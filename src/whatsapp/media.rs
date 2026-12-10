//! Download/decrypt with authenticated WhatsApp media handling and a hard cap.
use anyhow::{Result, bail};
use std::io::{Cursor, Seek, SeekFrom, Write};
use whatsapp_rust::{
    Client,
    wacore::download::{DownloadWriter, Downloadable},
};

pub struct LimitedWriter {
    cursor: Cursor<Vec<u8>>,
    maximum: u64,
}
impl LimitedWriter {
    fn new(maximum: u64) -> Self {
        Self {
            cursor: Cursor::new(Vec::new()),
            maximum,
        }
    }
}
impl Write for LimitedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.cursor.position().saturating_add(bytes.len() as u64) > self.maximum {
            return Err(std::io::Error::other("media exceeds configured size limit"));
        }
        self.cursor.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Seek for LimitedWriter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.cursor.seek(pos)
    }
}
impl DownloadWriter for LimitedWriter {
    fn truncate(&mut self, len: u64) -> std::io::Result<()> {
        self.cursor.get_mut().truncate(len as usize);
        Ok(())
    }
}
pub async fn download(
    client: &Client,
    media: &dyn Downloadable,
    declared: Option<u64>,
    maximum: u64,
) -> Result<Vec<u8>> {
    if declared.is_some_and(|n| n > maximum) {
        bail!("Attachment is larger than the configured media limit.");
    }
    let sink = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        client.download_to_writer(media, LimitedWriter::new(maximum)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("WhatsApp attachment download timed out."))?
    .map_err(|_| anyhow::anyhow!("Could not download or verify this WhatsApp attachment."))?;
    Ok(sink.cursor.into_inner())
}
