//! REPL 主循环：命令分派、在途回合管理与事件渲染。
//!
//! 核心不变式：
//! - **复位权威**在回合任务完成分支（`turn_done_rx` 能拿到 `prompt`
//!   的 `Result`）；`AgentEnd` 仅作渲染权威——它早于落盘完成
//!   （agent_loop 事件 emit 先于 `store.append`），若由它复位会在
//!   append 进行中放行下一轮并吞掉落盘失败；
//! - 在途回合与当前会话键解耦：`/sessions <name>` 只影响后续回合；
//! - stdout 只承载对话渲染与提示，tracing 日志由 logging 落文件。

use std::future::Future;

use ra_core::error::RiboResult;
use tokio::io::AsyncBufReadExt as _;
use tokio::sync::mpsc;

use crate::commands::{Command, parse_line};
use crate::config::ConfigMode;
use crate::config::assemble::CliSession;
use crate::render::Renderer;

/// 可注入输入源（生产用标准输入，E2E 用通道回放实现）。
pub trait LineSource {
  /// 取下一行输入；`None` 表示 EOF。
  ///
  /// 返回值用 RPITIT 并显式携带 `Send` 约束：[`Repl::run`] 的 future
  /// 需要跨任务 spawn（E2E 主循环与 REPL 并行驱动）。
  fn next_line(&mut self) -> impl Future<Output = Option<String>> + Send;
}

/// 审批请求流的 select 辅助：未装配通道（`None`）时永不触发。
async fn approval_request(
  rx: &mut Option<mpsc::UnboundedReceiver<ra_tools::approval::ApprovalRequest>>,
) -> Option<ra_tools::approval::ApprovalRequest> {
  match rx {
    Some(rx) => rx.recv().await,
    None => std::future::pending().await,
  }
}

/// 在途回合状态：在途 key 与当前会话键解耦。
enum TurnState {
  /// 空闲：可发起新回合。
  Idle,
  /// 回合进行中：`key` 为在途会话键（与当前会话键可不同）。
  ///
  /// `pending_approval` 非空表示回合挂起等待人工审批（工具执行链
  /// 内挂起，回合任务未结束）：输入分流按此进入审批应答模式，普通
  /// prompt 转 steering 注入。
  Running {
    /// 在途回合的会话键（`/stop` 定位用）。
    key: String,
    /// prompt 任务句柄（结果经 `turn_done_rx` 回传；EOF 收尾时等待）。
    task: tokio::task::JoinHandle<()>,
    /// 当前展示的待审批请求（`None` = 无挂起）；装箱避免枚举变体过大。
    pending_approval: Option<Box<ra_tools::approval::ApprovalRequest>>,
  },
}

/// REPL 主循环。
pub struct Repl<S: LineSource> {
  source: S,
  session: CliSession,
  renderer: Box<dyn Renderer + Send>,
  turn: TurnState,
  /// 当前会话键（`/sessions <name>` 切换）。
  current_key: String,
  /// prompt 任务结果通道（复位唯一权威）；每回合重建。
  /// `None`（全部 Sender 释放且无值）= 任务 panic 或被杀，异常终止。
  turn_done_rx: mpsc::Receiver<Result<(), ra_core::error::RiboError>>,
}

