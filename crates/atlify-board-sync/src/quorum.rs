use std::sync::Arc;

use iroh::{
    Endpoint, PublicKey,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;

use atlify_board_network::ATLIFY_BOARD_QUORUM_ALPN;
use atlify_board_protocol::canonical_cbor_bytes;
use atlify_board_storage::Storage;

const MAX_QUORUM_FRAME: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum QuorumError {
    #[error("strict mode quorum unavailable: need {needed} of {total} peers, reached {reached}")]
    QuorumUnavailable {
        needed: usize,
        total: usize,
        reached: usize,
    },
    #[error("task already claimed until {until}")]
    TaskClaimed { until: String },
    #[error("claim lost or fenced (expected active epoch {expected})")]
    ClaimLost { expected: i64 },
    #[error("quorum term preempted by higher ballot {term}; retry")]
    Preempted { term: u64 },
    #[error("storage error: {0}")]
    Storage(String),
    #[error("network error: {0}")]
    Network(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QuorumCommand {
    Claim {
        task_id: String,
        actor: String,
        token_hash: String,
        until_ms: i64,
        until_iso: String,
    },
    Renew {
        task_id: String,
        actor: String,
        epoch: i64,
        token_hash: String,
        until_ms: i64,
        until_iso: String,
    },
    Settle {
        task_id: String,
        actor: String,
        epoch: i64,
        token_hash: String,
        outcome: String, // "released" | "completed" | "failed" | "blocked" | "canceled"
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuorumLeaseState {
    pub task_id: String,
    pub epoch: i64,
    pub holder_actor: Option<String>,
    pub token_hash: Option<String>,
    pub until_ms: i64,
    pub until_iso: Option<String>,
    pub settled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuorumLeaseResult {
    pub epoch: i64,
    pub ballot_term: u64,
    pub acked_peers: usize,
    pub quorum_size: usize,
}

pub type QuorumResult<T> = Result<T, QuorumError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum QuorumFrame {
    Prepare {
        board_id: String,
        task_id: String,
        ballot_term: u64,
        proposer_id: String,
    },
    Promise {
        ok: bool,
        current_term: u64,
        lease_state: Option<QuorumLeaseState>,
    },
    Accept {
        board_id: String,
        ballot_term: u64,
        new_state: QuorumLeaseState,
        command: QuorumCommand,
    },
    Accepted {
        ok: bool,
        current_term: u64,
    },
}

async fn write_qframe(
    send: &mut iroh::endpoint::SendStream,
    frame: &QuorumFrame,
) -> Result<(), QuorumError> {
    let bytes = canonical_cbor_bytes(frame).map_err(QuorumError::Network)?;
    let len = (bytes.len() as u32).to_be_bytes();
    send.write_all(&len)
        .await
        .map_err(|e| QuorumError::Network(e.to_string()))?;
    send.write_all(&bytes)
        .await
        .map_err(|e| QuorumError::Network(e.to_string()))?;
    Ok(())
}

async fn read_qframe(recv: &mut iroh::endpoint::RecvStream) -> Result<QuorumFrame, QuorumError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| QuorumError::Network(e.to_string()))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_QUORUM_FRAME {
        return Err(QuorumError::Network("quorum frame too large".into()));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| QuorumError::Network(e.to_string()))?;
    ciborium::from_reader(buf.as_slice()).map_err(|e| QuorumError::Network(e.to_string()))
}

#[derive(Clone)]
pub struct QuorumProtocolHandler {
    pub storage: Arc<Storage>,
}

impl std::fmt::Debug for QuorumProtocolHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuorumProtocolHandler").finish()
    }
}

impl ProtocolHandler for QuorumProtocolHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let (mut send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(AcceptError::from_err)?;
        match read_qframe(&mut recv).await {
            Ok(req) => {
                let resp = handle_local_quorum_request(&self.storage, req);
                let _ = write_qframe(&mut send, &resp).await;
            }
            Err(e) => {
                debug!("quorum read failed: {e}");
            }
        }
        let _ = send.finish();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), connection.closed()).await;
        Ok(())
    }
}

