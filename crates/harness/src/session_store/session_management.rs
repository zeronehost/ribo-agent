use super::*;

impl JsonlSessionStore {
  /// 会话文件是否存在（IO 错误按不存在处理并告警）。
  pub async fn exists(&self, key: &str) -> bool {
    let Ok(hash) = Self::session_hash(key) else {
      return false;
    };
    let path = self.session_path_from_hash(&hash);
    match fs::try_exists(&path).await {
      Ok(exists) => exists,
      Err(err) => {
        tracing::warn!(session_key = %key, error = %err, "session exists check failed");
        false
      }
    }
  }

  /// 删除会话文件；文件不存在视为成功（幂等）。
  ///
  /// 与 `append` 使用同一把逐键写锁，避免「写入进行中删除」产生幽灵文件。
  pub async fn delete(&self, key: &str) -> RiboResult<()> {
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);

    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    match fs::remove_file(&path).await {
      Ok(()) => {
        tracing::info!(session_key = %key, "session file removed");
        Ok(())
      }
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
      Err(err) => Err(session_create_failed(
        key,
        format!("delete session file: {err}"),
      )),
    }
  }

  /// 列出全部会话键（无稳定顺序，调用方排序）。
  ///
  /// 只扫 hash 分片目录，根目录旧文件不再返回。
  pub async fn list_keys(&self) -> RiboResult<Vec<String>> {
    Ok(
      self
        .list_session_files()
        .await?
        .into_iter()
        .map(|file| file.key)
        .collect(),
    )
  }

  /// 列举新格式会话文件及其首行元数据。
  ///
  /// 只认两位小写 hex 子目录下的 64 位小写 hex 文件名。命名不合规的条目
  /// 忽略并记 debug（用户可能放置杂文件）；命名合规但 meta 缺失或损坏的
  /// 跳过并记 warn。
  ///
  /// # Errors
  ///
  /// 读取 sessions 目录失败 → `agent.session_create_failed`。
  pub async fn list_session_files(&self) -> RiboResult<Vec<SessionFile>> {
    let mut files = Vec::new();
    if !fs::try_exists(&self.root).await.unwrap_or(false) {
      return Ok(files);
    }

    let mut dirs = fs::read_dir(&self.root).await.map_err(|err| {
      session_create_failed("", format!("list sessions dir: {err}"))
    })?;
    while let Some(entry) = dirs.next_entry().await.map_err(|err| {
      session_create_failed("", format!("read sessions dir entry: {err}"))
    })? {
      if !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
        continue;
      }
      let name = entry.file_name();
      let Some(dir_name) = name.to_str() else {
        continue;
      };
      if !is_lower_hex(dir_name, 2) {
        tracing::debug!(
          dir = %entry.path().display(),
          "skip non-hex session subdirectory"
        );
        continue;
      }

      let mut entries = match fs::read_dir(entry.path()).await {
        Ok(entries) => entries,
        Err(err) => {
          tracing::warn!(
            dir = %entry.path().display(),
            error = %err,
            "read session subdirectory failed"
          );
          continue;
        }
      };
      while let Some(file) = entries.next_entry().await.map_err(|err| {
        session_create_failed("", format!("read sessions dir entry: {err}"))
      })? {
        let path = file.path();
        let name = file.file_name();
        let Some(file_name) = name.to_str() else {
          continue;
        };
        let Some(stem) = file_name.strip_suffix(".jsonl") else {
          tracing::debug!(file = %path.display(), "skip non-session file");
          continue;
        };
        if !is_lower_hex(stem, 64) {
          tracing::debug!(file = %path.display(), "skip non-session file");
          continue;
        }
        match Self::read_meta(&path).await {
          Ok(Some(meta)) => files.push(SessionFile {
            path,
            key: meta.key.clone(),
            meta,
          }),
          Ok(None) => tracing::warn!(
            file = %path.display(),
            "skip session file without meta"
          ),
          Err(err) => tracing::warn!(
            file = %path.display(),
            error = %err,
            "skip session file with corrupt meta"
          ),
        }
      }
    }
    Ok(files)
  }

  /// 按会话键读取首行 meta（[`Self::read_meta`] 的按键便捷入口）。
  ///
  /// # Errors
  ///
  /// 空 key 或 meta 损坏 → `agent.session_create_failed`。
  pub async fn session_meta(
    &self,
    key: &str,
  ) -> RiboResult<Option<SessionMeta>> {
    let path = self.session_path(key)?;
    Self::read_meta(&path).await
  }

  /// 读取会话文件首行 meta。
  ///
  /// `Ok(None)` 表示文件不存在或首行不是 meta；`Err` 表示首行是 meta
  /// 但 JSON 损坏、字段类型非法或读文件失败。缺字段按 User / None / 0 默认。
  ///
  /// # Errors
  ///
  /// 首行 meta 解析失败 → `agent.session_create_failed`。
  pub async fn read_meta(
    path: &std::path::Path,
  ) -> RiboResult<Option<SessionMeta>> {
    let content = match fs::read_to_string(path).await {
      Ok(content) => content,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
        return Ok(None);
      }
      Err(err) => {
        return Err(session_create_failed(
          path.display().to_string(),
          format!("read session file: {err}"),
        ));
      }
    };
    let Some(first) = content.lines().next() else {
      return Ok(None);
    };
    let value: serde_json::Value =
      serde_json::from_str(first.trim()).map_err(|err| {
        session_create_failed(
          path.display().to_string(),
          format!("parse meta record: {err}"),
        )
      })?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("meta") {
      return Ok(None);
    }
    let key = value
      .get("key")
      .and_then(serde_json::Value::as_str)
      .ok_or_else(|| {
        session_create_failed(
          path.display().to_string(),
          "meta record missing key",
        )
      })?;
    let kind = match value.get("kind").and_then(serde_json::Value::as_str) {
      Some("subagent") => SessionKind::Subagent,
      Some("user") | None => SessionKind::User,
      Some(other) => {
        return Err(session_create_failed(
          path.display().to_string(),
          format!("invalid session kind: {other}"),
        ));
      }
    };
    let parent_session_key = match value.get("parent_session_key") {
      None | Some(serde_json::Value::Null) => None,
      Some(serde_json::Value::String(parent)) => Some(parent.clone()),
      Some(_) => {
        return Err(session_create_failed(
          path.display().to_string(),
          "invalid parent_session_key",
        ));
      }
    };
    let created_at = match value.get("created_at") {
      None => 0,
      Some(value) => value.as_i64().ok_or_else(|| {
        session_create_failed(path.display().to_string(), "invalid created_at")
      })?,
    };
    Ok(Some(SessionMeta {
      key: key.to_string(),
      kind,
      parent_session_key,
      created_at,
    }))
  }

  /// 确保会话首行 meta 为指定形态（子代理会话标记的落盘入口）。
  ///
  /// 持 `write_lock(hash)` 调 `Self::create_session`：目标不存在时
  /// 写入 `meta`；已存在且首行 meta 的 key 一致时幂等成功（不覆盖，
  /// 既有 kind 保持不变）；key 不一致报 hash 碰撞、meta 损坏报创建失败。
  ///
  /// # Errors
  ///
  /// 同 `Self::create_session` 的错误语义。
  pub async fn ensure_meta(
    &self,
    key: &str,
    meta: &SessionMeta,
  ) -> RiboResult<()> {
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;
    self.create_session(key, meta).await
  }

  /// 创建会话文件并写首行 meta。
  ///
  /// 内部不拿锁：调用方须先持有 `write_lock(hash)`，避免重入死锁。
  /// 目标已存在时按首行 meta 区分幂等成功、hash 碰撞与 meta 损坏。
  ///
  /// # Errors
  ///
  /// 键不一致、hash 碰撞、meta 损坏或写盘失败 → `agent.session_create_failed`
  /// 或 `agent.session_hash_collision`。
  pub(crate) async fn create_session(
    &self,
    key: &str,
    meta: &SessionMeta,
  ) -> RiboResult<()> {
    if meta.key != key {
      return Err(session_create_failed(
        key,
        format!("meta key mismatch: {}", meta.key),
      ));
    }
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);
    fs::create_dir_all(path.parent().unwrap_or(&self.root))
      .await
      .map_err(|err| {
        session_create_failed(key, format!("create sessions dir: {err}"))
      })?;

    if fs::try_exists(&path).await.unwrap_or(false) {
      let len = fs::metadata(&path)
        .await
        .map_err(|err| {
          session_create_failed(key, format!("stat session file: {err}"))
        })?
        .len();
      if len > 0 {
        return match Self::read_meta(&path).await {
          Ok(Some(existing)) if existing.key == key => Ok(()),
          Ok(Some(_)) => Err(session_hash_collision(key)),
          Ok(None) => Err(session_create_failed(
            key,
            format!("existing session file has no meta: {}", path.display()),
          )),
          Err(err) => Err(session_create_failed(
            key,
            format!("existing session file has corrupt meta: {err}"),
          )),
        };
      }
      // 0 字节文件是 torn tail 截断后的中间态，按未初始化处理
      fs::remove_file(&path).await.map_err(|err| {
        session_create_failed(key, format!("remove empty session file: {err}"))
      })?;
    }

    let tmp = self.root.join(&hash[..2]).join(format!(
      ".{hash}.tmp.{}.{}",
      std::process::id(),
      RECORD_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
      .create_new(true)
      .write(true)
      .open(&tmp)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("create temp session file: {err}"))
      })?;
    let line = self.render_meta(meta)?;
    file.write_all(line.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("write meta record: {err}"))
    })?;
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync meta record: {err}"))
    })?;
    drop(file);
    fs::rename(&tmp, &path).await.map_err(|err| {
      session_create_failed(key, format!("rename temp session file: {err}"))
    })?;
    tracing::info!(session_key = %key, "session file created");
    Ok(())
  }

  /// TornTail 物理截断自愈：把文件截回最后一个合法 `\n` 处。
  ///
  /// 持逐键写锁，避免与并发 `append` / `delete` 竞争；锁内二次核对
  /// 当前文件长度，已变小（被并发修复）则跳过。失败仅告警，不影响
  /// 本次回放结果——自愈是尽力而为，不是正确性依赖。
  pub(crate) async fn truncate_torn_tail(
    &self,
    key: &str,
    hash: &str,
    path: &std::path::Path,
    content: &str,
  ) {
    // 末行损坏时，最后合法内容止于最后一个 '\n'；无 '\n' 说明整份
    // 文件只有半行（甚至 meta 都没写完），截断到 0。
    let valid_len = content.rfind('\n').map_or(0, |i| i + 1) as u64;

    let lock = self.write_lock(hash);
    let _guard = lock.lock().await;
    let opened = OpenOptions::new().write(true).open(path).await;
    let file = match opened {
      Ok(file) => file,
      Err(err) => {
        tracing::warn!(
          session_key = %key,
          error = %err,
          "torn tail truncation open failed; left as-is"
        );
        return;
      }
    };

    let current = file.metadata().await.map(|meta| meta.len()).unwrap_or(0);
    if current <= valid_len {
      // 已被并发截断或内容以 '\n' 结尾（末行完整但解析失败，属
      // CorruptLine 语义），无需截断
      return;
    }
    if let Err(err) = file.set_len(valid_len).await {
      tracing::warn!(
        session_key = %key,
        error = %err,
        "torn tail truncation failed; left as-is"
      );
      return;
    }
    if let Err(err) = file.sync_all().await {
      tracing::warn!(
        session_key = %key,
        error = %err,
        "torn tail truncation sync failed"
      );
    }
    tracing::warn!(
      session_key = %key,
      truncated_from = current,
      truncated_to = valid_len,
      "torn tail truncated to last valid line"
    );
  }

  /// 取（必要时创建）某 hash 的写锁，返回克隆的 `Arc` 以便跨 await 使用。
  pub(crate) fn write_lock(&self, hash: &str) -> Arc<Mutex<()>> {
    self
      .locks
      .entry(hash.to_string())
      .or_insert_with(|| Arc::new(Mutex::new(())))
      .clone()
  }
}
