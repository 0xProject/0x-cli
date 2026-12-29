use crate::api::solana_swap::{ApiInstruction, SolanaSwapResponse};
use crate::chain::retry::{with_retry, DEFAULT_RPC_RETRIES};
use crate::error::{CliError, ErrorCode};
use solana_client::client_error::ClientErrorKind;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_client::rpc_request::RpcError;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::message::{v0::Message as MessageV0, VersionedMessage};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::signer::keypair::Keypair;
use solana_sdk::signer::Signer;
use solana_sdk::transaction::VersionedTransaction;
use std::str::FromStr;
use std::time::Duration;

/// Convert an API instruction to a native Solana instruction.
fn convert_instruction(api_ix: &ApiInstruction) -> Result<Instruction, CliError> {
    let program_id_bytes: [u8; 32] =
        api_ix
            .program_id
            .clone()
            .try_into()
            .map_err(|_| CliError::Api {
                code: ErrorCode::ApiError,
                message: "Invalid program_id length in swap instructions".into(),
                status: None,
                details: None,
                suggestion: None,
            })?;

    let accounts: Result<Vec<AccountMeta>, CliError> = api_ix
        .accounts
        .iter()
        .map(|a| {
            let pubkey_bytes: [u8; 32] =
                a.pubkey.clone().try_into().map_err(|_| CliError::Api {
                    code: ErrorCode::ApiError,
                    message: "Invalid pubkey length in swap instructions".into(),
                    status: None,
                    details: None,
                    suggestion: None,
                })?;
            let pubkey = Pubkey::new_from_array(pubkey_bytes);
            Ok(if a.is_writable {
                AccountMeta::new(pubkey, a.is_signer)
            } else {
                AccountMeta::new_readonly(pubkey, a.is_signer)
            })
        })
        .collect();

    Ok(Instruction {
        program_id: Pubkey::new_from_array(program_id_bytes),
        accounts: accounts?,
        data: api_ix.data.clone(),
    })
}

/// Fetch address lookup tables from the Solana RPC.
async fn fetch_lookup_tables(
    rpc: &RpcClient,
    table_keys: &[String],
) -> Result<Vec<AddressLookupTableAccount>, CliError> {
    let mut tables = Vec::new();

    for key_str in table_keys {
        let key = Pubkey::from_str(key_str).map_err(|e| CliError::Api {
            code: ErrorCode::InputInvalid,
            message: format!("Invalid lookup table address '{key_str}': {e}"),
            status: None,
            details: None,
            suggestion: None,
        })?;

        let account = with_retry(DEFAULT_RPC_RETRIES, || async {
            rpc.get_account(&key).await
        })
        .await
        .map_err(|e| CliError::Transaction {
            code: ErrorCode::RpcError,
            message: format!("Failed to fetch lookup table {key_str}: {e}"),
            tx_hash: None,
            suggestion: None,
        })?;

        let table =
            solana_sdk::address_lookup_table::state::AddressLookupTable::deserialize(&account.data)
                .map_err(|e| CliError::Transaction {
                    code: ErrorCode::RpcError,
                    message: format!("Failed to deserialize lookup table {key_str}: {e}"),
                    tx_hash: None,
                    suggestion: None,
                })?;

        tables.push(AddressLookupTableAccount {
            key,
            addresses: table.addresses.to_vec(),
        });
    }

    Ok(tables)
}

