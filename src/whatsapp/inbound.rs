//! Convert WhatsApp protobufs into an untrusted content envelope for the agent.
use super::media::download;
use crate::{config::Config, storage::private_dir};
use anyhow::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io::Write, path::PathBuf};
use whatsapp_rust::{prelude::*, wacore::download::Downloadable};

pub struct Content {
    pub value: Value,
    pub files: Vec<Value>,
}
type MediaRef<'a> = (
    &'a dyn Downloadable,
    Option<u64>,
    &'a str,
    &'a str,
    Option<&'a str>,
);
pub async fn normalize(
    client: &Client,
    inbound: &InboundMessage,
    config: &Config,
    max_bytes: u64,
    peer: &str,
) -> Result<Content> {
    let message = inbound.message.get_base_message();
    let mut value =
        json!({"text":message.text_content().unwrap_or(""),"message_id":inbound.info.id.as_str()});
    let mut files = Vec::new();
    if let Some(c) = message.context_info()
        && let Some(quoted) = c.quoted_message.as_option()
    {
        value["quoted"] =
            json!({"text":quoted.get_base_message().text_content(),"message_id":c.stanza_id});
    }
    if let Some(c) = message.contact_message.as_option() {
        value["contact"] = json!({"name":c.display_name,"vcard":c.vcard});
    }
    if let Some(c) = message.contacts_array_message.as_option() {
        value["contacts"] = json!(
            c.contacts
                .iter()
                .map(|c| json!({"name":c.display_name,"vcard":c.vcard}))
                .collect::<Vec<_>>()
        );
    }
    if let Some(l) = message.location_message.as_option() {
        value["location"] = json!({"latitude":l.degrees_latitude,"longitude":l.degrees_longitude,"name":l.name,"address":l.address,"url":l.url,"live":l.is_live});
    }
    if let Some(l) = message.live_location_message.as_option() {
        value["location"] = json!({"latitude":l.degrees_latitude,"longitude":l.degrees_longitude,"caption":l.caption,"live":true,"sequence":l.sequence_number});
    }
    let media: Option<MediaRef<'_>> = if let Some(m) = message.image_message.as_option() {
        value["text"] = json!(m.caption);
        Some((
            m,
            m.file_length,
            "image",
            m.mimetype.as_deref().unwrap_or("image/jpeg"),
            None,
        ))
    } else if let Some(m) = message.video_message.as_option() {
        value["text"] = json!(m.caption);
        Some((
            m,
            m.file_length,
            "video",
            m.mimetype.as_deref().unwrap_or("video/mp4"),
            None,
        ))
    } else if let Some(m) = message.audio_message.as_option() {
        Some((
            m,
            m.file_length,
            if m.ptt.unwrap_or(false) {
                "voice_note"
            } else {
                "audio"
            },
            m.mimetype.as_deref().unwrap_or("audio/ogg"),
            None,
        ))
    } else if let Some(m) = message.document_message.as_option() {
        value["text"] = json!(m.caption);
        Some((
            m,
            m.file_length,
            "document",
            m.mimetype.as_deref().unwrap_or("application/octet-stream"),
            m.file_name.as_deref(),
        ))
    } else if let Some(m) = message.sticker_message.as_option() {
        Some((
            m,
            m.file_length,
            "sticker",
            m.mimetype.as_deref().unwrap_or("image/webp"),
            None,
        ))
    } else {
        None
    };
    if let Some((media, length, kind, mime, name)) = media {
        let bytes = download(client, media, length, max_bytes).await?;
        let peer_hash = format!("{:x}", Sha256::digest(peer.as_bytes()));
        let dir = config
            .data_dir
            .join("workspaces")
            .join(peer_hash)
            .join("inputs");
        private_dir(&dir)?;
        let hash = format!("{:x}", Sha256::digest(&bytes));
        // Use a fixed MIME mapping, never a sender-controlled filename suffix.
        let extension = match mime.split(';').next().unwrap_or("").trim() {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "video/mp4" => "mp4",
            "video/quicktime" => "mov",
            "video/webm" => "webm",
            "audio/ogg" => "ogg",
            "audio/mpeg" => "mp3",
            "audio/mp4" => "m4a",
            "audio/wav" => "wav",
            "application/pdf" => "pdf",
            "text/plain" => "txt",
            "text/csv" => "csv",
            "text/markdown" => "md",
            "application/json" => "json",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
            _ => "bin",
        };
        let path: PathBuf = dir.join(format!("{hash}.{extension}"));
        let mut staging = tempfile::NamedTempFile::new_in(&dir)?;
        staging.write_all(&bytes)?;
        staging.as_file().sync_all()?;
        if let Err(e) = staging.persist_noclobber(&path)
            && e.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.error.into());
        }
        let file = json!({"path":std::fs::canonicalize(&path)?,"mime":mime,"kind":kind,"name":name,"bytes":bytes.len()});
        value["attachment"] = file.clone();
        files.push(file);
    }
    if value.get("text").is_some_and(|v| v.is_null() || v == "")
        && files.is_empty()
        && value.get("contact").is_none()
        && value.get("contacts").is_none()
        && value.get("location").is_none()
    {
        value["unsupported"] = json!(
            "This WhatsApp event has no supported user content (it may be a reaction, poll, payment, or protocol update)."
        );
    }
    Ok(Content { value, files })
}
