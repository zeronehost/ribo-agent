use super::*;

#[async_trait]
impl MemoryStore for FileMemoryStore {
  async fn upsert(&self, records: Vec<MemoryRecord>) -> RiboResult<()> {
    if records.is_empty() {
      return Ok(());
    }
    #[cfg(test)]
    {
      if self.fail_writes.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(plain_error(CODE_IO, "simulated write failure"));
      }
    }

    let mut payload = String::new();
    for record in &records {
      payload.push_str(&serde_json::to_string(record).map_err(|err| {
        io_error(CODE_INVALID, "serialize memory record", err)
      })?);
      payload.push('\n');
    }
    fs::create_dir_all(&self.root)
      .await
      .map_err(|err| io_error(CODE_IO, "create memory directory", err))?;
    let path = self.root.join("records.jsonl");
    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| io_error(CODE_IO, "open records file", err))?;
    file
      .write_all(payload.as_bytes())
      .await
      .map_err(|err| io_error(CODE_IO, "write records file", err))?;
    file
      .sync_all()
      .await
      .map_err(|err| io_error(CODE_IO, "sync records file", err))?;
    drop(file);

    for record in records {
      self.replace_indexed(record)?;
    }
    Ok(())
  }

  async fn search(
    &self,
    query: &MemoryQuery<'_>,
  ) -> RiboResult<Vec<MemoryHit>> {
    let tokens = query_tokens(query.text);
    if tokens.is_empty() {
      return Ok(Vec::new());
    }
    let selected: Vec<MemoryRecord> = match query.session_scope {
      MemoryScope::All => self
        .all
        .read()
        .map_err(|_| plain_error(CODE_LOCK, "memory index lock poisoned"))?
        .clone(),
      MemoryScope::Only(key) => self
        .by_session
        .get(key)
        .map(|entries| (*entries.value()).clone())
        .unwrap_or_default(),
    };
    let now_secs = now_ms() / 1000;
    let mut hits = Vec::new();
    for record in selected {
      if !query.kinds.is_empty() && !query.kinds.contains(&record.kind) {
        continue;
      }
      let score = score_record(&record, &tokens, now_secs);
      if score >= query.min_score {
        hits.push(MemoryHit { record, score });
      }
    }
    hits.sort_by(|left, right| {
      right
        .score
        .total_cmp(&left.score)
        .then_with(|| right.record.created_at.cmp(&left.record.created_at))
        .then_with(|| left.record.id.cmp(&right.record.id))
    });
    hits.truncate(query.limit);
    Ok(hits)
  }

  async fn last_projected(
    &self,
    session_key: &str,
  ) -> RiboResult<Option<MemoryCursor>> {
    let _guard = self.cursor_write_lock.lock().await;
    Ok(
      self
        .cursors
        .get(session_key)
        .map(|cursor| (*cursor.value()).clone()),
    )
  }

  async fn mark_projected(
    &self,
    session_key: &str,
    run_id: &str,
    line: usize,
  ) -> RiboResult<()> {
    let _guard = self.cursor_write_lock.lock().await;
    let previous = self
      .cursors
      .get(session_key)
      .map(|cursor| (*cursor.value()).clone());
    self.cursors.insert(
      session_key.to_string(),
      MemoryCursor {
        run_id: run_id.to_string(),
        line,
      },
    );
    if let Err(err) = self.write_cursor_file().await {
      match previous {
        Some(old) => {
          self.cursors.insert(session_key.to_string(), old);
        }
        None => {
          self.cursors.remove(session_key);
        }
      }
      return Err(err);
    }
    Ok(())
  }
}

pub(crate) fn is_cjk(ch: char) -> bool {
  matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

pub(crate) fn push_token(tokens: &mut Vec<String>, token: String) {
  if !token.is_empty() && !tokens.contains(&token) {
    tokens.push(token);
  }
}

pub(crate) fn flush_word(word: &mut String, tokens: &mut Vec<String>) {
  if !word.is_empty() {
    push_token(tokens, word.to_lowercase());
    word.clear();
  }
}

/// 查询分词：ASCII 词整体保留，中文连续段取相邻二元组（单字段保留单字）。
pub(crate) fn query_tokens(text: &str) -> Vec<String> {
  let chars: Vec<char> = text.chars().collect();
  let mut tokens = Vec::new();
  let mut word = String::new();
  let mut index = 0;
  while index < chars.len() {
    let ch = chars[index];
    if ch.is_ascii_alphanumeric() {
      word.push(ch);
      index += 1;
      continue;
    }
    flush_word(&mut word, &mut tokens);
    if is_cjk(ch) {
      let start = index;
      while index < chars.len() && is_cjk(chars[index]) {
        index += 1;
      }
      let run = &chars[start..index];
      if run.len() == 1 {
        push_token(&mut tokens, run[0].to_string());
      } else {
        for pair in run.windows(2) {
          push_token(&mut tokens, pair.iter().collect());
        }
      }
      continue;
    }
    index += 1;
  }
  flush_word(&mut word, &mut tokens);
  tokens
}

pub(crate) fn score_record(
  record: &MemoryRecord,
  tokens: &[String],
  now_secs: i64,
) -> f32 {
  let mut haystack = record.content.to_lowercase();
  for tag in &record.tags {
    haystack.push(' ');
    haystack.push_str(&tag.to_lowercase());
  }
  let hits = tokens
    .iter()
    .filter(|token| haystack.contains(token.as_str()))
    .count();
  let keyword_hit = hits as f32 / tokens.len() as f32;
  let tag_hit = if record.tags.is_empty() {
    0.0
  } else {
    let matched = record
      .tags
      .iter()
      .filter(|tag| {
        let tag = tag.to_lowercase();
        tokens.iter().any(|token| {
          tag.contains(token.as_str()) || token.contains(tag.as_str())
        })
      })
      .count();
    matched as f32 / record.tags.len() as f32
  };
  let importance = record.importance.clamp(0.0, 1.0);
  let age_days = ((now_secs - record.created_at).max(0) / 86400) as f32;
  let age_factor = (age_days / 30.0).min(1.0);
  // 时间衰减项可独立超过关键词 / 重要度之和（如零命中且 importance < 0.5
  // 的 30 天以上记录），下限钳制保证评分非负，避免 `min_score` 语义被负值干扰。
  (keyword_hit * 0.5 + tag_hit * 0.3 + importance * 0.2 - age_factor * 0.1)
    .max(0.0)
}
