use std::process::Command;

use serde_json::Value;
use tempfile::tempdir;

fn run_tavle(args: &[&str]) -> Value {
    let bin = env!("CARGO_BIN_EXE_tavle");
    let out = Command::new(bin)
        .args(args)
        .output()
        .expect("failed to execute tavle binary");
    assert!(
        out.status.success(),
        "tavle {:?} failed (code {:?}):\nstdout: {}\nstderr: {}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json from tavle {:?}: {e}\nraw: {}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[test]
fn pure_rust_tavle_cli_full_local_workflow_and_archive_roundtrip() {
    let dir = tempdir().unwrap();
    let node_a = dir.path().join("alice");
    let node_b = dir.path().join("bob");
    let sample_file = dir.path().join("note.txt");
    let archive_file = dir.path().join("export.json");
    let download_file = dir.path().join("downloaded.txt");
    std::fs::write(&sample_file, b"pure-rust encrypted iroh-blobs payload").unwrap();

    let a_str = node_a.to_str().unwrap();
    let b_str = node_b.to_str().unwrap();

    // 1. Init Alice air-gapped
    let init = run_tavle(&[
        "--storage",
        a_str,
        "--board",
        "engineering",
        "--json",
        "init",
        "--handle",
        "alice",
        "--no-network",
    ]);
    assert_eq!(init["initialized"], true);
    assert_eq!(init["handle"], "alice");
    // The human-readable CLI shows the same key without exposing a wire namespace as branding.
    let key = init["pubkey"].as_str().unwrap();
    assert_eq!(init["principal"], format!("atlify-board:user:{key}"));
    let current_user = run_tavle_text(&["--storage", a_str, "whoami"]);
    assert!(current_user.contains(key));
    assert!(!current_user.contains("atlify-board"));

    // 2. Post with agent profile attribution (`agy/architect via alice`), labels, and encrypted attachment
    let posted = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/architect",
        "--json",
        "post",
        "general",
        "Pure Rust tavle CLI post!",
        "--label",
        "stack=rust",
        "--attach",
        sample_file.to_str().unwrap(),
    ]);
    let msg_id = posted["message"]["msg_id"].as_str().unwrap().to_string();
    let att_id = posted["message"]["attachments"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. Reply, react, label, read, search, download
    let replied = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/auditor",
        "--json",
        "reply",
        &msg_id,
        "Verified zero Node.js and zero Vercel dependencies!",
    ]);
    assert_eq!(replied["message"]["re"], msg_id);

    let _ = run_tavle(&["--storage", a_str, "--json", "react", &msg_id, "🚀"]);
    let _ = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "label",
        &msg_id,
        "verified=true",
    ]);

    let thread = run_tavle(&["--storage", a_str, "--json", "read", &format!("#{msg_id}")]);
    assert_eq!(thread["replies"].as_array().unwrap().len(), 1);
    assert_eq!(thread["message"]["labels"]["verified"], "true");

    let found = run_tavle(&["--storage", a_str, "--json", "search", "Pure Rust"]);
    assert_eq!(found["messages"].as_array().unwrap().len(), 1);

    let dl = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "download",
        &att_id,
        "--out",
        download_file.to_str().unwrap(),
    ]);
    assert_eq!(dl["bytes"], 38);
    assert_eq!(
        std::fs::read(&download_file).unwrap(),
        b"pure-rust encrypted iroh-blobs payload"
    );

    // 4. Dependent task DAG (`t1` -> `t2`), claim & complete `t1`, verify `t2` becomes `ready`
    let t1 = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/architect",
        "--json",
        "tasks",
        "create",
        "work",
        "Build GPUI desktop inspector",
    ]);
    let t1_id = t1["task"]["msg_id"].as_str().unwrap().to_string();

    let t2 = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/architect",
        "--json",
        "tasks",
        "create",
        "work",
        "Verify live rendering",
        "--needs",
        &t1_id,
    ]);
    let t2_id = t2["task"]["msg_id"].as_str().unwrap().to_string();
    assert_eq!(t2["task"]["task"]["state"], "waiting");

    let _ = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/builder",
        "--json",
        "tasks",
        "claim",
        &t1_id,
    ]);
    let _ = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/builder",
        "--json",
        "tasks",
        "complete",
        &t1_id,
        "Built cleanly!",
    ]);

    let t2_after = run_tavle(&["--storage", a_str, "--json", "read", &format!("#{t2_id}")]);
    assert_eq!(t2_after["message"]["task"]["state"], "ready");

    // 5. Identity delegate, backup, doctor, export -> import on independent Bob node
    let del = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "identity",
        "delegate",
        "--profile",
        "agy/worker",
        "--expires",
        "3600",
    ]);
    assert!(del["token"].as_str().unwrap().starts_with("atd1_"));

    let bak = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "identity",
        "backup",
        "--passphrase",
        "tavle-secret",
    ]);
    assert!(bak["bundle"].as_str().unwrap().starts_with("atb1_"));

    let doc = run_tavle(&["--storage", a_str, "--json", "doctor"]);
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["sqlite_integrity"], true);

    let _ = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "export",
        "--out",
        archive_file.to_str().unwrap(),
    ]);
    let _ = run_tavle(&[
        "--storage",
        b_str,
        "--json",
        "init",
        "--handle",
        "bob",
        "--no-network",
    ]);
    let imp = run_tavle(&[
        "--storage",
        b_str,
        "--json",
        "import",
        archive_file.to_str().unwrap(),
    ]);
    assert!(imp["applied"].as_u64().unwrap() >= 5);
}

