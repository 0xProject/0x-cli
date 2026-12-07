//! `0x status --type cross-chain` against a local stand-in for
//! GET /cross-chain/status.

use assert_cmd::Command;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const ORIGIN_TX: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const REFUND_TX: &str = "0x2222222222222222222222222222222222222222222222222222222222222222";

struct MockApi {
    home: TempDir,
    requests: Arc<AtomicUsize>,
}

impl MockApi {
    /// Serves `responses` in order, repeating the last one.
    fn serve(responses: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let served = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).unwrap() {
                        0 => break,
                        n => head.extend_from_slice(&buf[..n]),
                    }
                }
                let i = served.fetch_add(1, Ordering::SeqCst);
                let body = responses[i.min(responses.len() - 1)].to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let home = TempDir::new().unwrap();
        let config_dir = home.path().join(".0x-config");
        std::fs::create_dir(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!("[profiles.mock]\nbase_url = \"{base_url}\"\napi_key = \"dummy\"\n"),
        )
        .unwrap();
        Self { home, requests }
    }

    fn status(&self, extra: &[&str]) -> String {
        let out = Command::cargo_bin("0x")
            .unwrap()
            .env("HOME", self.home.path())
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("ZEROEX_API_KEY")
            .args(["--profile", "mock", "--quiet", "status", ORIGIN_TX])
            .args(["--type", "cross-chain", "--chain", "base"])
            .args(extra)
            // A `--poll` that fails to stop would otherwise run for an hour.
            .timeout(Duration::from_secs(30))
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).unwrap()
    }

    fn status_json(&self, extra: &[&str]) -> Value {
        let args: Vec<&str> = ["-o", "json"].iter().chain(extra).copied().collect();
        serde_json::from_str(&self.status(&args)).unwrap()
    }

    fn status_human(&self) -> String {
        self.status(&["-o", "human"])
    }
}

fn tx(hash: &str) -> Value {
    json!({"chainId": 8453, "chain": "base", "txHash": hash, "timestamp": 1754335333})
}

fn response(status: &str, transactions: Vec<Value>, failure: Value) -> Value {
    json!({
        "status": status,
        "bridge": "relay",
        "steps": [],
        "transactions": transactions,
        "failure": failure,
        "zid": "0xabc",
    })
}

fn recovery(manual_transaction: Value, deadline: Value, settled_amount: Value) -> Value {
    json!({
        "chainId": 8453,
        "token": "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
        "amount": "1000000",
        "estimatedTimeSeconds": 6,
        "deadline": deadline,
        "manualTransaction": manual_transaction,
        "settledAmount": settled_amount,
    })
}

fn manual_action_without_recovery() -> Value {
    response(
        "bridge_failed",
        vec![tx(ORIGIN_TX)],
        json!({"status": "manual_action_required", "reason": "slippage", "transactions": [], "recovery": null}),
    )
}

fn refund_succeeded() -> Value {
    response(
        "bridge_failed",
        vec![tx(ORIGIN_TX)],
        json!({
            "status": "refund_succeeded",
            "reason": "slippage",
            "transactions": [tx(REFUND_TX), {"chainId": 8453, "txHash": null}],
            "recovery": recovery(Value::Null, Value::Null, json!("998000")),
        }),
    )
}

#[test]
fn json_reports_why_the_bridge_failed_and_that_action_is_required() {
    let data = MockApi::serve(vec![manual_action_without_recovery()]).status_json(&[]);

    assert!(data.get("failure_status").is_none());
    assert_eq!(data["failure_reason"], "slippage");
    assert_eq!(data["failure"]["status"], "manual_action_required");
    assert_eq!(data["failure"]["reason"], "slippage");
    assert!(data["failure"].get("recovery").is_none());
    assert_eq!(
        data["status_detail"],
        "Bridge transfer failed - MANUAL ACTION REQUIRED to recover funds"
    );
}

#[test]
fn json_reports_the_refund_transaction_and_recovery() {
    let data = MockApi::serve(vec![refund_succeeded()]).status_json(&[]);

    assert_eq!(data["failure"]["status"], "refund_succeeded");
    assert_eq!(data["failure"]["transactions"][0]["tx_hash"], REFUND_TX);
    assert_eq!(
        data["failure"]["transactions"][0]["explorer_url"],
        format!("https://basescan.org/tx/{REFUND_TX}")
    );
    let recovery = &data["failure"]["recovery"];
    assert_eq!(recovery["chain_id"], "8453");
    assert_eq!(recovery["amount"], "1000000");
    assert_eq!(recovery["settled_amount"], "998000");
    assert_eq!(recovery["estimated_time_seconds"], 6);
}

#[test]
fn json_keeps_the_legacy_flat_failure_reason() {
    let body = json!({"status": "bridge_failed", "failureReason": "expired"});
    let data = MockApi::serve(vec![body]).status_json(&[]);

    assert_eq!(data["failure_reason"], "expired");
    assert!(data.get("failure").is_none());
}

#[test]
fn json_omits_failure_fields_when_the_bridge_has_not_failed() {
    let body = response("bridge_filled", vec![tx(ORIGIN_TX)], Value::Null);
    let data = MockApi::serve(vec![body]).status_json(&[]);

    assert!(data.get("failure_reason").is_none());
    assert!(data.get("failure").is_none());
}

