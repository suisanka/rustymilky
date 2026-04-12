pub mod protocol;
use std::{error::Error as StdError, pin::Pin, time::Duration};

use anyhow::{Context, anyhow};
pub use anyhow::{Error, Result};
use futures_util::{Stream, StreamExt};
use reqwest_eventsource::{EventSource, retry::Never};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

use crate::protocol::{ApiEndpoint, ApiGeneralResponse, Event};

#[derive(Debug, Clone, PartialEq)]
pub struct MilkyClientConfig {
  pub event_reconnect: RetryOptions,
  pub request_retry: RetryOptions,
}

impl Default for MilkyClientConfig {
  fn default() -> Self {
    Self {
      event_reconnect: RetryOptions::Exponential {
        initial_delay: Duration::from_millis(300),
        factor: 2.0,
        max_delay: Some(Duration::from_secs(5)),
        max_retries: None,
      },
      request_retry: RetryOptions::Disabled,
    }
  }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RetryOptions {
  Disabled,
  Constant {
    delay: Duration,
    max_retries: Option<usize>,
  },
  Exponential {
    initial_delay: Duration,
    factor: f64,
    max_delay: Option<Duration>,
    max_retries: Option<usize>,
  },
}

impl Default for RetryOptions {
  fn default() -> Self {
    Self::Disabled
  }
}

#[derive(Debug, Clone)]
pub struct MilkyClient {
  base_url: reqwest::Url,
  client: reqwest::Client,
  authorization: Option<reqwest::header::HeaderValue>,
  config: MilkyClientConfig,
}

impl MilkyClient {
  pub fn new(base_url: &str, token: Option<&str>) -> Result<Self> {
    Self::with_config(base_url, token, MilkyClientConfig::default())
  }

  pub fn with_config(
    base_url: &str,
    token: Option<&str>,
    config: MilkyClientConfig,
  ) -> Result<Self> {
    let base_url = reqwest::Url::parse(base_url).context("Failed to parse base URL")?;

    let mut client = reqwest::Client::builder();
    let authorization = token
      .map(|token| reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")))
      .transpose()
      .context("Failed to parse authorization header")?;

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
      reqwest::header::CONTENT_TYPE,
      reqwest::header::HeaderValue::from_str("application/json")
        .context("Failed to parse content type header")?,
    );

    if let Some(authorization) = authorization.as_ref() {
      headers.insert(reqwest::header::AUTHORIZATION, authorization.clone());
    }

    client = client.default_headers(headers);
    let client = client.build().context("Failed to build client")?;

    Ok(Self {
      base_url,
      client,
      authorization,
      config,
    })
  }
}

impl MilkyClient {
  pub async fn request<T>(&self, input: T) -> Result<T::Output>
  where
    T: ApiEndpoint,
  {
    self.send_request_with_retry(input, None).await
  }

  pub async fn send_request_with_retry<T>(
    &self,
    input: T,
    retry: Option<RetryOptions>,
  ) -> Result<T::Output>
  where
    T: ApiEndpoint,
  {
    let url = build_api_url::<T>(&self.base_url)?;
    let response = self
      .send_request_response_with_retry(
        url,
        &input,
        retry.unwrap_or_else(|| self.config.request_retry.clone()),
      )
      .await?;
    let output = response.json::<ApiGeneralResponse<T::Output>>().await?;

    if output.retcode != 0 {
      Err(anyhow!(
        "milky error: code={}, message={:?}",
        output.retcode,
        output.message
      ))
    } else {
      output.data.ok_or(anyhow!("milky error: data not found"))
    }
  }
}

impl MilkyClient {
  pub async fn event_sse(&self) -> Result<MilkyTransport> {
    let url = build_event_url(&self.base_url)?;
    Ok(spawn_sse_transport(
      self.client.clone(),
      url,
      self.config.event_reconnect.clone(),
    ))
  }