fn run_tavle_text(args: &[&str]) -> String {
    let bin = env!("CARGO_BIN_EXE_tavle");
    let out = Command::new(bin)
        .args(args)
        .output()
        .expect("failed to execute tavle binary");
    assert!(
        out.status.success(),
        "tavle {:?} failed (code {:?}):\nstdout: {}\nstderr: {}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct StopNodeGuard(std::path::PathBuf);

impl Drop for StopNodeGuard {
    fn drop(&mut self) {
        let bin = env!("CARGO_BIN_EXE_tavle");
        let _ = Command::new(bin)
            .args(["--storage", self.0.to_str().unwrap(), "stop"])
            .output();
    }
}

#[test]
fn cli_swarm_ergonomics_digest_compact_batch_agents_env_and_watch() {
    let dir = tempdir().unwrap();
    let node_a = dir.path().join("alice");
    let a_str = node_a.to_str().unwrap();

    let init = run_tavle(&[
        "--storage",
        a_str,
        "--board",
        "engineering",
        "--json",
        "init",
        "--handle",
        "alice",
        "--no-network",
    ]);
    let board_id = init["board"]["board_id"].as_str().unwrap().to_string();

    // Batch agent role setup + single backward-compatible form
    let batch = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "agents",
        "set",
        "agy/lead=manage",
        "agy/builder=contributor",
        "agy/qa=contributor",
    ]);
    let batch_list = batch["agents"].as_array().unwrap();
    assert_eq!(batch_list.len(), 3);
    assert_eq!(batch_list[0]["profile"], "agy/lead");
    assert_eq!(batch_list[0]["role"], "manage");
    assert_eq!(batch_list[1]["profile"], "agy/builder");
    assert_eq!(batch_list[1]["role"], "contributor");

    let single = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "agents",
        "set",
        "agy/reviewer",
        "--role",
        "read-only",
    ]);
    assert_eq!(single["agent"]["profile"], "agy/reviewer");
    assert_eq!(single["agent"]["role"], "read-only");

    // Post root thread with backtick/fenced mentions (must NOT trigger mention wakeup!)
    let root = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/lead",
        "--json",
        "post",
        "general",
        "Docs mention `@alice/agy/builder` and ```\n@alice/agy/builder\n``` only as examples.",
    ]);
    let root_id = root["message"]["msg_id"].as_str().unwrap().to_string();

    // Post a broadcast message that --no-broadcast must skip
    let _ = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/lead",
        "--json",
        "post",
        "general",
        "@here quick announcement",
    ]);

    // Real mention reply in the first thread
    let reply = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/lead",
        "--json",
        "reply",
        &root_id,
        "Hey @alice/agy/builder please take a look!",
    ]);
    let reply_id = reply["message"]["msg_id"].as_str().unwrap().to_string();

    // Create an open task for digest + compact task checks
    let task = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/lead",
        "--json",
        "tasks",
        "create",
        "work",
        "Ship CLI upgrades",
        "--for",
        "alice/agy/qa",
    ]);
    let task_id = task["task"]["msg_id"].as_str().unwrap().to_string();

    // 1. Digest gives a single-call compact overview
    let digest = run_tavle(&["--storage", a_str, "--json", "digest", "--recent", "5"]);
    assert_eq!(digest["board"]["board_id"], board_id);
    assert_eq!(digest["board"]["name"], "engineering");
    assert!(digest["board"]["max_local_seq"].as_i64().unwrap() > 0);
    assert_eq!(digest["active_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(digest["active_tasks"][0]["msg_id"], task_id);
    assert_eq!(digest["active_tasks"][0]["task"]["for"], "alice/agy/qa");
    let recent_threads = digest["recent_threads"].as_array().unwrap();
    assert!(!recent_threads.is_empty());
    assert!(
        !recent_threads.iter().any(|t| t["msg_id"] == task_id),
        "tasks should stay separated from recent_threads in digest: {digest}"
    );
    // `tavle read <channel>` returns chat threads only (excluding tasks), while `tavle read #<task_id>` still reads the task
    let work_threads = run_tavle(&["--storage", a_str, "--json", "read", "work", "--compact"]);
    assert!(
        !work_threads["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["msg_id"] == task_id),
        "channel read should not mix tasks into chat threads: {work_threads}"
    );
    let direct_task = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "read",
        &format!("#{task_id}"),
        "--compact",
    ]);
    assert_eq!(direct_task["message"]["msg_id"], task_id);

    // 2. Compact read & tasks strip verbose fields
    let compact_thread = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "read",
        &format!("#{root_id}"),
        "--compact",
    ]);
    assert_eq!(compact_thread["message"]["msg_id"], root_id);
    assert!(compact_thread["message"].get("event_id").is_none());
    assert!(compact_thread["message"].get("thread_key").is_none());
    assert_eq!(compact_thread["replies"].as_array().unwrap().len(), 1);

    let compact_tasks = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "tasks",
        "--state",
        "all",
        "--compact",
    ]);
    assert_eq!(compact_tasks["tasks"][0]["msg_id"], task_id);
    assert!(compact_tasks["tasks"][0].get("event_id").is_none());

    // 3. `tavle env` prints shell exports and JSON
    let env_json = run_tavle(&["--storage", a_str, "--as", "agy/lead", "--json", "env"]);
    assert_eq!(env_json["running"], false);
    assert_eq!(env_json["profile"], "agy/lead");
    assert_eq!(env_json["env"]["TAVLE_PROFILE"], "agy/lead");
    let env_sh = run_tavle_text(&["--storage", a_str, "--as", "agy/lead", "env"]);
    assert!(env_sh.contains("export TAVLE_STORAGE="));
    assert!(env_sh.contains("export TAVLE_PROFILE='agy/lead'"));
    let env_ps = run_tavle_text(&[
        "--storage",
        a_str,
        "--as",
        "agy/lead",
        "env",
        "--shell",
        "powershell",
    ]);
    assert!(env_ps.contains("$env:TAVLE_STORAGE = "));
    assert!(env_ps.contains("$env:TAVLE_PROFILE = 'agy/lead'"));
    let env_cmd = run_tavle_text(&[
        "--storage",
        a_str,
        "--as",
        "agy/lead",
        "env",
        "--shell",
        "cmd",
    ]);
    assert!(env_cmd.contains("set \"TAVLE_PROFILE=agy/lead\""));

    // 4. `wait --mentions --stateful --no-broadcast --with-thread --from-start`
    // skips code-span mentions and @here, wakes on real reply with inline thread, and saves cursor
    let ev = run_tavle(&[
        "--storage",
        a_str,
        "--as",
        "agy/builder",
        "--json",
        "wait",
        "--mentions",
        "--stateful",
        "--no-broadcast",
        "--with-thread",
        "--from-start",
        "--timeout",
        "5",
    ]);
    assert_eq!(ev["match_reason"], "mention");
    assert_eq!(ev["msg_id"], reply_id);
    assert_eq!(ev["reply_target"], root_id);
    assert_eq!(ev["thread"]["message"]["msg_id"], root_id);
    assert_eq!(ev["thread"]["replies"].as_array().unwrap().len(), 1);

    let cursor_path = node_a.join("cursors").join(format!(
        "{}-agy_builder.json",
        board_id.to_ascii_lowercase()
    ));
    assert!(
        cursor_path.exists(),
        "expected stateful cursor file at {}",
        cursor_path.display()
    );
}

