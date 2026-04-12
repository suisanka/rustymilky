#![doc = include_str!("../README.md")]

/// Milky 协议中的请求、响应、事件和消息结构定义。
pub mod protocol;

mod client;
mod retry;
mod transport;
mod url;

#[doc(hidden)]
pub use anyhow::Error;

#[doc(hidden)]
pub use anyhow::Result;

pub use client::{MilkyClient, MilkyClientConfig};
/// 请求重试和事件流重连共用的重试策略。
pub use retry::RetryOptions;
pub use transport::{MilkyTransport, MilkyTransportEvent, MilkyTransportKind};
