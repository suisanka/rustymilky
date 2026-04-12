use futures_util::{SinkExt, StreamExt};
use rustymilky::{
  MilkyClient, MilkyClientConfig, MilkyTransportEvent, RetryOptions, protocol::GetImplInfoInput,
};
use std::{
  io,
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::{TcpListener, TcpStream},
  time::timeout,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn request_retries_network_failures_when_enabled() {
  let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = reserved.local_addr().unwrap();
  drop(reserved);

  let accepted_requests = Arc::new(AtomicUsize::new(0));
  let server_requests = accepted_requests.clone();

  let server = tokio::spawn(async move {
    tokio::time::sleep(Duration::from_millis(20)).await;

    let listener = TcpListener::bind(address).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    server_requests.fetch_add(1, Ordering::SeqCst);
    read_http_request(&mut stream).await.unwrap();
    write_json_response(&mut stream, &impl_info_response_body())
      .await
      .unwrap();
  });

  let client = MilkyClient::with_config(
    &format!("http://{address}"),
    None,
    MilkyClientConfig {
      event_reconnect: RetryOptions::Disabled,
      request_retry: RetryOptions::Constant {
        delay: Duration::from_millis(10),
        max_retries: Some(1),
      },
    },
  )
  .unwrap();

  let output = client.request(GetImplInfoInput {}).await.unwrap();

  assert_eq!(output.impl_name, "Milky");
  assert_eq!(accepted_requests.load(Ordering::SeqCst), 1);

  server.await.unwrap();
}

#[tokio::test]
async fn send_request_with_retry_overrides_client_retry_policy() {
  let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = reserved.local_addr().unwrap();
  drop(reserved);

  let accepted_requests = Arc::new(AtomicUsize::new(0));
  let server_requests = accepted_requests.clone();

  let server = tokio::spawn(async move {
    tokio::time::sleep(Duration::from_millis(20)).await;

    let listener = TcpListener::bind(address).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    server_requests.fetch_add(1, Ordering::SeqCst);
    read_http_request(&mut stream).await.unwrap();
    write_json_response(&mut stream, &impl_info_response_body())
      .await
      .unwrap();
  });

  let client = MilkyClient::with_config(
    &format!("http://{address}"),
    None,
    MilkyClientConfig {
      event_reconnect: RetryOptions::Disabled,
      request_retry: RetryOptions::Disabled,
    },
  )
  .unwrap();

  let output = client
    .send_request_with_retry(
      GetImplInfoInput {},
      Some(RetryOptions::Constant {
        delay: Duration::from_millis(10),
        max_retries: Some(1),
      }),
    )
    .await
    .unwrap();

  assert_eq!(output.impl_name, "Milky");
  assert_eq!(accepted_requests.load(Ordering::SeqCst), 1);

  server.await.unwrap();
}

#[tokio::test]
async fn send_request_with_retry_uses_client_default_when_override_is_none() {
  let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = reserved.local_addr().unwrap();
  drop(reserved);

  let accepted_requests = Arc::new(AtomicUsize::new(0));
  let server_requests = accepted_requests.clone();

  let server = tokio::spawn(async move {
    tokio::time::sleep(Duration::from_millis(20)).await;

    let listener = TcpListener::bind(address).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    server_requests.fetch_add(1, Ordering::SeqCst);
    read_http_request(&mut stream).await.unwrap();
    write_json_response(&mut stream, &impl_info_response_body())
      .await
      .unwrap();
  });

  let client = MilkyClient::with_config(
    &format!("http://{address}"),
    None,
    MilkyClientConfig {
      event_reconnect: RetryOptions::Disabled,
      request_retry: RetryOptions::Constant {
        delay: Duration::from_millis(10),
        max_retries: Some(1),
      },
    },
  )
  .unwrap();

  let output = client
    .send_request_with_retry(GetImplInfoInput {}, None)
    .await
    .unwrap();

  assert_eq!(output.impl_name, "Milky");
  assert_eq!(accepted_requests.load(Ordering::SeqCst), 1);

  server.await.unwrap();
}

#[tokio::test]
async fn request_does_not_retry_by_default() {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();
  let attempts = Arc::new(AtomicUsize::new(0));
  let server_attempts = attempts.clone();

  let server = tokio::spawn(async move {
    let (mut stream, _) = listener.accept().await.unwrap();
    server_attempts.fetch_add(1, Ordering::SeqCst);
    read_http_request(&mut stream).await.unwrap();
    drop(stream);
  });

  let client = MilkyClient::new(&format!("http://{address}"), None).unwrap();
  let error = client.request(GetImplInfoInput {}).await.unwrap_err();

  assert_eq!(attempts.load(Ordering::SeqCst), 1);
  assert!(error.to_string().contains("error"));

  server.await.unwrap();
}

#[tokio::test]
async fn sse_emits_reconnecting_and_reconnected_events() {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();
  let reconnect_attempts = Arc::new(AtomicUsize::new(0));
  let reconnect_attempts_server = reconnect_attempts.clone();

  let server = tokio::spawn(async move {
    for attempt in 0..2 {
      let (mut stream, _) = listener.accept().await.unwrap();
      let request = read_http_request(&mut stream).await.unwrap();
      if attempt == 1 {
        assert!(
          request
            .to_ascii_lowercase()
            .contains("last-event-id: first")
        );
      }

      write_sse_headers(&mut stream).await.unwrap();
      let event_id = if attempt == 0 { "first" } else { "second" };
      write_sse_event(&mut stream, event_id).await.unwrap();
      reconnect_attempts_server.fetch_add(1, Ordering::SeqCst);
      drop(stream);
    }
  });

  let client = MilkyClient::with_config(
    &format!("http://{address}"),
    None,
    MilkyClientConfig {
      event_reconnect: RetryOptions::Constant {
        delay: Duration::from_millis(10),
        max_retries: Some(2),
      },
      request_retry: RetryOptions::Disabled,
    },
  )
  .unwrap();

  let mut transport = client.event_sse().await.unwrap();

  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Open
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Push(_)
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Reconnecting { attempt: 1, .. }
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Reconnected {
      transport: rustymilky::MilkyTransportKind::Sse
    }
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Push(_)
  ));

  transport.close();
  server.await.unwrap();
  assert_eq!(reconnect_attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn websocket_reconnects_after_remote_close() {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();

  let server = tokio::spawn(async move {
    for attempt in 0..2 {
      let (stream, _) = listener.accept().await.unwrap();
      let mut websocket = accept_async(stream).await.unwrap();

      if attempt == 0 {
        websocket.close(None).await.unwrap();
        continue;
      }

      websocket
        .send(Message::Text(bot_offline_payload().into()))
        .await
        .unwrap();
      websocket.close(None).await.unwrap();
    }
  });

  let client = MilkyClient::with_config(
    &format!("http://{address}"),
    None,
    MilkyClientConfig {
      event_reconnect: RetryOptions::Constant {
        delay: Duration::from_millis(10),
        max_retries: Some(2),
      },
      request_retry: RetryOptions::Disabled,
    },
  )
  .unwrap();

  let mut transport = client.event_ws().await.unwrap();

  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Open
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Reconnecting {
      attempt: 1,
      transport: rustymilky::MilkyTransportKind::WebSocket,
      ..
    }
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Reconnected {
      transport: rustymilky::MilkyTransportKind::WebSocket
    }
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Push(_)
  ));

  transport.close();
  server.await.unwrap();
}