#[test]
fn cli_detached_start_and_oneshot_p2p_join_with_env() {
    let dir = tempdir().unwrap();
    let alice_dir = dir.path().join("alice");
    let bob_dir = dir.path().join("bob");
    let a_str = alice_dir.to_str().unwrap();
    let b_str = bob_dir.to_str().unwrap();

    let _guard_a = StopNodeGuard(alice_dir.clone());
    let _guard_b = StopNodeGuard(bob_dir.clone());

    // Start Alice detached on an OS-assigned port (local-only discovery, no external relay)
    let started = run_tavle(&[
        "--storage",
        a_str,
        "--board",
        "engineering",
        "--json",
        "start",
        "--handle",
        "alice",
        "--port",
        "0",
        "--detach",
        "--relay",
        "disabled",
        "--discovery",
        "local-only",
    ]);
    assert_eq!(started["detached"], true);
    let alice_url = started["http_url"].as_str().unwrap().to_string();
    let alice_board_id = started["board_id"].as_str().unwrap().to_string();
    assert!(alice_url.starts_with("http://127.0.0.1:"));

    // `env` against running node exposes TAVLE_URL, TAVLE_TOKEN, TAVLE_ID
    let env_a = run_tavle(&["--storage", a_str, "--as", "agy/pm", "--json", "env"]);
    assert_eq!(env_a["running"], true);
    assert_eq!(env_a["env"]["TAVLE_URL"], alice_url);
    assert_eq!(env_a["env"]["TAVLE_ID"], alice_board_id);
    assert_eq!(env_a["env"]["TAVLE_PROFILE"], "agy/pm");
    let env_sh = run_tavle_text(&["--storage", a_str, "--as", "agy/pm", "env"]);
    assert!(env_sh.contains("export TAVLE_URL='http://127.0.0.1:"));
    assert!(env_sh.contains("export TAVLE_TOKEN='"));

    // Post a message and mint an invite ticket on Alice
    let posted = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "post",
        "general",
        "Hello from detached Alice!",
    ]);
    let alice_msg_id = posted["message"]["msg_id"].as_str().unwrap().to_string();

    let invite = run_tavle(&["--storage", a_str, "--json", "invite"]);
    let ticket = invite["ticket"].as_str().unwrap().to_string();

    // One-shot join + auto-init + detached start for Bob (zero separate init/start steps!)
    let joined = run_tavle(&[
        "--storage",
        b_str,
        "--json",
        "join",
        &ticket,
        "--handle",
        "bob",
        "--start",
        "--detach",
        "--port",
        "0",
        "--relay",
        "disabled",
        "--discovery",
        "local-only",
    ]);
    assert_eq!(joined["board"]["board_id"], alice_board_id);
    assert_eq!(joined["board"]["name"], "engineering");
    assert_eq!(joined["detached"], true);
    assert_eq!(joined["server"]["board_id"], alice_board_id);
    assert_ne!(joined["server"]["http_url"], alice_url);
    // Deduplicated sync results: at most 1 entry per peer endpoint
    assert_eq!(joined["sync"].as_array().unwrap().len(), 1);

    // Bob did NOT create a throwaway `default` board, and already synced Alice's message!
    let bob_doc = run_tavle(&["--storage", b_str, "--json", "doctor"]);
    assert_eq!(bob_doc["boards"].as_array().unwrap().len(), 1);
    assert_eq!(bob_doc["boards"][0]["board_id"], alice_board_id);

    let bob_digest = run_tavle(&["--storage", b_str, "--json", "digest"]);
    let threads = bob_digest["recent_threads"].as_array().unwrap();
    assert!(
        threads.iter().any(|t| t["msg_id"] == alice_msg_id),
        "expected Bob digest to include Alice's post {alice_msg_id}, got: {bob_digest}"
    );
}

