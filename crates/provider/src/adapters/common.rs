//! 适配器公共骨架：身份 / 模型目录 / HTTP 客户端 / 鉴权密钥。
//!
//! 三家线格式（Chat Completions、Responses、Anthropic Messages）的
//! `Provider::stream` 在 PreStream 阶段完全同构：
//!
//! 1. 模型归属校验（目录外模型直接拒绝）；
//! 2. 鉴权配置校验（缺密钥即部署错误）；
//! 3. 采样参数校验（非法参数不带病发出）；
//! 4. 发送请求并等待响应头（受取消 / 超时约束）；
//! 5. 非 2xx 与传输错误映射为建流错误。
//!
//! 上述步骤统一收敛到 [`ProviderCore`]，各适配器只保留线格式差异：
//! 端点拼接、鉴权头形态与请求体构造。

use std::path::{Path, PathBuf};

use ra_core::error::RiboResult;
use ra_core::message::Content;

use crate::{
  error::{
    AUTH_FAILED, CANCELLED, INVALID_REQUEST, TIMEOUT, from_http, from_reqwest,
    pre_stream,
  },
  ids::ProviderId,
  model::Model,
  options::StreamOptions,
};

/// 拼接内容块中的文本片段（忽略思考、工具调用等非文本块）。
///
/// 多个文本块以换行符连接——三家线格式（OpenAI Chat / Responses /
/// Anthropic）对同一条消息的多段文本均采用该表示，因此上提到共享层。
pub(crate) fn join_text(blocks: &[Content]) -> String {
  blocks
    .iter()
    .filter_map(|block| match block {
      Content::Text(text) => Some(text.content.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// 失败请求体落盘开关：设置后仅把非 2xx 响应的原始请求体写到该目录。
///
/// 默认关闭；只写请求体，不写请求头（含鉴权密钥），仅用于排障。
const DUMP_FAILED_REQUEST_DIR_ENV: &str = "RIBO_DUMP_FAILED_REQUEST_DIR";

/// 把失败请求的原始 body 写入落盘目录，并在日志中记录文件路径。
///
/// 文件名带毫秒时间戳、HTTP 状态码与模型名；落盘失败只记 warn，
/// 不影响原有建流错误的上抛。
fn dump_failed_request(
  dir: &Path,
  model: &Model,
  status: u16,
  body: Option<&[u8]>,
) {
  let Some(body) = body else {
    tracing::warn!("failed request body unavailable for dump");
    return;
  };
  if let Err(err) = std::fs::create_dir_all(dir) {
    tracing::warn!(
      path = %dir.display(),
      error = %err,
      "failed to create request dump directory"
    );
    return;
  }
  let safe_model: String = model
    .id
    .as_str()
    .chars()
    .map(|c| {
      if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
        c
      } else {
        '_'
      }
    })
    .collect();
  let path = dir.join(format!(
    "failed-{}-{}-{}-{}.json",
    ra_core::utils::time::now_ms(),
    std::process::id(),
    status,
    safe_model
  ));
  if let Err(err) = std::fs::write(&path, body) {
    tracing::warn!(
      path = %path.display(),
      error = %err,
      "failed to dump request body"
    );
    return;
  }
  tracing::warn!(
    provider = %model.provider.as_str(),
    model = model.id.as_str(),
    status,
    dump_path = %path.display(),
    "failed request body dumped"
  );
}

/// 适配器共享状态与建流骨架。
///
/// 字段语义与历史实现一致：
///
/// - `id`：提供方标识（注册校验保证目录内 `Model.provider` 与之一致）；
/// - `models`：模型目录快照（注册后不得就地修改）；
/// - `http`：共享客户端，只设 `connect_timeout`，**不得**设全局
///   `timeout`——建流超时必须只约束到响应头到达；
/// - `api_key`：只进入请求头，禁止进入日志与错误 context；
/// - `dump_dir`：失败请求体落盘目录，仅显式设置
///   `RIBO_DUMP_FAILED_REQUEST_DIR` 时启用。
pub(crate) struct ProviderCore {
  id: ProviderId,
  models: Vec<Model>,
  http: reqwest::Client,
  api_key: Option<String>,
  dump_dir: Option<PathBuf>,
}

impl ProviderCore {
  /// 构造共享骨架。
  pub(crate) fn new(
    id: ProviderId,
    models: Vec<Model>,
    http: reqwest::Client,
    api_key: Option<String>,
  ) -> Self {
    Self {
      id,
      models,
      http,
      api_key,
      dump_dir: std::env::var(DUMP_FAILED_REQUEST_DIR_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from),
    }
  }

  /// 覆盖失败请求体落盘目录（仅测试使用）。
  #[cfg(test)]
  pub(crate) fn with_dump_dir(mut self, dir: PathBuf) -> Self {
    self.dump_dir = Some(dir);
    self
  }

  /// 提供方标识。
  pub(crate) fn id(&self) -> &ProviderId {
    &self.id
  }

  /// 模型目录快照。
  pub(crate) fn models(&self) -> &[Model] {
    &self.models
  }

  /// 鉴权密钥：缺失即部署配置错误。
  ///
  /// 与 [`crate::traits::Provider::supports`] 的默认实现一致，
  /// 按模型目录线性查找。
  pub(crate) fn api_key(&self) -> RiboResult<&str> {
    match self.api_key.as_deref() {
      Some(key) => Ok(key),
      None => {
        tracing::error!(provider = self.id.as_str(), "api key not configured");
        Err(pre_stream(
          AUTH_FAILED,
          "api key not configured for provider",
        ))
      }
    }
  }

  /// PreStream 校验：模型归属 → 鉴权 → 采样参数。
  ///
  /// # 参数
  ///
  /// - `model`：本次调用的模型；
  /// - `options`：流式运行选项（温度校验只读取 `sampling.temperature`）；
  /// - `max_temperature`：该提供方允许的温度上限（含）。
  ///
  /// # 返回
  ///
  /// 校验通过时返回鉴权密钥，供调用方构造鉴权头。
  pub(crate) fn validate(
    &self,
    model: &Model,
    options: &StreamOptions,
    max_temperature: f64,
  ) -> RiboResult<&str> {
    // 1. 模型归属：不支持的模型属路由错误，立即拒绝
    if !self.models.iter().any(|m| m.id == model.id) {
      tracing::warn!(
        provider = self.id.as_str(),
        model = model.id.as_str(),
        "model not exposed by provider"
      );
      return Err(pre_stream(
        INVALID_REQUEST,
        format!(
          "model {} is not exposed by provider {}",
          model.id.as_str(),
          self.id.as_str()
        ),
      ));
    }

    // 2. 鉴权配置
    let api_key = self.api_key()?;

    // 3. 采样参数合法性
    if let Some(t) = options.sampling.temperature
      && !(0.0..=max_temperature).contains(&t)
    {
      return Err(pre_stream(
        INVALID_REQUEST,
        format!("temperature {t} out of range [0, {max_temperature}]"),
      ));
    }

    Ok(api_key)
  }

  /// 发送请求并等待响应头，返回 2xx 响应。
  ///
  /// `build` 由调用方注入线格式差异（端点鉴权头、`content-type`、请求体）；
  /// 模型自带 `header` 与调用方 `extra_headers` 在此统一追加。
  ///
  /// # 超时语义
  ///
  /// 建流超时只约束到响应头到达：用 `select!` 竞争实现而非
  /// per-request `timeout`——后者覆盖整个 body 读取期，会把建流超时
  /// 误扩展为「流总时长超时」。`options.timeout` 为 `None` 表示不限制。
  pub(crate) async fn send_stream<F>(
    &self,
    endpoint: &str,
    model: &Model,
    options: &StreamOptions,
    build: F,
  ) -> RiboResult<reqwest::Response>
  where
    F: FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
  {
    // 请求构造：鉴权由闭包注入，附加头在此统一追加
    let mut req = build(self.http.post(endpoint));
    for (key, value) in model.header.iter().flatten() {
      req = req.header(key, value);
    }
    for (key, value) in &options.extra_headers {
      req = req.header(key, value);
    }
    let request = req.build().map_err(from_reqwest)?;
    // 仅开启落盘开关时保留请求体快照；请求头（含密钥）一律不落盘
    let dump_body = self
      .dump_dir
      .as_ref()
      .and_then(|_| request.body().and_then(|body| body.as_bytes()))
      .map(<[u8]>::to_vec);

    // 外部调用起点：记录出站请求锚点（endpoint 不含鉴权信息）
    tracing::debug!(
      provider = self.id.as_str(),
      model = model.id.as_str(),
      endpoint = %endpoint,
      "sending provider request"
    );

    // 发送并等待响应头（受 cancel / timeout 约束）
    let response = tokio::select! {
      biased;
      // 建流等待中取消：立即放弃，被 drop 的 send future 会中止底层请求。
      _ = async {
        match &options.cancel {
          Some(token) => token.cancelled().await,
          // 显式 None = 不可取消：退化为永不触发的分支
          None => std::future::pending::<()>().await,
        }
      } => {
        tracing::info!(
          provider = self.id.as_str(), model = model.id.as_str(),
          "pre-stream cancelled"
        );
        return Err(pre_stream(
          CANCELLED,
          "cancelled while awaiting response headers",
        ));
      }
      _ = async {
        match options.timeout {
          Some(d) => tokio::time::sleep(d).await,
          None => std::future::pending::<()>().await,
        }
      } => {
        tracing::warn!(
          provider = self.id.as_str(), model = model.id.as_str(),
          "pre-stream timeout while awaiting response headers"
        );
        return Err(pre_stream(TIMEOUT, "response headers not received in time"));
      }
      resp = self.http.execute(request) => resp,
    };

    // 非 2xx / 传输失败：建流错误（可重试 / 可降级）
    match response {
      Ok(resp) if resp.status().is_success() => Ok(resp),
      Ok(resp) => {
        let status = resp.status();
        // body 截断与换行清理由 from_http 统一处理
        let body_text = resp.text().await.unwrap_or_default();
        tracing::warn!(
          provider = self.id.as_str(),
          model = model.id.as_str(),
          status = status.as_u16(),
          "pre-stream http error"
        );
        if let Some(dir) = &self.dump_dir {
          dump_failed_request(
            dir,
            model,
            status.as_u16(),
            dump_body.as_deref(),
          );
        }
        Err(from_http(status.as_u16(), &body_text))
      }
      // DNS / TCP / TLS / 连接超时：保留 source 链
      Err(err) => {
        tracing::warn!(
          provider = self.id.as_str(), model = model.id.as_str(),
          error = %err, "pre-stream transport error"
        );
        Err(from_reqwest(err))
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  use tokio::net::TcpListener;

  use super::*;
  use crate::{ids::ModelId, options::StreamOptions};

  /// 场景：非 2xx 响应且开启落盘目录。
  ///
  /// 预期：原始请求体以合法 JSON 写入目录，请求头（鉴权密钥）不落盘，
  /// 建流错误仍按原语义返回。
  #[tokio::test]
  async fn failed_request_body_dumped_without_headers() {
    crate::test_support::init();
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind local port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.expect("accept");
      let mut buf = [0u8; 8192];
      let _ = socket.read(&mut buf).await;
      let response = "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
      let _ = socket.write_all(response.as_bytes()).await;
      let _ = socket.shutdown().await;
    });

    let dir = std::env::temp_dir().join(format!(
      "ribo-dump-test-{}-{}",
      std::process::id(),
      ra_core::utils::time::now_ms()
    ));
    let pid = ProviderId::parse("p1").expect("valid provider id");
    let model = Model::new(
      pid.clone(),
      ModelId::parse("m1").expect("valid model id"),
      "Model One",
      format!("http://{addr}"),
    );
    let core = ProviderCore::new(
      pid,
      vec![model.clone()],
      reqwest::Client::new(),
      Some("sk-secret-value".to_string()),
    )
    .with_dump_dir(dir.clone());

    let body = serde_json::json!({
      "messages": [{ "role": "user", "content": "hello" }]
    });
    let err = core
      .send_stream(
        &format!("http://{addr}/chat/completions"),
        &model,
        &StreamOptions::default(),
        |req| req.bearer_auth("sk-secret-value").json(&body),
      )
      .await
      .expect_err("400 must fail");
    assert_eq!(err.code(), INVALID_REQUEST);
    server.await.expect("server task");

    let entries: Vec<_> = std::fs::read_dir(&dir)
      .expect("dump dir created")
      .map(|entry| entry.expect("entry").path())
      .collect();
    assert_eq!(entries.len(), 1, "only failed request dumped");
    let dumped = std::fs::read_to_string(&entries[0]).expect("read dump");
    let value: serde_json::Value =
      serde_json::from_str(&dumped).expect("valid json body");
    assert_eq!(value, body);
    assert!(
      !dumped.contains("sk-secret-value"),
      "headers must not be dumped"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup test dir");
  }
}
