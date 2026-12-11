use super::{identity, inbound, outbound};
use crate::{
    commands,
    config::Config,
    conversation::{Conversations, handoff_target},
    hermes,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use whatsapp_rust::prelude::*;

pub struct Messages {
    tx: mpsc::Sender<(InboundMessage, f64)>,
}
impl Messages {
    pub fn new(tx: mpsc::Sender<(InboundMessage, f64)>) -> Self {
        Self { tx }
    }
}
impl EventHandler for Messages {
    fn handle_event(&self, event: Arc<Event>) {
        if let Event::Messages(batch) = &*event {
            for inbound in batch {
                if inbound.info.source.is_from_me || inbound.info.source.is_group {
                    continue;
                }
                let chat = &inbound.info.source.chat;
                if !chat.is_pn() && !chat.is_lid() {
                    continue;
                }
                if self
                    .tx
                    .try_send((inbound.clone(), super::timestamp()))
                    .is_err()
                {
                    log::warn!("message queue full; an inbound event was skipped");
                }
            }
        }
    }
}
/// Index ordinary DMs without downloading other callers' files or granting them a bot turn.
fn inbox_event(
    inbound: &InboundMessage,
    number: Option<&str>,
    owner: &str,
    observed: f64,
) -> Option<Value> {
    let info = &inbound.info;
    let source = &info.source;
    if number == Some(owner)
        || source.is_from_me
        || source.is_group
        || !(source.chat.is_pn() || source.chat.is_lid())
    {
        return None;
    }
    let msg = inbound.message.get_base_message();
    let kind = if inbound.message.is_view_once()
        || inbound.message.is_ephemeral()
        || msg
            .context_info()
            .is_some_and(|c| c.expiration.unwrap_or(0) > 0)
    {
        "disappearing message"
    } else if msg.image_message.as_option().is_some() {
        "image"
    } else if msg.video_message.as_option().is_some() {
        "video"
    } else if msg.audio_message.as_option().is_some() {
        "audio"
    } else if msg.document_message.as_option().is_some() {
        "document"
    } else if msg.sticker_message.as_option().is_some() {
        "sticker"
    } else if msg.contact_message.as_option().is_some()
        || msg.contacts_array_message.as_option().is_some()
    {
        "contact"
    } else if msg.location_message.as_option().is_some()
        || msg.live_location_message.as_option().is_some()
    {
        "location"
    } else if msg.reaction_message.as_option().is_some() {
        "reaction"
    } else if msg.poll_creation_message.as_option().is_some()
        || msg.poll_creation_message_v3.as_option().is_some()
    {
        "poll"
    } else if msg.text_content().is_some_and(|s| !s.is_empty()) {
        "text"
    } else {
        return None;
    };
    let text = if kind == "disappearing message" {
        ""
    } else {
        msg.text_content()
            .or_else(|| msg.get_caption())
            .or_else(|| msg.reaction_message.as_option()?.text.as_deref())
            .unwrap_or("")
    };
    let lid = [Some(&source.chat), source.sender_alt.as_ref()]
        .into_iter()
        .flatten()
        .find(|j| j.is_lid())
        .map(|j| j.to_non_ad().to_string());
    Some(
        json!({"type":"inbox", "owner":owner, "peer":number.or(lid.as_deref())?, "lid":lid,
        "message_id":info.id.as_str(), "timestamp":info.timestamp.timestamp(), "observed":observed,
        "kind":kind, "text":text.chars().take(65536).collect::<String>()}),
    )
}

pub async fn worker(
    mut rx: mpsc::Receiver<(InboundMessage, f64)>,
    client: Arc<Client>,
    config: Arc<Config>,
    router: Arc<Conversations>,
    inbox: mpsc::Sender<Value>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tasks = tokio::task::JoinSet::new();
    // A bounded number of turns across users; each user is serialized separately.
    let slots = Arc::new(tokio::sync::Semaphore::new(8));
    loop {
        tokio::select! {
            biased;
            _=shutdown.changed()=>break,
            Some(done)=tasks.join_next(),if !tasks.is_empty()=>{if done.is_err(){log::warn!("message task stopped unexpectedly");}},
            Some((inbound, observed))=rx.recv(),if tasks.len()<64=>{
                let client=client.clone();let config=config.clone();let router=router.clone();let shutdown=shutdown.clone();let slots=slots.clone();let inbox=inbox.clone();
                tasks.spawn(async move {
                    let number=identity::number(&client,&inbound.info.source.chat,inbound.info.source.sender_alt.as_ref()).await;
                    if let Some(event)=inbox_event(&inbound,number.as_deref(),&router.policy().owner,observed)
                        && inbox.send(event).await.is_err() {log::warn!("inbox supervisor stopped");}
                    let Some(number)=number else {return;};
                    if router.resolve(&number).is_err(){return;}
                    let body=inbound.message.get_base_message().text_content().unwrap_or("");
                    let control=body.starts_with('.') || handoff_target(body).is_some();
                    let lock=router.user_lock(&number);
                    let _serial=if control {None} else {Some(lock.lock().await)};
                    let _slot=if control {None} else {let Ok(slot)=slots.acquire_owned().await else {return;};Some(slot)};
                    if *shutdown.borrow() {return;}
                    match handle(&client,&config,&router,&number,&inbound,shutdown).await {
                        Ok(())=>{},
                        Err(error)=>{

                            log::warn!("message processing failed: {error}");
                            // Avoid leaking a local error to a now-revoked contact.
                            if router.resolve(&number).is_ok() {let _=outbound::text(&client,&inbound.info.source.chat,"The request could not be completed.").await;}
                        }
                    }
                });
            }
            else=>break,
        }
    }
    // Existing agent requests receive the same shutdown signal and close stdin.
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(std::time::Duration::from_secs(9), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
    }
}
async fn handle(
    client: &Client,
    config: &Config,
    router: &Conversations,
    number: &str,
    inbound: &InboundMessage,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let to = &inbound.info.source.chat;
    let text = inbound
        .message
        .get_base_message()
        .text_content()
        .unwrap_or("");
    if (text.starts_with('.') || handoff_target(text).is_some())
        && !router.claim(number, inbound.info.id.as_str())?
    {
        return Ok(());
    }
    if text == ".jobs" || text.starts_with(".job ") {
        let event = hermes::request(
            config,
            "control",
            json!({"route":router.resolve(number)?.settings(),"text":text}),
        )
        .await?;
        return outbound::text(
            client,
            to,
            event["message"]
                .as_str()
                .unwrap_or("Job control completed."),
        )
        .await;
    }
    match commands::execute(router, number, text) {
        Ok(Some(reply)) => return outbound::text(client, to, &reply).await,
        Err(error) if router.resolve(number).is_ok() => {
            return outbound::text(client, to, &error.to_string()).await;
        }
        Err(error) => return Err(error),
        Ok(None) => {}
    }
    if let Some(target) = handoff_target(text) {
        let route = router.select(number, &target)?;
        return outbound::text(
            client,
            to,
            &format!("Switched to {}.", route.personality.name),
        )
        .await;
    }
    let route = router.resolve(number)?;
    let call_id = router.active_id(number);
    let max = router.policy().media_max_mb * 1024 * 1024;
    let content = inbound::normalize(client, inbound, config, max, &route.session_key).await?;
    if content.value.get("unsupported").is_some() {
        return Ok(());
    }
    let notice = format!(
        "A new WhatsApp message arrived in this same conversation. Content: {}. Its attachments are saved locally. A separate agent turn is preparing an answer; do not invent attachment contents.",
        content.value
    );
    router.notify(&route, call_id, &notice, false);
    if *shutdown.borrow() {
        return Ok(());
    }
    let settings = route.settings();
    hermes::request(config,"submit",json!({"route":settings,"key":inbound.info.id.as_str(),"body":{"message":content.value,"files":content.files}})).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::wacore::types::message::{MessageInfo, MessageSource};

    #[test]
    fn inbox_indexes_authenticated_direct_messages_and_media_captions() {
        let jid: Jid = "91999@lid".parse().unwrap();
        let source = MessageSource {
            chat: jid.clone(),
            sender: jid,
            ..Default::default()
        };
        let make = |source: MessageSource, msg: wa::Message| {
            InboundMessage::builder()
                .info(Arc::new(MessageInfo {
                    source,
                    id: "m1".into(),
                    ..Default::default()
                }))
                .message(Arc::new(msg))
                .build()
        };
        let photo = |once| wa::Message {
            image_message: wa::message::ImageMessage {
                caption: Some("a link".into()),
                view_once: Some(once),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let event =
            |source, msg, number| inbox_event(&make(source, msg), number, "+12025550100", 1.0);
        let e = event(source.clone(), photo(false), Some("+12025550199")).unwrap();
        assert_eq!(e["kind"], "image");
        assert_eq!(e["text"], "a link");
        assert_eq!(e["peer"], "+12025550199");
        assert_eq!(e["lid"], "91999@lid");
        assert_eq!(
            event(source.clone(), photo(true), None).unwrap()["text"],
            ""
        );
        assert_eq!(
            event(source.clone(), wa::Message::text("Hi"), None).unwrap()["peer"],
            "91999@lid"
        );
        assert!(event(source.clone(), wa::Message::default(), None).is_none());
        assert!(event(source.clone(), photo(false), Some("+12025550100")).is_none());
        assert!(
            event(
                MessageSource {
                    is_group: true,
                    ..source.clone()
                },
                photo(false),
                None
            )
            .is_none()
        );
        assert!(
            event(
                MessageSource {
                    is_from_me: true,
                    ..source
                },
                photo(false),
                None
            )
            .is_none()
        );
    }
}