impl<S: LineSource + Send + 'static> Repl<S> {
  /// 创建 REPL（`renderer` 由调用方注入，E2E 用录制实现）。
  pub fn new(
    source: S,
    session: CliSession,
    renderer: Box<dyn Renderer + Send>,
  ) -> Self {
    let current_key = session.default_key.clone();
    // 占位通道：回合发起时整体重建（Sender 立即丢弃不影响 recv 语义）
    let (_tx, rx) = mpsc::channel(1);
    Self {
      source,
      session,
      renderer,
      turn: TurnState::Idle,
      current_key,
      turn_done_rx: rx,
    }
  }

  /// 主循环：三方 `select`（回合完成 / 输入行 / 事件流）。
  ///
  /// `biased` 保证回合完成优先于输入处理：回合自然收尾时，即使下一行
  /// 输入已就绪，也先复位再放行（避免「回合已结束但仍拒绝新 Chat」的
  /// 误报窗口）。
  ///
  /// # Errors
  ///
  /// 当前实现始终返回 `Ok`；保留 `RiboResult` 签名与装配/落盘错误
  /// 上浮路径对齐。
  pub async fn run(mut self) -> RiboResult<()> {
    banner(&self.session);
    // 审批请求流：装配未注入审批通道时为 None（分支永不触发）
    let mut approval_rx = self.session.approval_rx.take();
    loop {
      tokio::select! {
        biased;
        // 回合任务完成：复位 TurnState 的唯一权威
        result = self.turn_done_rx.recv(),
          if matches!(self.turn, TurnState::Running { .. }) =>
        {
          self.reset_turn(result);
        }
        // 审批请求（工具执行链挂起，等待人工决策）
        req = approval_request(&mut approval_rx) => {
          if let Some(req) = req {
            self.handle_approval_request(req);
          }
        }
        // 输入行
        line = self.source.next_line() => match line {
          // EOF：请求取消在途回合后退出（不等待收尾——进程即将结束）
          None => {
            self.request_stop_if_running().await;
            break;
          }
          Some(line) => match parse_line(&line) {
            // 挂起审批期间普通 prompt 转 steering（人工干预入口）
            Ok(Command::Chat(text)) if !text.is_empty() => {
              if self.pending_question().is_some() {
                self.handle_question_reply(&text);
              } else if self.pending_approval().is_some() {
                self.handle_steer(&text).await;
              } else {
                self.handle_chat(text).await;
              }
            }
            Ok(Command::Chat(_)) => {} // 空行忽略
            Ok(Command::Exit) => break,
            Ok(cmd) => self.dispatch(cmd).await,
            Err(e) => println!("{e}"),
          },
        },
        // 事件流：仅渲染权威；复位见回合完成分支
        recv = self.session.events.recv() => match recv {
          Ok(event) => self.renderer.on_event(&event),
          Err(broadcast_lagged) => {
            // broadcast 满载丢帧：丢弃基线等重同步
            let skipped = match broadcast_lagged {
              tokio::sync::broadcast::error::RecvError::Lagged(n) => n,
              tokio::sync::broadcast::error::RecvError::Closed => {
                self.renderer.on_closed();
                break;
              }
            };
            self.renderer.on_lagged(skipped);
          }
        },
      }
    }
    // 退出路径：回收插件事件分发 task（cancel 即时收敛，未 spawn 则 no-op）
    self.session.shutdown_event_dispatcher().await;
    Ok(())
  }

  /// 发起用户回合：在途时拒绝（串行回合，进度可观察）。
  async fn handle_chat(&mut self, text: String) {
    if matches!(self.turn, TurnState::Running { .. }) {
      println!("回合进行中：/stop 取消后可继续。");
      return;
    }
    // spawn prompt 任务（结果经通道回传）
    let key = self.current_key.clone();
    let (tx, rx) = mpsc::channel(1);
    let harness = self.session.harness.clone();
    let task_key = key.clone(); // 闭包持有副本，原值留给在途状态
    let task = tokio::spawn(async move {
      // Vec<Message> → ()：复位只关心成败
      let result = harness.prompt(&task_key, &text).await.map(|_| ());
      // 任务 panic/被杀时不发送：recv 返回 None，三分支兜底覆盖
      let _ = tx.send(result).await;
    });
    // 登记在途状态（key 与当前会话键解耦快照）
    self.turn_done_rx = rx;
    self.turn = TurnState::Running {
      key,
      task,
      pending_approval: None,
    };
  }

  /// `/stop`：触发取消并等待复位（终止渲染先于提示符）。
  ///
  /// spawn 的回合任务可能尚未注册运行标志（会话未建 / `running` 未
  /// 置位），`stop` 未命中时让出调度权重试；回合自然收尾的结果经
  /// `try_recv` 探测，避免死等。
  async fn handle_stop(&mut self) {
    let TurnState::Running { key, .. } = &self.turn else {
      println!("没有进行中的回合。");
      return;
    };
    let key = key.clone();

    // 触发取消（重试直至命中或回合已自行收尾）
    loop {
      if self.session.harness.stop(&key).await {
        break;
      }
      // 未命中：让出调度权让回合任务推进（注册运行或收尾）
      tokio::task::yield_now().await;
      match self.turn_done_rx.try_recv() {
        // 回合已自然收尾（结果缓冲在通道）
        Ok(result) => {
          self.reset_turn(Some(result));
          return;
        }
        // 任务 panic / 被杀（Sender 全部释放且无值）
        Err(mpsc::error::TryRecvError::Disconnected) => {
          self.reset_turn(None);
          return;
        }
        Err(mpsc::error::TryRecvError::Empty) => {}
      }
    }

    // 等待复位（取消收敛后 prompt 返回 Ok）
    while matches!(self.turn, TurnState::Running { .. }) {
      // 先取值再复位（避免 recv 与 reset_turn 的借用重叠）
      let result = self.turn_done_rx.recv().await;
      self.reset_turn(result);
    }
  }

  /// `/sessions [name]`：无参列出会话；带参切换会话（不存在则新建）。
  ///
  /// 在途回合时拒绝切换（串行回合期间切换会让「在途」与
  /// 「当前」分离，保持语义简单）。
  async fn handle_sessions(&mut self, name: Option<String>) {
    let Some(name) = name else {
      self.print_sessions().await;
      return;
    };
    if matches!(self.turn, TurnState::Running { .. }) {
      println!("回合进行中：/stop 取消后再切换会话。");
      return;
    }
    if name == self.current_key {
      println!("已在会话 {name}。");
      return;
    }
    let existed = self
      .session
      .harness
      .list_sessions()
      .await
      .iter()
      .any(|k| k == &name);
    self.current_key = name.clone();
    if existed {
      println!("已切换到会话 {name}");
    } else {
      println!("会话 {name} 不存在，已新建（空白历史）。");
    }
  }

  /// 当前展示的待审批请求（无挂起为 `None`）。
  fn pending_approval(&self) -> Option<&ra_tools::approval::ApprovalRequest> {
    match &self.turn {
      TurnState::Running {
        pending_approval: Some(req),
        ..
      } => Some(req.as_ref()),
      _ => None,
    }
  }

  /// 当前挂起的人类参与提问（普通审批返回 `None`）。
  fn pending_question(&self) -> Option<&ra_tools::approval::HumanQuestion> {
    match &self.turn {
      TurnState::Running {
        pending_approval: Some(req),
        ..
      } => req.question.as_ref(),
      _ => None,
    }
  }

  /// 挂起人类参与提问期间的输入：序号选择预设项，其余文本作为自定义需求。
  fn handle_question_reply(&mut self, line: &str) {
    let options = self
      .pending_question()
      .map(ra_tools::approval::HumanQuestion::display_options)
      .unwrap_or_default();
    match parse_question_reply(line, &options) {
      QuestionReply::Empty => println!("回答不能为空，请重新输入。"),
      QuestionReply::ChooseCustom => {
        println!("已选择自定义项，请输入你的具体需求：")
      }
      QuestionReply::Answer(outcome) => self.send_approval_decision(outcome),
    }
  }

  /// 收到审批请求：展示卡片并进入挂起态（输入分流生效）。
  fn handle_approval_request(
    &mut self,
    req: ra_tools::approval::ApprovalRequest,
  ) {
    if let Some(question) = &req.question {
      println!();
      println!("❓ 需要你的决定（request_id: {}）", req.request_id);
      println!("   问题：{}", question.question);
      let options = question.display_options();
      if !options.is_empty() {
        println!("   选项：");
        for (index, option) in options.iter().enumerate() {
          println!("     {}. {option}", index + 1);
        }
        println!(
          "   输入序号选择，或直接输入你的需求（自定义）；/stop 取消回合"
        );
      } else {
        println!("   请直接输入回答；/stop 取消回合");
      }
      let TurnState::Running {
        pending_approval, ..
      } = &mut self.turn
      else {
        println!("   （回合已结束，该请求将被丢弃）");
        return;
      };
      *pending_approval = Some(Box::new(req));
      return;
    }
    println!();
    println!("⛔ 待审批 {}（request_id: {}）", req.tool, req.request_id);
    if !req.reason.is_empty() {
      println!("   原因：{}", req.reason);
    }
    println!("   参数：{}", req.args_display);
    if let Some(suggestion) = &req.suggested_edit {
      println!("   改参建议：{suggestion}");
    }
    println!(
      "   /approve [note]｜/deny [note]｜/approve-edit <json>｜/approve-session｜/stop 取消"
    );
    let TurnState::Running {
      pending_approval, ..
    } = &mut self.turn
    else {
      // 回合已收尾（审批请求与回合结束竞态）：丢弃请求，manager 侧
      // pending 无人应答将随超时 fail-closed
      println!("   （回合已结束，该请求将被丢弃）");
      return;
    };
    *pending_approval = Some(Box::new(req));
  }

  /// 挂起审批期间的普通 prompt：读入即转 steering（不等待决策）。
  async fn handle_steer(&mut self, text: &str) {
    let TurnState::Running { key, .. } = &self.turn else {
      return;
    };
    let key = key.clone();
    match self.session.harness.steer(&key, text).await {
      true => println!("已注入 steer，将在审批结束后生效。"),
      false => println!("steer 注入失败（会话或运行不可达）。"),
    }
  }

  /// 送出审批决策：按当前挂起请求的 `request_id` 取走 oneshot 发送。
  ///
  /// 迟到决策（回合已收尾）静默丢弃；`/approve-session` 生成会话级
  /// 授权指令（落盘由桥在通道返回前完成）。
  fn send_approval_decision(
    &mut self,
    outcome: ra_tools::approval::ApprovalOutcome,
  ) {
    let TurnState::Running {
      key,
      pending_approval,
      ..
    } = &mut self.turn
    else {
      println!("当前没有待审批请求。");
      return;
    };
    let Some(req) = pending_approval.take() else {
      println!("当前没有待审批请求。");
      return;
    };
    let _ = key;
    if let Some(sender) = self.session.approval_bridge.take(&req.request_id) {
      let _ = sender.send(outcome);
      println!("决策已送达（{req} 等待执行结果）。", req = req.tool);
    } else {
      println!("决策未送达（请求已被丢弃或已应答）。");
    }
  }

  /// 复位在途回合：`turn_done` 结果三分支（复位唯一权威）。
  fn reset_turn(
    &mut self,
    result: Option<Result<(), ra_core::error::RiboError>>,
  ) {
    match result {
      Some(Ok(())) => {} // 正常收敛（含 Aborted；AgentEnd 已渲染）
      Some(Err(e)) => println!("落盘失败：{e}"),
      None => println!("回合异常终止"), // 任务 panic / 被杀兜底
    }
    self.turn = TurnState::Idle;
  }

  /// EOF 退出前请求取消在途回合并等待任务收尾（进程退出态干净）。
  async fn request_stop_if_running(&mut self) {
    if let TurnState::Running { key, .. } = &self.turn {
      let key = key.clone();
      let _ = self.session.harness.stop(&key).await;
    }
    // 取任务句柄并等待：prompt 任务在取消收敛后自然退出；
    // 未在途（Idle）时 replace 返回 Idle，无需等待
    if let TurnState::Running { task, .. } =
      std::mem::replace(&mut self.turn, TurnState::Idle)
    {
      let _ = task.await;
    }
  }

  /// 命令分派（`Chat` 与 `Exit` 已在主循环分流）。
  async fn dispatch(&mut self, cmd: Command) {
    match cmd {
      Command::Chat(_) => unreachable!("Chat 已在主循环分流"),
      Command::Help => print_help(),
      Command::Stop | Command::Cancel => self.handle_stop().await,
      Command::Skills => self.print_skills(),
      Command::Sessions(name) => self.handle_sessions(name).await,
      Command::Snapshot(name) => self.handle_snapshot(name).await,
      Command::Snapshots => self.handle_snapshots().await,
      Command::Rollback(target) => self.handle_rollback(target).await,
      Command::Model(arg) => self.handle_model(arg).await,
      Command::Status => self.print_status().await,
      Command::Usage => self.print_usage().await,
      Command::History(n) => self.print_history(n).await,
      Command::Approve { note } => {
        self.send_approval_decision(
          ra_tools::approval::ApprovalOutcome::Approve { grant: None },
        );
        let _ = note;
      }
      Command::Deny { note } => {
        self.send_approval_decision(
          ra_tools::approval::ApprovalOutcome::Deny { note },
        );
      }
      Command::ApproveEdit(json_text) => {
        match serde_json::from_str::<serde_json::Value>(&json_text) {
          Ok(args) => {
            self.send_approval_decision(
              ra_tools::approval::ApprovalOutcome::Edit { args, note: None },
            );
          }
          // 解析失败保持挂起，等待再次决策
          Err(e) => println!("参数 JSON 解析失败：{e}"),
        }
      }
      Command::ApproveSession { note } => {
        // 会话级即席授权：工具名取当前挂起请求
        let tool = self
          .pending_approval()
          .map(|req| req.tool.clone())
          .unwrap_or_default();
        self.send_approval_decision(
          ra_tools::approval::ApprovalOutcome::Approve {
            grant: Some(ra_tools::approval::GrantSpec {
              kind: ra_tools::approval::GrantSpecKind::Session,
              tool,
              note,
            }),
          },
        );
      }
      Command::Exit => unreachable!("Exit 已在主循环分流"),
    }
  }

  /// `/snapshot <name>`：给当前活跃叶打命名快照标签。
  ///
  /// 运行中拒绝——快照指向的「会话末尾」随回合产出漂移，分支操作
  /// 串行化的落地形态。
  async fn handle_snapshot(&mut self, name: String) {
    if matches!(self.turn, TurnState::Running { .. }) {
      println!("回合进行中：/stop 取消后再打快照。");
      return;
    }
    match self
      .session
      .harness
      .session_snapshot(&self.current_key, &name)
      .await
    {
      Ok(()) => println!("快照 {name} 已保存（指向会话末尾）。"),
      Err(err) => println!("快照失败：{err}"),
    }
  }

  /// `/snapshots`：列出命名快照（重名取最新一条展示）。
  async fn handle_snapshots(&mut self) {
    let snapshots = match self
      .session
      .harness
      .session_snapshots(&self.current_key)
      .await
    {
      Ok(snapshots) => snapshots,
      Err(err) => {
        println!("读取快照失败：{err}");
        return;
      }
    };
    if snapshots.is_empty() {
      println!("（无快照，/snapshot <name> 打标）");
      return;
    }
    // 重名以文件序最后一条为最新；节点摘自行由 session_nodes 反查
    let nodes = self
      .session
      .harness
      .session_nodes(&self.current_key)
      .await
      .unwrap_or_default();
    let mut latest: std::collections::HashMap<
      &str,
      &ra_harness::SessionSnapshot,
    > = std::collections::HashMap::new();
    for snapshot in &snapshots {
      latest.insert(snapshot.name.as_str(), snapshot);
    }
    for (name, snapshot) in latest {
      let node = nodes
        .iter()
        .find(|node| node.id == snapshot.node_id)
        .map(|node| snapshot_preview(&node.message))
        .unwrap_or_else(|| "（节点不可见）".to_string());
      println!("{name} → {}｜{node}", snapshot.node_id);
    }
  }

  /// `/rollback <name|node-id>`：回滚到目标节点，旧分支保留。
  ///
  /// 运行中拒绝 + `Harness::rollback` 内 `session_busy` 双重门禁；
  /// 摘要文本直接展示（结构化六段或降级占位）。
  async fn handle_rollback(&mut self, target: String) {
    if matches!(self.turn, TurnState::Running { .. }) {
      println!("回合进行中：/stop 取消后再回滚。");
      return;
    }
    match self
      .session
      .harness
      .rollback(&self.current_key, &target)
      .await
    {
      Ok(outcome) => {
        if outcome.abandoned_messages == 0 {
          println!(
            "已回滚到 {}（无放弃内容，未生成摘要）。",
            outcome.target_node_id
          );
        } else {
          println!(
            "已回滚到 {}，放弃 {} 条消息（旧分支保留）。",
            outcome.target_node_id, outcome.abandoned_messages
          );
        }
        if outcome.duplicate_names > 1 {
          println!(
            "注意：{} 个同名快照，已回滚到最新。",
            outcome.duplicate_names
          );
        }
        if let Some(text) = &outcome.summary_text {
          println!("分支摘要：\n{text}");
        }
      }
      Err(err) => println!("回滚失败：{err}"),
    }
  }

  /// `/model [provider/]model`：查看或切换会话模型。
  ///
  /// 无参显示当前生效模型与来源（会话 override 或 routing.default）；
  /// 带参切换——provider 省略时沿用装配默认 provider。切换走
  /// `Harness::set_session_model`：可达模型集校验 + 运行中拒绝 +
  /// 落 `<model-switched>` 标签，重启回落默认（临时语义）。
  async fn handle_model(&mut self, arg: Option<String>) {
    let Some(spec) = arg else {
      match self
        .session
        .harness
        .session_model_override(&self.current_key)
        .await
      {
        Some((provider, model)) => {
          println!("当前模型：{provider}/{model}（会话内切换，重启回落默认）");
        }
        None => println!(
          "当前模型：{}/{}（routing.default）",
          self.session.provider_id, self.session.model_name
        ),
      }
      return;
    };
    let (provider, model) = match spec.split_once('/') {
      Some((p, m)) if !p.is_empty() && !m.is_empty() => {
        (p.to_string(), m.to_string())
      }
      _ => {
        // 只有 model 段：沿用装配默认 provider
        (self.session.provider_id.clone(), spec)
      }
    };
    match self
      .session
      .harness
      .set_session_model(&self.current_key, &provider, &model)
      .await
    {
      Ok(display) => println!("已切换到 {display}（临时生效，重启回落默认）。"),
      Err(err) => println!("切换失败：{err}"),
    }
  }

  /// `/status`：状态摘要（会话键 / 模式 / 在途回合 / 上下文三态）。
  ///
  /// 上下文三态（压缩前消息估算 / 已压缩占比 / 当前请求估算）读自最近一次
  /// 上下文装配写入会话的统计；未装配过显示 ctx: —。
  async fn print_status(&mut self) {
    let in_flight = matches!(self.turn, TurnState::Running { .. });
    let mode = match self.session.mode {
      ConfigMode::Real => "real",
      ConfigMode::Mock => "mock",
    };
    tracing::info!(
      session_key = %self.current_key,
      mode,
      in_flight,
      "status command invoked"
    );
    println!(
      "session: {} | mode: {mode} | in_flight: {in_flight} | warnings: {}",
      self.current_key,
      self.session.warnings.len()
    );
    // 三态：压缩前可见消息估算 token（不含 system prompt）；已压缩占其百分比；
    // 当前请求估算 token（system prompt + 压缩后消息）+ 占窗口百分比
    match self
      .session
      .harness
      .session_compaction_stats(&self.current_key)
      .await
    {
      Some(stats) => {
        let compressed_pct = if stats.total_tokens > 0 {
          stats.compressed_tokens as f64 / stats.total_tokens as f64 * 100.0
        } else {
          0.0
        };
        let window = self.session.context_window;
        let current_part = if window > 0 {
          format!(
            " ({:.0}%)",
            stats.current_tokens as f64 / window as f64 * 100.0
          )
        } else {
          String::new()
        };
        println!(
          "ctx: messages={} tokens | compressed={:.0}% | current={}{}",
          stats.total_tokens,
          compressed_pct,
          stats.current_tokens,
          current_part
        );
      }
      None => println!("ctx: —"),
    }
  }

  /// `/usage`：会话三维用量聚合（总量 / 模型 / 工具）。
  async fn print_usage(&mut self) {
    tracing::info!(
      session_key = %self.current_key,
      "usage command invoked"
    );
    let Some(snapshot) =
      self.session.harness.usage_snapshot(&self.current_key).await
    else {
      println!("usage: —（会话尚无用量）");
      return;
    };
    println!(
      "session: tokens={} cost={:.6} USD",
      snapshot.total.context_tokens(),
      snapshot.total.cost.total
    );
    for (model, usage) in &snapshot.by_model {
      println!(
        "  model {model}: tokens={} cost={:.6}",
        usage.context_tokens(),
        usage.cost.total
      );
    }
    for (tool, usage) in &snapshot.by_tool {
      println!(
        "  tool {tool}: calls={} ok={} failed={}",
        usage.calls, usage.succeeded, usage.failed
      );
    }
  }

  /// `/skills`：技能名 + 装配期诊断。
  fn print_skills(&self) {
    tracing::info!(
      session_key = %self.current_key,
      skills = self.session.skills.len(),
      diagnostics = self.session.skill_diagnostics.len(),
      "skills command invoked"
    );
    if self.session.skills.is_empty()
      && self.session.skill_diagnostics.is_empty()
    {
      println!("（无技能）");
      return;
    }
    for (name, origin) in self
      .session
      .skills
      .iter()
      .zip(self.session.skill_origins.iter())
    {
      let origin_label = match origin.as_str() {
        "project" => "来自项目".to_string(),
        "global" => "来自全局".to_string(),
        other if other.starts_with("plugin:") => {
          format!("来自插件 {}", &other["plugin:".len()..])
        }
        other => other.to_string(),
      };
      println!("skill: {name}（{origin_label}）");
    }
    for diagnostic in &self.session.skill_diagnostics {
      println!("diagnostic: {diagnostic}");
    }
  }

  /// `/sessions`：列出全部会话键（内存 ∪ 磁盘）。
  ///
  /// `&mut self`：async 方法跨 await 持有引用时，`&self` 会要求
  /// `Repl: Sync`（`Box<dyn Renderer + Send>` 非 Sync），导致 run 的
  /// future 失去 `Send`（E2E 需 spawn）。全部 async 方法统一 `&mut self`。
  async fn print_sessions(&mut self) {
    let keys = self.session.harness.list_sessions().await;
    if keys.is_empty() {
      println!("（无会话）");
      return;
    }
    println!("{}", keys.join(", "));
  }

  /// `/history [n]`：当前会话最近 n 条历史记录。
  async fn print_history(&mut self, n: usize) {
    let messages = match self
      .session
      .harness
      .session_messages(&self.current_key)
      .await
    {
      Ok(messages) => messages,
      Err(e) => {
        println!("读取历史失败：{e}");
        return;
      }
    };
    if messages.is_empty() {
      println!("（会话 {} 无历史）", self.current_key);
      return;
    }
    let skip = messages.len().saturating_sub(n);
    for message in &messages[skip..] {
      println!("{}", summarize_message(message));
    }
  }
}

