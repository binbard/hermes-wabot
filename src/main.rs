mod commands;
mod config;
mod conversation;
mod hermes;
mod storage;
#[cfg(test)]
mod tests;
mod voice;
mod whatsapp;

use anyhow::{Result, bail};
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, sync::Arc};

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .filter_module("webrtc_sctp", log::LevelFilter::Error)
        .filter_module("webrtc_dtls", log::LevelFilter::Error)
        .init();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (mode, peer) = match args.as_slice() {
        [mode]
            if mode == "check"
                || mode == "listen"
                || mode == "config-check"
                || mode == "relink" =>
        {
            (mode.as_str(), None)
        }
        [mode, number] if mode == "call" => ("call", Some(config::phone(number)?)),
        _ => bail!(
            "usage: cargo run --release -- check | config-check | listen | relink | call <phone>"
        ),
    };
    let config = Arc::new(config::Config::from_env()?);
    storage::private_dir(&config.data_dir)?;
    let router = conversation::Conversations::load(&config)?;
    if mode == "config-check" {
        println!(
            "Configuration valid: {} users, {} personalities.",
            router.policy().users.len(),
            router.policy().personalities.len()
        );
        return Ok(());
    }
    if mode == "check" {
        hermes::check(&config, &router).await?;
        println!("Hermes and voice configuration checks passed.");
        return Ok(());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(config.data_dir.join("hermes-wabot.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| {
        anyhow::anyhow!("another hermes-wabot process is using this data directory")
    })?;
    if let Some(number) = &peer {
        router.resolve(number)?;
    }
    if mode == "relink" {
        whatsapp::prepare_relink(&config)?;
    }
    whatsapp::listen(config, router, peer).await
}
