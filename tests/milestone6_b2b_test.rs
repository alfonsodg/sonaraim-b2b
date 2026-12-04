//! TDD integration tests for Milestone 6 & 8 (`sonaraim-b2b` #7):
//! - #7: Durable JSONL tenant/consent store, dynamic `POST /v1/tenants` admin provisioning,
//!   and Redis RESP rate limiter.

use sonaraim_b2b::billing::SaasPlanTier;
use sonaraim_b2b::config::B2bConfig;
use sonaraim_b2b::http_api::{B2bState, start_test_server};
use sonaraim_b2b::outbound_dispatcher::{post_json_with_timeout, start_ai_stream_listener};
use sonaraim_b2b::persistence::{check_valkey_rate_limit, load_snapshot, save_snapshot};
use sonaraim_b2b::webhooks::compute_webhook_signature;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn sample_config(promo_rps: u32) -> B2bConfig {
    B2bConfig {
        http_host: "127.0.0.1".to_string(),
        http_port: 8041,
        grpc_port: 8042,
        node_rpc_url: "http://127.0.0.1:18031".to_string(),
        node_api_token: String::new(),
        instant_clip_base_url: "https://go.sonaraim.com".to_string(),
        promo_rate_limit_rps: promo_rps,
        storage_path: "/var/lib/sonaraim-b2b/test-state.jsonl".to_string(),
        allow_insecure_callbacks: false,
    }
}

fn ts_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000)
}

fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to b2b test server");
    let mut hdr_str = String::new();
    for (k, v) in headers {
        hdr_str.push_str(&format!("{k}: {v}\r\n"));
    }
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{hdr_str}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, resp_body.to_string())
}

#[test]
fn dynamic_tenant_provisioning_and_durable_jsonl_snapshot_persistence_work() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let snap_path = std::env::temp_dir()
        .join(format!("sonaraim_b2b_m6_{nanos}.jsonl"))
        .to_string_lossy()
        .to_string();

    let mut state = B2bState::new(sample_config(5));
    state.set_admin_key("kms-master-secret-99");
    state.set_storage_path(&snap_path);

    let (addr, handle) = start_test_server(state).expect("start server");

    // 1. Unauthorized POST /v1/tenants without valid X-Sonaraim-Admin-Key -> 401
    let (st, _) = send_http(
        &addr,
        "POST",
        "/v1/tenants",
        &[("X-Sonaraim-Admin-Key", "wrong-key")],
        r#"{"tenant_did":"did:web:acme.example.com","api_key":"sk_acme_live","tier":"enterprise_sovereign","max_seats":25}"#,
    );
    assert_eq!(st, 401);

    // 2. Authorized POST /v1/tenants -> 201 Created and persisted to disk
    let (st, reg_resp) = send_http(
        &addr,
        "POST",
        "/v1/tenants",
        &[("X-Sonaraim-Admin-Key", "kms-master-secret-99")],
        r#"{"tenant_did":"did:web:acme.example.com","api_key":"sk_acme_live","tier":"enterprise_sovereign","max_seats":25}"#,
    );
    assert_eq!(st, 201);
    assert!(reg_resp.contains("did:web:acme.example.com"));
    assert!(reg_resp.contains("enterprise_sovereign"));

    // 3. Newly provisioned tenant immediately dispatches messages and revokes consent
    let acme_auth = [("Authorization", "Bearer sk_acme_live")];
    let (st, msg_resp) = send_http(
        &addr,
        "POST",
        "/v1/messages",
        &acme_auth,
        r#"{"recipient_did":"did:sonaraim:bob","category":"TRANSACTIONAL","onboarded":false}"#,
    );
    assert_eq!(st, 202);
    assert!(msg_resp.contains("SMART_FALLBACK_INSTANT_CLIP"));

    let (st, _) = send_http(
        &addr,
        "POST",
        "/v1/consents/revoke",
        &acme_auth,
        r#"{"user_did":"did:sonaraim:bob"}"#,
    );
    assert_eq!(st, 200);
    drop(handle);

    // 4. Reload snapshot into a fresh B2bState and verify tenant + revoked consent survive restart
    let mut restored = B2bState::new(sample_config(5));
    load_snapshot(&mut restored, &snap_path).expect("reload snapshot");
    save_snapshot(&restored, &snap_path).expect("re-save snapshot");

    let (addr2, handle2) = start_test_server(restored).expect("start restored server");
    let (st, sub_resp) = send_http(
        &addr2,
        "GET",
        "/v1/tenants/did:web:acme.example.com/subscription",
        &acme_auth,
        "",
    );
    assert_eq!(st, 200);
    assert!(sub_resp.contains("\"tier\":\"enterprise_sovereign\""));
    assert!(sub_resp.contains("\"max_seats\":25"));

    let (st, promo_resp) = send_http(
        &addr2,
        "POST",
        "/v1/messages",
        &acme_auth,
        r#"{"recipient_did":"did:sonaraim:bob","category":"PROMOTIONAL","consent_token":"sig_valid_99","onboarded":true}"#,
    );
    assert_eq!(st, 403);
    assert!(promo_resp.contains("consent_revoked"));

    let _ = std::fs::remove_file(&snap_path);
    drop(handle2);
}

