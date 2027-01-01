pub mod fold;
pub mod schema;
pub mod store;

pub use store::{
    BoardInfo, BoardPeer, IngestOutcome, LocalWatcherRecord, MaterializedEventView, PeerSyncStats,
    Storage, StorageError, StoredAttachment, StoredMessage, StoredSchedule, WatcherMatchRecord,
};

/// Honor existing workspaces in place, including when both directories exist.
/// Never initialize a new identity just because the old directory is inaccessible.
pub fn default_storage_dir() -> std::path::PathBuf {
    storage_path(std::path::Path::new("."), ".tavle", ".atlify-board")
}

pub fn storage_path(base: &std::path::Path, current: &str, previous: &str) -> std::path::PathBuf {
    let legacy = base.join(previous);
    if matches!(legacy.try_exists(), Ok(false)) {
        base.join(current)
    } else {
        legacy
    }
}

/// Local-only evidence of a successful listener poll. No credentials, events or
/// peer metadata are written here. The UI reports recency, not agent readiness.
pub fn listener_stamp(storage: &std::path::Path, board: &str, profile: &str) -> std::path::PathBuf {
    let key = blake3::hash(format!("{board}\0{}", profile.trim().to_ascii_lowercase()).as_bytes());
    storage.join("listeners").join(key.to_hex().as_str())
}