fn handle_local_quorum_request(storage: &Storage, req: QuorumFrame) -> QuorumFrame {
    match req {
        QuorumFrame::Prepare {
            board_id,
            task_id,
            ballot_term,
            proposer_id,
        } => {
            let res = storage.with_conn(|conn| {
                let cur_term: u64 = conn
                    .query_row(
                        "SELECT current_term FROM quorum_state WHERE board_id = ?1",
                        params![&board_id],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .unwrap_or(0) as u64;

                if ballot_term <= cur_term {
                    return Ok((false, cur_term, None));
                }

                conn.execute(
                    "INSERT INTO quorum_state (board_id, current_term, voted_for, commit_index) VALUES (?1, ?2, ?3, 0) ON CONFLICT(board_id) DO UPDATE SET current_term = excluded.current_term, voted_for = excluded.voted_for",
                    params![&board_id, ballot_term as i64, &proposer_id],
                )?;

                let lease_state = read_task_lease_state(conn, &board_id, &task_id)?;
                Ok((true, ballot_term, lease_state))
            });
            match res {
                Ok((ok, current_term, lease_state)) => QuorumFrame::Promise {
                    ok,
                    current_term,
                    lease_state,
                },
                Err(_) => QuorumFrame::Promise {
                    ok: false,
                    current_term: 0,
                    lease_state: None,
                },
            }
        }
        QuorumFrame::Accept {
            board_id,
            ballot_term,
            new_state,
            command,
        } => {
            let res = storage.with_conn(|conn| {
                let cur_term: u64 = conn
                    .query_row(
                        "SELECT current_term FROM quorum_state WHERE board_id = ?1",
                        params![&board_id],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .unwrap_or(0) as u64;

                if ballot_term < cur_term {
                    return Ok((false, cur_term));
                }
                conn.execute(
                    "INSERT INTO quorum_state (board_id, current_term, voted_for, commit_index) VALUES (?1, ?2, NULL, 0) ON CONFLICT(board_id) DO UPDATE SET current_term = MAX(quorum_state.current_term, excluded.current_term)",
                    params![&board_id, ballot_term as i64],
                )?;

                let next_idx: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(log_index), 0) + 1 FROM quorum_log WHERE board_id = ?1",
                        params![&board_id],
                        |r| r.get(0),
                    )?;

                let entry = serde_json::json!({
                    "state": new_state,
                    "command": command,
                });
                conn.execute(
                    "INSERT INTO quorum_log (board_id, log_index, term, command_json) VALUES (?1, ?2, ?3, ?4)",
                    params![&board_id, next_idx, ballot_term as i64, entry.to_string()],
                )?;
                conn.execute(
                    "UPDATE quorum_state SET commit_index = MAX(commit_index, ?2) WHERE board_id = ?1",
                    params![&board_id, next_idx],
                )?;
                Ok((true, ballot_term))
            });
            match res {
                Ok((ok, current_term)) => QuorumFrame::Accepted { ok, current_term },
                Err(_) => QuorumFrame::Accepted {
                    ok: false,
                    current_term: 0,
                },
            }
        }
        other => other,
    }
}

fn read_task_lease_state(
    conn: &rusqlite::Connection,
    board_id: &str,
    task_id: &str,
) -> Result<Option<QuorumLeaseState>, atlify_board_storage::StorageError> {
    let mut stmt = conn.prepare(
        "SELECT command_json FROM quorum_log WHERE board_id = ?1 ORDER BY log_index DESC",
    )?;
    let rows = stmt
        .query_map(params![board_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for raw in rows {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(state_val) = val.get("state")
            && let Ok(state) = serde_json::from_value::<QuorumLeaseState>(state_val.clone())
            && state.task_id == task_id
        {
            return Ok(Some(state));
        }
    }
    Ok(None)
}

async fn send_quorum_rpc(
    endpoint: &Endpoint,
    peer: PublicKey,
    req: &QuorumFrame,
) -> Result<QuorumFrame, QuorumError> {
    let conn = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        endpoint.connect(peer, ATLIFY_BOARD_QUORUM_ALPN),
    )
    .await
    .map_err(|_| QuorumError::Network("quorum connect timeout".into()))?
    .map_err(|e| QuorumError::Network(e.to_string()))?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| QuorumError::Network(e.to_string()))?;
    write_qframe(&mut send, req).await?;
    let _ = send.finish();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(4), read_qframe(&mut recv))
        .await
        .map_err(|_| QuorumError::Network("quorum rpc timeout".into()))??;
    conn.close(0u32.into(), b"quorum_done");
    Ok(resp)
}

