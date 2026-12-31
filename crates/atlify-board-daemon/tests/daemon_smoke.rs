use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

#[test]
fn daemon_binary_boots_serves_ipc_and_shuts_down_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path().join("board");
    let bin = env!("CARGO_BIN_EXE_atlify-board-daemon");

    let mut child = Command::new(bin)
        .args([
            "--storage",
            storage.to_str().unwrap(),
            "--handle",
            "alice",
            "--network=false",
            "--ready-stdout",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn atlify-board-daemon");

    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read ready line");
    let meta: serde_json::Value = serde_json::from_str(line.trim()).expect("parse ready json");
    assert_eq!(meta["ready"], true);
    assert_eq!(meta["handle"], "alice");
    assert!(
        meta["http_url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let ipc_token = meta["ipc_token"].as_str().unwrap().to_string();
    let http_url = meta["http_url"].as_str().unwrap().to_string();

    // Verify authenticated HTTP IPC works and unauthenticated fails
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        use http_body_util::BodyExt;
        use hyper_util::client::legacy::Client;
        use hyper_util::rt::TokioExecutor;

        let client: Client<_, http_body_util::Full<bytes::Bytes>> =
            Client::builder(TokioExecutor::new()).build_http();

        // Unauthenticated should get 401
        let unauth_req = hyper::Request::builder()
            .method("GET")
            .uri(format!("{http_url}/v1/health"))
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap();
        let unauth_res = client.request(unauth_req).await.unwrap();
        assert_eq!(unauth_res.status(), hyper::StatusCode::UNAUTHORIZED);

        // Authenticated /v1/health should succeed
        let auth_req = hyper::Request::builder()
            .method("GET")
            .uri(format!("{http_url}/v1/health"))
            .header("x-atlify-board-token", &ipc_token)
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap();
        let auth_res = client.request(auth_req).await.unwrap();
        assert_eq!(auth_res.status(), hyper::StatusCode::OK);
        let body = auth_res.into_body().collect().await.unwrap().to_bytes();
        let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["handle"], "alice");

        // Graceful shutdown via /v1/shutdown
        let stop_req = hyper::Request::builder()
            .method("POST")
            .uri(format!("{http_url}/v1/shutdown"))
            .header("x-atlify-board-token", &ipc_token)
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap();
        let stop_res = client.request(stop_req).await.unwrap();
        assert_eq!(stop_res.status(), hyper::StatusCode::OK);
    });

    let status = child.wait().expect("wait daemon");
    assert!(
        status.success(),
        "daemon should exit cleanly on /v1/shutdown"
    );
}
