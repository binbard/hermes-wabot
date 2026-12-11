use super::audio::{FRAME_SAMPLES, PlaybackFrame};
use anyhow::{Context, Result, bail};
use async_channel::Sender;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use log::{info, warn};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    sync::oneshot,
};
pub async fn receive_bridge(
    output: impl AsyncRead + Unpin,
    playback: Sender<PlaybackFrame>,
    generation: Arc<AtomicU64>,
    switching: Arc<AtomicBool>,
    ready: oneshot::Sender<()>,
    events: Option<tokio::sync::mpsc::Sender<Value>>,
) -> Result<()> {
    let mut started = Instant::now();
    let mut first_audio = true;
    let mut lines = BufReader::new(output).lines();
    let mut ready = Some(ready);
    let mut dropped_audio_frames = 0u64;
    while let Some(line) = lines.next_line().await.context("read voice bridge")? {
        let event: Value = serde_json::from_str(&line).context("invalid voice bridge event")?;
        match event["type"].as_str() {
            Some("ready") => {
                switching.store(false, Ordering::Release);
                info!(
                    "voice ready in {} ms; personality={}, voice={}",
                    started.elapsed().as_millis(),
                    event["personality"].as_str().unwrap_or("unknown"),
                    event["voice"].as_str().unwrap_or("unknown")
                );
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
            }
            Some("audio") => {
                if switching.load(Ordering::Acquire) {
                    continue;
                }
                let bytes = STANDARD.decode(event["data"].as_str().context("missing audio")?)?;
                if bytes.len() != FRAME_SAMPLES * 2 {
                    bail!("voice bridge returned an invalid PCM frame");
                }
                let energy: i64 = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| {
                        let sample = i64::from(i16::from_le_bytes(*pair));
                        sample * sample
                    })
                    .sum();
                if first_audio && energy >= 40_000 * FRAME_SAMPLES as i64 {
                    first_audio = false;
                    info!(
                        "first audible speech in {} ms",
                        started.elapsed().as_millis()
                    );
                }
                let samples = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| i16::from_le_bytes(*pair))
                    .collect();
                // Live audio must not accumulate latency or delay control events.
                match playback.try_send(PlaybackFrame {
                    session_key: event["session_key"].as_str().map(str::to_owned),
                    samples,
                    generation: generation.load(Ordering::Acquire),
                    complete: None,
                }) {
                    Ok(()) => {}
                    Err(async_channel::TrySendError::Full(_)) => {
                        dropped_audio_frames += 1;
                        if dropped_audio_frames == 1 || dropped_audio_frames.is_multiple_of(100) {
                            warn!(
                                "voice playback buffer full; dropped {dropped_audio_frames} 60 ms audio frame(s)"
                            );
                        }
                    }
                    Err(async_channel::TrySendError::Closed(_)) => {
                        bail!("WhatsApp playback closed")
                    }
                }
            }
            Some("clear") => {
                generation.fetch_add(1, Ordering::AcqRel);
                info!("caller interrupted voice playback");
            }
            Some("transcript") => {
                if switching.load(Ordering::Acquire) && event["role"] == "assistant" {
                    continue;
                }
                let _text = event["text"].as_str().context("missing transcript text")?;
                match event["role"].as_str() {
                    Some("user") => {
                        if let Some(tx) = &events {
                            tx.send(event)
                                .await
                                .context("route completed caller turn")?;
                        }
                    }
                    Some("assistant") => {}
                    _ => bail!("unknown voice transcript role"),
                }
            }
            Some("switching") => {
                switching.store(true, Ordering::Release);
                started = Instant::now();
                first_audio = true;
                generation.fetch_add(1, Ordering::AcqRel);
            }
            Some("drain") => {
                let id = event["id"].as_str().context("missing playback marker ID")?;
                let (complete, played) = oneshot::channel();
                // A media-clock marker follows the farewell's queued PCM. The
                // bridge may still revoke its hangup if the caller speaks again.
                let completed = tokio::time::timeout(Duration::from_secs(4), async {
                    playback
                        .send(PlaybackFrame {
                            session_key: event["session_key"].as_str().map(str::to_owned),
                            samples: vec![0; FRAME_SAMPLES],
                            generation: generation.load(Ordering::Acquire),
                            complete: Some(complete),
                        })
                        .await
                        .context("queue final voice playback marker")?;
                    let completed = played.await.is_ok();
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok::<_, anyhow::Error>(completed)
                })
                .await
                .context("final voice playback stalled")??;
                let tx = events.as_ref().context("missing call playback control")?;
                tx.send(json!({"type":"played", "id":id, "completed":completed}))
                    .await
                    .context("return final voice playback marker")?;
            }
            Some("call_status") => info!(
                "call lifecycle: action={}, reason={}",
                event["action"].as_str().unwrap_or("unknown"),
                event["reason"].as_str().unwrap_or("unknown")
            ),
            Some("error") => bail!(
                "Realtime voice: {}",
                event["message"].as_str().unwrap_or("bridge failed")
            ),
            Some("ended") => {
                info!(
                    "voice call ended: {}",
                    event["reason"].as_str().unwrap_or("remote_end")
                );
                return Ok(());
            }
            _ => bail!("unknown voice bridge event"),
        }
    }
    bail!("voice bridge exited unexpectedly")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn decodes_audio_and_invalidates_buffer_on_interruption() {
        let pcm = vec![1234_i16; FRAME_SAMPLES];
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let audio = json!({"type": "audio", "data": STANDARD.encode(&bytes)});
        let input = format!(
            "{{\"type\":\"ready\"}}\n{audio}\n{{\"type\":\"transcript\",\"role\":\"user\",\"text\":\"hello\"}}\n{{\"type\":\"transcript\",\"role\":\"assistant\",\"text\":\"hi\"}}\n{{\"type\":\"clear\"}}\n{audio}\n{{\"type\":\"ended\"}}\n"
        );
        let (tx, rx) = async_channel::bounded(4);
        let generation = Arc::new(AtomicU64::new(0));
        let (ready_tx, ready_rx) = oneshot::channel();
        receive_bridge(
            input.as_bytes(),
            tx,
            generation.clone(),
            Arc::new(AtomicBool::new(false)),
            ready_tx,
            None,
        )
        .await
        .unwrap();
        ready_rx.await.unwrap();
        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert_eq!(first.samples, pcm);
        assert_eq!(first.generation, 0);
        assert_eq!(second.generation, 1);
        assert_eq!(generation.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn full_audio_queue_does_not_block_control_or_errors() {
        let audio = json!({"type": "audio", "data": STANDARD.encode(vec![0; FRAME_SAMPLES * 2])});
        let input = format!(
            "{audio}\n{audio}\n{{\"type\":\"clear\"}}\n{{\"type\":\"error\",\"message\":\"token expired\"}}\n"
        );
        let (tx, _rx) = async_channel::bounded(1);
        let generation = Arc::new(AtomicU64::new(0));
        let (ready, _rx) = oneshot::channel();
        let err = receive_bridge(
            input.as_bytes(),
            tx,
            generation.clone(),
            Arc::new(AtomicBool::new(false)),
            ready,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("token expired"));
        assert_eq!(generation.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn rejects_bad_pcm_and_unexpected_exit() {
        for input in ["{\"type\":\"audio\",\"data\":\"AA==\"}\n", ""] {
            let (tx, _rx) = async_channel::bounded(1);
            let (ready, _rx) = oneshot::channel();
            assert!(
                receive_bridge(
                    input.as_bytes(),
                    tx,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(AtomicBool::new(false)),
                    ready,
                    None
                )
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn drops_old_voice_until_destination_is_ready() {
        let audio = json!({"type": "audio", "data": STANDARD.encode(vec![0; FRAME_SAMPLES * 2])});
        let input = format!(
            "{audio}\n{{\"type\":\"switching\"}}\n{audio}\n{{\"type\":\"ready\",\"personality\":\"adria\",\"voice\":\"vale\"}}\n{audio}\n{{\"type\":\"ended\"}}\n"
        );
        let (tx, rx) = async_channel::bounded(4);
        let (ready, _rx) = oneshot::channel();
        let switching = Arc::new(AtomicBool::new(true));
        receive_bridge(
            input.as_bytes(),
            tx,
            Arc::new(AtomicU64::new(0)),
            switching.clone(),
            ready,
            None,
        )
        .await
        .unwrap();
        assert_eq!(rx.len(), 1);
        assert!(!switching.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn farewell_is_sent_on_the_media_clock_before_playback_is_acknowledged() {
        let pcm = vec![2345_i16; FRAME_SAMPLES];
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let audio = json!({"type":"audio", "data":STANDARD.encode(bytes)});
        let input = format!(
            "{audio}\n{{\"type\":\"drain\",\"id\":\"farewell\"}}\n{{\"type\":\"ended\",\"reason\":\"caller_finished\"}}\n"
        );
        let (play_tx, play_rx) = async_channel::bounded(4);
        let (source_tx, source_rx) = async_channel::bounded(1);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
        let (ready, _ready_rx) = oneshot::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let media = tokio::spawn(super::super::audio::send_media(
            source_tx,
            play_rx,
            generation.clone(),
            |_| true,
        ));
        let receive = receive_bridge(
            input.as_bytes(),
            play_tx,
            generation,
            Arc::new(AtomicBool::new(false)),
            ready,
            Some(event_tx),
        );
        let playback = async {
            loop {
                let frame = source_rx.recv().await.unwrap();
                if frame == pcm {
                    break;
                }
            }
            assert!(
                event_rx.try_recv().is_err(),
                "farewell must precede its playback acknowledgment"
            );
            // The next media frame is the completion marker, after the farewell.
            assert_eq!(source_rx.recv().await.unwrap(), vec![0; FRAME_SAMPLES]);
            assert_eq!(
                event_rx.recv().await.unwrap(),
                json!({"type":"played", "id":"farewell", "completed":true})
            );
        };
        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(receive, playback);
            result
        })
        .await;
        media.abort();
        outcome.unwrap().unwrap();
    }
}