/// Build, sign, simulate, and send a Solana swap transaction.
pub async fn execute_solana_swap(
    rpc_url: &str,
    keypair: &Keypair,
    swap_response: &SolanaSwapResponse,
    dry_run: bool,
    on_status: &dyn Fn(&str),
) -> Result<SolanaSwapResult, CliError> {
    let rpc = RpcClient::new_with_commitment(rpc_url.to_string(), CommitmentConfig::confirmed());

    // Step 1: Convert API instructions
    on_status("Building transaction...");
    let instructions: Result<Vec<Instruction>, _> = swap_response
        .instructions
        .iter()
        .map(convert_instruction)
        .collect();
    let instructions = instructions?;

    // Step 2: Fetch address lookup tables
    let lookup_tables = if swap_response.address_lookup_tables.is_empty() {
        Vec::new()
    } else {
        on_status("Fetching address lookup tables...");
        fetch_lookup_tables(&rpc, &swap_response.address_lookup_tables).await?
    };

    // Step 3: Get recent blockhash. Idempotent read; retry on transient
    // failure. The blockhash itself rotates ~every 400ms, so the value may
    // shift between attempts — that's fine, we only need a recent one.
    on_status("Fetching blockhash...");
    let (blockhash, last_valid_height) = with_retry(DEFAULT_RPC_RETRIES, || async {
        rpc.get_latest_blockhash_with_commitment(CommitmentConfig::confirmed())
            .await
    })
    .await
    .map_err(|e| CliError::Transaction {
        code: ErrorCode::RpcError,
        message: format!("Failed to get recent blockhash: {e}"),
        tx_hash: None,
        suggestion: None,
    })?;

    // Step 4: Compile V0 message
    let v0_message =
        MessageV0::try_compile(&keypair.pubkey(), &instructions, &lookup_tables, blockhash)
            .map_err(|e| CliError::Transaction {
                code: ErrorCode::SigningFailed,
                message: format!("Failed to compile transaction message: {e}"),
                tx_hash: None,
                suggestion: None,
            })?;

    // Step 5: Sign
    on_status("Signing transaction...");
    let tx = VersionedTransaction::try_new(VersionedMessage::V0(v0_message), &[keypair]).map_err(
        |e| CliError::Transaction {
            code: ErrorCode::SigningFailed,
            message: format!("Failed to sign transaction: {e}"),
            tx_hash: None,
            suggestion: None,
        },
    )?;

    // Step 6: Simulate. Idempotent — retry on transient RPC failures so a
    // single hiccup on the public mainnet endpoint doesn't masquerade as a
    // real revert.
    on_status("Simulating transaction...");
    let sim_result = with_retry(DEFAULT_RPC_RETRIES, || async {
        rpc.simulate_transaction(&tx).await
    })
    .await
    .map_err(|e| CliError::Transaction {
        code: ErrorCode::SimulationFailed,
        message: format!("Transaction simulation failed: {e}"),
        tx_hash: None,
        suggestion: None,
    })?;

    if let Some(err) = sim_result.value.err {
        // Carry the first 10 sim logs as a structured array on `details`
        // instead of stuffing them into the single-line `suggestion` field —
        // JSON consumers (agents) can read them programmatically.
        let logs = sim_result.value.logs.unwrap_or_default();
        let log_preview: Vec<&str> = logs.iter().take(10).map(String::as_str).collect();
        return Err(CliError::Api {
            code: ErrorCode::SimulationFailed,
            message: format!("Solana transaction simulation failed: {err:?}"),
            status: None,
            details: Some(serde_json::json!({ "simulation_logs": log_preview })),
            suggestion: Some(
                "Simulation failures can be transient (RPC hiccup, stale blockhash) or real (balance, slippage). Check the simulation_logs in details; one retry is reasonable, but don't retry in a loop.".into(),
            ),
        });
    }

    if dry_run {
        return Ok(SolanaSwapResult::DryRun);
    }

    submit_swap(&rpc, &tx, last_valid_height, on_status).await
}

async fn submit_swap(
    rpc: &RpcClient,
    tx: &VersionedTransaction,
    last_valid_height: u64,
    on_status: &dyn Fn(&str),
) -> Result<SolanaSwapResult, CliError> {
    on_status("Sending transaction...");
    // The fee payer's signature identifies the signed transaction even if
    // the RPC accepted it but the response was lost. Never rebuild it here.
    let signature = tx.signatures[0];
    match rpc.send_transaction(tx).await {
        Ok(_) => on_status(&format!("Transaction sent: {signature}")),
        Err(err) if submission_uncertain(err.kind()) => {
            on_status(&format!("Submission uncertain. Checking {signature}"));
        }
        Err(err) => {
            return Err(CliError::Transaction {
                code: ErrorCode::SigningFailed,
                message: format!("Failed to send transaction: {err}"),
                tx_hash: None,
                suggestion: None,
            })
        }
    }
    on_status("Waiting for confirmation...");
    confirm_swap(rpc, signature, last_valid_height).await
}

fn submission_uncertain(error: &ClientErrorKind) -> bool {
    match error {
        // The SDK reports a mismatched response signature as RpcRequestError.
        ClientErrorKind::Io(_)
        | ClientErrorKind::SerdeJson(_)
        | ClientErrorKind::RpcError(RpcError::ParseError(_) | RpcError::RpcRequestError(_)) => true,
        ClientErrorKind::Reqwest(err) => {
            err.is_timeout()
                || err.is_body()
                || err.is_decode()
                || (err.is_request() && !err.is_connect())
                || err.status().is_some_and(|status| status.is_server_error())
        }
        _ => false,
    }
}