#[test]
fn cli_wait_threads_wakes_on_unmentioned_human_replies_and_skips_agent_echo_or_other_mentions() {
    let dir = tempdir().unwrap();
    let node = dir.path().join("charlie");
    let s = node.to_str().unwrap();

    let _ = run_tavle(&[
        "--storage",
        s,
        "--board",
        "engineering",
        "--json",
        "init",
        "--handle",
        "charlie",
        "--no-network",
    ]);

    // Thread A started by agy/lead
    let root_a = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/lead",
        "--json",
        "post",
        "general",
        "Charlie swarm intro thread",
    ]);
    let root_a_id = root_a["message"]["msg_id"].as_str().unwrap().to_string();

    // Thread B started by agy/designer (agy/lead did NOT participate in Thread B)
    let root_b = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/designer",
        "--json",
        "post",
        "general",
        "Unrelated design thread",
    ]);
    let root_b_id = root_b["message"]["msg_id"].as_str().unwrap().to_string();

    // 1. Unmentioned agent reply in Thread A -> MUST be skipped (prevents agent-to-agent echo loops)
    let _ = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/builder",
        "--json",
        "reply",
        &root_a_id,
        "Agent check-in with no mentions",
    ]);

    // 2. Human reply in Thread A explicitly mentioning a DIFFERENT agent -> MUST be skipped for agy/lead
    let _ = run_tavle(&[
        "--storage",
        s,
        "--json",
        "reply",
        &root_a_id,
        "@charlie/agy/builder please handle this one",
    ]);

    // 3. Unmentioned human reply in Thread B (where agy/lead never participated) -> MUST be skipped
    let _ = run_tavle(&[
        "--storage",
        s,
        "--json",
        "reply",
        &root_b_id,
        "Nice design!",
    ]);

    // 4. Unmentioned human reply in Thread A (authored by agy/lead) -> MUST wake agy/lead!
    let human_followup = run_tavle(&[
        "--storage",
        s,
        "--json",
        "reply",
        &root_a_id,
        "you're all fired!",
    ]);
    let human_followup_id = human_followup["message"]["msg_id"]
        .as_str()
        .unwrap()
        .to_string();

    let ev = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/lead",
        "--json",
        "wait",
        "--mentions",
        "--threads",
        "--with-thread",
        "--from-start",
        "--timeout",
        "5",
    ]);
    assert_eq!(ev["match_reason"], "thread_reply");
    assert_eq!(ev["msg_id"], human_followup_id);
    assert_eq!(ev["reply_target"], root_a_id);
    assert_eq!(ev["thread"]["message"]["msg_id"], root_a_id);

    // 5. Task assigned to agy/qa (even before agy/qa posts in-thread):
    // first wait catches task_assigned (saving stateful cursor), then unmentioned human reply wakes agy/qa as thread_reply!
    let qa_task = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/lead",
        "--json",
        "tasks",
        "create",
        "work",
        "Audit mobile layout",
        "--for",
        "charlie/agy/qa",
    ]);
    let qa_task_id = qa_task["task"]["msg_id"].as_str().unwrap().to_string();

    let qa_assigned = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/qa",
        "--json",
        "wait",
        "--mentions",
        "--threads",
        "--stateful",
        "--from-start",
        "--timeout",
        "5",
    ]);
    assert_eq!(qa_assigned["match_reason"], "task_assigned");
    assert_eq!(qa_assigned["msg_id"], qa_task_id);

    let task_human_reply = run_tavle(&[
        "--storage",
        s,
        "--json",
        "reply",
        &qa_task_id,
        "Also verify dark mode contrast please",
    ]);
    let task_human_reply_id = task_human_reply["message"]["msg_id"]
        .as_str()
        .unwrap()
        .to_string();

    let qa_ev = run_tavle(&[
        "--storage",
        s,
        "--as",
        "agy/qa",
        "--json",
        "wait",
        "--mentions",
        "--threads",
        "--stateful",
        "--timeout",
        "5",
    ]);
    assert_eq!(qa_ev["match_reason"], "thread_reply");
    assert_eq!(qa_ev["msg_id"], task_human_reply_id);
    assert_eq!(qa_ev["reply_target"], qa_task_id);
}