/// 启动横幅：模式 + 降级原因（模式显式化）。
fn banner(session: &CliSession) {
  let mode = match session.mode {
    ConfigMode::Real => "real",
    ConfigMode::Mock => "mock",
  };
  println!("ribo v0.0.1（{mode} 模式）");
  for warning in &session.warnings {
    println!("  - {warning}");
  }
  println!("输入 /help 查看命令。");
}

/// `/help` 命令清单（与 TUI 帮助浮层共用 `COMMANDS` 元数据表）。
fn print_help() {
  println!("命令：");
  for meta in crate::commands::COMMANDS {
    let alias = if meta.aliases.is_empty() {
      String::new()
    } else {
      format!("({})", meta.aliases.join(" "))
    };
    let args = if meta.args.is_empty() {
      String::new()
    } else {
      format!(" {} ", meta.args)
    };
    println!(
      "{:<16} {}",
      format!("{}{alias}{args}", meta.name),
      meta.description
    );
  }
  println!("其余输入作为消息发送给模型。");
}

/// 历史记录单行摘要：角色 + 首个文本块（`/history` 输出）。
fn summarize_message(message: &ra_core::message::Message) -> String {
  match message {
    ra_core::message::Message::User(user) => {
      let text = match &user.content {
        ra_core::message::UserContent::Text(text) => text.clone(),
        ra_core::message::UserContent::Blocks(blocks) => blocks
          .iter()
          .find_map(|b| match b {
            ra_core::message::Content::Text(t) => Some(t.content.clone()),
            _ => None,
          })
          .unwrap_or_default(),
      };
      format!("user: {text}")
    }
    ra_core::message::Message::Assistant(assistant) => {
      let text = assistant
        .content
        .iter()
        .find_map(|b| match b {
          ra_core::message::Content::Text(t) => Some(t.content.clone()),
          _ => None,
        })
        .unwrap_or_else(|| match assistant.stop_reason {
          ra_core::message::StopReason::Aborted => "（已中止）".to_string(),
          ra_core::message::StopReason::Error => "（失败）".to_string(),
          _ => "（无文本）".to_string(),
        });
      format!("assistant: {text}")
    }
    ra_core::message::Message::ToolResult(result) => {
      format!("tool_result: {}", result.tool_call_id)
    }
  }
}

