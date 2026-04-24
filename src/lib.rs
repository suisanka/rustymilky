#![doc = include_str!("../README.md")]

/// Milky 协议中的请求、响应、事件和消息结构定义。
pub mod protocol;

pub mod error;
pub use error::{Error, Result};

mod client;
mod retry;
mod transport;
mod url;

pub use client::{MilkyClient, MilkyClientConfig};
/// 请求重试和事件流重连共用的重试策略。
pub use retry::RetryOptions;
pub use transport::{MilkyTransport, MilkyTransportEvent, MilkyTransportKind};
