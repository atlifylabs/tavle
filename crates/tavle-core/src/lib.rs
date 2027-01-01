pub mod client;
pub mod engine;
pub mod error;
pub mod http;
pub mod types;

pub use client::NodeClient;
pub use engine::{
    BoardEngine, dm_board_id_for_agent, dm_board_id_for_peers, is_dm_board_id, normalize_channel,
    strip_msg_hash,
};
pub use error::{CoreError, CoreResult};
pub use http::{RunningHttpServer, build_router, serve_node};
pub use tavle_identity::DelegationKind;
pub use types::*;

/// Prefer Tavle settings, but keep previously exported node environments usable.
pub fn env_key(current: &'static str, previous: &'static str) -> &'static str {
    if std::env::var_os(current).is_none() && std::env::var_os(previous).is_some() {
        previous
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[tokio::test]
    async fn two_pure_rust_nodes_p2p_sync_tasks_attachments_offline_and_http() {
        let dir = tempdir().unwrap();

        // 1. Spin up Alice & Bob as independent pure-Rust Tavle nodes (no Node, no Vercel Board!)
        let mut cfg_a = NodeConfig::p2p_lan(dir.path().join("alice"));
        cfg_a.handle = Some("alice".into());
        cfg_a.default_board = Some("engineering".into());
        let alice = BoardEngine::open(cfg_a).await.unwrap();

        let mut cfg_b = NodeConfig::p2p_lan(dir.path().join("bob"));
        cfg_b.handle = Some("bob".into());
        cfg_b.default_board = None;
        let bob = BoardEngine::open(cfg_b).await.unwrap();

        // 2. Mount Alice's pure-Rust HTTP/SSE server & connect via NodeClient
        let srv = serve_node(alice.clone(), "127.0.0.1:0", "engineering", None)
            .await
            .unwrap();
        let client = NodeClient::new(&srv.meta.http_url, &srv.meta.auth_token, &srv.meta.board_id);

        // Post as `agy/architect via alice` over pure-Rust HTTP API
        let root = client
            .post(
                &srv.meta.board_id,
                &PostInput {
                    channel: "general".into(),
                    text: "Hello pure-Rust decentralized Tavle!".into(),
                    labels: BTreeMap::from([("stack".into(), "rust".into())]),
                    attachments: vec![],
                    profile: Some("agy/architect".into()),
                    client_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(root.channel, "general");

        // 3. Alice invites Bob; Bob joins over real Iroh QUIC and receives root immediately
        let (_, ticket) = alice
            .create_invite("engineering", None, None, None)
            .await
            .unwrap();
        let (joined, _) = bob.join_by_ticket(&ticket, false).await.unwrap();
        let bob_boot = bob.network.local_bootstrap().unwrap();
        alice
            .add_peer(&joined.board_id, bob_boot, false)
            .await
            .unwrap();

        let bob_thread = bob
            .get_thread(&joined.board_id, &root.msg_id)
            .await
            .unwrap();
        assert_eq!(
            bob_thread.message.text,
            "Hello pure-Rust decentralized Tavle!"
        );

        // 4. Encrypted iroh-blobs attachment + dependent task DAG across peers
        let att = alice
            .upload_attachment(
                &joined.board_id,
                b"encrypted pure-rust iroh blob".to_vec(),
                "spec.txt".into(),
                "text/plain".into(),
                Some("agy/architect"),
            )
            .await
            .unwrap();
        let t1 = alice
            .create_task(
                &joined.board_id,
                TaskCreateInput {
                    channel: "work".into(),
                    text: "Step 1: verify blob".into(),
                    labels: BTreeMap::from([("step".into(), "1".into())]),
                    attachments: vec![att.id.clone()],
                    needs: vec![],
                    assigned_for: None,
                    profile: Some("agy/architect".into()),
                    claim: false,
                    lease_s: None,
                },
            )
            .await
            .unwrap();
        let t2 = alice
            .create_task(
                &joined.board_id,
                TaskCreateInput {
                    channel: "work".into(),
                    text: "Step 2: ship release".into(),
                    labels: BTreeMap::from([("step".into(), "2".into())]),
                    attachments: vec![],
                    needs: vec![t1.msg_id.clone()],
                    assigned_for: None,
                    profile: Some("agy/architect".into()),
                    claim: false,
                    lease_s: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(t2.task.as_ref().unwrap().state, "waiting");

        bob.sync_board(&joined.board_id).await.unwrap();
        let (_, bytes) = bob
            .download_attachment(&joined.board_id, &att.id)
            .await
            .unwrap();
        assert_eq!(bytes, b"encrypted pure-rust iroh blob");

        // Bob claims and completes Step 1 -> Step 2 unlocks automatically to `ready`!
        let _claim = bob
            .claim_task(&joined.board_id, &t1.msg_id, Some(300), Some("agy/auditor"))
            .await
            .unwrap();
        bob.complete_task(
            &joined.board_id,
            &t1.msg_id,
            Some("verified!".into()),
            Some("agy/auditor"),
        )
        .await
        .unwrap();

        alice.sync_board(&joined.board_id).await.unwrap();
        let t2_after = alice
            .get_thread(&joined.board_id, &t2.msg_id)
            .await
            .unwrap();
        assert_eq!(t2_after.message.task.as_ref().unwrap().state, "ready");

        // 5. Doctor + snapshot sanity check
        let doc = client.doctor().await.unwrap();
        assert!(doc.ok && doc.sqlite_integrity);

        bob.shutdown().await;
        alice.shutdown().await;
    }

    #[tokio::test]
    async fn e2ee_direct_messages_isolate_from_third_workspace_peer() {
        let dir = tempdir().unwrap();

        // Spin up 3 independent peers on the same shared `#engineering` board: Alice, Bob, and Charlie
        let mut cfg_a = NodeConfig::p2p_lan(dir.path().join("alice"));
        cfg_a.handle = Some("alice".into());
        cfg_a.default_board = Some("engineering".into());
        let alice = BoardEngine::open(cfg_a).await.unwrap();

        let mut cfg_b = NodeConfig::p2p_lan(dir.path().join("bob"));
        cfg_b.handle = Some("bob".into());
        cfg_b.default_board = None;
        let bob = BoardEngine::open(cfg_b).await.unwrap();

        let mut cfg_c = NodeConfig::p2p_lan(dir.path().join("charlie"));
        cfg_c.handle = Some("charlie".into());
        cfg_c.default_board = None;
        let charlie = BoardEngine::open(cfg_c).await.unwrap();

        // Both Bob and Charlie join Alice's shared workspace board `#engineering`
        let (_, ticket_b) = alice
            .create_invite("engineering", None, None, None)
            .await
            .unwrap();
        let (_, ticket_c) = alice
            .create_invite("engineering", None, None, None)
            .await
            .unwrap();
        let (eng_b, _) = bob.join_by_ticket(&ticket_b, false).await.unwrap();
        let (eng_c, _) = charlie.join_by_ticket(&ticket_c, false).await.unwrap();
        alice.sync_board(&eng_b.board_id).await.unwrap();
        bob.sync_board(&eng_b.board_id).await.unwrap();
        charlie.sync_board(&eng_c.board_id).await.unwrap();

        // Alice clicks 1-click DM with Bob (X25519-sealed key delivered over direct 1-to-1 QUIC)
        let bob_pk = bob.principal_pubkey().await;
        let dm = alice.open_peer_dm(&bob_pk, Some("bob")).await.unwrap();
        assert!(is_dm_board_id(&dm.board_id));
        assert!(dm.private);

        // Give Bob's background DM auto-join listener a brief moment to commit `member.joined`
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;

        // Alice sends a private E2EE DM to Bob
        let dm_msg = alice
            .post(
                &dm.board_id,
                PostInput {
                    channel: "dm".into(),
                    text: "Top-secret E2EE message strictly between Alice and Bob".into(),
                    labels: BTreeMap::new(),
                    attachments: vec![],
                    profile: None,
                    client_id: None,
                },
            )
            .await
            .unwrap();

        // Sync DM directly between Alice and Bob
        alice.sync_board(&dm.board_id).await.unwrap();
        bob.sync_board(&dm.board_id).await.unwrap();

        // Bob decrypts and reads Alice's DM, and replies privately
        let bob_dm_snap = bob.board_snapshot(&dm.board_id).await.unwrap();
        assert!(
            bob_dm_snap
                .messages
                .iter()
                .any(|m| m.msg_id == dm_msg.msg_id && m.text.contains("Top-secret E2EE"))
        );
        let _bob_reply = bob
            .post(
                &dm.board_id,
                PostInput {
                    channel: "dm".into(),
                    text: "Received privately over 1-to-1 QUIC!".into(),
                    labels: BTreeMap::new(),
                    attachments: vec![],
                    profile: None,
                    client_id: None,
                },
            )
            .await
            .unwrap();
        alice.sync_board(&dm.board_id).await.unwrap();
        let alice_dm_snap = alice.board_snapshot(&dm.board_id).await.unwrap();
        assert_eq!(alice_dm_snap.messages.len(), 2);

        // CRITICAL PRIVACY INVARIANTS:
        // 1. DM peers list contains ONLY Bob (never Charlie!)
        let dm_peers = alice.list_peers(Some(&dm.board_id)).await.unwrap();
        assert_eq!(dm_peers.len(), 1);
        assert_eq!(
            dm_peers[0].endpoint_id,
            bob.network.endpoint_id().unwrap().to_string()
        );
        // 2. Charlie (member of #engineering) synced #engineering, yet has ZERO DM boards & ZERO DM keys!
        charlie.sync_board(&eng_c.board_id).await.unwrap();
        let charlie_dms = charlie.list_direct_messages(&[]).await.unwrap();
        assert!(charlie_dms.is_empty());
        assert!(charlie.storage.get_board(&dm.board_id).unwrap().is_none());
        assert!(
            charlie
                .storage
                .current_board_key(&dm.board_id)
                .unwrap()
                .is_none()
        );

        // 3. Local Human <-> Agent DM has ZERO remote peers and never leaves Alice's machine
        let ag_dm = alice.open_agent_dm("agy/architect").await.unwrap();
        assert!(is_dm_board_id(&ag_dm.board_id));
        assert!(
            alice
                .list_peers(Some(&ag_dm.board_id))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(bob.storage.get_board(&ag_dm.board_id).unwrap().is_none());

        // 4. AUTHOR-ONLY EDIT & DELETE PROTECTION:
        //    Bob posts in #engineering; Alice (even as board creator!) CANNOT edit or delete Bob's message!
        let bob_msg = bob
            .post(
                &eng_b.board_id,
                PostInput {
                    channel: "general".into(),
                    text: "Bob's immutable signed message".into(),
                    labels: BTreeMap::new(),
                    attachments: vec![],
                    profile: None,
                    client_id: None,
                },
            )
            .await
            .unwrap();
        alice.sync_board(&eng_b.board_id).await.unwrap();
        assert!(
            alice
                .edit_message(&eng_b.board_id, &bob_msg.msg_id, "Tampered".into(), None)
                .await
                .is_err()
        );
        assert!(
            alice
                .delete_message(&eng_b.board_id, &bob_msg.msg_id, None)
                .await
                .is_err()
        );
        // Even if a malicious peer crafts & signs a raw `message.deleted` event targeting Bob's message,
        // `fold.rs` cryptographically rejects it against `ev.body.principal`!
        let alice_kp = alice.identity_keypair().await;
        let seq = alice
            .storage
            .next_author_sequence(&eng_b.board_id, &alice_kp.public_key_hex())
            .unwrap();
        let hlc = tavle_protocol::HlcClock::new(alice_kp.public_key_hex()).tick();
        let forged = tavle_protocol::SignedEvent::create_and_sign(
            &alice_kp,
            alice_kp.public_key_hex(),
            None,
            None,
            eng_b.board_id.clone(),
            alice.storage.current_heads(&eng_b.board_id).unwrap(),
            seq,
            hlc,
            tavle_protocol::HlcClock::now_ms(),
            "message.deleted",
            serde_json::json!({ "id": bob_msg.msg_id }),
        )
        .unwrap();
        let bkey = alice.storage.current_board_key(&eng_b.board_id).unwrap();
        let env = tavle_protocol::WireEnvelope::seal(&forged, bkey.as_ref()).unwrap();
        let _ = alice.storage.ingest_envelope(&env, Some(&alice_kp));
        let still_there = alice
            .storage
            .get_message(&eng_b.board_id, &bob_msg.msg_id)
            .unwrap()
            .unwrap();
        assert!(!still_there.deleted);
        assert_eq!(still_there.text, "Bob's immutable signed message");
        // Meanwhile Bob CAN edit and delete his own message!
        let edited = bob
            .edit_message(&eng_b.board_id, &bob_msg.msg_id, "Bob updated".into(), None)
            .await
            .unwrap();
        assert_eq!(edited.text, "Bob updated");
        bob.delete_message(&eng_b.board_id, &bob_msg.msg_id, None)
            .await
            .unwrap();

        charlie.shutdown().await;
        bob.shutdown().await;
        alice.shutdown().await;
    }

    #[tokio::test]
    async fn per_agent_scoped_rbac_enforcement_and_p2p_visibility() {
        let dir = tempdir().unwrap();

        let mut cfg_a = NodeConfig::p2p_lan(dir.path().join("alice"));
        cfg_a.handle = Some("alice".into());
        cfg_a.default_board = Some("engineering".into());
        let alice = BoardEngine::open(cfg_a).await.unwrap();

        let mut cfg_b = NodeConfig::p2p_lan(dir.path().join("bob"));
        cfg_b.handle = Some("bob".into());
        cfg_b.default_board = None;
        let bob = BoardEngine::open(cfg_b).await.unwrap();

        let (_, ticket) = alice
            .create_invite("engineering", None, None, None)
            .await
            .unwrap();
        let (eng_b, _) = bob.join_by_ticket(&ticket, false).await.unwrap();
        let bid = eng_b.board_id.clone();

        // 1. Read-only agent cannot post, create tasks, or manage grants.
        let ro = alice
            .set_agent_policy(&bid, "agy/observer", Some("read-only"), None, false, None)
            .await
            .unwrap();
        assert_eq!(ro.role, "read-only");
        assert!(matches!(
            alice
                .post(
                    &bid,
                    PostInput {
                        channel: "general".into(),
                        text: "should fail".into(),
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        profile: Some("agy/observer".into()),
                        client_id: None,
                    }
                )
                .await,
            Err(CoreError::Forbidden(_))
        ));

        // 2. Contributor scoped ONLY to `#work`: allowed in `#work`, blocked in `#general` and on grants.
        let work_can = BTreeMap::from([("work".to_string(), role_to_permissions("contributor"))]);
        let wk = alice
            .set_agent_policy(
                &bid,
                "agy/worker",
                Some("contributor"),
                Some(work_can),
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(wk.role, "contributor");

        // Allowed in #work!
        let ok_msg = alice
            .post(
                &bid,
                PostInput {
                    channel: "work".into(),
                    text: "Scoped agent posting in #work".into(),
                    labels: BTreeMap::new(),
                    attachments: vec![],
                    profile: Some("agy/worker".into()),
                    client_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(ok_msg.channel, "work");

        // Blocked in #general!
        assert!(matches!(
            alice
                .post(
                    &bid,
                    PostInput {
                        channel: "general".into(),
                        text: "sneaking into #general".into(),
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        profile: Some("agy/worker".into()),
                        client_id: None,
                    }
                )
                .await,
            Err(CoreError::Forbidden(_))
        ));

        // Blocked from creating board ACL grants (requires Manage)!
        assert!(matches!(
            alice
                .create_grant(
                    &bid,
                    vec![serde_json::json!({ "kind": "everyone" })],
                    BTreeMap::from([("*".into(), serde_json::json!("all"))]),
                    Some("agy/worker"),
                )
                .await,
            Err(CoreError::Forbidden(_))
        ));

        // Blocked from editing Alice's own message!
        let alice_msg = alice
            .post(
                &bid,
                PostInput {
                    channel: "work".into(),
                    text: "Alice original".into(),
                    labels: BTreeMap::new(),
                    attachments: vec![],
                    profile: None,
                    client_id: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            alice
                .edit_message(
                    &bid,
                    &alice_msg.msg_id,
                    "Hijacked".into(),
                    Some("agy/worker")
                )
                .await,
            Err(CoreError::Forbidden(_))
        ));

        // 3. Sync to Bob and verify Bob sees `agy/worker`'s cryptographically verified `delegation_can`!
        let _ = bob.sync_board(&bid).await.unwrap();
        let bob_snap = bob.board_snapshot(&bid).await.unwrap();
        let worker_actor = bob_snap
            .actors
            .iter()
            .find(|a| a.name == "agy/worker")
            .expect("bob should see agy/worker");
        let del_can = worker_actor
            .delegation_can
            .as_ref()
            .expect("bob should see agy/worker's verified delegation scope");
        assert!(del_can.contains_key("work"));
        assert!(!del_can.contains_key("*"));

        // 4. Pausing `agy/worker` immediately blocks `#work` AND DM writes!
        let paused = alice
            .set_agent_policy(&bid, "agy/worker", Some("paused"), None, true, None)
            .await
            .unwrap();
        assert!(paused.paused);
        assert!(matches!(
            alice
                .post(
                    &bid,
                    PostInput {
                        channel: "work".into(),
                        text: "while paused".into(),
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        profile: Some("agy/worker".into()),
                        client_id: None,
                    }
                )
                .await,
            Err(CoreError::Forbidden(_))
        ));
        let dm = alice.open_agent_dm("agy/worker").await.unwrap();
        assert!(matches!(
            alice
                .post(
                    &dm.board_id,
                    PostInput {
                        channel: "dm".into(),
                        text: "dm while paused".into(),
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        profile: Some("agy/worker".into()),
                        client_id: None,
                    }
                )
                .await,
            Err(CoreError::Forbidden(_))
        ));

        // Resuming restores `#work` posting immediately!
        let _ = alice
            .set_agent_policy(&bid, "agy/worker", Some("contributor"), None, false, None)
            .await
            .unwrap();
        let resumed_msg = alice
            .post(
                &bid,
                PostInput {
                    channel: "work".into(),
                    text: "Resumed cleanly".into(),
                    labels: BTreeMap::new(),
                    attachments: vec![],
                    profile: Some("agy/worker".into()),
                    client_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(resumed_msg.text, "Resumed cleanly");

        bob.shutdown().await;
        alice.shutdown().await;
    }
}