/// 快照列表单行摘要：节点末消息截断 80 字符 + 打标时间。
fn snapshot_preview(message: &ra_core::message::Message) -> String {
  let summary = summarize_message(message);
  let mut truncated: String = summary.chars().take(80).collect();
  if summary.chars().count() > 80 {
    truncated.push('…');
  }
  let ts = match message {
    ra_core::message::Message::User(user) => user.timestamp,
    ra_core::message::Message::Assistant(assistant) => assistant.timestamp,
    ra_core::message::Message::ToolResult(result) => result.timestamp,
  };
  format!("{truncated}（ts={ts}）")
}

/// 标准输入行源（生产入口）。
pub struct StdinLineSource {
  lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>,
}

impl StdinLineSource {
  /// 创建标准输入行源。
  pub fn new() -> Self {
    Self {
      lines: tokio::io::BufReader::new(tokio::io::stdin()).lines(),
    }
  }
}

impl Default for StdinLineSource {
  fn default() -> Self {
    Self::new()
  }
}

impl LineSource for StdinLineSource {
  async fn next_line(&mut self) -> Option<String> {
    // IO 错误（stdin 关闭等）按 EOF 处理：交互进程不因管道断裂 panic
    self.lines.next_line().await.ok().flatten()
  }
}

/// 人类参与提问的输入解析结果。
enum QuestionReply {
  /// 空输入，保持挂起。
  Empty,
  /// 选中自定义项，等待用户具体需求。
  ChooseCustom,
  /// 已生成回答回执。
  Answer(ra_tools::approval::ApprovalOutcome),
}

