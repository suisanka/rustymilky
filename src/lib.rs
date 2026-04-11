pub mod protocol;
use anyhow::{Context, anyhow};
pub use anyhow::{Error, Result};
use futures_util::{
  Stream, StreamExt,
  stream::{self, BoxStream},
};
use reqwest_eventsource::EventSource;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

use crate::protocol::{ApiEndpoint, ApiGeneralResponse, Event};

#[derive(Debug, Clone)]
pub struct MilkyClient {
  base_url: reqwest::Url,
  client: reqwest::Client,
  authorization: Option<reqwest::header::HeaderValue>,
}

impl MilkyClient {
  pub fn new(base_url: &str, token: Option<&str>) -> Result<Self> {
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

      client = client.default_headers(headers)
    }

    let client = client.build().context("Failed to build client")?;

    Ok(Self {
      base_url,
      client,
      authorization,
    })
  }
}

impl MilkyClient {
  pub async fn request<T>(&self, input: T) -> Result<T::Output>
  where
    T: ApiEndpoint,
  {
    let url = build_api_url::<T>(&self.base_url)?;
    let response = self.client.post(url).json(&input).send().await?;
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
    let request = self.client.get(url);
    let source = EventSource::new(request)?;
    let source = source.map(map_event as fn(RawEventResult) -> Result<MilkyTransportEvent>);

    Ok(MilkyTransport::new(source.boxed()))
  }

  pub async fn event_ws(&self) -> Result<MilkyTransport> {
    let event_url = build_event_url(&self.base_url)?;
    let request = websocket_request(&event_url, self.authorization.as_ref())?;
    let (source, _) = tokio_tungstenite::connect_async(request).await?;
    let source = stream::once(async { Ok(MilkyTransportEvent::Open) }).chain(source.filter_map(
      |message| async move {
        match message {
          Ok(Message::Close(_)) => None,
          Ok(Message::Ping(_)) | Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => None,
          Ok(message) => Some(parse_websocket_message(message)),
          Err(error) => Some(Err(error.into())),
        }
      },
    ));

    Ok(MilkyTransport::new(source.boxed()))
  }

  pub async fn event(&self, kind: MilkyTransportKind) -> Result<MilkyTransport> {
    match kind {
      MilkyTransportKind::WebSocket => self.event_ws().await,
      MilkyTransportKind::Sse => self.event_sse().await,
    }
  }
}

type RawEventResult = std::result::Result<reqwest_eventsource::Event, reqwest_eventsource::Error>;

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

fn map_event(event: RawEventResult) -> Result<MilkyTransportEvent> {
  match event {
    Ok(reqwest_eventsource::Event::Message(content)) => {
      parse_message_event(&content.event, &content.data)
    }
    Ok(reqwest_eventsource::Event::Open) => Ok(MilkyTransportEvent::Open),
    Err(e) => Err(e.into()),
  }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MilkyTransportEvent {
  Push(Event),
  Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MilkyTransportKind {
  WebSocket,
  Sse,
}

type MilkyTransportInner = BoxStream<'static, Result<MilkyTransportEvent>>;

pub struct MilkyTransport {
  inner: MilkyTransportInner,
}

impl Stream for MilkyTransport {
  type Item = Result<MilkyTransportEvent>;

  fn poll_next(
    mut self: std::pin::Pin<&mut Self>,
    cx: &mut std::task::Context<'_>,
  ) -> std::task::Poll<Option<Self::Item>> {
    self.inner.as_mut().poll_next(cx)
  }
}

impl MilkyTransport {
  pub(crate) fn new(inner: MilkyTransportInner) -> Self {
    Self { inner }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::protocol::{EventBotOfflineData, GetImplInfoInput};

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
  fn maps_open_events() {
    let event = map_event(Ok(reqwest_eventsource::Event::Open)).unwrap();

    assert_eq!(event, MilkyTransportEvent::Open);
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
}