#[test]
fn redis_resp_rate_limiter_enforces_promotional_rps_over_tcp() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock redis");
    let valkey_addr = listener.local_addr().expect("local addr").to_string();

    thread::spawn(move || {
        let mut count = 0u64;
        for mut stream in listener.incoming().flatten().take(3) {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            count += 1;
            let reply = format!(":{count}\r\n");
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let valkey_url = format!("valkey://{valkey_addr}/0");
    assert_eq!(
        check_valkey_rate_limit(&valkey_url, "b2b:promo:did:web:acme.example.com", 2),
        Some(true)
    );
    assert_eq!(
        check_valkey_rate_limit(&valkey_url, "b2b:promo:did:web:acme.example.com", 2),
        Some(true)
    );
    assert_eq!(
        check_valkey_rate_limit(&valkey_url, "b2b:promo:did:web:acme.example.com", 2),
        Some(false)
    );

    let mut s = B2bState::new(sample_config(2));
    s.register_tenant("did:web:t.example.com", "k", SaasPlanTier::Free, 1);
    assert_eq!(s.tenants.len(), 1);
}

#[test]
fn outbound_webhook_dispatcher_and_node_relay_forwarding_work() {
    // 1. Mock sonaraim-node listener for /v1/relay/envelopes
    let node_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock node");
    let node_addr = node_listener.local_addr().expect("node addr").to_string();
    let node_handle = thread::spawn(move || {
        let (mut stream, _) = node_listener.accept().expect("accept node relay");
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).expect("read relay req");
        let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
        let reply = "HTTP/1.1 202 Accepted\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"wake_up_token\":\"wk1\"}";
        stream
            .write_all(reply.as_bytes())
            .expect("write relay resp");
        req_str
    });

    // 2. Mock merchant webhook listener for /v1/cards/actions callback_url
    let hook_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock webhook");
    let hook_addr = hook_listener.local_addr().expect("hook addr").to_string();
    let hook_handle = thread::spawn(move || {
        let (mut stream, _) = hook_listener.accept().expect("accept hook");
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).expect("read hook req");
        let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
        let reply =
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
        stream.write_all(reply.as_bytes()).expect("write hook resp");
        req_str
    });

    let mut cfg = sample_config(10);
    cfg.node_rpc_url = format!("http://{node_addr}");
    cfg.allow_insecure_callbacks = true;
    let mut state = B2bState::new(cfg);
    state.register_tenant(
        "did:web:merchant.example.com",
        "sk_merchant_1",
        SaasPlanTier::SmbPro,
        5,
    );
    let (b2b_addr, b2b_handle) = start_test_server(state).expect("start b2b");
    let auth = [("Authorization", "Bearer sk_merchant_1")];

    // Dispatch onboarded message -> forwards to node /v1/relay/envelopes
    let (st, msg_resp) = send_http(
        &b2b_addr,
        "POST",
        "/v1/messages",
        &auth,
        r#"{"recipient_did":"did:sonaraim:carol","category":"TRANSACTIONAL","onboarded":true}"#,
    );
    assert_eq!(st, 202);
    assert!(msg_resp.contains("\"route\":\"NATIVE_MLS_E2EE\""));
    assert!(msg_resp.contains("\"relayed\":true"));

    let captured_node_req = node_handle.join().expect("join node mock");
    assert!(captured_node_req.starts_with("POST /v1/relay/envelopes HTTP/1.1"));
    assert!(captured_node_req.contains("\"recipient_mailbox_id\":\"did:sonaraim:carol\""));

    // Submit card action with callback_url -> dispatches signed webhook
    let callback_url = format!("http://{hook_addr}/webhooks/sonaraim");
    let body = format!(
        "{{\"card_id\":\"c-7\",\"action_id\":\"pay\",\"user_did\":\"did:sonaraim:carol\",\"callback_url\":\"{callback_url}\",\"webhook_timestamp\":{}}}",
        ts_now()
    );
    let action_sig = compute_webhook_signature(
        &sonaraim_b2b::persistence::derive_signing_secret("did:web:merchant.example.com"),
        &body,
    );
    let act_headers = [
        ("Authorization", "Bearer sk_merchant_1"),
        ("X-Sonaraim-Signature", action_sig.as_str()),
    ];
    let (st, act_resp) = send_http(&b2b_addr, "POST", "/v1/cards/actions", &act_headers, &body);
    assert_eq!(st, 200);
    assert!(act_resp.contains("\"webhook_delivered\":true"));

    let captured_hook_req = hook_handle.join().expect("join hook mock");
    assert!(captured_hook_req.starts_with("POST /webhooks/sonaraim HTTP/1.1"));
    assert!(
        captured_hook_req
            .to_ascii_lowercase()
            .contains("x-sonaraim-signature: sha256=")
    );

    // Direct post_json_with_timeout against unreachable port returns Err cleanly
    let err_res = post_json_with_timeout("http://127.0.0.1:9/unreachable", &[], "{}", 50);
    assert!(err_res.is_err());

    drop(b2b_handle);
}