/// 将 REPL 输入行解析为回答回执：
/// 数字序号命中预设选项即选中；命中自定义项提示继续输入；
/// 其余非空文本一律作为自定义需求回灌模型。
fn parse_question_reply(line: &str, options: &[String]) -> QuestionReply {
  use ra_tools::approval::{ApprovalOutcome, HumanAnswer, HumanQuestion};

  let trimmed = line.trim();
  if trimmed.is_empty() {
    return QuestionReply::Empty;
  }
  let is_index = !options.is_empty()
    && trimmed.len() <= 2
    && trimmed.chars().all(|ch| ch.is_ascii_digit());
  if is_index {
    let index = trimmed.parse::<usize>().unwrap_or(0);
    if let Some(option) = options.get(index.saturating_sub(1)) {
      if HumanQuestion::is_custom_option(option) {
        return QuestionReply::ChooseCustom;
      }
      return QuestionReply::Answer(ApprovalOutcome::Answer(
        HumanAnswer::chosen(option.clone()),
      ));
    }
  }
  QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer::custom(trimmed)))
}

#[cfg(test)]
mod tests {
  use ra_tools::approval::{ApprovalOutcome, CUSTOM_OPTION, HumanAnswer};

  use super::*;

  // 场景：序号选择预设项、选中自定义项、直接输入自定义需求。
  #[test]
  fn parse_question_reply_covers_choice_and_custom() {
    let options = vec!["方案 A".into(), "方案 B".into(), CUSTOM_OPTION.into()];
    assert!(matches!(
      parse_question_reply("2", &options),
      QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer {
        selected: Some(option),
        ..
      })) if option == "方案 B"
    ));
    assert!(matches!(
      parse_question_reply("3", &options),
      QuestionReply::ChooseCustom
    ));
    assert!(matches!(
      parse_question_reply("保留旧接口", &options),
      QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer {
        selected: None,
        text,
      })) if text == "保留旧接口"
    ));
    assert!(matches!(
      parse_question_reply("   ", &options),
      QuestionReply::Empty
    ));
    // 自由输入模式（无选项）：任意文本直接作为回答
    assert!(matches!(
      parse_question_reply("偏好简洁", &[]),
      QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer {
        selected: None,
        text,
      })) if text == "偏好简洁"
    ));
  }
}
