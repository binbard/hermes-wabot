pub(crate) mod calls;
pub(crate) mod contacts;
mod identity;
mod inbound;
mod media;
mod messages;
pub(crate) mod outbound;
mod session;

use crate::{config::Config, conversation::Conversations};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};
use whatsapp_rust::{prelude::*, wacore::store::DevicePropsOverride};

pub(crate) fn timestamp() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn prepare_relink(config: &Config) -> Result<()> {
    if let Some(backup) = session::archive(&config.whatsapp_db)? {
        log::info!(
            "previous WhatsApp session backed up in {}",
            backup.display()
        );
    }
    log::info!(
        "relink requested: remove the old rust entry in Android Linked Devices before scanning the new Hermes QR"
    );
    Ok(())
}

pub async fn listen(
    config: Arc<Config>,
    router: Arc<Conversations>,
    outgoing: Option<String>,
) -> Result<()> {
    let _session_lock = session::lock(&config.whatsapp_db)?;
    let store = SqliteStore::new(
        config
            .whatsapp_db
            .to_str()
            .context("WhatsApp database path is not UTF-8")?,
    )
    .await
    .context("open WhatsApp session store")?;
    let bot = Bot::builder()
        .with_backend(store)
        .with_device_props(
            DevicePropsOverride::new()
                .with_os(router.policy().device_name)
                .with_platform_type(wa::device_props::PlatformType::CHROME),
        )
        .on_qr_code(|code, timeout| async move {
            println!(
                "Link Hermes in WhatsApp → Linked Devices (QR expires in {}s):",
                timeout.as_secs()
            );
            if qr2term::print_qr(&code).is_err() {
                log::error!("could not render QR");
            }
        })
        .on_connected(|_| async {
            log::info!("Hermes WhatsApp device connected");
        })
        .build()
        .await
        .context("build WhatsApp connection")?;
    let client = bot.client();
    let book = Arc::new(contacts::ContactBook::default());
    let _contacts = client.subscribe_handler(book.clone());
    let directory = config.data_dir.join("whatsapp-contacts.json");
    crate::storage::atomic_json(&directory, &serde_json::Value::Null)?;
    let sync_client = client.clone();
    let sync_book = book.clone();
    let contact_sync = async move {
        loop {
            if let Err(error) = sync_book.sync(sync_client.clone(), directory.clone()).await {
                log::warn!("could not publish the WhatsApp contact directory: {error}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    };
    let (shutdown_tx, shutdown) = watch::channel(false);
    let calls = calls::Calls::new(
        client.clone(),
        config.clone(),
        router.clone(),
        shutdown.clone(),
    );
    let call_subscription = client.subscribe_handler(calls.clone());
    let (tx, rx) = mpsc::channel(128);
    let message_subscription = client.subscribe_handler(Arc::new(messages::Messages::new(tx)));
    let (inbox_tx, inbox_rx) = mpsc::channel(128);
    let mut delivery = tokio::spawn(crate::hermes::deliveries(
        config.clone(),
        router.clone(),
        client.clone(),
        calls.clone(),
        book,
        inbox_rx,
        shutdown.clone(),
    ));
    let worker = tokio::spawn(messages::worker(
        rx, client, config, router, inbox_tx, shutdown,
    ));
    let mut bot = bot.spawn();
    let mut outgoing = outgoing.map(|number| calls.dial(number)).transpose()?;
    log::info!("listening for messages and direct/group calls; Ctrl+C stops Hermes");
    let mut finished = false;
    let mut call_result = None;
    tokio::select! {
        _=contact_sync=>unreachable!(),
        _=&mut bot=>{finished=true;log::warn!("WhatsApp task ended");},
        result=async {outgoing.as_mut().expect("outgoing call").await},if outgoing.is_some()=>{
            call_result=Some(result.context("outgoing task failed").and_then(|r|r));
        },
        res=&mut delivery=>{call_result=Some(res.context("delivery supervisor failed").and_then(|r|r));},
        _=whatsapp_rust::shutdown_signal()=>{},
    }
    let _ = shutdown_tx.send(true);
    if !delivery.is_finished() {
        let _ = delivery.await;
    }
    drop(call_subscription);
    drop(message_subscription);
    calls.stop().await;
    if let Some(mut task) = outgoing
        && call_result.is_none()
        && tokio::time::timeout(Duration::from_secs(8), &mut task)
            .await
            .is_err()
    {
        task.abort();
        let _ = task.await;
    }
    let mut worker = worker;
    if tokio::time::timeout(Duration::from_secs(10), &mut worker)
        .await
        .is_err()
    {
        worker.abort();
        let _ = worker.await;
    }
    if finished {
        let _ = tokio::time::timeout(Duration::from_secs(15), bot.client().shutdown()).await;
    } else {
        let _ = tokio::time::timeout(Duration::from_secs(15), bot.shutdown()).await;
    }
    if let Some(result) = call_result {
        result?;
    }
    Ok(())
}