/// Execute a Strict Mode exclusive task lease mutation across a majority quorum (`floor(N/2)+1`)
/// over Iroh QUIC. Never silently degrades to optimistic mode when quorum is unreachable!
pub async fn run_quorum_command(
    endpoint: &Endpoint,
    storage: &Storage,
    board_id: &str,
    quorum_peers: &[PublicKey],
    command: QuorumCommand,
    now_ms: i64,
) -> QuorumResult<QuorumLeaseResult> {
    let own_ep = endpoint.id();
    let mut all_peers: Vec<PublicKey> = quorum_peers.to_vec();
    if !all_peers.contains(&own_ep) {
        all_peers.push(own_ep);
    }
    all_peers.sort();
    all_peers.dedup();

    let total = all_peers.len();
    let needed = (total / 2) + 1;

    let task_id = match &command {
        QuorumCommand::Claim { task_id, .. }
        | QuorumCommand::Renew { task_id, .. }
        | QuorumCommand::Settle { task_id, .. } => task_id.clone(),
    };

    // Retry up to 3 ballots on concurrent ballot preemption.
    let mut ballot_term = storage
        .with_conn(|conn| {
            let t: i64 = conn
                .query_row(
                    "SELECT current_term FROM quorum_state WHERE board_id = ?1",
                    params![board_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            Ok(t as u64)
        })
        .map_err(|e| QuorumError::Storage(e.to_string()))?
        + 1;

    for _attempt in 0..4 {
        // PHASE 1: Prepare across all quorum peers (including self)
        let prep_req = QuorumFrame::Prepare {
            board_id: board_id.to_string(),
            task_id: task_id.clone(),
            ballot_term,
            proposer_id: own_ep.to_string(),
        };

        let mut promises = 0usize;
        let mut reachable = 0usize;
        let mut highest_seen_term = ballot_term;
        let mut latest_lease: Option<QuorumLeaseState> = None;

        for &peer in &all_peers {
            let resp = if peer == own_ep {
                Ok(handle_local_quorum_request(storage, prep_req.clone()))
            } else {
                send_quorum_rpc(endpoint, peer, &prep_req).await
            };
            if let Ok(QuorumFrame::Promise {
                ok,
                current_term,
                lease_state,
            }) = resp
            {
                reachable += 1;
                highest_seen_term = highest_seen_term.max(current_term);
                if ok {
                    promises += 1;
                    if let Some(st) = lease_state {
                        let replace = latest_lease
                            .as_ref()
                            .map(|cur| {
                                st.epoch > cur.epoch || (st.epoch == cur.epoch && st.settled)
                            })
                            .unwrap_or(true);
                        if replace {
                            latest_lease = Some(st);
                        }
                    }
                }
            }
        }

        if reachable < needed {
            return Err(QuorumError::QuorumUnavailable {
                needed,
                total,
                reached: reachable,
            });
        }
        if promises < needed {
            ballot_term = highest_seen_term + 1 + (rand::random::<u64>() % 3);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            continue;
        }

        // Validate lease transition against quorum-recovered state!
        let cur_epoch = latest_lease.as_ref().map(|s| s.epoch).unwrap_or(0);
        let active_claim = latest_lease
            .as_ref()
            .filter(|s| !s.settled && s.holder_actor.is_some() && s.until_ms > now_ms);

        let new_state = match &command {
            QuorumCommand::Claim {
                actor,
                token_hash,
                until_ms,
                until_iso,
                ..
            } => {
                if let Some(live) = active_claim {
                    if live.token_hash.as_deref() == Some(token_hash.as_str()) {
                        return Ok(QuorumLeaseResult {
                            epoch: live.epoch,
                            ballot_term,
                            acked_peers: promises,
                            quorum_size: needed,
                        });
                    }
                    return Err(QuorumError::TaskClaimed {
                        until: live.until_iso.clone().unwrap_or_default(),
                    });
                }
                QuorumLeaseState {
                    task_id: task_id.clone(),
                    epoch: cur_epoch + 1,
                    holder_actor: Some(actor.clone()),
                    token_hash: Some(token_hash.clone()),
                    until_ms: *until_ms,
                    until_iso: Some(until_iso.clone()),
                    settled: false,
                }
            }
            QuorumCommand::Renew {
                actor,
                epoch,
                token_hash,
                until_ms,
                until_iso,
                ..
            } => {
                let Some(live) = active_claim else {
                    return Err(QuorumError::ClaimLost { expected: *epoch });
                };
                if live.epoch != *epoch || live.token_hash.as_deref() != Some(token_hash.as_str()) {
                    return Err(QuorumError::ClaimLost { expected: *epoch });
                }
                QuorumLeaseState {
                    task_id: task_id.clone(),
                    epoch: live.epoch,
                    holder_actor: Some(actor.clone()),
                    token_hash: Some(token_hash.clone()),
                    until_ms: *until_ms,
                    until_iso: Some(until_iso.clone()),
                    settled: false,
                }
            }
            QuorumCommand::Settle {
                epoch, token_hash, ..
            } => {
                let Some(live) = active_claim else {
                    return Err(QuorumError::ClaimLost { expected: *epoch });
                };
                if live.epoch != *epoch || live.token_hash.as_deref() != Some(token_hash.as_str()) {
                    return Err(QuorumError::ClaimLost { expected: *epoch });
                }
                QuorumLeaseState {
                    task_id: task_id.clone(),
                    epoch: live.epoch,
                    holder_actor: None,
                    token_hash: None,
                    until_ms: 0,
                    until_iso: None,
                    settled: true,
                }
            }
        };

        // PHASE 2: Accept across all quorum peers
        let accept_req = QuorumFrame::Accept {
            board_id: board_id.to_string(),
            ballot_term,
            new_state: new_state.clone(),
            command: command.clone(),
        };

        let mut accepted = 0usize;
        let mut accept_reachable = 0usize;
        for &peer in &all_peers {
            let resp = if peer == own_ep {
                Ok(handle_local_quorum_request(storage, accept_req.clone()))
            } else {
                send_quorum_rpc(endpoint, peer, &accept_req).await
            };
            if let Ok(QuorumFrame::Accepted { ok, current_term }) = resp {
                accept_reachable += 1;
                highest_seen_term = highest_seen_term.max(current_term);
                if ok {
                    accepted += 1;
                }
            }
        }

        if accept_reachable < needed {
            return Err(QuorumError::QuorumUnavailable {
                needed,
                total,
                reached: accept_reachable,
            });
        }
        if accepted >= needed {
            return Ok(QuorumLeaseResult {
                epoch: new_state.epoch,
                ballot_term,
                acked_peers: accepted,
                quorum_size: needed,
            });
        }

        ballot_term = highest_seen_term + 1 + (rand::random::<u64>() % 3);
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    Err(QuorumError::Preempted { term: ballot_term })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{SyncProtocolHandler, sync_board_with_peer};
    use atlify_board_identity::{BoardKeyEpoch, IdentityKeypair, InviteTicket};
    use atlify_board_network::{NetworkConfig, NetworkNode};
    use atlify_board_protocol::{HlcClock, SignedEvent, WireEnvelope};
    use iroh::SecretKey;
    use serde_json::json;
    use std::collections::BTreeMap;
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn three_peer_sync_offline_convergence_and_strict_quorum() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();

        let id_a = Arc::new(IdentityKeypair::generate());
        let id_b = Arc::new(IdentityKeypair::generate());
        let id_c = Arc::new(IdentityKeypair::generate());

        let store_a = Arc::new(Storage::open(&dir_a.path().join("ob.db")).unwrap());
        let store_b = Arc::new(Storage::open(&dir_b.path().join("ob.db")).unwrap());
        let store_c = Arc::new(Storage::open(&dir_c.path().join("ob.db")).unwrap());

        let (tx_a, _) = broadcast::channel(64);
        let (tx_b, _) = broadcast::channel(64);
        let (tx_c, _) = broadcast::channel(64);

        let net_a = NetworkNode::start(
            NetworkConfig::direct_p2p(dir_a.path().join("blobs")),
            SecretKey::from_bytes(&rand::random::<[u8; 32]>()),
            Some(SyncProtocolHandler {
                storage: store_a.clone(),
                identity: id_a.clone(),
                board_events_tx: tx_a.clone(),
            }),
            Some(QuorumProtocolHandler {
                storage: store_a.clone(),
            }),
        )
        .await
        .unwrap();

        let net_b = NetworkNode::start(
            NetworkConfig::direct_p2p(dir_b.path().join("blobs")),
            SecretKey::from_bytes(&rand::random::<[u8; 32]>()),
            Some(SyncProtocolHandler {
                storage: store_b.clone(),
                identity: id_b.clone(),
                board_events_tx: tx_b.clone(),
            }),
            Some(QuorumProtocolHandler {
                storage: store_b.clone(),
            }),
        )
        .await
        .unwrap();

        let net_c = NetworkNode::start(
            NetworkConfig::direct_p2p(dir_c.path().join("blobs")),
            SecretKey::from_bytes(&rand::random::<[u8; 32]>()),
            Some(SyncProtocolHandler {
                storage: store_c.clone(),
                identity: id_c.clone(),
                board_events_tx: tx_c.clone(),
            }),
            Some(QuorumProtocolHandler {
                storage: store_c.clone(),
            }),
        )
        .await
        .unwrap();

        let ba = net_a.local_bootstrap().unwrap();
        let bb = net_b.local_bootstrap().unwrap();
        let bc = net_c.local_bootstrap().unwrap();

        let ep_a = net_b.add_peer_bootstrap(&ba).unwrap();
        let ep_b = net_a.add_peer_bootstrap(&bb).unwrap();
        let ep_c = net_a.add_peer_bootstrap(&bc).unwrap();
        net_b.add_peer_bootstrap(&bc).unwrap();
        net_c.add_peer_bootstrap(&ba).unwrap();
        net_c.add_peer_bootstrap(&bb).unwrap();

        // Create private board on A, invite B and C
        let board_id = "brd_3peer";
        let bkey = BoardKeyEpoch::generate(1);
        let clock_a = HlcClock::new(id_a.public_key_hex());
        let clock_b = HlcClock::new(id_b.public_key_hex());
        let clock_c = HlcClock::new(id_c.public_key_hex());

        let genesis = SignedEvent::create_and_sign(
            &id_a,
            id_a.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![],
            1,
            clock_a.tick_at(1000),
            1000,
            "board.created",
            json!({ "name": "team", "private": true, "creator_handle": "alice" }),
        )
        .unwrap();
        let ticket = InviteTicket::create(
            &id_a,
            "alice".into(),
            board_id.into(),
            "team".into(),
            true,
            1,
            Some(bkey.secret_hex()),
            BTreeMap::from([("*".into(), vec!["all".into()])]),
            None,
            vec![ba.clone()],
            1001,
            None,
        )
        .unwrap();

        for (st, kp) in [(&store_a, &id_a), (&store_b, &id_b), (&store_c, &id_c)] {
            st.put_board_key(board_id, &bkey).unwrap();
            let info = atlify_board_storage::BoardInfo {
                board_id: board_id.into(),
                name: "team".into(),
                creator_pubkey: id_a.public_key_hex(),
                private: true,
                revocation_policy: "strict_drop".into(),
                current_epoch: 1,
                blind_replica: false,
                created_at_ms: 1000,
            };
            st.upsert_board(&info).unwrap();
            let _ = kp;
        }
        store_a
            .ingest_envelope(
                &WireEnvelope::seal(&genesis, Some(&bkey)).unwrap(),
                Some(&id_a),
            )
            .unwrap();

        // Sync genesis to B and C, then B and C join and post offline concurrently!
        sync_board_with_peer(
            net_b.endpoint().unwrap(),
            &store_b,
            &id_b,
            board_id,
            ep_a,
            &tx_b,
        )
        .await
        .unwrap();
        sync_board_with_peer(
            net_c.endpoint().unwrap(),
            &store_c,
            &id_c,
            board_id,
            ep_a,
            &tx_c,
        )
        .await
        .unwrap();

        let join_b = SignedEvent::create_and_sign(
            &id_b,
            id_b.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![genesis.id.clone()],
            1,
            clock_b.tick_at(1010),
            1010,
            "member.joined",
            json!({ "handle": "bob", "ticket": ticket.clone() }),
        )
        .unwrap();
        let post_b = SignedEvent::create_and_sign(
            &id_b,
            id_b.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![join_b.id.clone()],
            2,
            clock_b.tick_at(1020),
            1020,
            "message.posted",
            json!({ "channel": "general", "text": "offline from bob", "labels": {}, "noSync": false }),
        )
        .unwrap();
        store_b
            .ingest_envelope(
                &WireEnvelope::seal(&join_b, Some(&bkey)).unwrap(),
                Some(&id_b),
            )
            .unwrap();
        store_b
            .ingest_envelope(
                &WireEnvelope::seal(&post_b, Some(&bkey)).unwrap(),
                Some(&id_b),
            )
            .unwrap();

        let join_c = SignedEvent::create_and_sign(
            &id_c,
            id_c.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![genesis.id.clone()],
            1,
            clock_c.tick_at(1011),
            1011,
            "member.joined",
            json!({ "handle": "carol", "ticket": ticket }),
        )
        .unwrap();
        let post_c = SignedEvent::create_and_sign(
            &id_c,
            id_c.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![join_c.id.clone()],
            2,
            clock_c.tick_at(1015),
            1015,
            "message.posted",
            json!({ "channel": "general", "text": "offline from carol", "labels": {}, "noSync": false }),
        )
        .unwrap();
        store_c
            .ingest_envelope(
                &WireEnvelope::seal(&join_c, Some(&bkey)).unwrap(),
                Some(&id_c),
            )
            .unwrap();
        store_c
            .ingest_envelope(
                &WireEnvelope::seal(&post_c, Some(&bkey)).unwrap(),
                Some(&id_c),
            )
            .unwrap();

        let post_a = SignedEvent::create_and_sign(
            &id_a,
            id_a.public_key_hex(),
            None,
            None,
            board_id.into(),
            vec![genesis.id.clone()],
            2,
            clock_a.tick_at(1030),
            1030,
            "message.posted",
            json!({ "channel": "general", "text": "offline from alice", "labels": {}, "noSync": false }),
        )
        .unwrap();
        store_a
            .ingest_envelope(
                &WireEnvelope::seal(&post_a, Some(&bkey)).unwrap(),
                Some(&id_a),
            )
            .unwrap();

        // Reconnect: A syncs with B, A syncs with C, B syncs with A -> all 3 converge!
        sync_board_with_peer(
            net_a.endpoint().unwrap(),
            &store_a,
            &id_a,
            board_id,
            ep_b,
            &tx_a,
        )
        .await
        .unwrap();
        sync_board_with_peer(
            net_a.endpoint().unwrap(),
            &store_a,
            &id_a,
            board_id,
            ep_c,
            &tx_a,
        )
        .await
        .unwrap();
        sync_board_with_peer(
            net_b.endpoint().unwrap(),
            &store_b,
            &id_b,
            board_id,
            ep_a,
            &tx_b,
        )
        .await
        .unwrap();

        let ma: Vec<String> = store_a
            .get_messages(board_id)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect();
        let mb: Vec<String> = store_b
            .get_messages(board_id)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect();
        let mc: Vec<String> = store_c
            .get_messages(board_id)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(
            ma,
            vec![
                "offline from carol",
                "offline from bob",
                "offline from alice"
            ]
        );
        assert_eq!(ma, mb);
        assert_eq!(ma, mc);

        // STRICT MODE QUORUM TEST across A, B, C (majority = 2 of 3)!
        let peers = vec![ep_a, ep_b, ep_c];
        let now = 10_000i64;
        // A claims task_1 with quorum -> succeeds with epoch 1!
        let claim_a = run_quorum_command(
            net_a.endpoint().unwrap(),
            &store_a,
            board_id,
            &peers,
            QuorumCommand::Claim {
                task_id: "msg_task1".into(),
                actor: "alice".into(),
                token_hash: "tok_a".into(),
                until_ms: now + 60_000,
                until_iso: "2026-12-21T20:00:00.000Z".into(),
            },
            now,
        )
        .await
        .unwrap();
        assert_eq!(claim_a.epoch, 1);

        // B tries to claim the same task while A holds it -> 409 TaskClaimed!
        let claim_b = run_quorum_command(
            net_b.endpoint().unwrap(),
            &store_b,
            board_id,
            &peers,
            QuorumCommand::Claim {
                task_id: "msg_task1".into(),
                actor: "bob".into(),
                token_hash: "tok_b".into(),
                until_ms: now + 60_000,
                until_iso: "2026-12-21T20:00:00.000Z".into(),
            },
            now + 1000,
        )
        .await;
        assert!(matches!(claim_b, Err(QuorumError::TaskClaimed { .. })));

        // Shut down B and C -> A is now alone (1 of 3 < quorum 2) -> MUST fail with QuorumUnavailable!
        net_b.shutdown().await;
        net_c.shutdown().await;

        let claim_partitioned = run_quorum_command(
            net_a.endpoint().unwrap(),
            &store_a,
            board_id,
            &peers,
            QuorumCommand::Claim {
                task_id: "msg_task2".into(),
                actor: "alice".into(),
                token_hash: "tok_a2".into(),
                until_ms: now + 60_000,
                until_iso: "2026-12-21T20:00:00.000Z".into(),
            },
            now + 2000,
        )
        .await;
        assert!(matches!(
            claim_partitioned,
            Err(QuorumError::QuorumUnavailable {
                needed: 2,
                total: 3,
                ..
            })
        ));

        net_a.shutdown().await;
    }
}
