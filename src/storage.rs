//! Private, atomic JSON persistence. Callers serialize writes under one mutex.
use anyhow::{Context, Result};
use serde::Serialize;
use std::os::unix::fs::PermissionsExt;
use std::{fs, io::Write, path::Path};

pub fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
pub fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut stream =
        tempfile::NamedTempFile::new_in(parent).context("stage private configuration")?;
    serde_json::to_writer_pretty(&mut stream, value)?;
    stream.write_all(b"\n")?;
    stream.as_file().sync_all()?;
    stream
        .persist(path)
        .context("publish private configuration")?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}
