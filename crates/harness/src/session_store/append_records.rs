use super::*;

impl JsonlSessionStore {
  /// 以会话文件目录创建存储（目录在首次写入时创建）。
  pub fn new(root: impl Into<PathBuf>) -> Self {
    Self {
      root: root.into(),
      locks: DashMap::new(),
      run_chains: DashMap::new(),
    }
  }

  /// 会话键的 hash：blake3 输出的 64 位小写十六进制串。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`。
  pub(crate) fn session_hash(key: &str) -> RiboResult<String> {
    if key.is_empty() {
      return Err(session_create_failed("", "empty session key"));
    }
    Ok(blake3::hash(key.as_bytes()).to_hex().to_string())
  }

  /// 会话 JSONL 路径：hash 前两位做目录，hash 全文做文件名。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`。
  pub(crate) fn session_path(&self, key: &str) -> RiboResult<PathBuf> {
    let hash = Self::session_hash(key)?;
    Ok(self.session_path_from_hash(&hash))
  }

  /// 由已算出的 hash 组装会话文件路径。
  pub(crate) fn session_path_from_hash(&self, hash: &str) -> PathBuf {
    self.root.join(&hash[..2]).join(format!("{hash}.jsonl"))
  }

  /// 追加一批消息（回合级原子写），每条记录携带本回合 `run_id`。
  ///
  /// 线性追加：`parent_id` 均为 `null`，回放时
  /// 按文件序解析为前一条消息的子节点。分支写入用
  /// [`append_with_parent`](Self::append_with_parent)。
  ///
  /// # Errors
  ///
  /// 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append(
    &self,
    key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    self.append_with_parent(key, run_id, None, messages).await
  }

  /// 追加一批消息并挂接到指定父节点。
  ///
  /// `parent_id = None` 等价于 [`append`](Self::append)（线性尾部）；
  /// `Some(id)` 时本批**第一条**消息挂到该历史节点，批内后续消息依次
  /// 挂到前一条新消息，形成从分支点出发的完整路径。旧分支记录不删除，
  /// 冷启动 `load` 默认沿最后一条消息（活跃叶）回溯。
  ///
  /// 不校验 `parent_id` 是否存在：回放侧对悬空父节点记
  /// [`DanglingParent`](ReplayDiagnosticCode::DanglingParent) 诊断并按根处理。
  ///
  /// # Errors
  ///
  /// 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_with_parent(
    &self,
    key: &str,
    run_id: &str,
    parent_id: Option<&str>,
    messages: &[Message],
  ) -> RiboResult<()> {
    // 空批次不产生 IO，也不创建文件
    if messages.is_empty() {
      return Ok(());
    }

    // hash 路径与逐键写锁（同键写入绝不并发）
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    self
      .append_message_batch_locked(key, &hash, run_id, parent_id, messages)
      .await?;
    Ok(())
  }

  /// 逐轮增量落盘：把本回合尚未落盘的产出追加进转录并续接 parent 链。
  ///
  /// `messages` 传「截至当前的累计回合产出」（与 `LoopReport.new_messages`
  /// 同一规则）；实现按 [`begin_run_chain`](Self::begin_run_chain) 建立的
  /// 运行链状态跳过已落盘前缀，只追加新增部分：首批挂到回合基点
  /// （分支叶或根），后续批次续接上一条记录，落盘进度随之推进。多次
  /// 调用幂等——重复传入已落盘前缀不产生重复记录。回合收尾由
  /// [`end_run_chain`](Self::end_run_chain) 回收状态。
  ///
  /// 与 [`append_with_parent`](Self::append_with_parent) 共用逐键写锁与
  /// 记录格式；每条记录 `ts` 取消息自身时间戳（产生时刻而非落盘时刻）。
  ///
  /// # Errors
  ///
  /// 同 [`append_with_parent`](Self::append_with_parent) 的错误语义。
  pub async fn append_run_progress(
    &self,
    key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    // 读取进度快照；无条目视为全新回合（根链起步）
    let state = self
      .run_chains
      .entry((key.to_string(), run_id.to_string()))
      .or_insert_with(|| RunChainState {
        base_parent: None,
        last_id: None,
        persisted: 0,
      })
      .clone();

    // 跳过已落盘前缀：本回合产出只增不减，按条数前缀对齐
    let skip = state.persisted.min(messages.len());
    if skip >= messages.len() {
      return Ok(());
    }
    let new_messages = &messages[skip..];
    // 首批挂回合基点（分支叶或根）；已写过则续接上一条记录
    let first_parent = state.last_id.clone().or(state.base_parent.clone());

    // hash 路径与逐键写锁（同键写入绝不并发）
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let last_id = self
      .append_message_batch_locked(
        key,
        &hash,
        run_id,
        first_parent.as_deref(),
        new_messages,
      )
      .await?;

    // 推进落盘进度。同 `(key, run_id)` 的写入按构造串行：循环逐轮触发、
    // 门面收尾在循环返回之后，无需额外互斥
    if let Some(mut st) = self
      .run_chains
      .get_mut(&(key.to_string(), run_id.to_string()))
    {
      st.persisted = skip + new_messages.len();
      st.last_id = Some(last_id);
    }
    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      appended = new_messages.len(),
      persisted = skip + new_messages.len(),
      "run progress appended"
    );
    Ok(())
  }

  /// 登记回合的运行链状态：记录本回合首批消息的挂接基点。
  ///
  /// 在回合启动前调用——分支续写传目标叶节点 id，普通回合传 `None`；
  /// 同 `(key, run_id)` 已有条目时保留原状（幂等）。
  pub fn begin_run_chain(
    &self,
    key: &str,
    run_id: &str,
    base_parent: Option<&str>,
  ) {
    self
      .run_chains
      .entry((key.to_string(), run_id.to_string()))
      .or_insert_with(|| RunChainState {
        base_parent: base_parent.map(str::to_string),
        last_id: None,
        persisted: 0,
      });
  }

  /// 回收回合的运行链状态（回合收尾调用，成败都回收）。
  pub fn end_run_chain(&self, key: &str, run_id: &str) {
    self
      .run_chains
      .remove(&(key.to_string(), run_id.to_string()));
  }

  /// 写入一批消息记录（调用方已持逐键写锁），返回最后一条记录 id。
  ///
  /// 首次写入前建立文件与首行 meta；每条记录的 `ts` 取消息自身时间戳，
  /// 批内按 `first_parent` 链式衔接。非空批次才允许进入。
  ///
  /// # Errors
  ///
  /// 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub(crate) async fn append_message_batch_locked(
    &self,
    key: &str,
    hash: &str,
    run_id: &str,
    first_parent: Option<&str>,
    messages: &[Message],
  ) -> RiboResult<String> {
    debug_assert!(!messages.is_empty(), "空批次由调用方拦截，不产生 IO");
    let path = self.session_path_from_hash(hash);

    // 首次写入前建立文件与首行 meta；当前已持写锁，create_session 内部不再拿锁
    self
      .create_session(key, &SessionMeta::user(key.to_string(), now_ms()))
      .await?;

    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;

    // 单次 write_all 尽量压低「写入一半」的窗口，但不承诺单系统调用
    // （write_all 内部可能多次 write）；并发 load 读到跨批次半行时由
    // load 的 CorruptLine 诊断兜底，重新 load 可自愈。
    let mut buffer = String::new();
    let mut current_parent = first_parent.map(str::to_string);
    for message in messages {
      // 记录 ts 取消息自身时间戳：批量落盘时保留每条消息的产生时刻，
      // 而非统一取落盘时刻
      let ts = message.timestamp();
      let id = next_record_id(ts);
      let record = WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Message {
          ts,
          id: id.clone(),
          run_id,
          parent_id: current_parent.as_deref(),
          message,
        },
      };
      let line = serde_json::to_string(&record).map_err(|err| {
        session_create_failed(key, format!("serialize message record: {err}"))
      })?;
      buffer.push_str(&line);
      buffer.push('\n');
      // 批内链式衔接：后续消息挂到刚写入的新节点
      current_parent = Some(id);
    }

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append session file: {err}"))
    })?;
    // 写时强同步：正常转录与 compaction 同等耐久性，
    // 进程崩溃 / 断电时已写入的回合产出不丢。LLM 单轮数十秒，
    // 几毫秒刷盘成本可忽略。
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync session file: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      parent_id = ?first_parent,
      messages = messages.len(),
      "session transcript appended"
    );
    Ok(current_parent.expect("非空批次至少写入一条记录"))
  }

  /// 追加一条摘要旁路记录。
  ///
  /// 与 `append` 共用逐键写锁；首轮（文件不存在）时先写 meta 首行。
  /// 摘要记录**不写回转录**：不截断、不删除任何 `message`。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_compaction(
    &self,
    key: &str,
    cache: &CompactionCache,
    kept_message_ids: Option<&[String]>,
  ) -> RiboResult<()> {
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    self
      .create_session(key, &SessionMeta::user(key.to_string(), now_ms()))
      .await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Compaction {
        summary: &cache.last_summary,
        checkpoint: cache.checkpoint_fingerprint.to_string(),
        model: &cache.summarizer_model,
        ts: cache.generated_at,
        summary_json: cache.summary_json.as_ref(),
        kept_message_ids,
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize compaction record: {err}"))
    })?;

    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;

    let mut buffer = String::new();
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append compaction record: {err}"))
    })?;
    // 显式同步：确保随后的读（回放 / 冷启动统计）立即看到完整内容
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync session file: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      checkpoint = %cache.checkpoint_fingerprint,
      "compaction record appended"
    );
    Ok(())
  }

  /// 追加一条软阈值兜底快照。
  ///
  /// 写「截至当前的全部回合产出」；与 `append` / `append_compaction`
  /// 共用逐键写锁，不与正常回合写交错。空快照不写（无兜底价值）。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_partial(
    &self,
    key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    // 空快照无兜底价值：中断场景下也没有可恢复的产出
    if messages.is_empty() {
      return Ok(());
    }

    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let mut file = self.open_for_append(key, &hash).await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Partial {
        run_id,
        messages,
        created_at: now_ms(),
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize partial record: {err}"))
    })?;

    let mut buffer = String::new();
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append partial record: {err}"))
    })?;
    // 兜底快照的目的就是抗崩溃，必须强同步
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync partial record: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      messages = messages.len(),
      "run checkpoint partial appended"
    );
    Ok(())
  }
}
