use super::*;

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
  pub(crate) async fn handle_chat(&mut self, text: String) {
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
  pub(crate) async fn handle_stop(&mut self) {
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
  pub(crate) async fn handle_sessions(&mut self, name: Option<String>) {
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
  pub(crate) fn pending_approval(
    &self,
  ) -> Option<&ra_tools::approval::ApprovalRequest> {
    match &self.turn {
      TurnState::Running {
        pending_approval: Some(req),
        ..
      } => Some(req.as_ref()),
      _ => None,
    }
  }

  /// 当前挂起的人类参与提问（普通审批返回 `None`）。
  pub(crate) fn pending_question(
    &self,
  ) -> Option<&ra_tools::approval::HumanQuestion> {
    match &self.turn {
      TurnState::Running {
        pending_approval: Some(req),
        ..
      } => req.question.as_ref(),
      _ => None,
    }
  }

  /// 挂起人类参与提问期间的输入：序号选择预设项，其余文本作为自定义需求。
  pub(crate) fn handle_question_reply(&mut self, line: &str) {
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
  pub(crate) fn handle_approval_request(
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
  pub(crate) async fn handle_steer(&mut self, text: &str) {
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
  pub(crate) fn send_approval_decision(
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
  pub(crate) fn reset_turn(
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
  pub(crate) async fn request_stop_if_running(&mut self) {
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
  pub(crate) async fn dispatch(&mut self, cmd: Command) {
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
}