#[test]
fn unrecognised_failure_values_are_passed_through() {
    let body = response(
        "bridge_failed",
        vec![],
        json!({"status": "escalated", "reason": "brand_new_reason", "transactions": [], "recovery": null}),
    );
    let data = MockApi::serve(vec![body]).status_json(&[]);

    assert_eq!(data["failure"]["status"], "escalated");
    assert_eq!(data["failure_reason"], "brand_new_reason");
    assert_eq!(data["status_detail"], "Bridge transfer failed");
}

#[test]
fn human_output_makes_required_manual_action_unmistakable() {
    let out = MockApi::serve(vec![manual_action_without_recovery()]).status_human();

    assert!(out.contains("MANUAL ACTION REQUIRED"), "{out}");
    assert!(out.contains("Status:    manual_action_required"), "{out}");
    assert!(out.contains("Reason:    slippage"), "{out}");
    assert!(
        out.contains("No recovery transaction was returned. Contact 0x support"),
        "{out}"
    );
}

#[test]
fn human_output_points_at_the_recovery_transaction_and_deadline() {
    let mut body = response(
        "bridge_failed",
        vec![tx(ORIGIN_TX)],
        json!({
            "status": "manual_action_required",
            "reason": "out_of_gas",
            "transactions": [],
            "recovery": recovery(
                json!({"chainType": "evm", "details": {"to": "0xabc", "data": "0xdeadbeef"}}),
                json!(1798761600),
                Value::Null,
            ),
        }),
    );
    body["failureReason"] = json!("legacy_summary");
    let api = MockApi::serve(vec![body]);

    let out = api.status_human();
    assert!(out.contains("Reason:    out_of_gas"), "{out}");
    assert!(out.contains("Chain:     Base"), "{out}");
    assert!(out.contains("Amount:    1000000 (base units)"), "{out}");
    assert!(out.contains("Deadline:  1798761600 (unix time)"), "{out}");
    assert!(out.contains("failure.recovery.manual_transaction"), "{out}");

    let data = api.status_json(&[]);
    assert_eq!(data["failure_reason"], "legacy_summary");
    assert_eq!(data["failure"]["reason"], "out_of_gas");
    assert_eq!(
        data["failure"]["recovery"]["manual_transaction"]["details"]["data"],
        "0xdeadbeef"
    );
}

#[test]
fn human_output_labels_the_refund_transaction_as_a_refund() {
    let nested_only = refund_succeeded();
    let mut repeated = nested_only.clone();
    repeated["transactions"]
        .as_array_mut()
        .unwrap()
        .push(tx(REFUND_TX));
    let tx_line = format!("Tx:        {REFUND_TX}");
    let explorer = format!("https://basescan.org/tx/{REFUND_TX}");

    for body in [nested_only, repeated] {
        let out = MockApi::serve(vec![body]).status_human();

        assert!(out.contains("funds were refunded"), "{out}");
        assert_eq!(out.matches("Refund (Base)").count(), 1, "{out}");
        assert_eq!(out.matches(tx_line.as_str()).count(), 1, "{out}");
        assert_eq!(out.matches(explorer.as_str()).count(), 1, "{out}");
        assert!(!out.contains("Destination"), "{out}");
        assert!(out.contains("Status:    refund_succeeded"), "{out}");
        assert!(out.contains("Settled:   998000 (base units)"), "{out}");
        assert!(!out.contains("ACTION REQUIRED"), "{out}");
    }
}

#[test]
fn poll_stops_on_a_failure_that_needs_manual_action() {
    let pending = response("bridge_pending", vec![tx(ORIGIN_TX)], Value::Null);
    let api = MockApi::serve(vec![pending, manual_action_without_recovery()]);

    let data = api.status_json(&["--poll", "--poll-interval", "1"]);

    assert_eq!(data["terminal"], true);
    assert_eq!(data["failure"]["status"], "manual_action_required");
    assert_eq!(api.requests.load(Ordering::SeqCst), 2);
}

/// `bridge_failed` is the API's final bridge status. A refund lands on its own
/// schedule, so polling on would turn a known failure into a timeout.
#[test]
fn poll_stops_while_a_refund_is_still_pending() {
    let body = response(
        "bridge_failed",
        vec![tx(ORIGIN_TX)],
        json!({"status": "refund_pending", "reason": "expired", "recovery": {"estimatedTimeSeconds": 90}}),
    );
    let api = MockApi::serve(vec![body]);

    let data = api.status_json(&["--poll", "--poll-interval", "1"]);

    assert_eq!(data["terminal"], true);
    assert_eq!(data["failure"]["status"], "refund_pending");
    assert_eq!(data["failure"]["recovery"]["estimated_time_seconds"], 90);
    assert_eq!(api.requests.load(Ordering::SeqCst), 1);

    let out = api.status_human();
    assert!(out.contains("refund is pending"), "{out}");
    assert!(out.contains("Estimate:  90 seconds"), "{out}");
    assert!(out.contains("Run `0x status` again"), "{out}");
}
