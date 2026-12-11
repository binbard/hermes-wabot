//! Send agent payloads using the same WhatsApp client that owns the call.
use anyhow::{Context, Result, bail};

use std::{path::Path, time::Duration};
use whatsapp_rust::{
    media::{self, AudioOptions, DocumentOptions, ImageOptions, VideoOptions},
    prelude::*,
    upload::UploadOptions,
    wacore::download::MediaType,
};

pub async fn text(client: &Client, to: &Jid, body: &str) -> Result<()> {
    send_text(client, to, body).await.map(|_| ())
}

pub async fn send_text(client: &Client, to: &Jid, body: &str) -> Result<(String, f64)> {
    let mut receipt = String::new();
    // Split on UTF-8 characters, never inside a code point.
    let chars: Vec<_> = body.chars().collect();
    let since = super::timestamp();
    for chunk in chars.chunks(3500) {
        receipt = tokio::time::timeout(
            Duration::from_secs(30),
            client.send_message(to, wa::Message::text(chunk.iter().collect::<String>())),
        )
        .await
        .context("WhatsApp reply timed out")?
        .map_err(|_| anyhow::anyhow!("WhatsApp could not send the reply"))?
        .message_id;
    }
    Ok((receipt, since))
}
fn open_output(root: &Path, job: &str, name: &str, maximum: u64) -> Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::os::unix::fs::MetadataExt;
    for component in [job, name] {
        anyhow::ensure!(
            Path::new(component)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(component),
            "invalid output component"
        );
    }
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = open(root, directory, Mode::empty())?;
    let job = openat(root, job, directory, Mode::empty())?;
    let file = std::fs::File::from(openat(
        job,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > maximum {
        bail!("Invalid or oversized job output");
    }
    Ok(file)
}

pub async fn file(
    client: &Client,
    to: &Jid,
    root: &Path,
    job: &str,
    name: &str,
    maximum: u64,
    ptt: bool,
) -> Result<(String, f64)> {
    use tokio::io::AsyncReadExt;
    let opened = open_output(root, job, name, maximum)?;
    let path = Path::new(name);
    let mut data = Vec::new();
    tokio::fs::File::from_std(opened)
        .take(maximum + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > maximum {
        bail!("Output exceeds the media limit");
    }
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let (kind, mime) = media_format(&extension, &data);
    let ptt = ptt && mime == "audio/ogg; codecs=opus";
    let upload = tokio::time::timeout(
        Duration::from_secs(90),
        client.upload(data, kind, UploadOptions::default()),
    )
    .await
    .context("WhatsApp upload timed out")??;
    let message = match kind {
        MediaType::Image => media::image_message(
            upload,
            ImageOptions {
                mimetype: Some(mime.into()),
                ..Default::default()
            },
        ),
        MediaType::Video => media::video_message(
            upload,
            VideoOptions {
                mimetype: Some(mime.into()),
                ..Default::default()
            },
        ),
        MediaType::Audio => media::audio_message(
            upload,
            AudioOptions {
                mimetype: Some(mime.into()),
                ptt: Some(ptt),
                ..Default::default()
            },
        ),
        _ => media::document_message(
            upload,
            DocumentOptions {
                mimetype: Some(mime.into()),
                file_name: path.file_name().and_then(|n| n.to_str()).map(str::to_owned),
                ..Default::default()
            },
        ),
    };
    let since = super::timestamp();
    let id = tokio::time::timeout(Duration::from_secs(30), client.send_message(to, message))
        .await
        .context("WhatsApp media reply timed out")??;
    Ok((id.message_id, since))
}

fn media_format(extension: &str, bytes: &[u8]) -> (MediaType, &'static str) {
    let mp4 = bytes.get(4..8) == Some(b"ftyp");
    match extension {
        "jpg" | "jpeg" if bytes.starts_with(&[0xff, 0xd8, 0xff]) => {
            (MediaType::Image, "image/jpeg")
        }
        "png" if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => (MediaType::Image, "image/png"),
        "mp4" | "m4v" if mp4 => (MediaType::Video, "video/mp4"),
        "ogg" | "opus"
            if bytes.starts_with(b"OggS")
                && bytes[..bytes.len().min(256)]
                    .windows(8)
                    .any(|w| w == b"OpusHead") =>
        {
            (MediaType::Audio, "audio/ogg; codecs=opus")
        }
        "mp3"
            if bytes.starts_with(b"ID3")
                || (bytes.first() == Some(&0xff)
                    && bytes.get(1).is_some_and(|b| b & 0xe0 == 0xe0)) =>
        {
            (MediaType::Audio, "audio/mpeg")
        }
        "m4a" if mp4 => (MediaType::Audio, "audio/mp4"),
        "pdf" if bytes.starts_with(b"%PDF-") => (MediaType::Document, "application/pdf"),
        "txt" if std::str::from_utf8(bytes).is_ok() => (MediaType::Document, "text/plain"),
        _ => (MediaType::Document, "application/octet-stream"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    #[test]
    fn delivery_opens_only_regular_job_owned_files() {
        let root = tempfile::tempdir().unwrap();
        let job = root.path().join("job");
        fs::create_dir(&job).unwrap();
        fs::write(job.join("clip"), b"bytes").unwrap();
        assert!(open_output(root.path(), "job", "clip", 5).is_ok());
        assert!(open_output(root.path(), "job", "clip", 4).is_err());
        symlink(job.join("clip"), job.join("link")).unwrap();
        assert!(open_output(root.path(), "job", "link", 5).is_err());
        symlink(&job, root.path().join("alias")).unwrap();
        assert!(open_output(root.path(), "alias", "clip", 5).is_err());
        assert!(open_output(root.path(), "job", "../job/clip", 5).is_err());
        fs::hard_link(job.join("clip"), job.join("duplicate")).unwrap();
        assert!(open_output(root.path(), "job", "clip", 5).is_err());
        assert_eq!(
            media_format("ogg", b"OggS-test-OpusHead").1,
            "audio/ogg; codecs=opus"
        );
        assert_eq!(
            media_format("mp4", b"plain text").1,
            "application/octet-stream"
        );
    }
}