#[test]
fn ai_agent_stream_listener_and_prometheus_metrics_endpoint_work() {
    let mut state = B2bState::new(sample_config(10));
    state.register_tenant(
        "did:web:ai.example.com",
        "sk_ai_1",
        SaasPlanTier::EnterpriseSovereign,
        50,
    );

    let shared = Arc::new(Mutex::new(state.clone()));
    let (stream_addr, stream_handle) =
        start_ai_stream_listener("127.0.0.1", 0, shared).expect("start ai stream listener");

    let mut tcp = TcpStream::connect(&stream_addr).expect("connect to ai stream");
    tcp.write_all(b"{\"agent_did\":\"did:sonaraim:agent-1\",\"prompt\":\"Summarize order #42\"}\n")
        .expect("write ai frame");
    let _ = tcp.shutdown(std::net::Shutdown::Write);
    let mut streamed = String::new();
    tcp.read_to_string(&mut streamed)
        .expect("read streamed response");
    assert!(streamed.contains("\"stream\":\"sonaraim.ai.v1\""));
    assert!(streamed.contains("\"agent_did\":\"did:sonaraim:agent-1\""));
    assert!(streamed.contains("\"toll_free\":true"));
    drop(stream_handle);

    let (http_addr, http_handle) = start_test_server(state).expect("start http server");
    let auth = [("Authorization", "Bearer sk_ai_1")];
    let (st, _) = send_http(
        &http_addr,
        "POST",
        "/v1/messages",
        &auth,
        r#"{"recipient_did":"did:sonaraim:dave","category":"TRANSACTIONAL","onboarded":false}"#,
    );
    assert_eq!(st, 202);

    let (st, metrics_body) = send_http(&http_addr, "GET", "/metrics", &[], "");
    assert_eq!(st, 200);
    assert!(metrics_body.contains("sonaraim_b2b_tenants_total 1"));
    assert!(metrics_body.contains("sonaraim_b2b_messages_sent_total 1"));
    assert!(metrics_body.contains("sonaraim_b2b_card_actions_total 0"));

    let mut raw = TcpStream::connect(&http_addr).expect("connect metrics");
    raw.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write raw metrics req");
    let mut raw_resp = String::new();
    raw.read_to_string(&mut raw_resp)
        .expect("read raw metrics resp");
    assert!(raw_resp.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8"));

    drop(http_handle);
}
