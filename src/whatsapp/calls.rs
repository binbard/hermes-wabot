//! One active direct or group call. Video offers are negotiated with audio only.
use super::identity;
use crate::{config::Config, conversation::Conversations, voice};
use anyhow::{Context, Result};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};
use whatsapp_rust::{
    prelude::*,
    voip::{CallHandle, CallTermination},
    wacore::types::call::{CallAction, IncomingCall},
};

#[derive(Debug)]
pub struct DialFailure(pub &'static str);
impl std::fmt::Display for DialFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for DialFailure {}

/// Held from the initial offer through hangup, including voice handovers.
struct Reservation {
    busy: Arc<AtomicBool>,
    _gate: File,
}
impl Reservation {
    fn acquire(path: &Path, busy: &Arc<AtomicBool>) -> Result<Self> {
        let gate = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .context("open call reservation lock")?;
        if let Err(error) = fs2::FileExt::try_lock_shared(&gate) {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Err(DialFailure("busy").into());
            }
            return Err(error.into());
        }
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .map_err(|_| DialFailure("busy"))?;
        Ok(Self {
            busy: busy.clone(),
            _gate: gate,
        })
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

pub struct Calls {
    client: Arc<Client>,
    config: Arc<Config>,
    router: Arc<Conversations>,
    shutdown: watch::Receiver<bool>,
    busy: Arc<AtomicBool>,
    task: Mutex<Option<JoinHandle<()>>>,
    handle: Arc<Mutex<Option<Arc<CallHandle>>>>,
    offering: Arc<Mutex<Option<(String, Jid)>>>,
}
impl Calls {
    fn reserve(&self) -> Result<Reservation> {
        let path = std::env::var_os("WABOT_CALL_LOCK")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| self.config.data_dir.join("calls.lock"));
        Reservation::acquire(&path, &self.busy)
    }
    pub fn dial(self: &Arc<Self>, number: String) -> Result<JoinHandle<Result<()>>> {
        self.dial_with_reason(number, None)
    }
    pub fn dial_with_reason(
        self: &Arc<Self>,
        number: String,
        reason: Option<String>,
    ) -> Result<JoinHandle<Result<()>>> {
        self.router.resolve(&number)?;
        let reservation = self.reserve()?;
        let calls = self.clone();
        Ok(tokio::spawn(async move {
            let _reservation = reservation;
            let result = calls.outgoing(number, reason).await;
            calls.hangup().await;
            *calls.handle.lock().unwrap() = None;
            result
        }))
    }
    async fn outgoing(&self, number: String, reason: Option<String>) -> Result<()> {
        let mut shutdown = self.shutdown.clone();
        tokio::select! {
            biased;
            _=shutdown.changed()=>anyhow::bail!("shutdown before answer"),
            r=self.client.wait_for_connected(Duration::from_secs(90))=>r.context("waiting for WhatsApp connection")?,
        }
        let pn: Jid = format!("{}@s.whatsapp.net", number.trim_start_matches('+')).parse()?;
        let peer = if let Some(mapping) = self.client.get_lid_pn_entry(&pn).await? {
            Jid::lid(mapping.lid.as_ref())
        } else {
            let results = self
                .client
                .contacts()
                .is_on_whatsapp(std::slice::from_ref(&pn))
                .await?;
            results
                .into_iter()
                .find(|r| r.jid == pn && r.is_registered)
                .and_then(|r| r.lid)
                .context("WhatsApp could not resolve the configured recipient")?
        };
        let (answer_tx, answer_rx) = async_channel::bounded(16);
        let subscription = self.client.subscribe_handler(Arc::new(Answered(answer_tx)));
        let (source_tx, source_rx) = async_channel::bounded(1);
        let (peer_tx, peer_rx) = async_channel::bounded(16);
        let voip = self.client.voip();
        let handle = tokio::select! {
            biased;
            _=shutdown.changed()=>anyhow::bail!("shutdown before answer"),
            r=voip.call(&peer).audio(source_rx,peer_tx).start()=>Arc::new(r.context("place WhatsApp call")?),
        };
        *self.handle.lock().unwrap() = Some(handle.clone());
        let answer = async {
            loop {
                let (id, accepted) = answer_rx
                    .recv()
                    .await
                    .context("answer event channel closed")?;
                if id == handle.call_id() {
                    if !accepted {
                        return Err(anyhow::Error::new(DialFailure("rejected")));
                    }
                    return Ok::<(), anyhow::Error>(());
                }
            }
        };
        tokio::select! {
            biased;
            _=shutdown.changed()=>anyhow::bail!("shutdown before answer"),
            r=tokio::time::timeout(Duration::from_secs(90),answer)=>r.map_err(|_| DialFailure("no_answer"))??,
            _=handle.wait_ended()=>return Err(DialFailure("ended_before_answer").into()),
        }
        drop(subscription);
        voice::run(
            handle,
            source_tx,
            peer_rx,
            self.config.clone(),
            self.router.clone(),
            voice::CallContext {
                number,
                group: None,
                reason,
            },
            shutdown,
        )
        .await
    }
    pub fn new(
        client: Arc<Client>,
        config: Arc<Config>,
        router: Arc<Conversations>,
        shutdown: watch::Receiver<bool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            client,
            config,
            router,
            shutdown,
            busy: Arc::new(AtomicBool::new(false)),
            task: Mutex::new(None),
            handle: Arc::new(Mutex::new(None)),
            offering: Arc::new(Mutex::new(None)),
        })
    }
    pub async fn stop(&self) {
        self.hangup().await;
        let task = self.task.lock().unwrap().take();
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(8), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.hangup().await;
    }
    async fn hangup(&self) {
        let handle = self.handle.lock().unwrap().clone();
        if let Some(handle) = handle {
            match tokio::time::timeout(Duration::from_secs(8), handle.terminate()).await {
                Ok(CallTermination::PeerNotified | CallTermination::AlreadyEnded) => {}
                _ => log::warn!("call media ended; peer hangup could not be confirmed"),
            }
        }
    }
}
struct Answered(async_channel::Sender<(String, bool)>);
impl EventHandler for Answered {
    fn handle_event(&self, event: Arc<Event>) {
        if let Event::IncomingCall(call) = &*event {
            let (id, accepted) = match &call.action {
                CallAction::Accept { call_id, .. } => (call_id, true),
                // Device-local busy or decryption failures leave other devices ringing.
                CallAction::Reject {
                    call_id, reason, ..
                } if reason
                    .as_deref()
                    .is_none_or(|s| !matches!(s, "busy" | "enc")) =>
                {
                    (call_id, false)
                }
                _ => return,
            };
            let _ = self.0.try_send((id.clone(), accepted));
        }
    }
}
impl EventHandler for Calls {
    fn handle_event(&self, event: Arc<Event>) {
        let Event::IncomingCall(call) = &*event else {
            return;
        };
        let CallAction::Offer {
            call_id,
            call_creator,
            ..
        } = &call.action
        else {
            return;
        };
        // The library applies roster/relay changes to an existing group call.
        // Rejecting a duplicate offer here can terminate that same live call.
        if self
            .offering
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(id, creator)| {
                id == call_id && creator.to_non_ad() == call_creator.to_non_ad()
            })
            || self.handle.lock().unwrap().as_ref().is_some_and(|handle| {
                handle.call_id() == call_id
                    && handle.call_creator().to_non_ad() == call_creator.to_non_ad()
            })
        {
            log::debug!("ignoring repeated offer for the active WhatsApp call");
            return;
        }
        let reject = should_decline(
            call,
            *self.shutdown.borrow(),
            self.router.policy().accept_video_calls,
        );
        let call = call.clone();
        let client = self.client.clone();
        // Track the task before shutdown can take it. The busy flag reserves media.
        let mut task = self.task.lock().unwrap();
        let reservation = (!reject && !*self.shutdown.borrow()).then(|| self.reserve());
        let Some(Ok(reservation)) = reservation else {
            tokio::spawn(async move {
                let _ = client.voip().reject(&call).await;
            });
            return;
        };
        let router = self.router.clone();
        let config = self.config.clone();
        let shutdown = self.shutdown.clone();
        let handle = self.handle.clone();
        let offering = self.offering.clone();
        *offering.lock().unwrap() = Some((call_id.clone(), call_creator.clone()));
        *task = Some(tokio::spawn(async move {
            let _reservation = reservation;
            let result = incoming(client, &call, config, router, shutdown, handle.clone()).await;
            if let Err(error) = result {
                log::warn!("incoming call failed: {error}");
            }
            *handle.lock().unwrap() = None;
            *offering.lock().unwrap() = None;
        }));
    }
}
async fn incoming(
    client: Arc<Client>,
    call: &IncomingCall,
    config: Arc<Config>,
    router: Arc<Conversations>,
    mut shutdown: watch::Receiver<bool>,
    active: Arc<Mutex<Option<Arc<CallHandle>>>>,
) -> Result<()> {
    let (caller, alternative) = caller_identity(call);
    let number = identity::number(&client, caller, alternative).await;
    let number = match number.filter(|n| router.resolve(n).is_ok()) {
        Some(n) if !*shutdown.borrow() => n,
        _ => {
            log::info!(
                "declining WhatsApp call: inviting user is not enabled or shutdown is pending"
            );
            let _ = client.voip().reject(call).await;
            return Ok(());
        }
    };
    let (source_tx, source_rx) = async_channel::bounded(1);
    let (peer_tx, peer_rx) = async_channel::bounded(16);
    let voip = client.voip();
    let handle = tokio::select! {
        biased;
        _=shutdown.changed()=>return Ok(()),
        result=voip.accept(call).audio(source_rx,peer_tx).start()=>Arc::new(result.context("accept WhatsApp audio")?),
    };
    *active.lock().unwrap() = Some(handle.clone());
    let group = group_scope(call);
    log::info!(
        "WhatsApp {}call connected with audio only",
        if group.is_some() { "group " } else { "" }
    );
    let private = group.is_none();
    let result = voice::run(
        handle.clone(),
        source_tx,
        peer_rx,
        config,
        router.clone(),
        voice::CallContext {
            number: number.clone(),
            group,
            reason: None,
        },
        shutdown,
    )
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(8), handle.terminate()).await;
    if result.is_err()
        && private
        && handle.group_state().is_none()
        && router.resolve(&number).is_ok()
    {
        let to = format!("{}@s.whatsapp.net", number.trim_start_matches('+')).parse()?;
        let _ = super::outbound::text(
            &client,
            &to,
            "The voice session disconnected. You can continue here by message.",
        )
        .await;
    }
    result
}

