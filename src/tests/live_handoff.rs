//! Subscription loopback. Supply a 16 kHz mono s16le handoff request in
//! WABOT_HANDOFF_PCM and a spoken question in followup.pcm alongside it.
use super::{OWNER, fixture};
use crate::hermes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::ChildStdin,
    sync::mpsc,
    time::Instant,
};

async fn write_event(input: &mut ChildStdin, event: Value) {
    let mut line = serde_json::to_vec(&event).unwrap();
    line.push(b'\n');
    input.write_all(&line).await.unwrap();
}

#[tokio::test]
#[ignore = "requires subscription voice and WABOT_HANDOFF_PCM"]
async fn spoken_request_changes_voice_on_one_call() {
    let path = PathBuf::from(std::env::var_os("WABOT_HANDOFF_PCM").expect("set WABOT_HANDOFF_PCM"));
    let clip = std::fs::read(&path).unwrap();
    let followup = std::fs::read(path.with_file_name("followup.pcm")).unwrap();
    let (_dir, mut cfg, router) = fixture();
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    cfg.python = repo.join(".venv/bin/python").to_string_lossy().into_owned();
    cfg.bridge_dir = repo.join("python");
    let (tx, mut controls) = mpsc::channel(8);
    let lease = router.register(OWNER, tx).unwrap();
    let mut child = hermes::command(&cfg, "voice").spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    write_event(&mut input, router.voice_settings(&lease.route)).await;

    let mut tick = tokio::time::interval(Duration::from_millis(60));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut parts = clip.chunks(1920);
    let mut play_at = None;
    let mut destination = None;
    let mut destination_ready = false;
    let mut followup_heard = false;
    let mut destination_spoke = false;
    let mut voiced_frames = 0;
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let line = tokio::select! {
                Some(control) = controls.recv() => {
                    write_event(&mut input, control).await;
                    continue;
                }
                _ = tick.tick() => {
                    let mut frame = [0; 1920];
                    if play_at.is_some_and(|start| Instant::now() >= start)
                        && let Some(chunk) = parts.next() {
                        frame[..chunk.len()].copy_from_slice(chunk);
                    }
                    write_event(&mut input, json!({"type":"audio", "data":STANDARD.encode(frame)})).await;
                    continue;
                }
                line = lines.next_line() => line.unwrap().expect("voice adapter ended"),
            };
            let event: Value = serde_json::from_str(&line).unwrap();
            let on_destination = destination_ready && event["session_key"].as_str() == destination.as_deref();
            match event["type"].as_str() {
                Some("ready") if event["personality"] == "ardon" => {
                    assert_eq!(event["voice"], "ember");
                    play_at = Some(Instant::now() + Duration::from_secs(2));
                }
                Some("transcript") if on_destination => {
                    if event["role"] == "user" {
                        followup_heard = true;
                    } else if event["role"] == "assistant" {
                        destination_spoke = true;
                    }
                }
                Some("transcript") if event["role"] == "user" => {
                    let text = event["text"].as_str().unwrap();
                    eprintln!("Caller transcript: {text}");
                    let selected = router.handoff(OWNER, text).unwrap().expect("missed handoff");
                    assert_eq!(selected.id, "adria");
                    destination = Some(selected.session_key);
                }
                Some("ready") if event["personality"] == "adria" => {
                    assert_eq!(event["voice"], "vale");
                    assert_eq!(event["session_key"].as_str(), destination.as_deref());
                    destination_ready = true;
                    parts = followup.chunks(1920);
                    play_at = Some(Instant::now() + Duration::from_secs(1));
                }
                Some("audio") if on_destination => {
                    let pcm = STANDARD.decode(event["data"].as_str().unwrap()).unwrap();
                    if pcm.as_chunks::<2>().0.iter().any(|b| i16::from_le_bytes(*b).unsigned_abs() > 100) {
                        voiced_frames += 1;
                    }
                }
                Some("ended" | "error") => panic!("voice adapter terminated: {}", event["type"]),
                _ => {}
            }
            // The ready tone is only two frames. Require a real reply on the new route.
            if followup_heard && destination_spoke && voiced_frames > 2 {
                return;
            }
        }
    }).await;
    let _ = child.kill().await;
    result.expect("timed out waiting for Adria's reply");
    assert_eq!(router.active_id(OWNER), Some(lease.id));
}
