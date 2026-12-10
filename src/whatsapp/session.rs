//! Session-file locking and an explicit, recoverable relink operation.
use crate::storage::private_dir;
use anyhow::{Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn lock(database: &Path) -> Result<File> {
    if let Some(parent) = database.parent()
        && !parent.as_os_str().is_empty()
    {
        private_dir(parent)?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(database.with_extension("db.ardon-lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("another process is using this WhatsApp database; stop it before relinking")?;
    Ok(lock)
}

/// The caller also holds the application lock. Archive SQLite and its WAL
/// together while no client is connected. Never erase an existing identity.
pub fn archive(database: &Path) -> Result<Option<PathBuf>> {
    let _lock = lock(database)?;
    let paths = [
        database.to_path_buf(),
        sqlite_sidecar(database, "-wal"),
        sqlite_sidecar(database, "-shm"),
    ];
    if !paths.iter().any(|p| p.exists()) {
        return Ok(None);
    }
    let parent = database
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let backup_root = parent.join("session-backups");
    private_dir(&backup_root)?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let backup = backup_root.join(format!("before-relink-{nonce}"));
    private_dir(&backup)?;
    let mut moved = Vec::new();
    for original in paths.iter().filter(|p| p.exists()) {
        let destination = backup.join(
            original
                .file_name()
                .context("invalid WhatsApp database filename")?,
        );
        if let Err(error) = fs::rename(original, &destination) {
            // Restore already-moved files before allowing an error to escape.
            for (source, dest) in moved.iter().rev() {
                fs::rename(dest,source).context("could not restore the archived session; recover it from session-backups before restarting")?;
            }
            return Err(error)
                .context("could not archive WhatsApp session; the previous session was restored");
        }
        moved.push((original.clone(), destination));
    }
    File::open(&backup)?.sync_all()?;
    File::open(parent)?.sync_all()?;
    Ok(Some(backup))
}
fn sqlite_sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relink_archives_database_and_wal_without_touching_other_state() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("whatsapp.db");
        fs::write(&db, b"session").unwrap();
        fs::write(sqlite_sidecar(&db, "-wal"), b"wal").unwrap();
        fs::write(sqlite_sidecar(&db, "-shm"), b"shm").unwrap();
        let conversations = directory.path().join("conversations.json");
        fs::write(&conversations, b"history").unwrap();
        let backup = archive(&db).unwrap().unwrap();
        assert!(!db.exists());
        assert!(!sqlite_sidecar(&db, "-wal").exists());
        assert_eq!(fs::read(backup.join("whatsapp.db")).unwrap(), b"session");
        assert_eq!(fs::read(backup.join("whatsapp.db-wal")).unwrap(), b"wal");
        assert_eq!(fs::read(backup.join("whatsapp.db-shm")).unwrap(), b"shm");
        assert_eq!(fs::read(conversations).unwrap(), b"history");
        assert!(archive(&db).unwrap().is_none());
    }
    #[test]
    fn active_database_lock_prevents_relink() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("whatsapp.db");
        fs::write(&db, b"session").unwrap();
        let _held = lock(&db).unwrap();
        assert!(archive(&db).is_err());
        assert_eq!(fs::read(&db).unwrap(), b"session");
    }
}
