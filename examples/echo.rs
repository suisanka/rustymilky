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
  println!("Milky Server: {}, {}", impl_info.impl_name, impl_info.impl_version);

  let mut source = client.event_sse().await?;
  while let Some(event) = source.next().await {
    handle_event(&client, event?).await?;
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
