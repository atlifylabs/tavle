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
