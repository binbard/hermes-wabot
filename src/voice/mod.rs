pub mod audio;
mod output;

use crate::{config::Config, conversation::Conversations, hermes};
use anyhow::{Context, Result, bail};
use async_channel::{Receiver, Sender};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{mpsc, oneshot, watch},
};
use whatsapp_rust::voip::{CallHandle, CallTermination};

pub struct CallContext {
    pub number: String,
    pub group: Option<String>,
    pub reason: Option<String>,
}

pub async fn run(
    handle: Arc<CallHandle>,
    source: Sender<Vec<i16>>,
    peer: Receiver<Vec<i16>>,
    config: Arc<Config>,
    router: Arc<Conversations>,
    caller: CallContext,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let CallContext {
        number,
        group,
        reason,
    } = caller;
    let (control_tx, mut controls) = mpsc::channel::<Value>(32);
    let mut lease = match group {
        Some(group) => router.register_scoped(&number, Some(group), control_tx.clone())?,
        None => router.register(&number, control_tx.clone())?,
    };
    let route = lease.route.clone();
    let mut child = hermes::command(&config, "voice")
        .spawn()
        .context("start realtime bridge")?;
    let mut input = child.stdin.take().context("open voice input")?;
    let output = child.stdout.take().context("open voice output")?;
    let mut initial = router.voice_settings(&route);
    initial["reason"] = json!(reason);
    let mut settings = serde_json::to_vec(&initial)?;
    settings.push(b'\n');
    input.write_all(&settings).await?;
    let (play_tx, play_rx) = async_channel::bounded(24);
    let generation = Arc::new(AtomicU64::new(0));
    let switching = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = oneshot::channel();
    let (event_tx, mut events) = mpsc::channel(32);
    let send_generation = generation.clone();
    let send_switching = switching.clone();
    let input_handle = handle.clone();
    let mut shared_input = route.group.is_some();
    let send = async move {
        loop {
            let item = tokio::select! {
                biased;
                Some(control)=controls.recv()=>control,
                frame=peer.recv()=>{
                    let frame=frame.context("caller media closed")?;
                    if !shared_input && input_handle.group_state().is_some() {continue;}
                    json!({"type":"audio","data":STANDARD.encode(frame.iter().flat_map(|s|s.to_le_bytes()).collect::<Vec<_>>())})
                }
            };
            if item["type"] == "switch" {
                shared_input = item["settings"]["group_call"] == true;
                // Applies equally to speech, chat commands, and owner changes.
                send_switching.store(true, Ordering::Release);
                send_generation.fetch_add(1, Ordering::AcqRel);
            }
            let mut bytes = serde_json::to_vec(&item)?;
            bytes.push(b'\n');
            input
                .write_all(&bytes)
                .await
                .context("write voice bridge")?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let receive = output::receive_bridge(
        output,
        play_tx,
        generation.clone(),
        switching.clone(),
        ready_tx,
        Some(event_tx),
    );
    let media = audio::send_media(source, play_rx, generation.clone(), |key| {
        router.call_route(&number).is_ok_and(|active| {
            key == Some(active.session_key.as_str())
                && (handle.group_state().is_none() || active.group.is_some())
        })
    });
    let startup = async {
        tokio::time::timeout(Duration::from_secs(90), ready_rx)
            .await
            .context("voice startup timed out")??;
        log::info!("realtime voice connected");
        std::future::pending::<Result<()>>().await
    };
    let group_updates = async {
        if route.group.is_some() {
            return std::future::pending::<Result<()>>().await;
        }
        let mut clock = tokio::time::interval(Duration::from_millis(200));
        let mut detected = false;
        loop {
            clock.tick().await;
            if let Some(state) = handle.group_state() {
                if !detected {
                    switching.store(true, Ordering::Release);
                    generation.fetch_add(1, Ordering::AcqRel);
                    detected = true;
                }
                let group = state
                    .snapshot()
                    .and_then(|snapshot| snapshot.group_jid.as_ref())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("call:{}", handle.call_id()));
                if router.promote_call(&number, group).is_ok() {
                    log::info!("WhatsApp call promoted to an isolated group conversation");
                    return std::future::pending::<Result<()>>().await;
                }
            }
        }
    };
    let handoffs = async {
        while let Some(event) = events.recv().await {
            if event["type"] == "played" {
                control_tx
                    .send(event)
                    .await
                    .context("acknowledge final voice playback")?;
                continue;
            }
            if event["role"] != "user" {
                continue;
            }
            let active = router.call_route(&number)?;
            if (active.group.is_none() && handle.group_state().is_some())
                || event["session_key"] != active.session_key
            {
                continue;
            }
            if let Some(text) = event["text"].as_str() {
                match router.handoff(&number, text) {
                    Ok(Some(route)) => {
                        log::info!(
                            "voice handoff accepted: personality={}, agent={}, voice={}",
                            route.id,
                            route.personality.agent,
                            route.personality.voice
                        );
                    }
                    Ok(None) => {
                        control_tx.send(json!({"type":"speech_route","turn":event["turn"],"session_key":event["session_key"],"allowed":true})).await.context("authorize caller turn")?;
                    }
                    Err(error) => {
                        log::warn!("voice handoff rejected by app: {error}");
                        let route = router.call_route(&number)?;
                        let _=control_tx.try_send(json!({"type":"context","session_key":route.session_key,"text":format!("Fresh application routing result: the requested switch failed: {error}. Explain this actual reason briefly. Do not claim to have checked another agent or a phone-call transfer service."),"speak":true}));
                    }
                }
            }
        }
        bail!("voice event channel closed")
    };
    let result = if *shutdown.borrow() || *lease.cancelled.borrow() {
        Ok(())
    } else {
        tokio::select! {
            _=handle.wait_ended()=>Ok(()),
            _=shutdown.changed()=>Ok(()),
            _=lease.cancelled.changed()=>Ok(()),
            r=send=>r,
            r=receive=>r,
            r=media=>r,
            r=startup=>r,
            r=group_updates=>r,
            r=handoffs=>r,
        }
    };
    // The farewell has passed the playback marker before a natural ending.
    // Notify the phone now; provider cleanup can finish afterward.
    match tokio::time::timeout(Duration::from_secs(8), handle.terminate()).await {
        Ok(CallTermination::PeerNotified) => log::info!("WhatsApp hangup sent to peer"),
        Ok(CallTermination::AlreadyEnded) => log::info!("WhatsApp call already ended"),
        Ok(_) => log::warn!("WhatsApp call ended locally; peer hangup could not be confirmed"),
        Err(_) => log::warn!("WhatsApp hangup timed out"),
    }
    if tokio::time::timeout(Duration::from_secs(7), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    result
}
