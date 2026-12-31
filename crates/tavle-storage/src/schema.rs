use rusqlite::Connection;

pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 5000;

        -- Immutable board metadata & keys
        CREATE TABLE IF NOT EXISTS boards (
            board_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            creator_pubkey TEXT NOT NULL,
            private INTEGER NOT NULL DEFAULT 1,
            revocation_policy TEXT NOT NULL DEFAULT 'strict_drop',
            current_epoch INTEGER NOT NULL DEFAULT 1,
            blind_replica INTEGER NOT NULL DEFAULT 0,
            created_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS board_keys (
            board_id TEXT NOT NULL,
            epoch INTEGER NOT NULL,
            secret_hex TEXT NOT NULL,
            PRIMARY KEY (board_id, epoch)
        );

        -- Immutable signed event DAG log (source of truth)
        CREATE TABLE IF NOT EXISTS events (
            event_id TEXT PRIMARY KEY,
            board_id TEXT NOT NULL,
            author_pubkey TEXT NOT NULL,
            principal_pubkey TEXT NOT NULL,
            event_type TEXT NOT NULL,
            hlc_wall_ms INTEGER NOT NULL,
            hlc_logical INTEGER NOT NULL,
            timestamp_ms INTEGER NOT NULL,
            sequence INTEGER NOT NULL,
            parents_json TEXT NOT NULL,
            event_cbor BLOB NOT NULL,
            envelope_cbor BLOB NOT NULL,
            key_epoch INTEGER NOT NULL DEFAULT 0,
            decrypted INTEGER NOT NULL DEFAULT 1,
            local_seq INTEGER NOT NULL UNIQUE
        );
        CREATE INDEX IF NOT EXISTS idx_events_board_seq ON events(board_id, local_seq);
        CREATE INDEX IF NOT EXISTS idx_events_board_hlc ON events(board_id, hlc_wall_ms, hlc_logical, event_id);

        CREATE TABLE IF NOT EXISTS event_parents (
            board_id TEXT NOT NULL,
            event_id TEXT NOT NULL,
            parent_id TEXT NOT NULL,
            PRIMARY KEY (event_id, parent_id)
        );
        CREATE INDEX IF NOT EXISTS idx_event_parents_parent ON event_parents(board_id, parent_id);

        -- Quarantine buffer for out-of-order events waiting for missing parents
        CREATE TABLE IF NOT EXISTS orphans (
            event_id TEXT PRIMARY KEY,
            board_id TEXT NOT NULL,
            parents_json TEXT NOT NULL,
            envelope_cbor BLOB NOT NULL,
            received_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_orphans_board ON orphans(board_id);

        -- Known peers per board
        CREATE TABLE IF NOT EXISTS board_peers (
            board_id TEXT NOT NULL,
            endpoint_id TEXT NOT NULL,
            relay_url TEXT,
            direct_addrs_json TEXT NOT NULL DEFAULT '[]',
            last_seen_ms INTEGER NOT NULL DEFAULT 0,
            last_sync_ms INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (board_id, endpoint_id)
        );

        -- Local node metadata & monotonic counters
        CREATE TABLE IF NOT EXISTS local_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        -- ============================================================
        -- Materialized state tables (100% rebuildable from `events`)
        -- ============================================================

        CREATE TABLE IF NOT EXISTS mat_members (
            board_id TEXT NOT NULL,
            pubkey TEXT NOT NULL,
            handle TEXT NOT NULL,
            invited_by TEXT,
            joined_at_event TEXT NOT NULL,
            initial_can_json TEXT NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0,
            revoked_at_event TEXT,
            PRIMARY KEY (board_id, pubkey)
        );

        CREATE TABLE IF NOT EXISTS mat_channels (
            board_id TEXT NOT NULL,
            path TEXT NOT NULL,
            last_seq INTEGER NOT NULL DEFAULT 0,
            message_count INTEGER NOT NULL DEFAULT 0,
            thread_count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (board_id, path)
        );

        CREATE TABLE IF NOT EXISTS mat_channel_renames (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            board_id TEXT NOT NULL,
            from_path TEXT NOT NULL,
            to_path TEXT NOT NULL,
            topo_rank INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS mat_messages (
            msg_id TEXT PRIMARY KEY,
            event_id TEXT NOT NULL UNIQUE,
            board_id TEXT NOT NULL,
            channel TEXT NOT NULL,
            text TEXT NOT NULL,
            re TEXT,
            reply_to TEXT,
            thread_key TEXT NOT NULL,
            labels_json TEXT NOT NULL,
            reactions_json TEXT NOT NULL,
            by_actor TEXT NOT NULL,
            by_principal TEXT NOT NULL,
            by_profile TEXT,
            no_sync INTEGER NOT NULL DEFAULT 0,
            origin_json TEXT,
            from_sync TEXT,
            created_at TEXT NOT NULL,
            edited_at TEXT,
            deleted INTEGER NOT NULL DEFAULT 0,
            undelivered_json TEXT NOT NULL DEFAULT '{}',
            attachments_json TEXT NOT NULL DEFAULT '[]',
            links_json TEXT NOT NULL DEFAULT '[]',
            schedule_json TEXT,
            task_json TEXT,
            blind INTEGER NOT NULL DEFAULT 0,
            platform_text INTEGER NOT NULL DEFAULT 0,
            client_id TEXT,
            imported_by TEXT,
            version INTEGER NOT NULL DEFAULT 1,
            revision INTEGER NOT NULL DEFAULT 1,
            topo_rank INTEGER NOT NULL,
            local_seq INTEGER NOT NULL,
            last_activity_rank INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_mat_messages_board_channel ON mat_messages(board_id, channel, topo_rank);
        CREATE INDEX IF NOT EXISTS idx_mat_messages_board_re ON mat_messages(board_id, re, topo_rank);
        CREATE INDEX IF NOT EXISTS idx_mat_messages_board_client ON mat_messages(board_id, client_id);
        CREATE INDEX IF NOT EXISTS idx_mat_messages_board_thread ON mat_messages(board_id, thread_key);
        CREATE INDEX IF NOT EXISTS idx_mat_messages_board_activity ON mat_messages(board_id, last_activity_rank, msg_id);

        CREATE VIRTUAL TABLE IF NOT EXISTS mat_messages_fts USING fts5(
            msg_id UNINDEXED,
            board_id UNINDEXED,
            text,
            tokenize = 'unicode61'
        );

        CREATE TABLE IF NOT EXISTS mat_actors (
            board_id TEXT NOT NULL,
            actor_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            handle TEXT NOT NULL,
            name TEXT NOT NULL,
            avatar TEXT,
            via_json TEXT,
            platform TEXT,
            person TEXT,
            host INTEGER NOT NULL DEFAULT 0,
            verified INTEGER NOT NULL DEFAULT 0,
            delegation_can_json TEXT,
            PRIMARY KEY (board_id, actor_id)
        );
        CREATE INDEX IF NOT EXISTS idx_mat_actors_handle ON mat_actors(board_id, handle COLLATE NOCASE);

        CREATE TABLE IF NOT EXISTS mat_attachments (
            board_id TEXT NOT NULL,
            attachment_id TEXT NOT NULL,
            blake3_hash TEXT NOT NULL,
            name TEXT NOT NULL,
            mime_type TEXT NOT NULL,
            size INTEGER NOT NULL,
            uploaded_by TEXT,
            blob_key_hex TEXT,
            blob_nonce_hex TEXT,
            PRIMARY KEY (board_id, attachment_id)
        );

        CREATE TABLE IF NOT EXISTS mat_grants (
            board_id TEXT NOT NULL,
            grant_id TEXT NOT NULL,
            principals_json TEXT NOT NULL,
            can_json TEXT NOT NULL,
            by_actor TEXT,
            at_iso TEXT,
            created_order INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (board_id, grant_id)
        );

        CREATE TABLE IF NOT EXISTS mat_schemas (
            board_id TEXT NOT NULL,
            schema_id TEXT NOT NULL,
            name TEXT NOT NULL,
            version INTEGER NOT NULL,
            description TEXT,
            schema_json TEXT NOT NULL,
            by_actor TEXT NOT NULL,
            at_iso TEXT NOT NULL,
            PRIMARY KEY (board_id, schema_id)
        );

        CREATE TABLE IF NOT EXISTS mat_schedules (
            board_id TEXT NOT NULL,
            schedule_id TEXT NOT NULL,
            data_json TEXT NOT NULL,
            PRIMARY KEY (board_id, schedule_id)
        );

        CREATE TABLE IF NOT EXISTS mat_sync_threads (
            board_id TEXT NOT NULL,
            thread_key TEXT NOT NULL,
            root_msg_id TEXT NOT NULL,
            channel TEXT NOT NULL,
            targets_json TEXT NOT NULL,
            external_json TEXT NOT NULL,
            kinds_json TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY (board_id, thread_key)
        );

        CREATE TABLE IF NOT EXISTS mat_sync_copies (
            board_id TEXT NOT NULL,
            msg_id TEXT NOT NULL,
            target TEXT NOT NULL,
            external_thread TEXT NOT NULL,
            external_message TEXT NOT NULL,
            files_json TEXT,
            synced_by TEXT,
            PRIMARY KEY (board_id, msg_id, target)
        );
        CREATE INDEX IF NOT EXISTS idx_mat_sync_copies_ext ON mat_sync_copies(board_id, external_thread, external_message);

        CREATE TABLE IF NOT EXISTS mat_batches (
            board_id TEXT NOT NULL,
            principal TEXT NOT NULL,
            batch_id TEXT NOT NULL,
            request_digest TEXT NOT NULL,
            task_ids_json TEXT NOT NULL,
            PRIMARY KEY (board_id, principal, batch_id)
        );

        -- ============================================================
        -- Materialized event feed (arrival order for non-skipping cursors)
        -- ============================================================
        CREATE TABLE IF NOT EXISTS mat_feed_events (
            local_seq INTEGER PRIMARY KEY,
            board_id TEXT NOT NULL,
            event_id TEXT NOT NULL UNIQUE,
            event_type TEXT NOT NULL,
            created_at TEXT NOT NULL,
            msg_id TEXT,
            channel TEXT,
            payload_json TEXT NOT NULL,
            by_actor TEXT,
            before_msg_json TEXT,
            after_msg_json TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_mat_feed_board_seq ON mat_feed_events(board_id, local_seq);

        -- ============================================================
        -- Local-node operational tables (durable across restarts)
        -- ============================================================

        -- Personal inbox state per actor
        CREATE TABLE IF NOT EXISTS local_inbox_follows (
            board_id TEXT NOT NULL,
            reader TEXT NOT NULL,
            target_kind TEXT NOT NULL, -- 'channel' | 'thread'
            target_id TEXT NOT NULL,
            by_reason TEXT NOT NULL,   -- 'asked' | 'posted' | 'mentioned'
            left_flag INTEGER NOT NULL DEFAULT 0,
            at_iso TEXT NOT NULL,
            order_seq INTEGER NOT NULL,
            PRIMARY KEY (board_id, reader, target_kind, target_id)
        );

        CREATE TABLE IF NOT EXISTS local_inbox_items (
            board_id TEXT NOT NULL,
            reader TEXT NOT NULL,
            item_key TEXT NOT NULL,    -- 't:<root_msg_id>' | 'm:<msg_id>'
            thread_id TEXT NOT NULL,
            message_id TEXT,
            reasons_json TEXT NOT NULL,
            read_through_seq INTEGER NOT NULL DEFAULT 0,
            unread_ids_json TEXT NOT NULL DEFAULT '[]',
            unread_task TEXT,
            snoozed_until TEXT,
            at_iso TEXT NOT NULL,
            order_seq INTEGER NOT NULL,
            version INTEGER NOT NULL DEFAULT 1,
            last_change TEXT NOT NULL DEFAULT 'arrived',
            removed INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (board_id, reader, item_key)
        );

        CREATE TABLE IF NOT EXISTS local_inbox_events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            board_id TEXT NOT NULL,
            reader TEXT NOT NULL,
            event_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_local_inbox_events ON local_inbox_events(board_id, reader, seq);

        CREATE TABLE IF NOT EXISTS local_inbox_cursor (
            board_id TEXT NOT NULL,
            reader TEXT NOT NULL,
            last_local_seq INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (board_id, reader)
        );

        -- Durable watchers & registrations
        CREATE TABLE IF NOT EXISTS local_watchers (
            board_id TEXT NOT NULL,
            owner TEXT NOT NULL,
            watch_json TEXT NOT NULL,
            sync_json TEXT NOT NULL,
            hash TEXT NOT NULL,
            url TEXT,
            path TEXT,
            branch TEXT,
            last_checkpoint_seq INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (board_id, owner)
        );

        CREATE TABLE IF NOT EXISTS local_watcher_matches (
            match_id TEXT PRIMARY KEY,
            board_id TEXT NOT NULL,
            owner TEXT NOT NULL,
            watcher TEXT NOT NULL,
            thread_key TEXT NOT NULL,
            event_id TEXT NOT NULL,
            event_json TEXT NOT NULL,
            lease_id TEXT,
            lease_until_ms INTEGER NOT NULL DEFAULT 0,
            attempt INTEGER NOT NULL DEFAULT 0,
            next_retry_ms INTEGER NOT NULL DEFAULT 0,
            acked INTEGER NOT NULL DEFAULT 0,
            failed_reason TEXT,
            created_seq INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_watcher_dedup ON local_watcher_matches(board_id, owner, watcher, event_id);
        CREATE INDEX IF NOT EXISTS idx_watcher_pending ON local_watcher_matches(board_id, owner, acked, next_retry_ms, created_seq);

        -- Durable sync inbox (platform events pushed via inboxPush / leased via inboxNext)
        CREATE TABLE IF NOT EXISTS local_sync_inbox (
            board_id TEXT NOT NULL,
            owner TEXT NOT NULL,
            sync_key TEXT NOT NULL,
            event_id TEXT NOT NULL,
            thread TEXT NOT NULL,
            channel TEXT NOT NULL,
            event_json TEXT NOT NULL,
            raw_json TEXT NOT NULL,
            created_at TEXT NOT NULL,
            lease_id TEXT,
            lease_until_ms INTEGER NOT NULL DEFAULT 0,
            attempt INTEGER NOT NULL DEFAULT 0,
            next_retry_ms INTEGER NOT NULL DEFAULT 0,
            acked INTEGER NOT NULL DEFAULT 0,
            seq INTEGER NOT NULL,
            PRIMARY KEY (board_id, owner, sync_key, event_id)
        );
        CREATE INDEX IF NOT EXISTS idx_local_sync_inbox_seq ON local_sync_inbox(board_id, owner, sync_key, acked, seq);

        -- Strict Mode Raft quorum state (durable across restarts)
        CREATE TABLE IF NOT EXISTS quorum_state (
            board_id TEXT PRIMARY KEY,
            current_term INTEGER NOT NULL DEFAULT 0,
            voted_for TEXT,
            commit_index INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS quorum_log (
            board_id TEXT NOT NULL,
            log_index INTEGER NOT NULL,
            term INTEGER NOT NULL,
            command_json TEXT NOT NULL,
            PRIMARY KEY (board_id, log_index)
        );
        "#,
    )?;
    // Idempotent schema migrations for existing SQLite databases.
    let _ = conn.execute(
        "ALTER TABLE mat_actors ADD COLUMN delegation_can_json TEXT",
        [],
    );
    Ok(())
}
