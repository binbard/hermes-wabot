use anyhow::{Context, Result};
use async_channel::{Receiver, Sender};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{sync::oneshot, time::MissedTickBehavior};
pub const FRAME_SAMPLES: usize = 960;

pub(crate) struct PlaybackFrame {
    pub samples: Vec<i16>,
    pub generation: u64,
    pub session_key: Option<String>,
    pub complete: Option<oneshot::Sender<()>>,
}

/// Owns the outbound 60 ms media clock for the entire call, including pauses.
pub(crate) async fn send_media(
    source_tx: Sender<Vec<i16>>,
    playback_rx: Receiver<PlaybackFrame>,
    playback_generation: Arc<AtomicU64>,
    allowed: impl Fn(Option<&str>) -> bool,
) -> Result<()> {
    let mut clock = tokio::time::interval(Duration::from_millis(60));
    clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        clock.tick().await;
        let queued = loop {
            match playback_rx.try_recv() {
                Ok(item)
                    if item.generation == playback_generation.load(Ordering::Acquire)
                        && allowed(item.session_key.as_deref()) =>
                {
                    break Some(item);
                }
                Ok(_) => continue,
                Err(_) => break None,
            }
        };
        let (frame, complete) = match queued {
            Some(item) => (item.samples, item.complete),
            None => (vec![0; FRAME_SAMPLES], None),
        };
        source_tx
            .send(frame)
            .await
            .context("send frame to WhatsApp media")?;
        if let Some(done) = complete {
            let _ = done.send(());
        }
    }
}
