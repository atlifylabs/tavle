use std::sync::Arc;

use iroh::{
    Endpoint, PublicKey,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;
use tracing::{debug, warn};

use atlify_board_identity::{
    BoardKeyEpoch, IdentityKeypair, InviteTicket, SealedBoardKey,
    keys::{DOMAIN_SYNC_AUTH, verify_domain_signature_hex},
    open_sealed_key,
};
use atlify_board_network::ATLIFY_BOARD_SYNC_ALPN;
use atlify_board_protocol::{WireEnvelope, canonical_cbor_bytes};
use atlify_board_storage::{BoardInfo, IngestOutcome, Storage};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("network error: {0}")]
    Network(String),
    #[error("framing error: {0}")]
    Framing(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("auth error: {0}")]
    Auth(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub board_id: String,
    pub peer_endpoint: String,
    pub sent: usize,
    pub received: usize,
    pub quarantined: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum SyncFrame {
    Hello {
        board_id: String,
        sender_pubkey: String,
        sender_endpoint: String,
        heads: Vec<String>,
        event_ids: Vec<String>,
        auth_sig: String,
    },
    SyncDiff {
        board_id: String,
        want_ids: Vec<String>,
        envelopes: Vec<WireEnvelope>,
        #[serde(default)]
        responder_pubkey: Option<String>,
    },
    OfferDm {
        board_id: String,
        sender_pubkey: String,
        sender_endpoint: String,
        ticket_encoded: String,
        sealed_key: SealedBoardKey,
        initial_envelopes: Vec<WireEnvelope>,
        auth_sig: String,
    },
    PushEnvelopes {
        board_id: String,
        envelopes: Vec<WireEnvelope>,
    },
    Ack {
        applied: usize,
        quarantined: usize,
        missing_parents: Vec<String>,
    },
    Error {
        message: String,
    },
}

fn sync_auth_bytes(board_id: &str, sender_ep: &str, remote_ep: &str) -> Vec<u8> {
    format!("{board_id}|{sender_ep}|{remote_ep}").into_bytes()
}

async fn write_frame(
    send: &mut iroh::endpoint::SendStream,
    frame: &SyncFrame,
) -> Result<(), SyncError> {
    let bytes = canonical_cbor_bytes(frame).map_err(SyncError::Framing)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(SyncError::Framing("frame exceeds max size".into()));
    }
    let len = (bytes.len() as u32).to_be_bytes();
    send.write_all(&len)
        .await
        .map_err(|e| SyncError::Network(e.to_string()))?;
    send.write_all(&bytes)
        .await
        .map_err(|e| SyncError::Network(e.to_string()))?;
    Ok(())
}

async fn read_frame(recv: &mut iroh::endpoint::RecvStream) -> Result<SyncFrame, SyncError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| SyncError::Network(e.to_string()))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(SyncError::Framing(format!(
            "incoming sync frame too large: {len}"
        )));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| SyncError::Network(e.to_string()))?;
    ciborium::from_reader(buf.as_slice()).map_err(|e| SyncError::Framing(e.to_string()))
}

#[derive(Clone)]
pub struct SyncProtocolHandler {
    pub storage: Arc<Storage>,
    pub identity: Arc<IdentityKeypair>,
    pub board_events_tx: broadcast::Sender<String>,
}

impl std::fmt::Debug for SyncProtocolHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncProtocolHandler").finish()
    }
}

impl ProtocolHandler for SyncProtocolHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote_ep = connection.remote_id();
        let (mut send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(AcceptError::from_err)?;
        if let Err(e) = self.handle_session(remote_ep, &mut send, &mut recv).await {
            debug!("sync session with {remote_ep} ended with error: {e}");
            let _ = write_frame(
                &mut send,
                &SyncFrame::Error {
                    message: e.to_string(),
                },
            )
            .await;
        }
        let _ = send.finish();
        // Wait for the peer to receive the final Ack frame and close the connection cleanly.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), connection.closed()).await;
        Ok(())
    }
}

