use super::*;

impl JsonlSessionStore {
  /// 逐行解析 JSONL，收集回放所需的全部中间结构。
  ///
  /// 单行问题只记诊断、不中断回放；末行解析失败额外标记 `torn_tail`，
  /// 由 `load_impl` 持写锁物理截断。
  pub(crate) fn collect_replay(key: &str, content: &str) -> ReplayCollection {
    let mut collection = ReplayCollection::default();
    let lines: Vec<&str> = content.lines().collect();
    let last = lines.len().saturating_sub(1);

    for (index, raw) in lines.iter().enumerate() {
      let trimmed = raw.trim();
      if trimmed.is_empty() {
        continue;
      }
      let line = index + 1;

      let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
          let code = if index == last {
            collection.torn_tail = true;
            ReplayDiagnosticCode::TornTail
          } else {
            ReplayDiagnosticCode::CorruptLine
          };
          collection.diagnostics.push(ReplayDiagnostic { line, code });
          continue;
        }
      };

      // 版本：高版本按 v1 尽力回放
      let version = value
        .get("v")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::from(RECORD_VERSION));
      if version != u64::from(RECORD_VERSION) {
        collection.diagnostics.push(ReplayDiagnostic {
          line,
          code: ReplayDiagnosticCode::UnsupportedVersion,
        });
      }

      match value.get("type").and_then(serde_json::Value::as_str) {
        Some("meta") => {}
        Some("message") => {
          let run_id = value
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
          let id = value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("legacy-{line}"));
          // `parent_id` 缺失 / null => 线性尾部（前一条节点）；
          // 显式 id => 分支挂接。旧文件天然按线性链回放。
          let parent_id = value
            .get("parent_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| collection.nodes.last().map(|node| node.id.clone()));
          let Some(message_value) = value.get("message") else {
            continue;
          };
          match serde_json::from_value::<Message>(message_value.clone()) {
            Ok(message) => {
              if let Some(run_id) = run_id {
                collection.message_run_ids.insert(run_id);
              }
              collection.nodes.push(MessageNode {
                id,
                parent_id,
                line,
                message,
              });
            }
            Err(_) => collection.diagnostics.push(ReplayDiagnostic {
              line,
              code: ReplayDiagnosticCode::CorruptLine,
            }),
          }
        }
        Some("partial") => {
          match serde_json::from_value::<PartialRecord>(value.clone()) {
            Ok(record) => {
              if let Some(slot) = collection
                .partials
                .iter_mut()
                .find(|(_, run, _)| run == &record.run_id)
              {
                *slot = (line, record.run_id, record.messages);
              } else {
                collection.partials.push((
                  line,
                  record.run_id,
                  record.messages,
                ));
              }
            }
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "corrupt partial record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::CorruptLine,
              });
            }
          }
        }
        Some("run_end") => {
          match serde_json::from_value::<RunEndRecord>(value.clone()) {
            Ok(record) => {
              collection.completed_runs.insert(record.run_id);
            }
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "corrupt run_end record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::CorruptLine,
              });
            }
          }
        }
        Some("compaction") => {
          match serde_json::from_value::<CompactionRecord>(value.clone()) {
            Ok(record) => match record.checkpoint.parse::<u64>() {
              Ok(checkpoint) => {
                collection.compaction = Some(CompactionCache {
                  last_summary: record.summary,
                  checkpoint_fingerprint: checkpoint,
                  summarizer_model: record.model,
                  generated_at: record.ts,
                  summary_json: record.summary_json,
                });
              }
              Err(err) => {
                tracing::warn!(
                  session_key = %key,
                  line,
                  error = %err,
                  "stale compaction checkpoint ignored during replay"
                );
                collection.diagnostics.push(ReplayDiagnostic {
                  line,
                  code: ReplayDiagnosticCode::StaleCompaction,
                });
              }
            },
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "stale compaction record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::StaleCompaction,
              });
            }
          }
        }
        Some("snapshot") => {
          // 快照记录只是节点标签：不进转录、不决定读取起点；解析失败与
          // run_end 同规则记 CorruptLine，不中断回放。
          match serde_json::from_value::<SnapshotRecord>(value.clone()) {
            Ok(record) => {
              collection.snapshots.push(SessionSnapshot {
                line,
                name: record.name,
                node_id: record.node_id,
                ts: record.ts,
                run_id: record.run_id,
              });
            }
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "corrupt snapshot record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::CorruptLine,
              });
            }
          }
        }
        _ => collection.diagnostics.push(ReplayDiagnostic {
          line,
          code: ReplayDiagnosticCode::UnknownRecordType,
        }),
      }
    }

    // 悬空父节点诊断：回溯时该节点按根处理（不丢消息）
    let ids: HashSet<String> = collection
      .nodes
      .iter()
      .map(|node| node.id.clone())
      .collect();
    for node in &collection.nodes {
      if node
        .parent_id
        .as_ref()
        .is_some_and(|parent| !ids.contains(parent))
      {
        collection.diagnostics.push(ReplayDiagnostic {
          line: node.line,
          code: ReplayDiagnosticCode::DanglingParent,
        });
      }
    }

    collection
  }

  /// 渲染首行 `meta` 记录。
  pub(crate) fn render_meta(&self, meta: &SessionMeta) -> RiboResult<String> {
    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Meta {
        key: &meta.key,
        kind: meta.kind,
        parent_session_key: meta.parent_session_key.as_deref(),
        created_at: meta.created_at,
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(
        meta.key.as_str(),
        format!("serialize meta record: {err}"),
      )
    })?;
    Ok(format!("{line}\n"))
  }

  /// 供长期记忆投影器读取会话 JSONL。
  ///
  /// 容错规则与 [`load`](Self::load) 一致：非 JSON 行（含并发写时读到
  /// 的半行）跳过 + 告警，字段非法的 `message` / `partial` / `run_end`
  /// 记录同样跳过；旧记录无 `run_id` 时不产出投影记录（无法归属回合）。
  /// 返回的记录按物理行号升序，是续投排序的唯一依据。
  ///
  /// # Errors
  ///
  /// 键编码 / 文件读取失败 → `agent.*` 域错误。
  pub async fn load_projection(
    &self,
    key: &str,
  ) -> RiboResult<Vec<ProjectionRecord>> {
    let path = self.session_path(key)?;
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(
        key,
        format!("read session file for projection: {err}"),
      )
    })?;
    Ok(collect_projection(key, &content))
  }
}