async fn confirm_swap(
    rpc: &RpcClient,
    signature: Signature,
    last_valid_height: u64,
) -> Result<SolanaSwapResult, CliError> {
    let unresolved = |reason: &str| CliError::Transaction {
        code: ErrorCode::TransactionTimeout,
        message: format!("Could not confirm Solana transaction {signature}: {reason}"),
        tx_hash: Some(signature.to_string()),
        suggestion: Some("Do not resubmit. Check the signature on Solscan.".into()),
    };
    let commitment = CommitmentConfig::confirmed();
    let poll = async {
        let mut expired = false;
        loop {
            // The boolean confirmation helper conflates pending and failed transactions.
            let response = if expired {
                rpc.get_signature_statuses_with_history(&[signature]).await
            } else {
                rpc.get_signature_statuses(&[signature]).await
            };
            let status = match response {
                Ok(response) => response.value.into_iter().next().flatten(),
                Err(err) => {
                    tracing::debug!("Solana signature lookup failed: {err}");
                    None
                }
            };
            if let Some(status) = status.filter(|s| s.satisfies_commitment(commitment)) {
                if let Some(err) = status.err.or_else(|| status.status.err()) {
                    return Err(CliError::Transaction {
                        code: ErrorCode::TransactionReverted,
                        message: format!("Solana transaction {signature} failed: {err}"),
                        tx_hash: Some(signature.to_string()),
                        suggestion: None,
                    });
                }
                return Ok(SolanaSwapResult::Success {
                    signature: signature.to_string(),
                });
            }
            // A transaction may have landed before expiry. Check history once.
            if expired {
                return Err(unresolved("blockhash expired without a confirmed result"));
            }
            if rpc
                .get_block_height_with_commitment(commitment)
                .await
                .is_ok_and(|height| height > last_valid_height)
            {
                expired = true;
                continue;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    // Include stalled RPC reads and sleeps in the same budget.
    tokio::select! {
        biased;
        result = tokio::time::timeout(Duration::from_secs(120), poll) => {
            result.unwrap_or_else(|_| Err(unresolved("timed out after 120s")))
        }
        () = crate::api::poll::interrupted() => Err(unresolved("confirmation interrupted")),
    }
}

#[derive(Debug)]
pub enum SolanaSwapResult {
    Success { signature: String },
    DryRun,
}

/// Sign a pre-serialized transaction (for cross-chain Solana origin).
pub fn sign_preserialized_transaction(
    base64_tx: &str,
    signers: &[&Keypair],
) -> Result<VersionedTransaction, CliError> {
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, base64_tx)
        .map_err(|e| CliError::Transaction {
            code: ErrorCode::SigningFailed,
            message: format!("Failed to decode base64 transaction: {e}"),
            tx_hash: None,
            suggestion: None,
        })?;

    let mut tx: VersionedTransaction =
        bincode::deserialize(&bytes).map_err(|e| CliError::Transaction {
            code: ErrorCode::SigningFailed,
            message: format!("Failed to deserialize Solana transaction: {e}"),
            tx_hash: None,
            suggestion: None,
        })?;

    if tx.signatures.is_empty() {
        return Err(CliError::Transaction {
            code: ErrorCode::SigningFailed,
            message: "Pre-built transaction has no signature slots".into(),
            tx_hash: None,
            suggestion: None,
        });
    }

    // Each required-signer slot maps to the same-index static account key.
    // Sign every slot we hold a keypair for; any slot left unsigned is an
    // error (the network would reject the transaction anyway).
    let msg_bytes = tx.message.serialize();
    let signer_keys: Vec<Pubkey> = tx
        .message
        .static_account_keys()
        .iter()
        .take(tx.signatures.len())
        .copied()
        .collect();
    for (slot, key) in signer_keys.iter().enumerate() {
        let Some(signer) = signers.iter().find(|kp| kp.pubkey() == *key) else {
            return Err(CliError::Transaction {
                code: ErrorCode::SigningFailed,
                message: format!("No keypair available for required signer {key}"),
                tx_hash: None,
                suggestion: None,
            });
        };
        tx.signatures[slot] = signer.sign_message(&msg_bytes);
    }

    Ok(tx)
}

#[cfg(test)]
mod sign_tests {
    use super::*;
    use solana_sdk::hash::Hash;
    use solana_sdk::message::v0::Message;
    use solana_sdk::signature::Signature;
    use solana_sdk::signer::Signer;

    fn two_signer_tx_base64(payer: &Keypair, extra: &Keypair) -> String {
        let ix = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![
                AccountMeta::new(payer.pubkey(), true),
                AccountMeta::new(extra.pubkey(), true),
            ],
            data: vec![1, 2, 3],
        };
        let msg = Message::try_compile(&payer.pubkey(), &[ix], &[], Hash::new_unique()).unwrap();
        let n = msg.header.num_required_signatures as usize;
        let tx = VersionedTransaction {
            signatures: vec![Signature::default(); n],
            message: VersionedMessage::V0(msg),
        };
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            bincode::serialize(&tx).unwrap(),
        )
    }

    #[test]
    fn signs_all_required_slots_with_matching_keypairs() {
        let payer = Keypair::new();
        let extra = Keypair::new();
        let b64 = two_signer_tx_base64(&payer, &extra);

        let tx = sign_preserialized_transaction(&b64, &[&payer, &extra]).unwrap();

        assert_eq!(tx.signatures.len(), 2);
        let msg_bytes = tx.message.serialize();
        let keys = tx.message.static_account_keys();
        for (slot, sig) in tx.signatures.iter().enumerate() {
            assert_ne!(*sig, Signature::default());
            assert!(sig.verify(keys[slot].as_ref(), &msg_bytes));
        }
    }

    #[test]
    fn errors_when_a_required_signer_is_missing() {
        let payer = Keypair::new();
        let extra = Keypair::new();
        let b64 = two_signer_tx_base64(&payer, &extra);

        let err = sign_preserialized_transaction(&b64, &[&payer]).unwrap_err();
        assert!(err.to_string().contains(&extra.pubkey().to_string()));
    }
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;
    use serde_json::json;
    use solana_client::rpc_request::RpcRequest;

    #[tokio::test]
    async fn confirmed_instruction_error_is_a_revert() {
        let rpc = RpcClient::new_mock("instruction_error".into());
        let signature = Signature::new_unique();
        let error = confirm_swap(&rpc, signature, 1234).await.unwrap_err();
        assert_eq!(error.exit_code(), 11);
        assert!(error.to_string().contains(&signature.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_confirmation_after_missing_and_processed_status() {
        let mocks = [
            (
                RpcRequest::GetSignatureStatuses,
                json!({"context":{"slot":1}, "value":[null]}),
            ),
            (
                RpcRequest::GetSignatureStatuses,
                json!({
                    "context":{"slot":2},
                    "value":[{
                        "slot":2, "confirmations":0, "confirmationStatus":"processed",
                        "err":"AccountInUse", "status":{"Err":"AccountInUse"}
                    }]
                }),
            ),
        ]
        .into_iter()
        .collect();
        // The SDK returns a finalised success after the scripted observations.
        let rpc = RpcClient::new_mock_with_mocks_map("succeeds", mocks);
        let signature = Signature::new_unique();
        let start = tokio::time::Instant::now();
        assert!(matches!(
            confirm_swap(&rpc, signature, 1234).await.unwrap(),
            SolanaSwapResult::Success { signature: actual } if actual == signature.to_string()
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_blockhash_without_a_receipt_stays_unresolved() {
        let mocks = [(RpcRequest::GetBlockHeight, json!(101))]
            .into_iter()
            .collect();
        let rpc = RpcClient::new_mock_with_mocks_map("sig_not_found", mocks);
        let signature = Signature::new_unique();
        let error = confirm_swap(&rpc, signature, 100).await.unwrap_err();
        assert_eq!(error.exit_code(), 12);
        assert!(error.to_string().contains("expired"));
        assert!(error.to_string().contains(&signature.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_checks_history_for_an_already_confirmed_swap() {
        let mocks = [
            (
                RpcRequest::GetSignatureStatuses,
                json!({"context":{"slot":1}, "value":[null]}),
            ),
            (RpcRequest::GetBlockHeight, json!(101)),
            (
                RpcRequest::GetSignatureStatuses,
                json!({
                    "context":{"slot":2},
                    "value":[{
                        "slot":1, "confirmations":1, "confirmationStatus":"confirmed",
                        "err":null, "status":{"Ok":null}
                    }]
                }),
            ),
        ]
        .into_iter()
        .collect();
        let rpc = RpcClient::new_mock_with_mocks_map("sig_not_found", mocks);
        let signature = Signature::new_unique();
        assert!(matches!(
            confirm_swap(&rpc, signature, 100).await.unwrap(),
            SolanaSwapResult::Success { signature: actual } if actual == signature.to_string()
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn missing_status_or_unavailable_rpc_times_out_with_signature() {
        for scenario in ["sig_not_found", "fails"] {
            let rpc = RpcClient::new_mock(scenario.into());
            let signature = Signature::new_unique();
            let start = tokio::time::Instant::now();
            // The mock height is 1234, the last height at which the hash is valid.
            let error = confirm_swap(&rpc, signature, 1234).await.unwrap_err();
            assert_eq!(error.exit_code(), 12);
            assert!(error.to_string().contains(&signature.to_string()));
            assert_eq!(start.elapsed(), Duration::from_secs(120));
        }
    }

    #[tokio::test]
    async fn missing_or_mismatched_submit_response_checks_the_local_signature() {
        let signature = Signature::new_unique();
        let tx = VersionedTransaction {
            signatures: vec![signature],
            ..Default::default()
        };
        for response in [json!(null), json!(Signature::new_unique().to_string())] {
            let mocks = [(RpcRequest::SendTransaction, response)]
                .into_iter()
                .collect();
            let rpc = RpcClient::new_mock_with_mocks_map("succeeds", mocks);
            assert!(matches!(
                submit_swap(&rpc, &tx, 1234, &|_| {}).await.unwrap(),
                SolanaSwapResult::Success { signature: actual } if actual == signature.to_string()
            ));
        }
    }
}