impl SyncProtocolHandler {
    async fn handle_session(
        &self,
        remote_ep: PublicKey,
        send: &mut iroh::endpoint::SendStream,
        recv: &mut iroh::endpoint::RecvStream,
    ) -> Result<(), SyncError> {
        let first = read_frame(recv).await?;
        match first {
            SyncFrame::Hello {
                board_id,
                sender_pubkey,
                sender_endpoint,
                heads: _,
                event_ids,
                auth_sig,
            } => {
                self.handle_sync_hello(
                    remote_ep,
                    send,
                    recv,
                    board_id,
                    sender_pubkey,
                    sender_endpoint,
                    event_ids,
                    auth_sig,
                )
                .await
            }
            SyncFrame::OfferDm {
                board_id,
                sender_pubkey,
                sender_endpoint,
                ticket_encoded,
                sealed_key,
                initial_envelopes,
                auth_sig,
            } => {
                self.handle_offer_dm(
                    remote_ep,
                    send,
                    board_id,
                    sender_pubkey,
                    sender_endpoint,
                    ticket_encoded,
                    sealed_key,
                    initial_envelopes,
                    auth_sig,
                )
                .await
            }
            _ => Err(SyncError::Framing("expected Hello or OfferDm frame".into())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_offer_dm(
        &self,
        remote_ep: PublicKey,
        send: &mut iroh::endpoint::SendStream,
        board_id: String,
        sender_pubkey: String,
        sender_endpoint: String,
        ticket_encoded: String,
        sealed_key: SealedBoardKey,
        initial_envelopes: Vec<WireEnvelope>,
        auth_sig: String,
    ) -> Result<(), SyncError> {
        if !board_id.starts_with("dm_") {
            return Err(SyncError::Auth(
                "OfferDm only permitted for dm_ boards".into(),
            ));
        }
        if sender_endpoint != remote_ep.to_string() {
            return Err(SyncError::Auth("sender_endpoint mismatch".into()));
        }
        let my_pubkey = self.identity.public_key_hex();
        let auth_payload = sync_auth_bytes(&board_id, &sender_endpoint, &my_pubkey);
        let alt_payload = sync_auth_bytes(&board_id, &sender_endpoint, "");
        if verify_domain_signature_hex(&sender_pubkey, DOMAIN_SYNC_AUTH, &auth_payload, &auth_sig)
            .is_err()
            && verify_domain_signature_hex(
                &sender_pubkey,
                DOMAIN_SYNC_AUTH,
                &alt_payload,
                &auth_sig,
            )
            .is_err()
        {
            return Err(SyncError::Auth("invalid DM offer signature".into()));
        }

        let ticket = InviteTicket::decode(ticket_encoded.trim())
            .map_err(|e| SyncError::Auth(format!("invalid DM ticket: {e}")))?;
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        ticket
            .verify(now_ms, Some(&my_pubkey))
            .map_err(|e| SyncError::Auth(format!("DM ticket verification failed: {e}")))?;
        if ticket.board_id != board_id || !ticket.private {
            return Err(SyncError::Auth("DM ticket board/privacy mismatch".into()));
        }
        if !ticket.inviter_pubkey.eq_ignore_ascii_case(&sender_pubkey) {
            return Err(SyncError::Auth("DM ticket inviter mismatch".into()));
        }
        if !ticket
            .invitee_pubkey
            .as_deref()
            .is_some_and(|pk| pk.eq_ignore_ascii_case(&my_pubkey))
        {
            return Err(SyncError::Auth(
                "DM ticket not addressed to this peer".into(),
            ));
        }

        // Open the X25519-sealed per-DM AES-256-GCM symmetric key (bound to board_id + epoch AAD,
        // only decryptable by this peer's secret key!)
        let epoch = ticket.key_epoch.max(1);
        let secret = open_sealed_key(&self.identity, &sealed_key, &board_id, epoch)
            .map_err(|e| SyncError::Auth(format!("cannot unseal DM key: {e}")))?;
        let board_key = BoardKeyEpoch { epoch, secret };

        // Record verified pubkey -> Iroh EndpointId mapping for future direct dials
        let _ = self.storage.set_meta(
            &format!("peer_ep:{}", sender_pubkey.to_ascii_lowercase()),
            &sender_endpoint,
        );

        let existing = self
            .storage
            .get_board(&board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        if existing.is_none() {
            let info = BoardInfo {
                board_id: board_id.clone(),
                name: ticket.board_name.clone(),
                creator_pubkey: ticket.inviter_pubkey.clone(),
                private: true,
                revocation_policy: "strict_drop".into(),
                current_epoch: epoch,
                blind_replica: false,
                created_at_ms: ticket.created_at_ms,
            };
            self.storage
                .upsert_board(&info)
                .map_err(|e| SyncError::Storage(e.to_string()))?;
            self.storage
                .put_board_key(&board_id, &board_key)
                .map_err(|e| SyncError::Storage(e.to_string()))?;
            // Persist pending join ticket so BoardEngine commits Bob's signed `member.joined` & joins the 2-party topic.
            let _ = self.storage.set_meta(
                &format!("dm_pending_join:{board_id}"),
                ticket_encoded.trim(),
            );
        } else if self
            .storage
            .current_board_key(&board_id)
            .ok()
            .flatten()
            .is_none()
        {
            let _ = self.storage.put_board_key(&board_id, &board_key);
        }

        // Record ONLY the sender as a peer of this 2-party DM board (never shared with other boards)
        let sender_boot = ticket
            .peers
            .iter()
            .find(|p| p.endpoint_id == sender_endpoint);
        let _ = self.storage.upsert_peer(&atlify_board_storage::BoardPeer {
            board_id: board_id.clone(),
            endpoint_id: sender_endpoint.clone(),
            relay_url: sender_boot.and_then(|p| p.relay_url.clone()),
            direct_addrs: sender_boot
                .map(|p| p.direct_addrs.clone())
                .unwrap_or_default(),
            last_seen_ms: now_ms,
            last_sync_ms: now_ms,
        });

        let (applied, quarantined) = self.ingest_batch(&board_id, initial_envelopes)?;
        let missing_parents = self
            .storage
            .missing_orphan_parents(&board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?;

        write_frame(
            send,
            &SyncFrame::Ack {
                applied,
                quarantined,
                missing_parents,
            },
        )
        .await?;

        let _ = self.board_events_tx.send(board_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_sync_hello(
        &self,
        remote_ep: PublicKey,
        send: &mut iroh::endpoint::SendStream,
        recv: &mut iroh::endpoint::RecvStream,
        board_id: String,
        sender_pubkey: String,
        sender_endpoint: String,
        event_ids: Vec<String>,
        auth_sig: String,
    ) -> Result<(), SyncError> {
        // Verify peer authenticated its identity key over (board_id, sender_ep, responder_ep).
        // Note: we bind to the actual QUIC-verified `remote_ep` so endpoint spoofing is impossible.
        if sender_endpoint != remote_ep.to_string() {
            return Err(SyncError::Auth("sender_endpoint mismatch".into()));
        }
        let auth_payload =
            sync_auth_bytes(&board_id, &sender_endpoint, &self.identity.public_key_hex());
        // Verify signature (fallback check over board_id|sender_ep if peer didn't know our identity pubkey yet)
        let alt_payload = sync_auth_bytes(&board_id, &sender_endpoint, "");
        if verify_domain_signature_hex(&sender_pubkey, DOMAIN_SYNC_AUTH, &auth_payload, &auth_sig)
            .is_err()
            && verify_domain_signature_hex(
                &sender_pubkey,
                DOMAIN_SYNC_AUTH,
                &alt_payload,
                &auth_sig,
            )
            .is_err()
        {
            return Err(SyncError::Auth("invalid sync handshake signature".into()));
        }

        // Remember verified peer pubkey -> Iroh EndpointId mapping for direct 1-to-1 DM routing
        let _ = self.storage.set_meta(
            &format!("peer_ep:{}", sender_pubkey.to_ascii_lowercase()),
            &sender_endpoint,
        );

        // Check we know this board locally
        if self
            .storage
            .get_board(&board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?
            .is_none()
        {
            return Err(SyncError::Auth(format!("unknown board {board_id}")));
        }

        // Compute symmetric diff:
        // 1. Events we want from the initiator
        let mut want_ids = self
            .storage
            .missing_event_ids(&board_id, &event_ids)
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        let orphan_missing = self
            .storage
            .missing_orphan_parents(&board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        for mid in orphan_missing {
            if !want_ids.contains(&mid) {
                want_ids.push(mid);
            }
        }

        // 2. Events we have that initiator lacks (ordered topologically so parents arrive first!)
        let remote_set: std::collections::HashSet<&str> =
            event_ids.iter().map(String::as_str).collect();
        let all_local = self
            .storage
            .all_envelopes_topo(&board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        let envelopes_to_send: Vec<WireEnvelope> = all_local
            .into_iter()
            .filter(|e| !remote_set.contains(e.event_id()))
            .collect();

        write_frame(
            send,
            &SyncFrame::SyncDiff {
                board_id: board_id.clone(),
                want_ids,
                envelopes: envelopes_to_send,
                responder_pubkey: Some(self.identity.public_key_hex()),
            },
        )
        .await?;

        // Receive pushed envelopes from initiator
        let push = read_frame(recv).await?;
        let SyncFrame::PushEnvelopes { envelopes, .. } = push else {
            return Err(SyncError::Framing("expected PushEnvelopes frame".into()));
        };

        let (applied, quarantined) = self.ingest_batch(&board_id, envelopes)?;
        let missing_parents = self
            .storage
            .missing_orphan_parents(&board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?;

        // Record peer sync timestamp
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let _ = self.storage.upsert_peer(&atlify_board_storage::BoardPeer {
            board_id: board_id.clone(),
            endpoint_id: remote_ep.to_string(),
            relay_url: None,
            direct_addrs: vec![],
            last_seen_ms: now_ms,
            last_sync_ms: now_ms,
        });

        write_frame(
            send,
            &SyncFrame::Ack {
                applied,
                quarantined,
                missing_parents,
            },
        )
        .await?;

        if applied > 0 {
            let _ = self.board_events_tx.send(board_id);
        }
        Ok(())
    }

    fn ingest_batch(
        &self,
        board_id: &str,
        envelopes: Vec<WireEnvelope>,
    ) -> Result<(usize, usize), SyncError> {
        let mut applied = 0usize;
        let mut quarantined = 0usize;
        for env in envelopes {
            if env.board_id() != board_id {
                continue;
            }
            match self.storage.ingest_envelope(&env, Some(&self.identity)) {
                Ok(IngestOutcome::Applied { applied_ids, .. }) => {
                    applied += applied_ids.len();
                }
                Ok(IngestOutcome::StoredBlind { .. }) => {
                    applied += 1;
                }
                Ok(IngestOutcome::Quarantined { .. }) => {
                    quarantined += 1;
                }
                Ok(IngestOutcome::Duplicate) => {}
                Err(e) => {
                    warn!(
                        "rejecting invalid/unauthorized synced event {}: {e}",
                        env.event_id()
                    );
                }
            }
        }
        Ok((applied, quarantined))
    }
}

/// Actively perform bidirectional DAG anti-entropy synchronization with `peer_ep` over `/atlify-board/sync/1`.
pub async fn sync_board_with_peer(
    endpoint: &Endpoint,
    storage: &Storage,
    identity: &IdentityKeypair,
    board_id: &str,
    peer_ep: PublicKey,
    board_events_tx: &broadcast::Sender<String>,
) -> Result<SyncResult, SyncError> {
    if peer_ep == endpoint.id() {
        return Ok(SyncResult {
            board_id: board_id.to_string(),
            peer_endpoint: peer_ep.to_string(),
            sent: 0,
            received: 0,
            quarantined: 0,
        });
    }

    let conn = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        endpoint.connect(peer_ep, ATLIFY_BOARD_SYNC_ALPN),
    )
    .await
    .map_err(|_| SyncError::Network(format!("connect timeout to {peer_ep}")))?
    .map_err(|e| SyncError::Network(format!("connect failed to {peer_ep}: {e}")))?;

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| SyncError::Network(e.to_string()))?;

    let heads = storage
        .current_heads(board_id)
        .map_err(|e| SyncError::Storage(e.to_string()))?;
    let event_ids = storage
        .list_event_ids(board_id)
        .map_err(|e| SyncError::Storage(e.to_string()))?;
    let own_ep = endpoint.id().to_string();
    let auth_payload = sync_auth_bytes(board_id, &own_ep, "");
    let auth_sig = identity.sign_domain_hex(DOMAIN_SYNC_AUTH, &auth_payload);

    write_frame(
        &mut send,
        &SyncFrame::Hello {
            board_id: board_id.to_string(),
            sender_pubkey: identity.public_key_hex(),
            sender_endpoint: own_ep,
            heads,
            event_ids,
            auth_sig,
        },
    )
    .await?;

    let diff = read_frame(&mut recv).await?;
    let (want_ids, incoming_envelopes, responder_pubkey) = match diff {
        SyncFrame::SyncDiff {
            want_ids,
            envelopes,
            responder_pubkey,
            ..
        } => (want_ids, envelopes, responder_pubkey),
        SyncFrame::Error { message } => return Err(SyncError::Auth(message)),
        other => {
            return Err(SyncError::Framing(format!(
                "unexpected frame from peer: {other:?}"
            )));
        }
    };
    if let Some(rpk) = responder_pubkey {
        let _ = storage.set_meta(
            &format!("peer_ep:{}", rpk.to_ascii_lowercase()),
            &peer_ep.to_string(),
        );
    }

    let mut received = 0usize;
    let mut quarantined = 0usize;
    for env in incoming_envelopes {
        if env.board_id() != board_id {
            continue;
        }
        match storage.ingest_envelope(&env, Some(identity)) {
            Ok(IngestOutcome::Applied { applied_ids, .. }) => received += applied_ids.len(),
            Ok(IngestOutcome::StoredBlind { .. }) => received += 1,
            Ok(IngestOutcome::Quarantined { .. }) => quarantined += 1,
            Ok(IngestOutcome::Duplicate) => {}
            Err(e) => {
                warn!(
                    "rejected invalid event {} from {peer_ep}: {e}",
                    env.event_id()
                );
            }
        }
    }

    // Send requested envelopes in topological order so remote ingests ancestors first!
    let want_set: std::collections::HashSet<&str> = want_ids.iter().map(String::as_str).collect();
    let envelopes_to_push: Vec<WireEnvelope> = if want_set.is_empty() {
        vec![]
    } else {
        storage
            .all_envelopes_topo(board_id)
            .map_err(|e| SyncError::Storage(e.to_string()))?
            .into_iter()
            .filter(|e| want_set.contains(e.event_id()))
            .collect()
    };
    let sent = envelopes_to_push.len();

    write_frame(
        &mut send,
        &SyncFrame::PushEnvelopes {
            board_id: board_id.to_string(),
            envelopes: envelopes_to_push,
        },
    )
    .await?;
    let _ = send.finish();

    let _ack = read_frame(&mut recv).await?;
    conn.close(0u32.into(), b"sync_done");

    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let _ = storage.upsert_peer(&atlify_board_storage::BoardPeer {
        board_id: board_id.to_string(),
        endpoint_id: peer_ep.to_string(),
        relay_url: None,
        direct_addrs: vec![],
        last_seen_ms: now_ms,
        last_sync_ms: now_ms,
    });

    if received > 0 {
        let _ = board_events_tx.send(board_id.to_string());
    }

    Ok(SyncResult {
        board_id: board_id.to_string(),
        peer_endpoint: peer_ep.to_string(),
        sent,
        received,
        quarantined,
    })
}

/// Deliver a private, X25519-sealed 2-party DM offer directly to `peer_ep` over authenticated 1-to-1 QUIC.
pub async fn offer_dm_to_peer(
    endpoint: &Endpoint,
    storage: &Storage,
    identity: &IdentityKeypair,
    board_id: &str,
    peer_ep: PublicKey,
    ticket_encoded: String,
    sealed_key: SealedBoardKey,
) -> Result<SyncResult, SyncError> {
    if peer_ep == endpoint.id() {
        return Err(SyncError::Auth("cannot offer DM to self".into()));
    }
    let conn = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        endpoint.connect(peer_ep, ATLIFY_BOARD_SYNC_ALPN),
    )
    .await
    .map_err(|_| SyncError::Network(format!("connect timeout to {peer_ep}")))?
    .map_err(|e| SyncError::Network(format!("connect failed to {peer_ep}: {e}")))?;

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| SyncError::Network(e.to_string()))?;

    let initial_envelopes = storage
        .all_envelopes_topo(board_id)
        .map_err(|e| SyncError::Storage(e.to_string()))?;
    let sent = initial_envelopes.len();
    let own_ep = endpoint.id().to_string();
    let auth_payload = sync_auth_bytes(board_id, &own_ep, "");
    let auth_sig = identity.sign_domain_hex(DOMAIN_SYNC_AUTH, &auth_payload);

    write_frame(
        &mut send,
        &SyncFrame::OfferDm {
            board_id: board_id.to_string(),
            sender_pubkey: identity.public_key_hex(),
            sender_endpoint: own_ep,
            ticket_encoded,
            sealed_key,
            initial_envelopes,
            auth_sig,
        },
    )
    .await?;
    let _ = send.finish();

    let resp = read_frame(&mut recv).await?;
    conn.close(0u32.into(), b"dm_offer_done");

    match resp {
        SyncFrame::Ack { quarantined, .. } => Ok(SyncResult {
            board_id: board_id.to_string(),
            peer_endpoint: peer_ep.to_string(),
            sent,
            received: 0,
            quarantined,
        }),
        SyncFrame::Error { message } => Err(SyncError::Auth(message)),
        other => Err(SyncError::Framing(format!(
            "unexpected OfferDm response: {other:?}"
        ))),
    }
}