#[tokio::test]
async fn close_stops_pending_reconnect_attempts() {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();

  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.unwrap();
    let mut websocket = accept_async(stream).await.unwrap();
    websocket.close(None).await.unwrap();
  });

  let client = MilkyClient::with_config(
    &format!("http://{address}"),
    None,
    MilkyClientConfig {
      event_reconnect: RetryOptions::Constant {
        delay: Duration::from_secs(1),
        max_retries: None,
      },
      request_retry: RetryOptions::Disabled,
    },
  )
  .unwrap();

  let mut transport = client.event_ws().await.unwrap();

  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Open
  ));
  assert!(matches!(
    transport.next().await.unwrap().unwrap(),
    MilkyTransportEvent::Reconnecting { .. }
  ));

  transport.close();

  let next = timeout(Duration::from_millis(100), transport.next())
    .await
    .unwrap();
  assert!(next.is_none());

  server.await.unwrap();
}

async fn read_http_request(stream: &mut TcpStream) -> io::Result<String> {
  let mut buffer = Vec::new();
  let mut chunk = [0u8; 1024];
  let mut header_end = None;

  loop {
    let read = stream.read(&mut chunk).await?;
    if read == 0 {
      break;
    }

    buffer.extend_from_slice(&chunk[..read]);
    if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
      header_end = Some(position + 4);
      break;
    }
  }

  if let Some(header_end) = header_end {
    let headers = String::from_utf8_lossy(&buffer[..header_end]);
    let content_length = headers
      .lines()
      .find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
          value.trim().parse::<usize>().ok()
        } else {
          None
        }
      })
      .unwrap_or(0);

    while buffer.len() < header_end + content_length {
      let read = stream.read(&mut chunk).await?;
      if read == 0 {
        break;
      }
      buffer.extend_from_slice(&chunk[..read]);
    }
  }

  Ok(String::from_utf8(buffer).unwrap())
}

async fn write_json_response(stream: &mut TcpStream, body: &str) -> io::Result<()> {
  let response = format!(
    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
    body.len(),
    body
  );
  stream.write_all(response.as_bytes()).await?;
  stream.flush().await
}

async fn write_sse_headers(stream: &mut TcpStream) -> io::Result<()> {
  stream
    .write_all(
      b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
    )
    .await?;
  stream.flush().await
}

async fn write_sse_event(stream: &mut TcpStream, event_id: &str) -> io::Result<()> {
  let payload = format!(
    "id: {event_id}\nevent: milky_event\ndata: {}\n\n",
    bot_offline_payload()
  );
  stream.write_all(payload.as_bytes()).await?;
  stream.flush().await
}

fn bot_offline_payload() -> &'static str {
  r#"{"event_type":"bot_offline","time":1712740200,"self_id":10001,"data":{"reason":"offline"}}"#
}

fn impl_info_response_body() -> String {
  r#"{"status":"ok","retcode":0,"data":{"impl_name":"Milky","impl_version":"1.0.0","qq_protocol_version":"9.9.9","qq_protocol_type":"desktop","milky_version":"1.2"}}"#
    .to_string()
}
