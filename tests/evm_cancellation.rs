//! Interrupt the real CLI before or during a broadcast with the RPC reply held open.
#![cfg(unix)]

use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

const ETH: &str = "0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE";
const USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";

#[tokio::test]
async fn ctrl_c_during_nonce_lookup_cancels_before_broadcast() {
    let (result, _) = interrupt_at("eth_getTransactionCount", false).await;
    assert_eq!(result["exit_code"], 20);
    assert_eq!(result["error"]["code"], "USER_CANCELLED");
    assert!(result["error"].get("details").is_none());
}

#[tokio::test]
async fn ctrl_c_during_broadcast_keeps_the_signed_swap_and_approval_hashes() {
    for approval in [false, true] {
        let (result, request) = interrupt_at("eth_sendRawTransaction", approval).await;
        let raw = request["params"][0].as_str().unwrap();
        assert_eq!(raw.contains("095ea7b3"), approval);
        let bytes = hex::decode(raw.strip_prefix("0x").unwrap()).unwrap();
        let hash = format!("{:?}", alloy::primitives::keccak256(bytes));
        assert_eq!(result["exit_code"], 12);
        assert_eq!(result["error"]["code"], "TRANSACTION_TIMEOUT");
        assert_eq!(result["error"]["retryable"], false);
        assert_eq!(result["error"]["details"]["tx_hash"], hash);
    }
}

async fn interrupt_at(method: &str, approval: bool) -> (Value, Value) {
    let (sell, buy) = if approval { (USDC, ETH) } else { (ETH, USDC) };
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".0x-config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!("[profiles.mock]\nbase_url = \"{url}\"\napi_key = \"dummy\"\n"),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_0x"))
        .env_clear()
        .env("HOME", home.path())
        .env("DO_NOT_TRACK", "1")
        .env("ZEROEX_EVM_PRIVATE_KEY", format!("0x{:064x}", 1))
        .env("ZEROEX_RPC_URL", &url)
        .args([
            "--profile",
            "mock",
            "--quiet",
            "--yes",
            "-o",
            "json-envelope",
        ])
        .args([
            "swap", "--chain", "base", "--sell", sell, "--buy", buy, "--amount", "1",
        ])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();

    let serve = async {
        loop {
            let (socket, _) = server.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut len = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                    len = size.trim().parse().unwrap();
                }
            }
            let reply = if len == 0 {
                let allowance = approval.then(|| json!({"actual": "0", "spender": USDC}));
                json!({
                    "liquidityAvailable": true, "sellToken": sell, "buyToken": buy,
                    "sellAmount": "1", "buyAmount": "2", "minBuyAmount": "1",
                    "issues": {"allowance": allowance}, "route": {"fills": [], "tokens": []}, "zid": "test",
                    "transaction": {"to": USDC, "data": "0x", "value": "1", "gas": "100000", "gasPrice": "1000000000"}
                })
            } else {
                let mut body = vec![0; len];
                reader.read_exact(&mut body).await.unwrap();
                let rpc: Value = serde_json::from_slice(&body).unwrap();
                let result = match rpc["method"].as_str().unwrap() {
                    m if m == method => {
                        assert!(Command::new("kill")
                            .args(["-INT", &pid.to_string()])
                            .status()
                            .await
                            .unwrap()
                            .success());
                        // Keep the connection open until the process exits.
                        return (reader, rpc);
                    }
                    "eth_chainId" => json!("0x2105"),
                    "eth_call" => json!(format!("0x{:064x}", 0)),
                    "eth_getTransactionCount" => json!("0x0"),
                    "eth_estimateGas" => json!("0x10000"),
                    "eth_feeHistory" => json!({
                        "baseFeePerGas": ["0x1", "0x1"], "gasUsedRatio": [0.5], "reward": [["0x1"]]
                    }),
                    method => panic!("unexpected RPC call: {method}"),
                };
                json!({"jsonrpc": "2.0", "id": rpc["id"], "result": result})
            };
            let body = reply.to_string();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    };

    let ((_, request), output) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(serve, child.wait_with_output())
    })
    .await
    .expect("CLI did not cancel with the RPC request still open");
    let output = output.unwrap();
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["exit_code"], output.status.code().unwrap());
    (result, request)
}
