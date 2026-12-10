use super::{identity, inbound, outbound};
use crate::{
    commands,
    config::Config,
    conversation::{Conversations, handoff_target},
    hermes,
};
use anyhow::Result;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use whatsapp_rust::prelude::*;

pub struct Messages {
    tx: mpsc::Sender<InboundMessage>,
}
impl Messages {
    pub fn new(tx: mpsc::Sender<InboundMessage>) -> Self {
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
                if self.tx.try_send(inbound.clone()).is_err() {
                    log::warn!("message queue full; an inbound event was skipped");
                }
            }
        }
    }
}
pub async fn worker(
    mut rx: mpsc::Receiver<InboundMessage>,
    client: Arc<Client>,
    config: Arc<Config>,
    router: Arc<Conversations>,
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
            Some(inbound)=rx.recv(),if tasks.len()<64=>{
                let client=client.clone();let config=config.clone();let router=router.clone();let shutdown=shutdown.clone();let slots=slots.clone();
                tasks.spawn(async move {
                    let Some(number)=identity::number(&client,&inbound.info.source.chat,inbound.info.source.sender_alt.as_ref()).await else {return;};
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
