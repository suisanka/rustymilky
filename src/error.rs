use std::io;

/// Milky SDK 统一错误类型。
#[derive(Debug, thiserror::Error)]
pub enum Error {
  /// 来自 HTTP 或 WebSocket 层的网络错误。
  #[error(transparent)]
  Network(#[from] reqwest::Error),

  /// Milky 服务端返回了非零 `retcode`。
  #[error("milky protocol error: code={code}, message={message:?}")]
  Protocol {
    code: i32,
    message: Option<String>,
  },

  /// API 响应成功但 `data` 字段为空。
  #[error("milky protocol error: data not found")]
  MissingData,

  /// SSE 或 WebSocket 传输层错误。
  #[error("transport error: {0}")]
  Transport(String),

  /// URL 构造或协议转换错误。
  #[error("url error: {0}")]
  Url(String),

  /// JSON 序列化或反序列化错误。
  #[error(transparent)]
  Json(#[from] serde_json::Error),

  /// 标准 I/O 错误。
  #[error(transparent)]
  Io(#[from] io::Error),
}

/// 使用 crate [`Error`] 类型的便捷结果别名。
pub type Result<T> = std::result::Result<T, Error>;