  pub async fn event_ws(&self) -> Result<MilkyTransport> {
    let event_url = build_event_url(&self.base_url)?;
    let request = websocket_request(&event_url, self.authorization.as_ref())?;

    Ok(spawn_websocket_transport(
      request,
      self.config.event_reconnect.clone(),
    ))
  }

  pub async fn event(&self, kind: MilkyTransportKind) -> Result<MilkyTransport> {
    match kind {
      MilkyTransportKind::WebSocket => self.event_ws().await,
      MilkyTransportKind::Sse => self.event_sse().await,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetryDecision {
  attempt: usize,
  delay: Duration,
}

#[derive(Debug, Clone)]
struct RetryState {
  options: RetryOptions,
  attempts: usize,
  last_delay: Option<Duration>,
}

impl RetryState {
  fn new(options: RetryOptions) -> Self {
    Self {
      options,
      attempts: 0,
      last_delay: None,
    }
  }

  fn next(&mut self) -> Option<RetryDecision> {
    match &self.options {
      RetryOptions::Disabled => None,
      RetryOptions::Constant { delay, max_retries } => {
        let attempt = self.attempts + 1;
        if max_retries.is_some_and(|max_retries| attempt > max_retries) {
          return None;
        }

        self.attempts = attempt;
        self.last_delay = Some(*delay);

        Some(RetryDecision {
          attempt,
          delay: *delay,
        })
      }
      RetryOptions::Exponential {
        initial_delay,
        factor,
        max_delay,
        max_retries,
      } => {
        let attempt = self.attempts + 1;
        if max_retries.is_some_and(|max_retries| attempt > max_retries) {
          return None;
        }

        let delay = if attempt == 1 {
          *initial_delay
        } else {
          self.last_delay.unwrap_or(*initial_delay).mul_f64(*factor)
        };
        let delay = max_delay.map_or(delay, |max_delay| delay.min(max_delay));

        self.attempts = attempt;
        self.last_delay = Some(delay);

        Some(RetryDecision { attempt, delay })
      }
    }
  }

  fn reset(&mut self) {
    self.attempts = 0;
    self.last_delay = None;
  }

  fn override_delay(&mut self, delay: Duration) {
    match &mut self.options {
      RetryOptions::Disabled => {}
      RetryOptions::Constant { delay: current, .. } => *current = delay,
      RetryOptions::Exponential {
        initial_delay,
        max_delay,
        ..
      } => {
        *initial_delay = delay;
        if let Some(max_delay) = max_delay.as_mut() {
          if *max_delay < delay {
            *max_delay = delay;
          }
        }
      }
    }
  }
}

fn build_event_url(base_url: &reqwest::Url) -> Result<reqwest::Url> {
  extend_url(base_url, &["event"])
}

fn build_api_url<T: ApiEndpoint>(base_url: &reqwest::Url) -> Result<reqwest::Url> {
  extend_url(base_url, &["api", T::NAME])
}

fn extend_url(base_url: &reqwest::Url, segments: &[&str]) -> Result<reqwest::Url> {
  let mut url = base_url.clone();
  let mut path_segments = url
    .path_segments_mut()
    .map_err(|()| anyhow!("Base URL cannot be used for path joins"))?;
  path_segments.pop_if_empty();

  for segment in segments {
    path_segments.push(segment);
  }

  drop(path_segments);

  Ok(url)
}

fn websocket_url(event_url: &reqwest::Url) -> Result<reqwest::Url> {
  let mut websocket_url = event_url.clone();

  match websocket_url.scheme() {
    "http" => websocket_url
      .set_scheme("ws")
      .map_err(|()| anyhow!("Failed to convert event URL to ws scheme"))?,
    "https" => websocket_url
      .set_scheme("wss")
      .map_err(|()| anyhow!("Failed to convert event URL to wss scheme"))?,
    scheme => {
      return Err(anyhow!(
        "Unsupported URL scheme for WebSocket transport: {scheme}"
      ));
    }
  }

  Ok(websocket_url)
}

fn websocket_request(
  event_url: &reqwest::Url,
  authorization: Option<&reqwest::header::HeaderValue>,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
  let websocket_url = websocket_url(event_url)?;
  let mut request = websocket_url.as_str().into_client_request()?;

  if let Some(authorization) = authorization {
    request
      .headers_mut()
      .insert(reqwest::header::AUTHORIZATION, authorization.clone());
  }

  Ok(request)
}

fn parse_message_event(event_name: &str, data: &str) -> Result<MilkyTransportEvent> {
  if event_name != "milky_event" {
    return Err(anyhow!("Unexpected SSE event type: {event_name}"));
  }

  let event: Event = serde_json::from_str(data)?;
  Ok(MilkyTransportEvent::Push(event))
}

fn parse_websocket_message(message: Message) -> Result<MilkyTransportEvent> {
  match message {
    Message::Text(payload) => {
      let event: Event = serde_json::from_str(&payload)?;
      Ok(MilkyTransportEvent::Push(event))
    }
    _ => Err(anyhow!("Unexpected WebSocket message type")),
  }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MilkyTransportEvent {
  Push(Event),
  Open,
  Reconnecting {
    transport: MilkyTransportKind,
    attempt: usize,
    next_delay: Duration,
  },
  Reconnected {
    transport: MilkyTransportKind,
  },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MilkyTransportKind {
  WebSocket,
  Sse,
}

pub struct MilkyTransport {
  receiver: mpsc::UnboundedReceiver<Result<MilkyTransportEvent>>,
  close_signal: watch::Sender<bool>,
}

impl Stream for MilkyTransport {
  type Item = Result<MilkyTransportEvent>;

  fn poll_next(
    mut self: std::pin::Pin<&mut Self>,
    cx: &mut std::task::Context<'_>,
  ) -> std::task::Poll<Option<Self::Item>> {
    Pin::new(&mut self.receiver).poll_recv(cx)
  }
}

impl MilkyTransport {
  pub fn close(&self) {
    self.close_signal.send_replace(true);
  }

  pub(crate) fn channel() -> (
    Self,
    mpsc::UnboundedSender<Result<MilkyTransportEvent>>,
    watch::Receiver<bool>,
  ) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let (close_signal, close_receiver) = watch::channel(false);

    (
      Self {
        receiver,
        close_signal,
      },
      sender,
      close_receiver,
    )
  }
}

impl Drop for MilkyTransport {
  fn drop(&mut self) {
    self.close();
  }
}

impl MilkyClient {
  async fn send_request_response_with_retry<T>(
    &self,
    url: reqwest::Url,
    input: &T,
    retry: RetryOptions,
  ) -> Result<reqwest::Response>
  where
    T: ApiEndpoint,
  {
    let mut retry_state = RetryState::new(retry);

    loop {
      match self.client.post(url.clone()).json(input).send().await {
        Ok(response) => return Ok(response),
        Err(error) if is_retryable_request_error(&error) => {
          let Some(decision) = retry_state.next() else {
            return Err(error.into());
          };

          tokio::time::sleep(decision.delay).await;
        }
        Err(error) => return Err(error.into()),
      }
    }
  }
}

fn spawn_sse_transport(
  client: reqwest::Client,
  url: reqwest::Url,
  reconnect: RetryOptions,
) -> MilkyTransport {
  let (transport, sender, mut close_receiver) = MilkyTransport::channel();

  tokio::spawn(async move {
    let mut retry_state = RetryState::new(reconnect);
    let mut last_event_id: Option<String> = None;
    let mut connected_once = false;

    'reconnect: loop {
      if is_closed(&close_receiver) {
        return;
      }

      let mut source = match EventSource::new(build_sse_request(
        &client,
        url.clone(),
        last_event_id.as_deref(),
      )) {
        Ok(mut source) => {
          source.set_retry_policy(Box::new(Never));
          source
        }
        Err(error) => {
          let _ = sender.send(Err(error.into()));
          return;
        }
      };

      loop {
        tokio::select! {
          changed = close_receiver.changed() => {
            if changed.is_ok() && is_closed(&close_receiver) {
              return;
            }
          }
          event = source.next() => match event {
            Some(Ok(reqwest_eventsource::Event::Open)) => {
              retry_state.reset();
              let transport_event = if connected_once {
                MilkyTransportEvent::Reconnected {
                  transport: MilkyTransportKind::Sse,
                }
              } else {
                MilkyTransportEvent::Open
              };
              connected_once = true;

              if sender.send(Ok(transport_event)).is_err() {
                return;
              }
            }
            Some(Ok(reqwest_eventsource::Event::Message(content))) => {
              if !content.id.is_empty() {
                last_event_id = Some(content.id.clone());
              }
              if let Some(delay) = content.retry {
                retry_state.override_delay(delay);
              }

              if sender
                .send(parse_message_event(&content.event, &content.data))
                .is_err()
              {
                return;
              }
            }
            Some(Err(error)) if is_recoverable_sse_error(&error) => {
              let Some(decision) = retry_state.next() else {
                let _ = sender.send(Err(error.into()));
                return;
              };

              if sender
                .send(Ok(MilkyTransportEvent::Reconnecting {
                  transport: MilkyTransportKind::Sse,
                  attempt: decision.attempt,
                  next_delay: decision.delay,
                }))
                .is_err()
              {
                return;
              }

              if sleep_or_closed(decision.delay, &mut close_receiver).await {
                return;
              }

              continue 'reconnect;
            }
            Some(Err(error)) => {
              let _ = sender.send(Err(error.into()));
              return;
            }
            None => return,
          }
        }
      }
    }
  });

  transport
}

fn spawn_websocket_transport(
  request: tokio_tungstenite::tungstenite::handshake::client::Request,
  reconnect: RetryOptions,
) -> MilkyTransport {
  let (transport, sender, mut close_receiver) = MilkyTransport::channel();

  tokio::spawn(async move {
    let mut retry_state = RetryState::new(reconnect);
    let mut connected_once = false;

    'reconnect: loop {
      if is_closed(&close_receiver) {
        return;
      }

      let connection = tokio::select! {
        changed = close_receiver.changed() => {
          if changed.is_ok() && is_closed(&close_receiver) {
            return;
          }
          continue;
        }
        connection = tokio_tungstenite::connect_async(request.clone()) => connection,
      };

      let (mut source, _) = match connection {
        Ok(connection) => connection,
        Err(error) => {
          let Some(decision) = retry_state.next() else {
            let _ = sender.send(Err(error.into()));
            return;
          };

          if sender
            .send(Ok(MilkyTransportEvent::Reconnecting {
              transport: MilkyTransportKind::WebSocket,
              attempt: decision.attempt,
              next_delay: decision.delay,
            }))
            .is_err()
          {
            return;
          }

          if sleep_or_closed(decision.delay, &mut close_receiver).await {
            return;
          }

          continue;
        }
      };

      retry_state.reset();
      let transport_event = if connected_once {
        MilkyTransportEvent::Reconnected {
          transport: MilkyTransportKind::WebSocket,
        }
      } else {
        MilkyTransportEvent::Open
      };
      connected_once = true;

      if sender.send(Ok(transport_event)).is_err() {
        return;
      }

      loop {
        tokio::select! {
          changed = close_receiver.changed() => {
            if changed.is_ok() && is_closed(&close_receiver) {
              return;
            }
          }
          message = source.next() => match message {
            Some(Ok(Message::Close(_))) | None => {
              let Some(decision) = retry_state.next() else {
                return;
              };

              if sender
                .send(Ok(MilkyTransportEvent::Reconnecting {
                  transport: MilkyTransportKind::WebSocket,
                  attempt: decision.attempt,
                  next_delay: decision.delay,
                }))
                .is_err()
              {
                return;
              }

              if sleep_or_closed(decision.delay, &mut close_receiver).await {
                return;
              }

              continue 'reconnect;
            }
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
            Some(Ok(message)) => {
              if sender.send(parse_websocket_message(message)).is_err() {
                return;
              }
            }
            Some(Err(error)) => {
              let Some(decision) = retry_state.next() else {
                let _ = sender.send(Err(error.into()));
                return;
              };

              if sender
                .send(Ok(MilkyTransportEvent::Reconnecting {
                  transport: MilkyTransportKind::WebSocket,
                  attempt: decision.attempt,
                  next_delay: decision.delay,
                }))
                .is_err()
              {
                return;
              }

              if sleep_or_closed(decision.delay, &mut close_receiver).await {
                return;
              }

              continue 'reconnect;
            }
          }
        }
      }
    }
  });

  transport
}

fn build_sse_request(
  client: &reqwest::Client,
  url: reqwest::Url,
  last_event_id: Option<&str>,
) -> reqwest::RequestBuilder {
  let mut request = client.get(url);

  if let Some(last_event_id) = last_event_id {
    request = request.header("last-event-id", last_event_id);
  }

  request
}

fn is_closed(close_receiver: &watch::Receiver<bool>) -> bool {
  *close_receiver.borrow()
}

async fn sleep_or_closed(delay: Duration, close_receiver: &mut watch::Receiver<bool>) -> bool {
  if is_closed(close_receiver) {
    return true;
  }

  tokio::select! {
    _ = tokio::time::sleep(delay) => false,
    changed = close_receiver.changed() => changed.is_ok() && is_closed(close_receiver),
  }
}

fn is_recoverable_sse_error(error: &reqwest_eventsource::Error) -> bool {
  matches!(
    error,
    reqwest_eventsource::Error::Transport(_) | reqwest_eventsource::Error::StreamEnded
  )
}

fn is_retryable_request_error(error: &reqwest::Error) -> bool {
  error.is_timeout() || error.is_connect() || source_contains_io_error(error)
}

fn source_contains_io_error(error: &reqwest::Error) -> bool {
  let mut source = error.source();

  while let Some(current) = source {
    if current.downcast_ref::<std::io::Error>().is_some() {
      return true;
    }
    source = current.source();
  }

  false
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::protocol::{EventBotOfflineData, GetImplInfoInput};
  use std::time::Duration;

  #[test]
  fn parses_milky_push_events() {
    let event = parse_message_event(
      "milky_event",
      r#"{"event_type":"bot_offline","time":1712740200,"self_id":10001,"data":{"reason":"offline"}}"#,
    )
    .unwrap();

    assert_eq!(
      event,
      MilkyTransportEvent::Push(Event::BotOffline {
        time: 1712740200,
        self_id: 10001,
        data: EventBotOfflineData {
          reason: "offline".to_string(),
        },
      })
    );
  }

  #[test]
  fn rejects_non_milky_message_types() {
    let error = parse_message_event("heartbeat", "{}").unwrap_err();

    assert!(error.to_string().contains("Unexpected SSE event type"));
  }

  #[test]
  fn rejects_invalid_milky_payloads() {
    assert!(parse_message_event("milky_event", "{").is_err());
  }

  #[test]
  fn retry_state_resets_after_successful_connection() {
    let mut retry_state = RetryState::new(RetryOptions::Exponential {
      initial_delay: Duration::from_millis(50),
      factor: 2.0,
      max_delay: Some(Duration::from_millis(200)),
      max_retries: Some(3),
    });

    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(50),
      })
    );
    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 2,
        delay: Duration::from_millis(100),
      })
    );

    retry_state.reset();

    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(50),
      })
    );
  }

  #[test]
  fn retry_state_applies_override_delay() {
    let mut retry_state = RetryState::new(RetryOptions::Constant {
      delay: Duration::from_millis(50),
      max_retries: Some(2),
    });

    retry_state.override_delay(Duration::from_millis(10));

    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(10),
      })
    );
    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 2,
        delay: Duration::from_millis(10),
      })
    );
    assert_eq!(retry_state.next(), None);
  }

  #[test]
  fn transport_close_is_idempotent() {
    let (transport, _sender, close_receiver) = MilkyTransport::channel();

    transport.close();
    transport.close();

    assert!(*close_receiver.borrow());
  }

  #[test]
  fn converts_http_event_url_to_ws() {
    let base_url = reqwest::Url::parse("http://127.0.0.1:3100/").unwrap();
    let event_url = build_event_url(&base_url).unwrap();
    let ws_url = websocket_url(&event_url).unwrap();

    assert_eq!(ws_url.as_str(), "ws://127.0.0.1:3100/event");
  }

  #[test]
  fn converts_https_event_url_to_wss() {
    let base_url = reqwest::Url::parse("https://milky.example/").unwrap();
    let event_url = build_event_url(&base_url).unwrap();
    let ws_url = websocket_url(&event_url).unwrap();

    assert_eq!(ws_url.as_str(), "wss://milky.example/event");
  }

  #[test]
  fn rejects_unsupported_websocket_url_schemes() {
    let url = reqwest::Url::parse("ftp://milky.example/event").unwrap();

    let error = websocket_url(&url).unwrap_err();

    assert!(error.to_string().contains("Unsupported URL scheme"));
  }

  #[test]
  fn parses_websocket_text_messages() {
    let message = tokio_tungstenite::tungstenite::Message::Text(
      r#"{"event_type":"bot_offline","time":1712740200,"self_id":10001,"data":{"reason":"offline"}}"#
        .into(),
    );

    let event = parse_websocket_message(message).unwrap();

    assert_eq!(
      event,
      MilkyTransportEvent::Push(Event::BotOffline {
        time: 1712740200,
        self_id: 10001,
        data: EventBotOfflineData {
          reason: "offline".to_string(),
        },
      })
    );
  }

  #[test]
  fn rejects_invalid_websocket_json_payloads() {
    let message = tokio_tungstenite::tungstenite::Message::Text("{".into());

    assert!(parse_websocket_message(message).is_err());
  }

  #[test]
  fn rejects_binary_websocket_messages() {
    let message = tokio_tungstenite::tungstenite::Message::Binary(vec![1, 2, 3].into());

    let error = parse_websocket_message(message).unwrap_err();

    assert!(
      error
        .to_string()
        .contains("Unexpected WebSocket message type")
    );
  }

  #[test]
  fn builds_websocket_handshake_with_authorization_header() {
    let event_url = reqwest::Url::parse("http://127.0.0.1:3100/event").unwrap();
    let authorization = reqwest::header::HeaderValue::from_static("Bearer token");

    let request = websocket_request(&event_url, Some(&authorization)).unwrap();

    assert_eq!(request.uri().to_string(), "ws://127.0.0.1:3100/event");
    assert_eq!(
      request.headers().get(reqwest::header::AUTHORIZATION),
      Some(&authorization)
    );
  }

  #[test]
  fn preserves_base_path_for_api_urls_without_trailing_slash() {
    let base_url = reqwest::Url::parse("https://milky.example/base").unwrap();

    let api_url = build_api_url::<GetImplInfoInput>(&base_url).unwrap();

    assert_eq!(
      api_url.as_str(),
      "https://milky.example/base/api/get_impl_info"
    );
  }

  #[test]
  fn preserves_base_path_for_event_urls_without_trailing_slash() {
    let base_url = reqwest::Url::parse("https://milky.example/base").unwrap();

    let event_url = build_event_url(&base_url).unwrap();

    assert_eq!(event_url.as_str(), "https://milky.example/base/event");
  }

  #[test]
  fn default_client_config_matches_transport_defaults() {
    let config = MilkyClientConfig::default();

    assert_eq!(
      config.event_reconnect,
      RetryOptions::Exponential {
        initial_delay: Duration::from_millis(300),
        factor: 2.0,
        max_delay: Some(Duration::from_secs(5)),
        max_retries: None,
      }
    );
    assert_eq!(config.request_retry, RetryOptions::Disabled);
  }
}