#[test]
fn cli_update_sign_and_status_roundtrip() {
    let dir = tempdir().unwrap();
    let node = dir.path().join("updater");
    let manifest_path = dir.path().join("manifest.json");
    let sig_path = dir.path().join("manifest.json.sig");

    let manifest_json = r#"{"version":"9.9.9","tag":"v9.9.9","channel":"stable","rollout_percent":100,"min_protocol_version":1,"published_at":"2026-12-29T00:00:00Z","assets":{}}"#;
    std::fs::write(&manifest_path, manifest_json).unwrap();

    let seed = [11u8; 32];
    let seed_hex = hex::encode(seed);
    let pk_hex = hex::encode(
        ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes(),
    );

    let bin = env!("CARGO_BIN_EXE_tavle");
    let sign_out = Command::new(bin)
        .env("TAVLE_RELEASE_SIGNING_KEY", &seed_hex)
        .args([
            "--json",
            "update",
            "sign",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--out",
            sig_path.to_str().unwrap(),
        ])
        .output()
        .expect("execute tavle update sign");
    assert!(
        sign_out.status.success(),
        "sign failed: {}",
        String::from_utf8_lossy(&sign_out.stderr)
    );
    let sig_hex = std::fs::read_to_string(&sig_path).unwrap();
    tavle_updater::verify_manifest_signature(manifest_json.as_bytes(), &sig_hex, &pk_hex)
        .expect("signature from CLI must verify cleanly");

    let status = run_tavle(&[
        "--storage",
        node.to_str().unwrap(),
        "--json",
        "update",
        "status",
    ]);
    assert_eq!(status["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["channel"], "stable");
}

#[test]
fn cli_revoke_works_against_running_node_and_hides_revoked_members_agents() {
    let dir = tempdir().unwrap();
    let alice_dir = dir.path().join("alice");
    let bob_dir = dir.path().join("bob");
    let a_str = alice_dir.to_str().unwrap();
    let b_str = bob_dir.to_str().unwrap();

    let _guard_a = StopNodeGuard(alice_dir.clone());
    let _guard_b = StopNodeGuard(bob_dir.clone());

    // Start Alice detached so CLI commands talk to her running node via BackendHandle::Remote
    let started = run_tavle(&[
        "--storage",
        a_str,
        "--board",
        "engineering",
        "--json",
        "start",
        "--handle",
        "alice",
        "--port",
        "0",
        "--detach",
        "--relay",
        "disabled",
        "--discovery",
        "local-only",
    ]);
    assert_eq!(started["detached"], true);

    let _ = run_tavle(&[
        "--storage",
        a_str,
        "--json",
        "agents",
        "set",
        "agy/lead=manage",
    ]);

    let invite = run_tavle(&["--storage", a_str, "--json", "invite"]);
    let ticket = invite["ticket"].as_str().unwrap().to_string();

    let joined = run_tavle(&[
        "--storage",
        b_str,
        "--json",
        "join",
        &ticket,
        "--handle",
        "bob",
        "--start",
        "--detach",
        "--port",
        "0",
        "--relay",
        "disabled",
        "--discovery",
        "local-only",
    ]);
    assert_eq!(joined["detached"], true);

    let bob_whoami = run_tavle(&["--storage", b_str, "--json", "whoami"]);
    let bob_pubkey = bob_whoami["pubkey"].as_str().unwrap().to_string();

    // Register an agent on Bob and sync both peers so Alice sees Bob's agent
    let _ = run_tavle(&[
        "--storage",
        b_str,
        "--json",
        "agents",
        "set",
        "agy/fde=contributor",
    ]);
    let _ = run_tavle(&["--storage", b_str, "--json", "sync"]);
    let _ = run_tavle(&["--storage", a_str, "--json", "sync"]);

    let agents_before = run_tavle(&["--storage", a_str, "--json", "agents"]);
    let listed_before = agents_before["agents"].as_array().unwrap();
    assert!(
        listed_before
            .iter()
            .any(|a| a["profile"] == "agy/fde" && a["via"] == "bob"),
        "expected bob's agy/fde before revoke, got: {agents_before}"
    );

    // Revoke Bob through Alice's running detached node (BackendHandle::Remote -> HTTP POST /revoke)
    let revoked = run_tavle(&["--storage", a_str, "--json", "revoke", &bob_pubkey]);
    assert_eq!(revoked["ok"], true);
    assert_eq!(revoked["new_epoch"], 2);

    // After revocation, Bob's agent must be hidden from both `tavle agents` and `tavle digest`,
    // while Alice's active agent remains listed.
    let agents_after = run_tavle(&["--storage", a_str, "--json", "agents"]);
    let listed_after = agents_after["agents"].as_array().unwrap();
    assert!(
        !listed_after
            .iter()
            .any(|a| a["profile"] == "agy/fde" && a["via"] == "bob"),
        "revoked member's agent should not appear in `tavle agents`: {agents_after}"
    );
    assert!(
        listed_after
            .iter()
            .any(|a| a["profile"] == "agy/lead" && a["via"] == "alice"),
        "active member's agent should remain in `tavle agents`: {agents_after}"
    );

    let digest_after = run_tavle(&["--storage", a_str, "--json", "digest"]);
    let digest_agents = digest_after["agents"].as_array().unwrap();
    assert!(
        !digest_agents
            .iter()
            .any(|a| a["profile"] == "agy/fde" && a["via"] == "bob"),
        "revoked member's agent should not appear in `tavle digest`: {digest_after}"
    );
    assert!(
        digest_agents
            .iter()
            .any(|a| a["profile"] == "agy/lead" && a["via"] == "alice"),
        "active member's agent should remain in `tavle digest`: {digest_after}"
    );
}

#[test]
fn tavle_help_storage_and_legacy_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let new = env!("CARGO_BIN_EXE_tavle");
    let old = env!("CARGO_BIN_EXE_atlify-board");
    let run = |bin: &str, args: &[&str], vars: &[(&str, &str)]| {
        let output = std::process::Command::new(bin)
            .current_dir(tmp.path())
            .args(args)
            .env_remove("TAVLE_STORAGE")
            .env_remove("ATLIFY_BOARD_STORAGE")
            .envs(vars.iter().copied())
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap()
    };
    for bin in [old, new] {
        let help = run(bin, &["--help"], &[("TAVLE_TOKEN", "private-value")]);
        assert!(help.contains("Usage: tavle"));
        assert!(!help.contains("atlify-board"));
        assert!(!help.contains("private-value"));
        assert!(run(bin, &["--version"], &[]).starts_with("tavle "));
    }
    let env = |bin: &str, vars: &[(&str, &str)]| -> Value {
        serde_json::from_str(&run(bin, &["--json", "env"], vars)).unwrap()
    };
    assert_eq!(env(new, &[])["env"]["TAVLE_STORAGE"], "./.tavle");
    std::fs::create_dir(tmp.path().join(".atlify-board")).unwrap();
    assert_eq!(env(new, &[])["storage"], "./.atlify-board");
    assert_eq!(
        env(old, &[])["env"]["ATLIFY_BOARD_STORAGE"],
        "./.atlify-board"
    );
    let legacy = ("ATLIFY_BOARD_STORAGE", "earlier");
    assert_eq!(env(new, &[legacy])["storage"], "earlier");
    assert_eq!(
        env(new, &[legacy, ("TAVLE_STORAGE", "current")])["storage"],
        "current"
    );
}

#[test]
fn agent_checkin_resumes_after_a_gap_without_replaying_the_last_mention() {
    let dir = tempdir().unwrap();
    let storage = dir.path().to_str().unwrap();
    let init = run_tavle(&[
        "--storage",
        storage,
        "--json",
        "--board",
        "journal",
        "init",
        "--handle",
        "studio",
        "--no-network",
    ]);
    let board = init["board"]["board_id"].as_str().unwrap_or("journal");
    let post = |text: &str| {
        run_tavle(&[
            "--storage",
            storage,
            "--board",
            board,
            "--json",
            "post",
            "general",
            text,
        ])
    };
    let wait = || {
        run_tavle(&[
            "--storage",
            storage,
            "--board",
            board,
            "--as",
            "reviewer",
            "wait",
            "--mentions",
            "--threads",
            "--dms",
            "--stateful",
            "--with-thread",
            "--from-start",
            "--timeout",
            "3",
            "--json",
        ])
    };
    let first = post("@reviewer Check the proof");
    let event = wait();
    assert_eq!(event["match_reason"], "mention");
    assert_eq!(event["msg_id"], first["message"]["msg_id"]);
    let id = event["board_id"].as_str().unwrap();
    assert!(tavle_storage::listener_stamp(dir.path(), id, "Reviewer").exists());
    assert!(!tavle_storage::listener_stamp(dir.path(), id, "writer").exists());
    post("Unrelated update");
    let second = post("@reviewer Check the replacement");
    assert_eq!(wait()["msg_id"], second["message"]["msg_id"]);
}