fn caller_identity(call: &IncomingCall) -> (&Jid, Option<&Jid>) {
    let CallAction::Offer {
        call_creator,
        caller_pn,
        ..
    } = &call.action
    else {
        return (&call.from, None);
    };
    let caller = call
        .participant
        .as_ref()
        .filter(|jid| jid.is_pn() || jid.is_lid())
        .or_else(|| (call.from.is_pn() || call.from.is_lid()).then_some(&call.from))
        .unwrap_or(call_creator);
    let roster_pn = call.group.as_ref().and_then(|group| {
        group
            .participants
            .iter()
            .find(|p| p.jid.to_non_ad() == caller.to_non_ad())
            .and_then(|p| p.pn.as_ref())
    });
    if group_scope(call).is_some() {
        // A group wrapper or original creator cannot authenticate a different inviter.
        let inviter = call.participant.as_ref().unwrap_or(&call.from);
        return (inviter, if inviter == caller { roster_pn } else { None });
    }
    (caller, roster_pn.or(caller_pn.as_ref()))
}

fn group_scope(call: &IncomingCall) -> Option<String> {
    let CallAction::Offer {
        group_jid, call_id, ..
    } = &call.action
    else {
        return None;
    };
    group_jid
        .as_ref()
        .map(ToString::to_string)
        .or_else(|| {
            call.group
                .as_ref()
                .and_then(|group| group.group_jid.as_ref())
                .map(ToString::to_string)
        })
        .or_else(|| call.group.as_ref().map(|_| format!("call:{call_id}")))
}

