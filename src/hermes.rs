//! Local Python process boundary. The Rust process exclusively owns the linked device.
use crate::{
    config::{self, Config},
    conversation::Conversations,
    whatsapp::{
        calls::{Calls, DialFailure},
        contacts::ContactBook,
        outbound,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::watch,
};
use whatsapp_rust::prelude::*;

pub fn command(config: &Config, mode: &str) -> Command {
    let mut cmd = Command::new(&config.python);
    cmd.args(["-u", "-m", "wabot", mode])
        .env("PYTHONPATH", &config.bridge_dir)
        .env("WABOT_CONFIG", &config.policy_path)
        .env("WABOT_DATA_DIR", &config.data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

pub async fn request(config: &Config, mode: &str, input: Value) -> Result<Value> {
    let mut child = command(config, mode)
        .spawn()
        .context("start Hermes adapter (run mise run setup)")?;
    let mut stdin = child.stdin.take().context("adapter input")?;
    stdin.write_all(&serde_json::to_vec(&input)?).await?;
    drop(stdin);
    let timeout = if mode == "provision" { 360 } else { 35 };
    let output =
        tokio::time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await??;
    let result: Value =
        serde_json::from_slice(&output.stdout).context("invalid adapter response")?;
    ensure!(
        output.status.success() && result["type"] != "error",
        "{}",
        result["message"].as_str().unwrap_or("adapter failed")
    );
    Ok(result)
}

pub async fn check(config: &Config, _: &Conversations) -> Result<()> {
    request(config, "check", json!({})).await?;
    Ok(())
}

async fn dispatch(
    action: &Value,
    config: &Config,
    router: &Conversations,
    client: &Client,
    calls: &Arc<Calls>,
    book: &ContactBook,
) -> Result<(String, Option<f64>)> {
    let route = &action["route"];
    let sender = route["sender"].as_str().context("missing sender")?;
    let id = route["personality"].as_str().context("missing agent")?;
    let policy = router.policy();
    let personality = policy.authorize(sender, id)?;
    ensure!(
        route["agent"] == personality.agent && route["group_call"] == false,
        "private delivery permission changed"
    );
    if action["owner_inbox"] == true || action["watch_reply"] == true {
        ensure!(sender == policy.owner, "private inbox access changed");
    }
    if action["kind"] == "create_profile" {
        ensure!(
            sender == policy.owner,
            "only the owner may create a profile"
        );
        let result = request(config, "provision", action.clone()).await?;
        let id = result["id"].as_str().context("missing new profile id")?;
        let persona = serde_json::from_value(result["personality"].clone())?;
        router.update_policy(|policy| {
            ensure!(
                policy.owner == sender && !policy.personalities.contains_key(id),
                "profile registration changed"
            );
            policy.personalities.insert(id.to_owned(), persona);
            Ok(())
        })?;
        return Ok((format!("Hermes profile {id}"), None));
    }
    if action["kind"] == "call" {
        ensure!(
            sender == policy.owner && action["contact"].is_null(),
            "incident call must target owner"
        );
        calls
            .dial_with_reason(
                sender.to_owned(),
                action["text"].as_str().map(str::to_owned),
            )?
            .await??;
        return Ok(("call completed".into(), None));
    }
    ensure!(action["kind"] == "send", "unknown delivery action");
    let recipient = if let Some(alias) = action["contact"].as_str() {
        let records = (sender == policy.owner).then(|| book.snapshot()).flatten();
        let current = request(
            config,
            "resolve-contact",
            json!({
                "route": route, "name": alias, "records": records
            }),
        )
        .await?;
        ensure!(
            current["recipient"] == action["recipient"],
            "recipient changed"
        );
        current["recipient"]
            .as_str()
            .context("missing recipient")?
            .to_owned()
    } else {
        sender.to_owned()
    };
    let jid: Jid = if recipient.starts_with('+') {
        format!(
            "{}@s.whatsapp.net",
            config::phone(&recipient)?.trim_start_matches('+')
        )
        .parse()?
    } else {
        let jid: Jid = recipient.parse()?;
        ensure!(
            jid.is_lid() && jid.to_non_ad() == jid,
            "invalid contact address"
        );
        jid
    };
    let mut receipt = None;
    if let Some(name) = action["file"].as_str() {
        let job = action["job"].as_str().context("missing job ID")?;
        ensure!(
            job.len() == 64
                && job.bytes().all(|b| b.is_ascii_hexdigit())
                && Path::new(name).file_name().and_then(|s| s.to_str()) == Some(name),
            "invalid output reference"
        );
        let scope = route["session_key"]
            .as_str()
            .context("missing file scope")?;
        let root = config
            .data_dir
            .join("workspaces")
            .join(format!("{:x}", Sha256::digest(scope.as_bytes())))
            .join("outputs");
        receipt = Some(
            outbound::file(
                client,
                &jid,
                &root,
                job,
                name,
                policy.media_max_mb * 1024 * 1024,
                action["voice_note"] == true,
            )
            .await?,
        );
    }
    if let Some(body) = action["text"].as_str() {
        let (id, since) = outbound::send_text(client, &jid, body).await?;
        receipt = Some((id, receipt.map_or(since, |(_, first)| first)));
    }
    let (id, since) = receipt.context("empty delivery")?;
    Ok((id, Some(since)))
}

pub async fn deliveries(
    config: Arc<Config>,
    router: Arc<Conversations>,
    client: Arc<Client>,
    calls: Arc<Calls>,
    book: Arc<ContactBook>,
    mut inbox: tokio::sync::mpsc::Receiver<Value>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut child = command(&config, "worker")
        .spawn()
        .context("start job supervisor")?;
    let mut input = child.stdin.take().context("supervisor stdin")?;
    let mut lines = BufReader::new(child.stdout.take().context("supervisor stdout")?).lines();
    let mut tasks = tokio::task::JoinSet::new();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
    loop {
        let reply = tokio::select! {
            _=shutdown.changed()=>return Ok(()),
            _=heartbeat.tick()=>json!({"type":"health","connected":client.is_connected() && client.is_logged_in()}),
            Some(event)=inbox.recv()=>event,
            Some(result)=tasks.join_next()=>result.context("delivery task stopped")?,
            line=lines.next_line()=>{
                let Some(line)=line? else {bail!("Hermes supervisor exited")};
                let request:Value=serde_json::from_str(&line)?;
                let (config,router,client,calls)=(config.clone(),router.clone(),client.clone(),calls.clone());
                let book = book.clone();
                tasks.spawn(async move{
                    let result=dispatch(&request["action"],&config,&router,&client,&calls,&book).await;
                    let (state,receipt,since) = match result {
                        Ok((id,since)) => ("sent",id,since),
                        Err(err) => {
                            log::warn!("WhatsApp delivery failed: {err}");
                            let state = err.downcast_ref::<DialFailure>().map_or("failed", |err| err.0);
                            (state,"Delivery did not complete".into(),None)
                        }
                    };
                    json!({"type":"receipt","id":request["id"],"state":state,"receipt":receipt,"since":since})
                });
                continue;
            }
        };
        let mut data = serde_json::to_vec(&reply)?;
        data.push(b'\n');
        input.write_all(&data).await?;
    }
}
