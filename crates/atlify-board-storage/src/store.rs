use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use atlify_board_identity::{BoardKeyEpoch, IdentityKeypair, SealedBoardKey, open_sealed_key};
use atlify_board_protocol::{
    EventError, RevocationPolicy, SignedEvent, StoredGrantRule, WireEnvelope,
};

use crate::fold::{
    FoldedActor, FoldedAttachment, FoldedChannel, FoldedFeedEvent, FoldedMessage, FoldedSchema,
    FoldedSyncCopy, FoldedSyncThread, InputEvent, MaterializedBoard,
};
use crate::schema::init_schema;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] EventError),
    #[error("serialization error: {0}")]
    Serde(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("bad request: {0}")]
    BadRequest(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardInfo {
    pub board_id: String,
    pub name: String,
    pub creator_pubkey: String,
    pub private: bool,
    pub revocation_policy: String,
    pub current_epoch: u32,
    pub blind_replica: bool,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardPeer {
    pub board_id: String,
    pub endpoint_id: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub last_seen_ms: u64,
    pub last_sync_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSyncStats {
    pub event_count: u64,
    pub orphan_count: u64,
    pub heads: Vec<String>,
    pub max_local_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Duplicate,
    Applied {
        applied_ids: Vec<String>,
        max_local_seq: i64,
    },
    Quarantined {
        event_id: String,
        missing_parents: Vec<String>,
    },
    StoredBlind {
        event_id: String,
        local_seq: i64,
    },
}

pub type StoredMessage = FoldedMessage;
pub type StoredAttachment = FoldedAttachment;
pub type StoredSchedule = Value;
pub type MaterializedEventView = FoldedFeedEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalWatcherRecord {
    pub board_id: String,
    pub owner: String,
    pub watch: Value,
    pub sync: Value,
    pub hash: String,
    pub url: Option<String>,
    pub path: Option<String>,
    pub branch: Option<String>,
    pub last_checkpoint_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherMatchRecord {
    pub match_id: String,
    pub board_id: String,
    pub owner: String,
    pub watcher: String,
    pub thread_key: String,
    pub event_id: String,
    pub event_json: Value,
    pub lease_id: Option<String>,
    pub lease_until_ms: i64,
    pub attempt: i64,
    pub next_retry_ms: i64,
    pub acked: bool,
    pub failed_reason: Option<String>,
    pub created_seq: i64,
}

pub struct Storage {
    conn: Mutex<Connection>,
}

impl Storage {
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StorageError::BadRequest(format!("mkdir failed: {e}")))?;
        }
        let conn = Connection::open(path)?;
        init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Execute a closure with direct exclusive access to the SQLite connection (used for atomic local checks + writes).
    pub fn with_conn<F, R>(&self, f: F) -> Result<R, StorageError>
    where
        F: FnOnce(&mut Connection) -> Result<R, StorageError>,
    {
        let mut guard = self.conn.lock().unwrap();
        f(&mut guard)
    }

    pub fn upsert_board(&self, info: &BoardInfo) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO boards (board_id, name, creator_pubkey, private, revocation_policy, current_epoch, blind_replica, created_at_ms)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(board_id) DO UPDATE SET
                name = excluded.name,
                current_epoch = MAX(boards.current_epoch, excluded.current_epoch),
                blind_replica = excluded.blind_replica
            "#,
            params![
                info.board_id,
                info.name,
                info.creator_pubkey.to_ascii_lowercase(),
                info.private as i64,
                info.revocation_policy,
                info.current_epoch as i64,
                info.blind_replica as i64,
                info.created_at_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_board(&self, board_id: &str) -> Result<Option<BoardInfo>, StorageError> {
        let conn = self.conn.lock().unwrap();
        get_board_conn(&conn, board_id)
    }

    pub fn find_board_by_name(&self, name: &str) -> Result<Option<BoardInfo>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT board_id, name, creator_pubkey, private, revocation_policy, current_epoch, blind_replica, created_at_ms FROM boards WHERE LOWER(name) = LOWER(?1) LIMIT 1",
            params![name],
            row_to_board_info,
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn list_boards(&self) -> Result<Vec<BoardInfo>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT board_id, name, creator_pubkey, private, revocation_policy, current_epoch, blind_replica, created_at_ms FROM boards ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_board_info)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn put_board_key(&self, board_id: &str, key: &BoardKeyEpoch) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO board_keys (board_id, epoch, secret_hex) VALUES (?1, ?2, ?3)",
            params![board_id, key.epoch as i64, key.secret_hex()],
        )?;
        conn.execute(
            "UPDATE boards SET current_epoch = MAX(current_epoch, ?2) WHERE board_id = ?1",
            params![board_id, key.epoch as i64],
        )?;
        Ok(())
    }

    pub fn get_board_key(
        &self,
        board_id: &str,
        epoch: u32,
    ) -> Result<Option<BoardKeyEpoch>, StorageError> {
        let conn = self.conn.lock().unwrap();
        get_board_key_conn(&conn, board_id, epoch)
    }

    pub fn current_board_key(&self, board_id: &str) -> Result<Option<BoardKeyEpoch>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT epoch, secret_hex FROM board_keys WHERE board_id = ?1 ORDER BY epoch DESC LIMIT 1",
                params![board_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((ep, hex_s)) => Ok(Some(
                BoardKeyEpoch::from_hex(ep as u32, &hex_s)
                    .map_err(|e| StorageError::Protocol(EventError::Identity(e)))?,
            )),
        }
    }

    pub fn current_heads(&self, board_id: &str) -> Result<Vec<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        current_heads_conn(&conn, board_id)
    }

    pub fn next_author_sequence(
        &self,
        board_id: &str,
        author_pubkey: &str,
    ) -> Result<u64, StorageError> {
        let conn = self.conn.lock().unwrap();
        let key = format!("seq:{board_id}:{}", author_pubkey.to_ascii_lowercase());
        let cur: u64 = conn
            .query_row(
                "SELECT value FROM local_meta WHERE key = ?1",
                params![&key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let next = cur + 1;
        conn.execute(
            "INSERT OR REPLACE INTO local_meta (key, value) VALUES (?1, ?2)",
            params![&key, next.to_string()],
        )?;
        Ok(next)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM local_meta WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO local_meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_meta(&self, key: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM local_meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn list_meta_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let like_pat = format!("{prefix}%");
        let mut stmt =
            conn.prepare("SELECT key, value FROM local_meta WHERE key LIKE ?1 ORDER BY key ASC")?;
        let rows = stmt
            .query_map(params![like_pat], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Reconstruct `BoardAuthState` directly from materialized board/member/grant tables
    /// for fast pre-commit authorization checks.
    pub fn get_board_auth_state(
        &self,
        board_id: &str,
    ) -> Result<atlify_board_protocol::BoardAuthState, StorageError> {
        let conn = self.conn.lock().unwrap();
        let board_row: (String, i64, String) = conn
            .query_row(
                "SELECT creator_pubkey, private, revocation_policy FROM boards WHERE board_id = ?1",
                params![board_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("board not found: {board_id}")))?;
        let policy = match board_row.2.as_str() {
            "causal_only" => atlify_board_protocol::RevocationPolicy::CausalOnly,
            _ => atlify_board_protocol::RevocationPolicy::StrictDrop,
        };
        let mut auth = atlify_board_protocol::BoardAuthState {
            board_id: board_id.to_string(),
            creator_pubkey: board_row.0,
            private: board_row.1 != 0,
            revocation_policy: policy,
            members: BTreeMap::new(),
            key_aliases: BTreeMap::new(),
            grants: BTreeMap::new(),
        };
        {
            let mut stmt = conn.prepare(
                "SELECT pubkey, handle, invited_by, joined_at_event, initial_can_json, revoked, revoked_at_event FROM mat_members WHERE board_id = ?1",
            )?;
            let rows = stmt.query_map(params![board_id], |r| {
                let pk: String = r.get(0)?;
                let can_s: String = r.get(4)?;
                Ok(atlify_board_protocol::MemberRecord {
                    pubkey: pk,
                    handle: r.get(1)?,
                    invited_by: r.get(2)?,
                    joined_at_event: r.get(3)?,
                    initial_can: serde_json::from_str(&can_s).unwrap_or_default(),
                    revoked: r.get::<_, i64>(5)? != 0,
                    revoked_at_event: r.get(6)?,
                })
            })?;
            for m in rows.flatten() {
                auth.members.insert(m.pubkey.clone(), m);
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT grant_id, principals_json, can_json, by_actor, at_iso FROM mat_grants WHERE board_id = ?1",
            )?;
            let rows = stmt.query_map(params![board_id], |r| {
                let gid: String = r.get(0)?;
                let pjson: String = r.get(1)?;
                let cjson: String = r.get(2)?;
                Ok(atlify_board_protocol::StoredGrantRule {
                    id: gid,
                    principals: serde_json::from_str(&pjson).unwrap_or_default(),
                    can: serde_json::from_str(&cjson).unwrap_or_default(),
                    by: r.get(3)?,
                    at: r.get(4)?,
                })
            })?;
            for g in rows.flatten() {
                auth.grants.insert(g.id.clone(), g);
            }
        }
        Ok(auth)
    }

    /// Ingest a `WireEnvelope` (from local write, gossip, sync, or import) with full signature,
    /// decryption, idempotency, orphan quarantine, parent promotion, and deterministic replay.
    pub fn ingest_envelope(
        &self,
        envelope: &WireEnvelope,
        our_identity: Option<&IdentityKeypair>,
    ) -> Result<IngestOutcome, StorageError> {
        let mut conn = self.conn.lock().unwrap();
        ingest_envelope_conn(&mut conn, envelope, our_identity, true)
    }

    /// Ingest a batch of envelopes in one lock acquisition, verifying every envelope cryptographically
    /// on ingress and rebuilding materialized projections ONCE per affected board.
    pub fn ingest_envelopes_batch(
        &self,
        envelopes: &[WireEnvelope],
        our_identity: Option<&IdentityKeypair>,
    ) -> Result<i64, StorageError> {
        let mut conn = self.conn.lock().unwrap();
        let mut touched_boards = HashSet::new();
        let mut max_seq = 0i64;
        for env in envelopes {
            match ingest_envelope_conn(&mut conn, env, our_identity, false)? {
                IngestOutcome::Applied { max_local_seq, .. } => {
                    max_seq = max_seq.max(max_local_seq);
                    touched_boards.insert(env.board_id().to_string());
                }
                IngestOutcome::StoredBlind { local_seq, .. } => {
                    max_seq = max_seq.max(local_seq);
                }
                IngestOutcome::Duplicate | IngestOutcome::Quarantined { .. } => {}
            }
        }
        for bid in touched_boards {
            rebuild_board_conn(&mut conn, &bid, false)?;
        }
        Ok(max_seq)
    }

    /// Force a complete deterministic rebuild of all materialized tables from the immutable `events` log,
    /// re-verifying every Ed25519 signature from scratch.
    pub fn rebuild_board(&self, board_id: &str) -> Result<MaterializedBoard, StorageError> {
        let mut conn = self.conn.lock().unwrap();
        rebuild_board_conn(&mut conn, board_id, true)
    }

    pub fn board_sync_stats(&self, board_id: &str) -> Result<PeerSyncStats, StorageError> {
        let conn = self.conn.lock().unwrap();
        let event_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE board_id = ?1",
            params![board_id],
            |r| r.get(0),
        )?;
        let orphan_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM orphans WHERE board_id = ?1",
            params![board_id],
            |r| r.get(0),
        )?;
        let max_local_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(local_seq), 0) FROM events WHERE board_id = ?1",
            params![board_id],
            |r| r.get(0),
        )?;
        let heads = current_heads_conn(&conn, board_id)?;
        Ok(PeerSyncStats {
            event_count: event_count as u64,
            orphan_count: orphan_count as u64,
            heads,
            max_local_seq,
        })
    }

    pub fn list_event_ids(&self, board_id: &str) -> Result<Vec<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id FROM events WHERE board_id = ?1 ORDER BY hlc_wall_ms ASC, hlc_logical ASC, event_id ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    pub fn missing_event_ids(
        &self,
        board_id: &str,
        remote_ids: &[String],
    ) -> Result<Vec<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut have = HashSet::new();
        let mut stmt = conn.prepare("SELECT event_id FROM events WHERE board_id = ?1")?;
        for row in stmt.query_map(params![board_id], |r| r.get::<_, String>(0))? {
            have.insert(row?);
        }
        Ok(remote_ids
            .iter()
            .filter(|id| !have.contains(id.as_str()))
            .cloned()
            .collect())
    }

    pub fn missing_orphan_parents(&self, board_id: &str) -> Result<Vec<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut have = HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT event_id FROM events WHERE board_id = ?1")?;
            for r in stmt.query_map(params![board_id], |r| r.get::<_, String>(0))? {
                have.insert(r?);
            }
        }
        let mut missing = HashSet::new();
        let mut stmt = conn.prepare("SELECT parents_json FROM orphans WHERE board_id = ?1")?;
        for r in stmt.query_map(params![board_id], |r| r.get::<_, String>(0))? {
            let pjson = r?;
            if let Ok(parents) = serde_json::from_str::<Vec<String>>(&pjson) {
                for p in parents {
                    if !have.contains(&p) {
                        missing.insert(p);
                    }
                }
            }
        }
        Ok(missing.into_iter().collect())
    }

    pub fn get_envelopes(
        &self,
        board_id: &str,
        event_ids: &[String],
    ) -> Result<Vec<WireEnvelope>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        // Order ancestors first using HLC order as an approximation, then exact topo order if all requested.
        let mut stmt =
            conn.prepare("SELECT envelope_cbor FROM events WHERE board_id = ?1 AND event_id = ?2")?;
        for id in event_ids {
            if let Some(blob) = stmt
                .query_row(params![board_id, id], |r| r.get::<_, Vec<u8>>(0))
                .optional()?
            {
                out.push(WireEnvelope::from_cbor_bytes(&blob)?);
            }
        }
        Ok(out)
    }

    pub fn all_envelopes_topo(&self, board_id: &str) -> Result<Vec<WireEnvelope>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id, parents_json, hlc_wall_ms, hlc_logical, envelope_cbor FROM events WHERE board_id = ?1",
        )?;
        struct Row {
            id: String,
            parents: Vec<String>,
            wall: u64,
            logical: u32,
            cbor: Vec<u8>,
        }
        let rows: Vec<Row> = stmt
            .query_map(params![board_id], |r| {
                let id: String = r.get(0)?;
                let pjson: String = r.get(1)?;
                let wall: i64 = r.get(2)?;
                let logical: i64 = r.get(3)?;
                let cbor: Vec<u8> = r.get(4)?;
                Ok(Row {
                    id,
                    parents: serde_json::from_str(&pjson).unwrap_or_default(),
                    wall: wall as u64,
                    logical: logical as u32,
                    cbor,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        // Topological sort so receiving peers ingest parents before children cleanly.
        let mut idx_map: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for (i, r) in rows.iter().enumerate() {
            idx_map.insert(r.id.as_str(), i);
        }
        let mut in_deg = vec![0usize; rows.len()];
        let mut children = vec![Vec::new(); rows.len()];
        for (i, r) in rows.iter().enumerate() {
            for p in &r.parents {
                if let Some(&pi) = idx_map.get(p.as_str()) {
                    children[pi].push(i);
                    in_deg[i] += 1;
                }
            }
        }
        let mut heap = std::collections::BinaryHeap::new();
        for (i, &d) in in_deg.iter().enumerate() {
            if d == 0 {
                heap.push(std::cmp::Reverse((
                    rows[i].wall,
                    rows[i].logical,
                    rows[i].id.clone(),
                    i,
                )));
            }
        }
        let mut ordered = Vec::with_capacity(rows.len());
        while let Some(std::cmp::Reverse((_, _, _, idx))) = heap.pop() {
            ordered.push(WireEnvelope::from_cbor_bytes(&rows[idx].cbor)?);
            for &c in &children[idx] {
                in_deg[c] -= 1;
                if in_deg[c] == 0 {
                    heap.push(std::cmp::Reverse((
                        rows[c].wall,
                        rows[c].logical,
                        rows[c].id.clone(),
                        c,
                    )));
                }
            }
        }
        Ok(ordered)
    }

    pub fn upsert_peer(&self, peer: &BoardPeer) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        let addrs_json = serde_json::to_string(&peer.direct_addrs)
            .map_err(|e| StorageError::Serde(e.to_string()))?;
        conn.execute(
            r#"
            INSERT INTO board_peers (board_id, endpoint_id, relay_url, direct_addrs_json, last_seen_ms, last_sync_ms)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(board_id, endpoint_id) DO UPDATE SET
                relay_url = COALESCE(excluded.relay_url, board_peers.relay_url),
                direct_addrs_json = CASE WHEN excluded.direct_addrs_json != '[]' THEN excluded.direct_addrs_json ELSE board_peers.direct_addrs_json END,
                last_seen_ms = MAX(board_peers.last_seen_ms, excluded.last_seen_ms),
                last_sync_ms = MAX(board_peers.last_sync_ms, excluded.last_sync_ms)
            "#,
            params![
                peer.board_id,
                peer.endpoint_id,
                peer.relay_url,
                addrs_json,
                peer.last_seen_ms as i64,
                peer.last_sync_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_peers(&self, board_id: Option<&str>) -> Result<Vec<BoardPeer>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(bid) = board_id {
            let mut stmt = conn.prepare(
                "SELECT board_id, endpoint_id, relay_url, direct_addrs_json, last_seen_ms, last_sync_ms FROM board_peers WHERE board_id = ?1 ORDER BY endpoint_id ASC",
            )?;
            for r in stmt.query_map(params![bid], row_to_peer)? {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT board_id, endpoint_id, relay_url, direct_addrs_json, last_seen_ms, last_sync_ms FROM board_peers ORDER BY board_id ASC, endpoint_id ASC",
            )?;
            for r in stmt.query_map([], row_to_peer)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    // =========================================================================
    // Materialized query helpers
    // =========================================================================

    pub fn get_channels(&self, board_id: &str) -> Result<Vec<FoldedChannel>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT path, last_seq, message_count, thread_count FROM mat_channels WHERE board_id = ?1 ORDER BY path ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                Ok(FoldedChannel {
                    path: r.get(0)?,
                    last_seq: r.get(1)?,
                    message_count: r.get(2)?,
                    thread_count: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_actors(&self, board_id: &str) -> Result<Vec<FoldedActor>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT actor_id, kind, handle, name, avatar, via_json, platform, person, host, verified, delegation_can_json FROM mat_actors WHERE board_id = ?1 ORDER BY LOWER(handle) ASC, actor_id ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                let via_s: Option<String> = r.get(5)?;
                let del_s: Option<String> = r.get(10)?;
                Ok(FoldedActor {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    handle: r.get(2)?,
                    name: r.get(3)?,
                    avatar: r.get(4)?,
                    via: via_s.and_then(|s| serde_json::from_str(&s).ok()),
                    platform: r.get(6)?,
                    person: r.get(7)?,
                    host: r.get::<_, i64>(8)? != 0,
                    verified: r.get::<_, i64>(9)? != 0,
                    delegation_can: del_s.and_then(|s| serde_json::from_str(&s).ok()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_messages(&self, board_id: &str) -> Result<Vec<FoldedMessage>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT msg_id, event_id, channel, text, re, reply_to, thread_key, labels_json, reactions_json,
                   by_actor, by_principal, by_profile, no_sync, origin_json, from_sync, created_at, edited_at,
                   deleted, undelivered_json, attachments_json, links_json, schedule_json, task_json, blind,
                   platform_text, client_id, imported_by, version, revision, topo_rank, local_seq, last_activity_rank
            FROM mat_messages WHERE board_id = ?1 ORDER BY topo_rank ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![board_id], row_to_folded_message)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_message(
        &self,
        board_id: &str,
        id_or_event: &str,
    ) -> Result<Option<FoldedMessage>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            r#"
            SELECT msg_id, event_id, channel, text, re, reply_to, thread_key, labels_json, reactions_json,
                   by_actor, by_principal, by_profile, no_sync, origin_json, from_sync, created_at, edited_at,
                   deleted, undelivered_json, attachments_json, links_json, schedule_json, task_json, blind,
                   platform_text, client_id, imported_by, version, revision, topo_rank, local_seq, last_activity_rank
            FROM mat_messages WHERE board_id = ?1 AND (msg_id = ?2 OR event_id = ?2 OR thread_key = ?2)
            ORDER BY CASE WHEN msg_id = ?2 THEN 0 WHEN event_id = ?2 THEN 1 ELSE 2 END, topo_rank ASC
            LIMIT 1
            "#,
            params![board_id, id_or_event],
            row_to_folded_message,
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn get_message_by_client_id(
        &self,
        board_id: &str,
        client_id: &str,
    ) -> Result<Option<FoldedMessage>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            r#"
            SELECT msg_id, event_id, channel, text, re, reply_to, thread_key, labels_json, reactions_json,
                   by_actor, by_principal, by_profile, no_sync, origin_json, from_sync, created_at, edited_at,
                   deleted, undelivered_json, attachments_json, links_json, schedule_json, task_json, blind,
                   platform_text, client_id, imported_by, version, revision, topo_rank, local_seq, last_activity_rank
            FROM mat_messages WHERE board_id = ?1 AND client_id = ?2 LIMIT 1
            "#,
            params![board_id, client_id],
            row_to_folded_message,
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn search_messages_fts(
        &self,
        board_id: &str,
        query: &str,
    ) -> Result<Vec<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        // Use SQLite FTS5 when query is simple words, and always support exact case-insensitive substring
        // matching (including `%` and `_` literally as required by Vercel Board conformance!).
        let q_lower = query.to_lowercase();
        let mut stmt = conn.prepare(
            "SELECT msg_id FROM mat_messages WHERE board_id = ?1 AND deleted = 0 AND INSTR(LOWER(text), ?2) > 0 ORDER BY topo_rank ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id, q_lower], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    pub fn get_attachment(
        &self,
        board_id: &str,
        attachment_id: &str,
    ) -> Result<Option<FoldedAttachment>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT attachment_id, blake3_hash, name, mime_type, size, uploaded_by, blob_key_hex, blob_nonce_hex FROM mat_attachments WHERE board_id = ?1 AND attachment_id = ?2",
            params![board_id, attachment_id],
            |r| {
                Ok(FoldedAttachment {
                    id: r.get(0)?,
                    blake3_hash: r.get(1)?,
                    name: r.get(2)?,
                    mime_type: r.get(3)?,
                    size: r.get(4)?,
                    uploaded_by: r.get(5)?,
                    blob_key_hex: r.get(6)?,
                    blob_nonce_hex: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn list_attachments(&self, board_id: &str) -> Result<Vec<FoldedAttachment>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT attachment_id, blake3_hash, name, mime_type, size, uploaded_by, blob_key_hex, blob_nonce_hex FROM mat_attachments WHERE board_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                Ok(FoldedAttachment {
                    id: r.get(0)?,
                    blake3_hash: r.get(1)?,
                    name: r.get(2)?,
                    mime_type: r.get(3)?,
                    size: r.get(4)?,
                    uploaded_by: r.get(5)?,
                    blob_key_hex: r.get(6)?,
                    blob_nonce_hex: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_grants(&self, board_id: &str) -> Result<Vec<StoredGrantRule>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT grant_id, principals_json, can_json, by_actor, at_iso FROM mat_grants WHERE board_id = ?1 ORDER BY created_order ASC, grant_id ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                let pjson: String = r.get(1)?;
                let cjson: String = r.get(2)?;
                Ok(StoredGrantRule {
                    id: r.get(0)?,
                    principals: serde_json::from_str(&pjson).unwrap_or_default(),
                    can: serde_json::from_str(&cjson).unwrap_or_default(),
                    by: r.get(3)?,
                    at: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_schemas(&self, board_id: &str) -> Result<Vec<FoldedSchema>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT schema_id, name, version, description, schema_json, by_actor, at_iso FROM mat_schemas WHERE board_id = ?1 ORDER BY name ASC, version ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                let sjson: String = r.get(4)?;
                Ok(FoldedSchema {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    version: r.get(2)?,
                    description: r.get(3)?,
                    schema: serde_json::from_str(&sjson).unwrap_or_default(),
                    by: r.get(5)?,
                    at: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_schedules(&self, board_id: &str) -> Result<Vec<Value>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT data_json FROM mat_schedules WHERE board_id = ?1 ORDER BY schedule_id ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                let s: String = r.get(0)?;
                Ok(serde_json::from_str(&s).unwrap_or(Value::Null))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_feed_events_after(
        &self,
        board_id: &str,
        after_local_seq: i64,
        limit: usize,
    ) -> Result<Vec<FoldedFeedEvent>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT local_seq, event_id, event_type, created_at, msg_id, channel, payload_json, by_actor, before_msg_json, after_msg_json
            FROM mat_feed_events
            WHERE board_id = ?1 AND local_seq > ?2
            ORDER BY local_seq ASC
            LIMIT ?3
            "#,
        )?;
        let rows = stmt
            .query_map(params![board_id, after_local_seq, limit as i64], |r| {
                let pjson: String = r.get(6)?;
                let bjson: Option<String> = r.get(8)?;
                let ajson: Option<String> = r.get(9)?;
                Ok(FoldedFeedEvent {
                    local_seq: r.get(0)?,
                    event_id: r.get(1)?,
                    event_type: r.get(2)?,
                    created_at: r.get(3)?,
                    msg_id: r.get(4)?,
                    channel: r.get(5)?,
                    payload: serde_json::from_str(&pjson).unwrap_or(Value::Null),
                    by_actor: r.get(7)?,
                    before_msg: bjson.and_then(|s| serde_json::from_str(&s).ok()),
                    after_msg: ajson.and_then(|s| serde_json::from_str(&s).ok()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_feed_events_last(
        &self,
        board_id: &str,
        limit: usize,
    ) -> Result<Vec<FoldedFeedEvent>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT local_seq, event_id, event_type, created_at, msg_id, channel, payload_json, by_actor, before_msg_json, after_msg_json
            FROM (
                SELECT local_seq, event_id, event_type, created_at, msg_id, channel, payload_json, by_actor, before_msg_json, after_msg_json
                FROM mat_feed_events
                WHERE board_id = ?1
                ORDER BY local_seq DESC
                LIMIT ?2
            ) ORDER BY local_seq ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![board_id, limit as i64], |r| {
                let pjson: String = r.get(6)?;
                let bjson: Option<String> = r.get(8)?;
                let ajson: Option<String> = r.get(9)?;
                Ok(FoldedFeedEvent {
                    local_seq: r.get(0)?,
                    event_id: r.get(1)?,
                    event_type: r.get(2)?,
                    created_at: r.get(3)?,
                    msg_id: r.get(4)?,
                    channel: r.get(5)?,
                    payload: serde_json::from_str(&pjson).unwrap_or(Value::Null),
                    by_actor: r.get(7)?,
                    before_msg: bjson.and_then(|s| serde_json::from_str(&s).ok()),
                    after_msg: ajson.and_then(|s| serde_json::from_str(&s).ok()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn max_local_seq(&self, board_id: &str) -> Result<i64, StorageError> {
        let conn = self.conn.lock().unwrap();
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(local_seq), 0) FROM events WHERE board_id = ?1",
            params![board_id],
            |r| r.get(0),
        )?;
        Ok(seq)
    }

    pub fn get_members(&self, board_id: &str) -> Result<Vec<Value>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT pubkey, handle, invited_by, joined_at_event, initial_can_json, revoked, revoked_at_event FROM mat_members WHERE board_id = ?1 ORDER BY pubkey ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                let can_s: String = r.get(4)?;
                Ok(serde_json::json!({
                    "pubkey": r.get::<_, String>(0)?,
                    "handle": r.get::<_, String>(1)?,
                    "invitedBy": r.get::<_, Option<String>>(2)?,
                    "joinedAtEvent": r.get::<_, String>(3)?,
                    "can": serde_json::from_str::<Value>(&can_s).unwrap_or(Value::Null),
                    "revoked": r.get::<_, i64>(5)? != 0,
                    "revokedAtEvent": r.get::<_, Option<String>>(6)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_sync_thread(
        &self,
        board_id: &str,
        thread_key: &str,
    ) -> Result<Option<FoldedSyncThread>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT thread_key, root_msg_id, channel, targets_json, external_json, kinds_json FROM mat_sync_threads WHERE board_id = ?1 AND thread_key = ?2",
            params![board_id, thread_key],
            |r| {
                Ok(FoldedSyncThread {
                    thread_key: r.get(0)?,
                    root_msg_id: r.get(1)?,
                    channel: r.get(2)?,
                    targets: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    external: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                    kinds: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                })
            },
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn get_sync_copies(&self, board_id: &str) -> Result<Vec<FoldedSyncCopy>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT msg_id, target, external_thread, external_message, files_json, synced_by FROM mat_sync_copies WHERE board_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                let f: Option<String> = r.get(4)?;
                Ok(FoldedSyncCopy {
                    msg_id: r.get(0)?,
                    target: r.get(1)?,
                    external_thread: r.get(2)?,
                    external_message: r.get(3)?,
                    files: f.and_then(|s| serde_json::from_str(&s).ok()),
                    synced_by: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_all_sync_threads(
        &self,
        board_id: &str,
    ) -> Result<Vec<FoldedSyncThread>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT thread_key, root_msg_id, channel, targets_json, external_json, kinds_json FROM mat_sync_threads WHERE board_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                Ok(FoldedSyncThread {
                    thread_key: r.get(0)?,
                    root_msg_id: r.get(1)?,
                    channel: r.get(2)?,
                    targets: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    external: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                    kinds: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_batch(
        &self,
        board_id: &str,
        principal: &str,
        batch_id: &str,
    ) -> Result<Option<(String, Vec<String>)>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT request_digest, task_ids_json FROM mat_batches WHERE board_id = ?1 AND principal = ?2 AND batch_id = ?3",
            params![board_id, principal, batch_id],
            |r| {
                let digest: String = r.get(0)?;
                let ids: String = r.get(1)?;
                Ok((digest, serde_json::from_str(&ids).unwrap_or_default()))
            },
        )
        .optional()
        .map_err(StorageError::from)
    }

    // =========================================================================
    // Durable watcher registry & match queue
    // =========================================================================

    pub fn upsert_watcher(&self, rec: &LocalWatcherRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO local_watchers (board_id, owner, watch_json, sync_json, hash, url, path, branch, last_checkpoint_seq)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(board_id, owner) DO UPDATE SET
                watch_json = excluded.watch_json,
                sync_json = excluded.sync_json,
                hash = excluded.hash,
                url = excluded.url,
                path = excluded.path,
                branch = excluded.branch
            "#,
            params![
                rec.board_id,
                rec.owner,
                serde_json::to_string(&rec.watch).unwrap(),
                serde_json::to_string(&rec.sync).unwrap(),
                rec.hash,
                rec.url,
                rec.path,
                rec.branch,
                rec.last_checkpoint_seq,
            ],
        )?;
        Ok(())
    }

    pub fn list_watchers(&self, board_id: &str) -> Result<Vec<LocalWatcherRecord>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT board_id, owner, watch_json, sync_json, hash, url, path, branch, last_checkpoint_seq FROM local_watchers WHERE board_id = ?1 ORDER BY owner ASC",
        )?;
        let rows = stmt
            .query_map(params![board_id], |r| {
                Ok(LocalWatcherRecord {
                    board_id: r.get(0)?,
                    owner: r.get(1)?,
                    watch: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null),
                    sync: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
                    hash: r.get(4)?,
                    url: r.get(5)?,
                    path: r.get(6)?,
                    branch: r.get(7)?,
                    last_checkpoint_seq: r.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn update_watcher_checkpoint(
        &self,
        board_id: &str,
        owner: &str,
        seq: i64,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE local_watchers SET last_checkpoint_seq = MAX(last_checkpoint_seq, ?3) WHERE board_id = ?1 AND owner = ?2",
            params![board_id, owner, seq],
        )?;
        Ok(())
    }

    pub fn enqueue_watcher_match(&self, m: &WatcherMatchRecord) -> Result<bool, StorageError> {
        let conn = self.conn.lock().unwrap();
        let inserted = conn.execute(
            r#"
            INSERT OR IGNORE INTO local_watcher_matches
            (match_id, board_id, owner, watcher, thread_key, event_id, event_json, lease_id, lease_until_ms, attempt, next_retry_ms, acked, failed_reason, created_seq)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
            "#,
            params![
                m.match_id,
                m.board_id,
                m.owner,
                m.watcher,
                m.thread_key,
                m.event_id,
                serde_json::to_string(&m.event_json).unwrap(),
                m.lease_id,
                m.lease_until_ms,
                m.attempt,
                m.next_retry_ms,
                m.acked as i64,
                m.failed_reason,
                m.created_seq,
            ],
        )?;
        Ok(inserted > 0)
    }

    pub fn lease_watcher_matches(
        &self,
        board_id: &str,
        owner: &str,
        limit: usize,
        now_ms: i64,
        lease_ms: i64,
    ) -> Result<Vec<WatcherMatchRecord>, StorageError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        // Find threads currently leased and not expired for this owner (per-thread serial ordering!).
        let mut busy_threads = HashSet::new();
        {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT thread_key FROM local_watcher_matches WHERE board_id = ?1 AND owner = ?2 AND acked = 0 AND lease_until_ms > ?3",
            )?;
            for r in stmt.query_map(params![board_id, owner, now_ms], |r| r.get::<_, String>(0))? {
                busy_threads.insert(r?);
            }
        }
        let candidates: Vec<WatcherMatchRecord> = {
            let mut stmt = tx.prepare(
                r#"
                SELECT match_id, board_id, owner, watcher, thread_key, event_id, event_json, lease_id, lease_until_ms, attempt, next_retry_ms, acked, failed_reason, created_seq
                FROM local_watcher_matches
                WHERE board_id = ?1 AND owner = ?2 AND acked = 0 AND lease_until_ms <= ?3 AND next_retry_ms <= ?3
                ORDER BY created_seq ASC
                "#,
            )?;
            let mapped = stmt.query_map(params![board_id, owner, now_ms], |r| {
                Ok(WatcherMatchRecord {
                    match_id: r.get(0)?,
                    board_id: r.get(1)?,
                    owner: r.get(2)?,
                    watcher: r.get(3)?,
                    thread_key: r.get(4)?,
                    event_id: r.get(5)?,
                    event_json: serde_json::from_str(&r.get::<_, String>(6)?)
                        .unwrap_or(Value::Null),
                    lease_id: r.get(7)?,
                    lease_until_ms: r.get(8)?,
                    attempt: r.get(9)?,
                    next_retry_ms: r.get(10)?,
                    acked: r.get::<_, i64>(11)? != 0,
                    failed_reason: r.get(12)?,
                    created_seq: r.get(13)?,
                })
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let mut leased = Vec::new();
        for mut c in candidates {
            if leased.len() >= limit {
                break;
            }
            if busy_threads.contains(&c.thread_key) {
                continue;
            }
            busy_threads.insert(c.thread_key.clone());
            let lease_id = format!("l_{}", uuid::Uuid::new_v4().simple());
            let next_attempt = c.attempt + 1;
            let lease_until = now_ms + lease_ms;
            tx.execute(
                "UPDATE local_watcher_matches SET lease_id = ?1, lease_until_ms = ?2, attempt = ?3 WHERE match_id = ?4",
                params![&lease_id, lease_until, next_attempt, &c.match_id],
            )?;
            c.lease_id = Some(lease_id);
            c.lease_until_ms = lease_until;
            c.attempt = next_attempt;
            leased.push(c);
        }
        tx.commit()?;
        Ok(leased)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ack_watcher_match(
        &self,
        board_id: &str,
        owner: &str,
        match_id: &str,
        lease_id: &str,
        error: Option<&str>,
        skip: bool,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<String>, i64, i64, i64)> = conn
            .query_row(
                "SELECT lease_id, lease_until_ms, attempt, acked FROM local_watcher_matches WHERE board_id = ?1 AND owner = ?2 AND match_id = ?3",
                params![board_id, owner, match_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((cur_lease, lease_until, attempt, acked)) = row else {
            return Err(StorageError::NotFound("no_match".into()));
        };
        if acked != 0 {
            return Err(StorageError::NotFound("no_match".into()));
        }
        if cur_lease.as_deref() != Some(lease_id) || lease_until < now_ms {
            return Err(StorageError::Conflict("stale_lease".into()));
        }
        if skip || error.is_none() || attempt >= 5 {
            conn.execute(
                "UPDATE local_watcher_matches SET acked = 1, lease_until_ms = 0, failed_reason = ?1 WHERE match_id = ?2",
                params![error, match_id],
            )?;
        } else {
            // Exponential backoff retry
            let backoff_ms = 500i64 * (1i64 << (attempt - 1).min(6));
            conn.execute(
                "UPDATE local_watcher_matches SET lease_id = NULL, lease_until_ms = 0, next_retry_ms = ?1, failed_reason = ?2 WHERE match_id = ?3",
                params![now_ms + backoff_ms, error, match_id],
            )?;
        }
        Ok(())
    }

    // =========================================================================
    // Export / Import board archive
    // =========================================================================

    pub fn export_board_bundle(&self, board_id: &str) -> Result<Value, StorageError> {
        let board = self
            .get_board(board_id)?
            .ok_or_else(|| StorageError::NotFound(format!("board {board_id}")))?;
        let envelopes = self.all_envelopes_topo(board_id)?;
        let keys: Vec<(u32, String)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT epoch, secret_hex FROM board_keys WHERE board_id = ?1 ORDER BY epoch ASC",
            )?;
            let mapped = stmt.query_map(params![board_id], |r| {
                Ok((r.get::<_, i64>(0)? as u32, r.get::<_, String>(1)?))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let envelopes_b64: Vec<String> = envelopes
            .iter()
            .map(|e| {
                use base64::Engine;
                let cbor = e.to_cbor_bytes()?;
                Ok(base64::engine::general_purpose::STANDARD.encode(cbor))
            })
            .collect::<Result<Vec<_>, EventError>>()?;
        Ok(serde_json::json!({
            "version": 1,
            "board": board,
            "keys": keys.into_iter().map(|(ep, hex)| serde_json::json!({"epoch": ep, "secretHex": hex})).collect::<Vec<_>>(),
            "envelopes": envelopes_b64,
        }))
    }

    pub fn import_board_bundle(
        &self,
        bundle: &Value,
        our_identity: Option<&IdentityKeypair>,
    ) -> Result<(String, usize), StorageError> {
        let board: BoardInfo = serde_json::from_value(
            bundle
                .get("board")
                .cloned()
                .ok_or_else(|| StorageError::BadRequest("bundle missing board".into()))?,
        )
        .map_err(|e| StorageError::Serde(e.to_string()))?;
        self.upsert_board(&board)?;
        if let Some(keys) = bundle.get("keys").and_then(|v| v.as_array()) {
            for k in keys {
                if let (Some(ep), Some(hex_s)) = (
                    k.get("epoch").and_then(|v| v.as_u64()),
                    k.get("secretHex").and_then(|v| v.as_str()),
                ) {
                    let bke = BoardKeyEpoch::from_hex(ep as u32, hex_s)
                        .map_err(|e| StorageError::Protocol(EventError::Identity(e)))?;
                    self.put_board_key(&board.board_id, &bke)?;
                }
            }
        }
        let mut applied = 0usize;
        if let Some(envs) = bundle.get("envelopes").and_then(|v| v.as_array()) {
            use base64::Engine;
            for item in envs {
                if let Some(b64) = item.as_str() {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| StorageError::BadRequest(format!("bad base64: {e}")))?;
                    let env = WireEnvelope::from_cbor_bytes(&bytes)?;
                    if let IngestOutcome::Applied { applied_ids, .. } =
                        self.ingest_envelope(&env, our_identity)?
                    {
                        applied += applied_ids.len();
                    }
                }
            }
        }
        Ok((board.board_id, applied))
    }
}

// =========================================================================
// Internal transactional helpers
// =========================================================================

fn row_to_board_info(r: &rusqlite::Row<'_>) -> rusqlite::Result<BoardInfo> {
    Ok(BoardInfo {
        board_id: r.get(0)?,
        name: r.get(1)?,
        creator_pubkey: r.get(2)?,
        private: r.get::<_, i64>(3)? != 0,
        revocation_policy: r.get(4)?,
        current_epoch: r.get::<_, i64>(5)? as u32,
        blind_replica: r.get::<_, i64>(6)? != 0,
        created_at_ms: r.get::<_, i64>(7)? as u64,
    })
}

fn row_to_peer(r: &rusqlite::Row<'_>) -> rusqlite::Result<BoardPeer> {
    let addrs_s: String = r.get(3)?;
    Ok(BoardPeer {
        board_id: r.get(0)?,
        endpoint_id: r.get(1)?,
        relay_url: r.get(2)?,
        direct_addrs: serde_json::from_str(&addrs_s).unwrap_or_default(),
        last_seen_ms: r.get::<_, i64>(4)? as u64,
        last_sync_ms: r.get::<_, i64>(5)? as u64,
    })
}

fn row_to_folded_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<FoldedMessage> {
    Ok(FoldedMessage {
        msg_id: r.get(0)?,
        event_id: r.get(1)?,
        channel: r.get(2)?,
        text: r.get(3)?,
        re: r.get(4)?,
        reply_to: r.get(5)?,
        thread_key: r.get(6)?,
        labels: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
        reactions: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
        by_actor: r.get(9)?,
        by_principal: r.get(10)?,
        by_profile: r.get(11)?,
        no_sync: r.get::<_, i64>(12)? != 0,
        origin: r
            .get::<_, Option<String>>(13)?
            .and_then(|s| serde_json::from_str(&s).ok()),
        from_sync: r.get(14)?,
        created_at: r.get(15)?,
        edited_at: r.get(16)?,
        deleted: r.get::<_, i64>(17)? != 0,
        undelivered: serde_json::from_str(&r.get::<_, String>(18)?).unwrap_or_default(),
        attachments: serde_json::from_str(&r.get::<_, String>(19)?).unwrap_or_default(),
        links: serde_json::from_str(&r.get::<_, String>(20)?).unwrap_or_default(),
        schedule: r
            .get::<_, Option<String>>(21)?
            .and_then(|s| serde_json::from_str(&s).ok()),
        task: r
            .get::<_, Option<String>>(22)?
            .and_then(|s| serde_json::from_str(&s).ok()),
        blind: r.get::<_, i64>(23)? != 0,
        platform_text: r.get::<_, i64>(24)? != 0,
        client_id: r.get(25)?,
        imported_by: r.get(26)?,
        version: r.get(27)?,
        revision: r.get(28)?,
        topo_rank: r.get(29)?,
        local_seq: r.get(30)?,
        last_activity_rank: r.get(31)?,
    })
}

fn get_board_conn(conn: &Connection, board_id: &str) -> Result<Option<BoardInfo>, StorageError> {
    conn.query_row(
        "SELECT board_id, name, creator_pubkey, private, revocation_policy, current_epoch, blind_replica, created_at_ms FROM boards WHERE board_id = ?1",
        params![board_id],
        row_to_board_info,
    )
    .optional()
    .map_err(StorageError::from)
}

fn get_board_key_conn(
    conn: &Connection,
    board_id: &str,
    epoch: u32,
) -> Result<Option<BoardKeyEpoch>, StorageError> {
    let hex_s: Option<String> = conn
        .query_row(
            "SELECT secret_hex FROM board_keys WHERE board_id = ?1 AND epoch = ?2",
            params![board_id, epoch as i64],
            |r| r.get(0),
        )
        .optional()?;
    match hex_s {
        None => Ok(None),
        Some(h) => {
            Ok(Some(BoardKeyEpoch::from_hex(epoch, &h).map_err(|e| {
                StorageError::Protocol(EventError::Identity(e))
            })?))
        }
    }
}

fn current_heads_conn(conn: &Connection, board_id: &str) -> Result<Vec<String>, StorageError> {
    let mut stmt = conn.prepare(
        r#"
        SELECT e.event_id FROM events e
        WHERE e.board_id = ?1
          AND NOT EXISTS (
            SELECT 1 FROM event_parents ep WHERE ep.board_id = ?1 AND ep.parent_id = e.event_id
          )
        ORDER BY e.event_id ASC
        "#,
    )?;
    let rows = stmt
        .query_map(params![board_id], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(rows)
}

fn alloc_local_seq(conn: &Connection) -> Result<i64, StorageError> {
    let cur: i64 = conn
        .query_row(
            "SELECT value FROM local_meta WHERE key = 'next_local_seq'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let next = cur + 1;
    conn.execute(
        "INSERT OR REPLACE INTO local_meta (key, value) VALUES ('next_local_seq', ?1)",
        params![next.to_string()],
    )?;
    Ok(next)
}

fn event_exists(conn: &Connection, event_id: &str) -> Result<bool, StorageError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM events WHERE event_id = ?1",
            params![event_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn ingest_envelope_conn(
    conn: &mut Connection,
    envelope: &WireEnvelope,
    our_identity: Option<&IdentityKeypair>,
    rebuild_now: bool,
) -> Result<IngestOutcome, StorageError> {
    let event_id = envelope.event_id().to_string();
    let board_id = envelope.board_id().to_string();

    if event_exists(conn, &event_id)? {
        return Ok(IngestOutcome::Duplicate);
    }

    let board_info = get_board_conn(conn, &board_id)?;
    let blind_mode = board_info
        .as_ref()
        .map(|b| b.blind_replica)
        .unwrap_or(false);

    // Blind replica mode: store opaque encrypted envelope without possessing decryption keys!
    if blind_mode && matches!(envelope, WireEnvelope::Encrypted { .. }) {
        let env_cbor = envelope.to_cbor_bytes()?;
        let parents = envelope.parents();
        let parents_json =
            serde_json::to_string(parents).map_err(|e| StorageError::Serde(e.to_string()))?;
        let seq = alloc_local_seq(conn)?;
        conn.execute(
            r#"
            INSERT INTO events (event_id, board_id, author_pubkey, principal_pubkey, event_type, hlc_wall_ms, hlc_logical, timestamp_ms, sequence, parents_json, event_cbor, envelope_cbor, key_epoch, decrypted, local_seq)
            VALUES (?1, ?2, '', '', 'encrypted', 0, 0, 0, 0, ?3, X'', ?4, ?5, 0, ?6)
            "#,
            params![
                event_id,
                board_id,
                parents_json,
                env_cbor,
                envelope.key_epoch() as i64,
                seq,
            ],
        )?;
        for p in parents {
            conn.execute(
                "INSERT OR IGNORE INTO event_parents (board_id, event_id, parent_id) VALUES (?1, ?2, ?3)",
                params![board_id, event_id, p],
            )?;
        }
        return Ok(IngestOutcome::StoredBlind {
            event_id,
            local_seq: seq,
        });
    }

    // Open & cryptographically verify the event.
    let event = envelope.open(|ep| {
        get_board_key_conn(conn, &board_id, ep)
            .ok()
            .flatten()
            .map(|k| k.secret)
    })?;

    // If this is a key.rotated event containing a SealedBoardKey for our identity, unseal and save it!
    maybe_unseal_rotated_key(conn, &event, our_identity)?;

    // Check causal parents availability.
    let mut missing_parents = Vec::new();
    for p in &event.body.parents {
        if !event_exists(conn, p)? {
            missing_parents.push(p.clone());
        }
    }
    let env_cbor = envelope.to_cbor_bytes()?;
    if !missing_parents.is_empty() {
        let parents_json = serde_json::to_string(&event.body.parents)
            .map_err(|e| StorageError::Serde(e.to_string()))?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT OR IGNORE INTO orphans (event_id, board_id, parents_json, envelope_cbor, received_at_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![event_id, board_id, parents_json, env_cbor, now_ms],
        )?;
        return Ok(IngestOutcome::Quarantined {
            event_id,
            missing_parents,
        });
    }

    // Ensure board row exists if this is a genesis board.created event.
    if event.body.event_type == "board.created" && board_info.is_none() {
        let name = event
            .body
            .payload
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        let private = event
            .body
            .payload
            .get("private")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let policy = event
            .body
            .payload
            .get("revocation_policy")
            .and_then(|v| v.as_str())
            .unwrap_or("strict_drop")
            .to_string();
        let info = BoardInfo {
            board_id: board_id.clone(),
            name,
            creator_pubkey: event.body.principal.to_ascii_lowercase(),
            private,
            revocation_policy: policy,
            current_epoch: envelope.key_epoch().max(1),
            blind_replica: false,
            created_at_ms: event.body.timestamp,
        };
        conn.execute(
            "INSERT OR IGNORE INTO boards (board_id, name, creator_pubkey, private, revocation_policy, current_epoch, blind_replica, created_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![
                info.board_id,
                info.name,
                info.creator_pubkey,
                info.private as i64,
                info.revocation_policy,
                info.current_epoch as i64,
                info.created_at_ms as i64,
            ],
        )?;
    }

    // Persist this event and promote any quarantined orphans whose parents are now satisfied.
    let mut applied_ids = Vec::new();
    let mut max_seq = insert_verified_event(conn, &event, &env_cbor, envelope.key_epoch())?;
    applied_ids.push(event.id.clone());

    loop {
        let ready = find_promotable_orphans(conn, &board_id)?;
        if ready.is_empty() {
            break;
        }
        let mut promoted_any = false;
        for (orphan_id, orphan_env_cbor) in ready {
            conn.execute(
                "DELETE FROM orphans WHERE event_id = ?1",
                params![&orphan_id],
            )?;
            if event_exists(conn, &orphan_id)? {
                continue;
            }
            if let Ok(orphan_env) = WireEnvelope::from_cbor_bytes(&orphan_env_cbor)
                && let Ok(orphan_ev) = orphan_env.open(|ep| {
                    get_board_key_conn(conn, &board_id, ep)
                        .ok()
                        .flatten()
                        .map(|k| k.secret)
                })
            {
                let _ = maybe_unseal_rotated_key(conn, &orphan_ev, our_identity);
                let seq = insert_verified_event(
                    conn,
                    &orphan_ev,
                    &orphan_env_cbor,
                    orphan_env.key_epoch(),
                )?;
                max_seq = max_seq.max(seq);
                applied_ids.push(orphan_ev.id);
                promoted_any = true;
            }
        }
        if !promoted_any {
            break;
        }
    }

    // Deterministic Kahn-heap materialization into SQLite projection tables!
    // Signatures were already cryptographically verified on ingress by `envelope.open()`.
    if rebuild_now {
        rebuild_board_conn(conn, &board_id, false)?;
    }

    Ok(IngestOutcome::Applied {
        applied_ids,
        max_local_seq: max_seq,
    })
}

fn maybe_unseal_rotated_key(
    conn: &Connection,
    event: &SignedEvent,
    our_identity: Option<&IdentityKeypair>,
) -> Result<(), StorageError> {
    if event.body.event_type != "key.rotated" {
        return Ok(());
    }
    let Some(id_kp) = our_identity else {
        return Ok(());
    };
    let Some(epoch) = event.body.payload.get("epoch").and_then(|v| v.as_u64()) else {
        return Ok(());
    };
    let Some(sealed_list) = event
        .body
        .payload
        .get("sealed_keys")
        .and_then(|v| v.as_array())
    else {
        return Ok(());
    };
    let our_pk = id_kp.public_key_hex();
    for item in sealed_list {
        if let Ok(sealed) = serde_json::from_value::<SealedBoardKey>(item.clone())
            && sealed.recipient_pubkey.eq_ignore_ascii_case(&our_pk)
            && let Ok(secret) = open_sealed_key(id_kp, &sealed, &event.body.board, epoch as u32)
        {
            let bke = BoardKeyEpoch {
                epoch: epoch as u32,
                secret,
            };
            conn.execute(
                "INSERT OR REPLACE INTO board_keys (board_id, epoch, secret_hex) VALUES (?1, ?2, ?3)",
                params![&event.body.board, epoch as i64, bke.secret_hex()],
            )?;
            conn.execute(
                "UPDATE boards SET current_epoch = MAX(current_epoch, ?2) WHERE board_id = ?1",
                params![&event.body.board, epoch as i64],
            )?;
        }
    }
    Ok(())
}

fn insert_verified_event(
    conn: &Connection,
    event: &SignedEvent,
    env_cbor: &[u8],
    key_epoch: u32,
) -> Result<i64, StorageError> {
    let ev_cbor = event.to_cbor_bytes()?;
    let parents_json = serde_json::to_string(&event.body.parents)
        .map_err(|e| StorageError::Serde(e.to_string()))?;
    let local_seq = alloc_local_seq(conn)?;
    conn.execute(
        r#"
        INSERT INTO events (
            event_id, board_id, author_pubkey, principal_pubkey, event_type,
            hlc_wall_ms, hlc_logical, timestamp_ms, sequence, parents_json,
            event_cbor, envelope_cbor, key_epoch, decrypted, local_seq
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 1, ?14)
        "#,
        params![
            event.id,
            event.body.board,
            event.body.author.to_ascii_lowercase(),
            event.body.principal.to_ascii_lowercase(),
            event.body.event_type,
            event.body.hlc.wall_ms as i64,
            event.body.hlc.logical as i64,
            event.body.timestamp as i64,
            event.body.sequence as i64,
            parents_json,
            ev_cbor,
            env_cbor,
            key_epoch as i64,
            local_seq,
        ],
    )?;
    for p in &event.body.parents {
        conn.execute(
            "INSERT OR IGNORE INTO event_parents (board_id, event_id, parent_id) VALUES (?1, ?2, ?3)",
            params![&event.body.board, &event.id, p],
        )?;
    }
    Ok(local_seq)
}

fn find_promotable_orphans(
    conn: &Connection,
    board_id: &str,
) -> Result<Vec<(String, Vec<u8>)>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT event_id, parents_json, envelope_cbor FROM orphans WHERE board_id = ?1 ORDER BY received_at_ms ASC",
    )?;
    let rows: Vec<(String, String, Vec<u8>)> = stmt
        .query_map(params![board_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut ready = Vec::new();
    for (oid, pjson, cbor) in rows {
        let parents: Vec<String> = serde_json::from_str(&pjson).unwrap_or_default();
        let mut all_present = true;
        for p in &parents {
            if !event_exists(conn, p)? {
                all_present = false;
                break;
            }
        }
        if all_present {
            ready.push((oid, cbor));
        }
    }
    Ok(ready)
}

fn rebuild_board_conn(
    conn: &mut Connection,
    board_id: &str,
    verify_sigs: bool,
) -> Result<MaterializedBoard, StorageError> {
    let policy = get_board_conn(conn, board_id)?
        .map(|b| match b.revocation_policy.as_str() {
            "causal_only" => RevocationPolicy::CausalOnly,
            _ => RevocationPolicy::StrictDrop,
        })
        .unwrap_or(RevocationPolicy::StrictDrop);

    let inputs: Vec<InputEvent> = {
        let mut stmt = conn.prepare(
            "SELECT event_cbor, local_seq FROM events WHERE board_id = ?1 AND decrypted = 1 ORDER BY local_seq ASC",
        )?;
        let rows: Vec<(Vec<u8>, i64)> = stmt
            .query_map(params![board_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (cbor, local_seq) in rows {
            if let Ok(event) = SignedEvent::from_cbor_bytes(&cbor) {
                out.push(InputEvent { event, local_seq });
            }
        }
        out
    };

    let mat = crate::fold::materialize_events_with_options(board_id, policy, &inputs, verify_sigs);
    flush_materialized_conn(conn, board_id, &mat)?;
    Ok(mat)
}

fn flush_materialized_conn(
    conn: &mut Connection,
    board_id: &str,
    mat: &MaterializedBoard,
) -> Result<(), StorageError> {
    let tx = conn.transaction()?;

    tx.execute(
        "DELETE FROM mat_members WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_channels WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_channel_renames WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_messages WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_messages_fts WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_actors WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_attachments WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_grants WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_schemas WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_schedules WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_sync_threads WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_sync_copies WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_batches WHERE board_id = ?1",
        params![board_id],
    )?;
    tx.execute(
        "DELETE FROM mat_feed_events WHERE board_id = ?1",
        params![board_id],
    )?;

    for m in mat.auth.members.values() {
        tx.execute(
            "INSERT INTO mat_members (board_id, pubkey, handle, invited_by, joined_at_event, initial_can_json, revoked, revoked_at_event) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                board_id,
                m.pubkey,
                m.handle,
                m.invited_by,
                m.joined_at_event,
                serde_json::to_string(&m.initial_can).unwrap(),
                m.revoked as i64,
                m.revoked_at_event,
            ],
        )?;
    }

    for ch in mat.channels.values() {
        tx.execute(
            "INSERT INTO mat_channels (board_id, path, last_seq, message_count, thread_count) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![board_id, ch.path, ch.last_seq, ch.message_count, ch.thread_count],
        )?;
    }

    for (from, to, rank) in &mat.channel_renames {
        tx.execute(
            "INSERT INTO mat_channel_renames (board_id, from_path, to_path, topo_rank) VALUES (?1, ?2, ?3, ?4)",
            params![board_id, from, to, rank],
        )?;
    }

    for msg in mat.messages.values() {
        tx.execute(
            r#"
            INSERT INTO mat_messages (
                msg_id, event_id, board_id, channel, text, re, reply_to, thread_key, labels_json, reactions_json,
                by_actor, by_principal, by_profile, no_sync, origin_json, from_sync, created_at, edited_at,
                deleted, undelivered_json, attachments_json, links_json, schedule_json, task_json, blind,
                platform_text, client_id, imported_by, version, revision, topo_rank, local_seq, last_activity_rank
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21, ?22, ?23, ?24, ?25,
                ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33
            )
            "#,
            params![
                msg.msg_id,
                msg.event_id,
                board_id,
                msg.channel,
                msg.text,
                msg.re,
                msg.reply_to,
                msg.thread_key,
                serde_json::to_string(&msg.labels).unwrap(),
                serde_json::to_string(&msg.reactions).unwrap(),
                msg.by_actor,
                msg.by_principal,
                msg.by_profile,
                msg.no_sync as i64,
                msg.origin.as_ref().map(|v| serde_json::to_string(v).unwrap()),
                msg.from_sync,
                msg.created_at,
                msg.edited_at,
                msg.deleted as i64,
                serde_json::to_string(&msg.undelivered).unwrap(),
                serde_json::to_string(&msg.attachments).unwrap(),
                serde_json::to_string(&msg.links).unwrap(),
                msg.schedule.as_ref().map(|v| serde_json::to_string(v).unwrap()),
                msg.task.as_ref().map(|v| serde_json::to_string(v).unwrap()),
                msg.blind as i64,
                msg.platform_text as i64,
                msg.client_id,
                msg.imported_by,
                msg.version,
                msg.revision,
                msg.topo_rank,
                msg.local_seq,
                msg.last_activity_rank,
            ],
        )?;
        if !msg.deleted {
            tx.execute(
                "INSERT INTO mat_messages_fts (msg_id, board_id, text) VALUES (?1, ?2, ?3)",
                params![msg.msg_id, board_id, msg.text],
            )?;
        }
    }

    for actor in mat.actors.values() {
        tx.execute(
            "INSERT INTO mat_actors (board_id, actor_id, kind, handle, name, avatar, via_json, platform, person, host, verified, delegation_can_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                board_id,
                actor.id,
                actor.kind,
                actor.handle,
                actor.name,
                actor.avatar,
                actor.via.as_ref().map(|v| serde_json::to_string(v).unwrap()),
                actor.platform,
                actor.person,
                actor.host as i64,
                actor.verified as i64,
                actor
                    .delegation_can
                    .as_ref()
                    .map(|v| serde_json::to_string(v).unwrap()),
            ],
        )?;
    }

    for att in mat.attachments.values() {
        tx.execute(
            "INSERT INTO mat_attachments (board_id, attachment_id, blake3_hash, name, mime_type, size, uploaded_by, blob_key_hex, blob_nonce_hex) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                board_id,
                att.id,
                att.blake3_hash,
                att.name,
                att.mime_type,
                att.size,
                att.uploaded_by,
                att.blob_key_hex,
                att.blob_nonce_hex,
            ],
        )?;
    }

    for (order_idx, g) in mat.auth.grants.values().enumerate() {
        let ord = match g.id.as_str() {
            "g1" => 1i64,
            "g2" => 2,
            "g3" => 3,
            _ => 10 + (order_idx as i64),
        };
        tx.execute(
            "INSERT INTO mat_grants (board_id, grant_id, principals_json, can_json, by_actor, at_iso, created_order) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                board_id,
                g.id,
                serde_json::to_string(&g.principals).unwrap(),
                serde_json::to_string(&g.can).unwrap(),
                g.by,
                g.at,
                ord,
            ],
        )?;
    }

    for s in mat.schemas.values() {
        tx.execute(
            "INSERT INTO mat_schemas (board_id, schema_id, name, version, description, schema_json, by_actor, at_iso) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                board_id,
                s.id,
                s.name,
                s.version,
                s.description,
                serde_json::to_string(&s.schema).unwrap(),
                s.by,
                s.at,
            ],
        )?;
    }

    for (sid, sched) in &mat.schedules {
        tx.execute(
            "INSERT INTO mat_schedules (board_id, schedule_id, data_json) VALUES (?1, ?2, ?3)",
            params![board_id, sid, serde_json::to_string(sched).unwrap()],
        )?;
    }

    for st in mat.sync_threads.values() {
        tx.execute(
            "INSERT INTO mat_sync_threads (board_id, thread_key, root_msg_id, channel, targets_json, external_json, kinds_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                board_id,
                st.thread_key,
                st.root_msg_id,
                st.channel,
                serde_json::to_string(&st.targets).unwrap(),
                serde_json::to_string(&st.external).unwrap(),
                serde_json::to_string(&st.kinds).unwrap(),
            ],
        )?;
    }

    for sc in mat.sync_copies.values() {
        tx.execute(
            "INSERT INTO mat_sync_copies (board_id, msg_id, target, external_thread, external_message, files_json, synced_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                board_id,
                sc.msg_id,
                sc.target,
                sc.external_thread,
                sc.external_message,
                sc.files.as_ref().map(|v| serde_json::to_string(v).unwrap()),
                sc.synced_by,
            ],
        )?;
    }

    for ((principal, batch_id), (digest, ids)) in &mat.batches {
        tx.execute(
            "INSERT INTO mat_batches (board_id, principal, batch_id, request_digest, task_ids_json) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                board_id,
                principal,
                batch_id,
                digest,
                serde_json::to_string(ids).unwrap(),
            ],
        )?;
    }

    for fe in &mat.feed_events {
        tx.execute(
            "INSERT INTO mat_feed_events (local_seq, board_id, event_id, event_type, created_at, msg_id, channel, payload_json, by_actor, before_msg_json, after_msg_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                fe.local_seq,
                board_id,
                fe.event_id,
                fe.event_type,
                fe.created_at,
                fe.msg_id,
                fe.channel,
                serde_json::to_string(&fe.payload).unwrap(),
                fe.by_actor,
                fe.before_msg.as_ref().map(|m| serde_json::to_string(m).unwrap()),
                fe.after_msg.as_ref().map(|m| serde_json::to_string(m).unwrap()),
            ],
        )?;
    }

    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlify_board_identity::{BoardKeyEpoch, IdentityKeypair, InviteTicket};
    use atlify_board_protocol::{HlcClock, SignedEvent, WireEnvelope};
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn out_of_order_duplicates_late_cursor_and_deterministic_convergence() {
        let alice = IdentityKeypair::generate();
        let bob = IdentityKeypair::generate();
        let key = BoardKeyEpoch::generate(1);
        let board_id = "brd_conv";

        let clock_a = HlcClock::new(alice.public_key_hex());
        let clock_b = HlcClock::new(bob.public_key_hex());

        let genesis = SignedEvent::create_and_sign(
            &alice,
            alice.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![],
            1,
            clock_a.tick_at(1000),
            1000,
            "board.created",
            json!({ "name": "engineering", "private": true, "creator_handle": "alice" }),
        )
        .unwrap();

        let ticket = InviteTicket::create(
            &alice,
            "alice".into(),
            board_id.into(),
            "engineering".into(),
            true,
            1,
            Some(key.secret_hex()),
            BTreeMap::from([("*".into(), vec!["all".into()])]),
            None,
            vec![],
            1001,
            None,
        )
        .unwrap();

        let bob_join = SignedEvent::create_and_sign(
            &bob,
            bob.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![genesis.id.clone()],
            1,
            clock_b.tick_at(1002),
            1002,
            "member.joined",
            json!({ "handle": "bob", "ticket": ticket }),
        )
        .unwrap();

        // Offline concurrent posts by Alice (at t=2000) and Bob (at t=1500 — earlier timestamp arriving late!)
        let alice_post = SignedEvent::create_and_sign(
            &alice,
            alice.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![bob_join.id.clone()],
            2,
            clock_a.tick_at(2000),
            2000,
            "message.posted",
            json!({ "channel": "general", "text": "hello from alice", "labels": {}, "noSync": false }),
        )
        .unwrap();

        let bob_late_post = SignedEvent::create_and_sign(
            &bob,
            bob.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![bob_join.id.clone()],
            2,
            clock_b.tick_at(1500),
            1500,
            "message.posted",
            json!({ "channel": "general", "text": "hello offline from bob", "labels": {}, "noSync": false }),
        )
        .unwrap();

        let e_gen = WireEnvelope::seal(&genesis, Some(&key)).unwrap();
        let e_join = WireEnvelope::seal(&bob_join, Some(&key)).unwrap();
        let e_alice = WireEnvelope::seal(&alice_post, Some(&key)).unwrap();
        let e_bob = WireEnvelope::seal(&bob_late_post, Some(&key)).unwrap();

        // Node A ingests genesis -> join -> alice_post, captures cursor, THEN receives bob_late_post (earlier HLC!).
        let store_a = Storage::open_in_memory().unwrap();
        store_a.put_board_key(board_id, &key).unwrap();
        store_a.ingest_envelope(&e_gen, Some(&alice)).unwrap();
        store_a.ingest_envelope(&e_join, Some(&alice)).unwrap();
        store_a.ingest_envelope(&e_alice, Some(&alice)).unwrap();

        let cursor_before_bob = store_a.max_local_seq(board_id).unwrap();
        // Now Bob's earlier-timestamped event arrives late!
        store_a.ingest_envelope(&e_bob, Some(&alice)).unwrap();
        // Existing cursor MUST NOT skip Bob's late-arriving event!
        let feed_after = store_a
            .get_feed_events_after(board_id, cursor_before_bob, 50)
            .unwrap();
        assert_eq!(feed_after.len(), 1);
        assert_eq!(feed_after[0].event_id, bob_late_post.id);

        // Node B ingests OUT OF ORDER + DUPLICATES: bob -> alice -> duplicate bob -> join -> genesis!
        let store_b = Storage::open_in_memory().unwrap();
        store_b.put_board_key(board_id, &key).unwrap();
        assert!(matches!(
            store_b.ingest_envelope(&e_bob, Some(&bob)).unwrap(),
            IngestOutcome::Quarantined { .. }
        ));
        assert!(matches!(
            store_b.ingest_envelope(&e_alice, Some(&bob)).unwrap(),
            IngestOutcome::Quarantined { .. }
        ));
        assert!(matches!(
            store_b.ingest_envelope(&e_join, Some(&bob)).unwrap(),
            IngestOutcome::Quarantined { .. }
        ));
        // Delivering genesis promotes the entire chain!
        assert!(matches!(
            store_b.ingest_envelope(&e_gen, Some(&bob)).unwrap(),
            IngestOutcome::Applied { .. }
        ));
        // Duplicate delivery is harmless idempotent no-op!
        assert_eq!(
            store_b.ingest_envelope(&e_alice, Some(&bob)).unwrap(),
            IngestOutcome::Duplicate
        );

        // Both nodes MUST converge on the EXACT same canonical message list and order!
        let msgs_a = store_a.get_messages(board_id).unwrap();
        let msgs_b = store_b.get_messages(board_id).unwrap();
        assert_eq!(msgs_a.len(), 2);
        assert_eq!(msgs_b.len(), 2);
        assert_eq!(
            msgs_a
                .iter()
                .map(|m| (&m.msg_id, &m.text, m.topo_rank))
                .collect::<Vec<_>>(),
            msgs_b
                .iter()
                .map(|m| (&m.msg_id, &m.text, m.topo_rank))
                .collect::<Vec<_>>()
        );
        // Bob's HLC (1500) precedes Alice's (2000) deterministically on BOTH nodes!
        assert_eq!(msgs_a[0].text, "hello offline from bob");
        assert_eq!(msgs_a[1].text, "hello from alice");
    }

    #[test]
    fn revocation_strict_drop_and_blind_replica() {
        let alice = IdentityKeypair::generate();
        let bob = IdentityKeypair::generate();
        let key1 = BoardKeyEpoch::generate(1);
        let board_id = "brd_rev";

        let clock_a = HlcClock::new(alice.public_key_hex());
        let clock_b = HlcClock::new(bob.public_key_hex());

        let genesis = SignedEvent::create_and_sign(
            &alice,
            alice.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![],
            1,
            clock_a.tick_at(1000),
            1000,
            "board.created",
            json!({ "name": "sec", "private": true, "revocation_policy": "strict_drop", "creator_handle": "alice" }),
        )
        .unwrap();
        let ticket = InviteTicket::create(
            &alice,
            "alice".into(),
            board_id.into(),
            "sec".into(),
            true,
            1,
            Some(key1.secret_hex()),
            BTreeMap::from([("*".into(), vec!["all".into()])]),
            None,
            vec![],
            1001,
            None,
        )
        .unwrap();
        let join = SignedEvent::create_and_sign(
            &bob,
            bob.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![genesis.id.clone()],
            1,
            clock_b.tick_at(1002),
            1002,
            "member.joined",
            json!({ "handle": "bob", "ticket": ticket }),
        )
        .unwrap();
        // Bob posts BEFORE revocation (Alice sees this before revoking Bob)
        let bob_before = SignedEvent::create_and_sign(
            &bob,
            bob.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![join.id.clone()],
            2,
            clock_b.tick_at(1010),
            1010,
            "message.posted",
            json!({ "channel": "general", "text": "legit before revoke", "labels": {}, "noSync": false }),
        )
        .unwrap();
        // Alice revokes Bob after observing bob_before
        let revoke = SignedEvent::create_and_sign(
            &alice,
            alice.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![bob_before.id.clone()],
            2,
            clock_a.tick_at(1020),
            1020,
            "member.revoked",
            json!({ "pubkey": bob.public_key_hex() }),
        )
        .unwrap();
        // Bob concurrently posts offline (parent is bob_before, NOT ancestor of revoke)
        let bob_concurrent = SignedEvent::create_and_sign(
            &bob,
            bob.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![bob_before.id.clone()],
            3,
            clock_b.tick_at(1015),
            1015,
            "message.posted",
            json!({ "channel": "general", "text": "dropped concurrent write", "labels": {}, "noSync": false }),
        )
        .unwrap();

        let store = Storage::open_in_memory().unwrap();
        store.put_board_key(board_id, &key1).unwrap();
        for ev in [&genesis, &join, &bob_before, &revoke, &bob_concurrent] {
            let env = WireEnvelope::seal(ev, Some(&key1)).unwrap();
            store.ingest_envelope(&env, Some(&alice)).unwrap();
        }
        let msgs = store.get_messages(board_id).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text, "legit before revoke");

        // Blind replica stores ciphertext envelopes without holding board_key!
        let blind = Storage::open_in_memory().unwrap();
        blind
            .upsert_board(&BoardInfo {
                board_id: board_id.into(),
                name: "sec".into(),
                creator_pubkey: alice.public_key_hex(),
                private: true,
                revocation_policy: "strict_drop".into(),
                current_epoch: 1,
                blind_replica: true,
                created_at_ms: 1000,
            })
            .unwrap();
        let env_before = WireEnvelope::seal(&bob_before, Some(&key1)).unwrap();
        assert!(matches!(
            blind.ingest_envelope(&env_before, None).unwrap(),
            IngestOutcome::StoredBlind { .. }
        ));
        assert!(blind.get_messages(board_id).unwrap().is_empty());
        assert_eq!(blind.list_event_ids(board_id).unwrap(), vec![bob_before.id]);
    }
}