fn should_decline(call: &IncomingCall, stopping: bool, accept_video: bool) -> bool {
    stopping
        || call.offline
        || matches!(call.action, CallAction::Offer { is_video: true, .. } if !accept_video)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_and_calls_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate");
        let busy = Arc::new(AtomicBool::new(false));
        let call = Reservation::acquire(&path, &busy).unwrap();
        assert!(Reservation::acquire(&path, &busy).is_err());
        let deploy = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(fs2::FileExt::try_lock_exclusive(&deploy).is_err());
        drop(call);
        fs2::FileExt::try_lock_exclusive(&deploy).unwrap();
        assert!(Reservation::acquire(&path, &busy).is_err());
        drop(deploy);
        assert!(Reservation::acquire(&path, &busy).is_ok());
    }

    fn offer(group: bool, video: bool) -> IncomingCall {
        IncomingCall::builder()
            .from(
                if group {
                    "111@g.us"
                } else {
                    "919876543210@s.whatsapp.net"
                }
                .parse()
                .unwrap(),
            )
            .stanza_id("offer-stanza".into())
            .timestamp("2026-10-24T00:00:00Z".parse().unwrap())
            .offline(false)
            .action(CallAction::Offer {
                call_id: "group-call".into(),
                call_creator: "919876543211@s.whatsapp.net".parse().unwrap(),
                caller_pn: None,
                caller_country_code: None,
                device_class: None,
                joinable: group,
                is_video: video,
                audio: vec![],
                group_jid: group.then(|| "111@g.us".parse().unwrap()),
            })
            .build()
    }

    #[test]
    fn group_audio_and_video_offers_reach_the_normal_authorization_path() {
        for group in [false, true] {
            for video in [false, true] {
                let mut call = offer(group, video);
                assert!(!should_decline(&call, false, true));
                assert!(should_decline(&call, true, true));
                assert_eq!(should_decline(&call, false, false), video);
                call.offline = true;
                assert!(should_decline(&call, false, true));
            }
        }
    }

    #[test]
    fn group_call_uses_the_inviting_participant_instead_of_group_or_original_creator() {
        let mut call = offer(true, false);
        call.participant = Some("919876543210:4@s.whatsapp.net".parse().unwrap());
        assert_eq!(
            caller_identity(&call).0.to_non_ad().to_string(),
            "919876543210@s.whatsapp.net"
        );
        assert_eq!(group_scope(&call).as_deref(), Some("111@g.us"));
        // A different inviter cannot inherit the original creator's identity.
        call.participant = Some("919876543212@s.whatsapp.net".parse().unwrap());
        assert_eq!(
            caller_identity(&call).0.to_string(),
            "919876543212@s.whatsapp.net"
        );
        let direct = offer(false, false);
        assert!(group_scope(&direct).is_none());
        assert_eq!(caller_identity(&direct).0, &direct.from);
    }
}
