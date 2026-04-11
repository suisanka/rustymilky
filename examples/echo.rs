use anyhow::Result;
use futures_util::StreamExt;
use rustymilky::{
  MilkyClient, MilkyTransportEvent,
  protocol::{
    Event, GetImplInfoInput, GroupMemberEntity, IncomingMessage, IncomingSegment,
    IncomingSegmentMentionData, OutgoingSegment, SendGroupMessageInput,
  },
};

#[tokio::main]
async fn main() -> Result<()> {
  let client = MilkyClient::new("http://127.0.0.1:3100", None)?;

  let impl_info = client.request(GetImplInfoInput {}).await?;
  println!(
    "Milky Server: {}, {}",
    impl_info.impl_name, impl_info.impl_version
  );

  let mut source = client.event_sse().await?;
  while let Some(event) = source.next().await {
    let Some(event) = next_transport_event(event)? else {
      continue;
    };

    handle_event(&client, event).await?;
  }

  Ok(())
}

async fn handle_event(client: &MilkyClient, event: MilkyTransportEvent) -> Result<()> {
  match event {
    MilkyTransportEvent::Open => println!("Milky Connected"),
    MilkyTransportEvent::Push(Event::MessageReceive {
      data:
        IncomingMessage::Group {
          peer_id,
          group_member: GroupMemberEntity {
            user_id, nickname, ..
          },
          message_seq,
          segments,
          ..
        },
      self_id,
      ..
    }) => {
      if segments.len() > 1
        && matches!(
          segments[0],
          IncomingSegment::Mention(IncomingSegmentMentionData { user_id, .. }) if user_id == self_id
        )
      {
        if let IncomingSegment::Text(text) = &segments[1] {
          let text = text.trim().to_string();
          println!(
            "Mentioned By: {} ({}), Received: {}",
            nickname, user_id, text
          );

          client
            .request(SendGroupMessageInput {
              group_id: peer_id,
              message: vec![
                OutgoingSegment::Reply(message_seq),
                OutgoingSegment::Text(text),
              ],
            })
            .await?;

          println!("Reply Sent");
        }
      }
    }

    _ => {}
  }

  Ok(())
}

fn next_transport_event(
  event: rustymilky::Result<MilkyTransportEvent>,
) -> Result<Option<MilkyTransportEvent>> {
  match event {
    Ok(event) => Ok(Some(event)),
    Err(error) if is_recoverable_sse_error(&error) => {
      eprintln!("Milky SSE disconnected: {error}. Waiting for reconnect...");
      Ok(None)
    }
    Err(error) => Err(error.into()),
  }
}

fn is_recoverable_sse_error(error: &rustymilky::Error) -> bool {
  match error.downcast_ref::<reqwest_eventsource::Error>() {
    Some(reqwest_eventsource::Error::Transport(_))
    | Some(reqwest_eventsource::Error::StreamEnded) => true,
    Some(_) | None => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use anyhow::anyhow;

  #[test]
  fn returns_transport_events() {
    let event = next_transport_event(Ok(MilkyTransportEvent::Open)).unwrap();

    assert_eq!(event, Some(MilkyTransportEvent::Open));
  }

  #[test]
  fn continues_after_stream_end() {
    let event = next_transport_event(Err(reqwest_eventsource::Error::StreamEnded.into())).unwrap();

    assert_eq!(event, None);
  }

  #[tokio::test]
  async fn continues_after_transport_errors() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let error = client
      .get(format!("http://{addr}"))
      .send()
      .await
      .unwrap_err();

    let event =
      next_transport_event(Err(reqwest_eventsource::Error::Transport(error).into())).unwrap();

    assert_eq!(event, None);
  }

  #[test]
  fn bubbles_non_recoverable_errors() {
    let error = next_transport_event(Err(anyhow!("boom").into())).unwrap_err();

    assert_eq!(error.to_string(), "boom");
  }
}
