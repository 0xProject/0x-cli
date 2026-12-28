use crate::api::poll::interrupted;
use crate::chain::retry::{with_retry, DEFAULT_RPC_RETRIES};
use crate::cli::ApprovalStrategy;
use crate::error::{CliError, ErrorCode};
use alloy::consensus::TxEnvelope;
use alloy::network::{Ethereum, TransactionBuilder};
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{PendingTransactionBuilder, Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolEvent;
use std::future::Future;
use std::str::FromStr;
use std::time::Duration;

// Minimal ERC-20 ABI for allowance checking, approvals, and decoding the
// post-swap Transfer events so we can report the *actual* buy amount the
// user received rather than only the quote estimate.
sol! {
    #[sol(rpc)]
    contract IERC20 {
        function approve(address spender, uint256 amount) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
        function balanceOf(address account) external view returns (uint256);
        function decimals() external view returns (uint8);
        function symbol() external view returns (string);

        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

/// Create a provider and execute a swap. Uses a concrete provider type internally.
pub struct EvmExecutor;

impl EvmExecutor {
    /// Fail closed if the RPC reports a chain_id that doesn't match the one
    /// the user selected via --chain. Catches "I pointed --rpc-url at an Arbitrum
    /// endpoint while passing --chain ethereum" type mistakes before any
    /// transaction (or approval) is signed.
    async fn verify_chain_id<P: Provider>(
        provider: &P,
        expected: u64,
        rpc_url: &str,
    ) -> Result<(), CliError> {
        // Idempotent read — safe to retry on transient RPC failures.
        let reported = with_retry(DEFAULT_RPC_RETRIES, || async {
            provider.get_chain_id().await
        })
        .await
        .map_err(|e| CliError::Api {
            code: ErrorCode::RpcError,
            message: format!("Failed to read chain_id from RPC: {e}"),
            status: None,
            details: None,
            suggestion: Some("Check that the RPC endpoint is reachable".into()),
        })?;
        if reported != expected {
            return Err(CliError::Api {
                code: ErrorCode::ChainNotSupported,
                message: format!(
                    "RPC at {rpc_url} reports chain_id {reported}, but --chain selected {expected}. Refusing to sign cross-chain."
                ),
                status: None,
                details: None,
                suggestion: Some(
                    "Configure --rpc-url (or `0x config set rpc.<chain> <url>`) to match the selected chain".into(),
                ),
            });
        }
        Ok(())
    }

    /// Ensure `spender` has at least `sell_amount` allowance to spend `sell_token`
    /// on behalf of the signer. Sends an approval tx and waits for confirmation
    /// when allowance is insufficient. Returns whether an approval was sent.
    ///
    /// In `dry_run` mode, reports the gap on stderr and returns `Ok(false)` —
    /// no on-chain tx is sent. Callers using dry-run for "simulate the swap"
    /// must therefore tolerate a real transferFrom revert if allowance is short.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_allowance(
        rpc_url: &str,
        chain_id: u64,
        signer: PrivateKeySigner,
        sell_token: &str,
        spender: &str,
        sell_amount: &str,
        approval_strategy: ApprovalStrategy,
        dry_run: bool,
        on_status: &dyn Fn(&str),
    ) -> Result<bool, CliError> {
        Self::approve_if_needed(
            rpc_url,
            chain_id,
            signer,
            sell_token,
            spender,
            sell_amount,
            approval_strategy,
            dry_run,
            on_status,
            std::pin::pin!(interrupted()),
        )
        .await
        .map(|hash| hash.is_some())
    }

    /// Keep a confirmed approval distinct from the subsequent swap.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn approve_if_needed(
        rpc_url: &str,
        chain_id: u64,
        signer: PrivateKeySigner,
        sell_token: &str,
        spender: &str,
        sell_amount: &str,
        approval_strategy: ApprovalStrategy,
        dry_run: bool,
        on_status: &dyn Fn(&str),
        mut interrupt: impl Future<Output = ()> + Unpin,
    ) -> Result<Option<String>, CliError> {
        let prepare = async {
            let address = signer.address();

            let provider = ProviderBuilder::new()
                .wallet(signer)
                .connect(rpc_url)
                .await
                .map_err(|e| CliError::Api {
                    code: ErrorCode::RpcError,
                    message: format!("Failed to connect to RPC: {e}"),
                    status: None,
                    details: None,
                    suggestion: Some(format!("Check the RPC URL: {rpc_url}")),
                })?;

            Self::verify_chain_id(&provider, chain_id, rpc_url).await?;

            let token_addr = Address::from_str(sell_token).map_err(|e| CliError::Api {
                code: ErrorCode::InputInvalid,
                message: format!("Invalid sell token address: {e}"),
                status: None,
                details: None,
                suggestion: None,
            })?;
            let spender_addr = Address::from_str(spender).map_err(|e| CliError::Api {
                code: ErrorCode::InputInvalid,
                message: format!("Invalid spender address: {e}"),
                status: None,
                details: None,
                suggestion: None,
            })?;
            let sell_amount_u256 = U256::from_str(sell_amount).map_err(|e| CliError::Api {
                code: ErrorCode::InputInvalid,
                message: format!("Invalid sell amount '{sell_amount}': {e}"),
                status: None,
                details: None,
                suggestion: None,
            })?;

            on_status("Checking token allowance...");
            let contract = IERC20::new(token_addr, &provider);
            // Idempotent read — safe to retry on transient RPC failures.
            let current_allowance = with_retry(DEFAULT_RPC_RETRIES, || async {
                contract.allowance(address, spender_addr).call().await
            })
            .await
            .map_err(|e| CliError::Transaction {
                code: ErrorCode::RpcError,
                message: format!("Failed to check allowance: {e}"),
                tx_hash: None,
                suggestion: None,
            })?;

            if current_allowance >= sell_amount_u256 {
                return Ok(None);
            }

            if dry_run {
                on_status("Approval needed (skipped in dry-run)");
                return Ok(None);
            }

            let approve_amount = match approval_strategy {
                ApprovalStrategy::Exact => sell_amount_u256,
                ApprovalStrategy::Unlimited => U256::MAX,
            };

            let tx = contract
                .approve(spender_addr, approve_amount)
                .into_transaction_request();
            let signed = provider
                .fill(tx)
                .await
                .map_err(|e| send_error("approval", e))?;
            let envelope = signed
                .try_into_envelope()
                .map_err(|_| send_error("approval", "missing signed transaction"))?;
            Ok(Some((provider, envelope)))
        };

        let prepared = tokio::select! {
            biased;
            () = &mut interrupt => return Err(CliError::UserCancelled),
            result = prepare => result?,
        };
        let Some((provider, envelope)) = prepared else {
            return Ok(None);
        };

        on_status("Sending token approval...");
        let pending = broadcast(&provider, envelope, "approval", &mut interrupt).await?;
        let approval_hash = format!("{:?}", pending.tx_hash());
        on_status(&format!("Approval tx sent: {approval_hash}"));

        let receipt = tokio::select! {
            biased;
            () = interrupt => {
                return Err(receipt_unknown(approval_hash, "Approval sent. Confirmation interrupted.".into()));
            }
            result = tokio::time::timeout(Duration::from_secs(120), pending.get_receipt()) => result,
        };

        match receipt {
            Ok(Ok(r)) => {
                if !r.status() {
                    return Err(CliError::Transaction {
                        code: ErrorCode::TransactionReverted,
                        message: "Approval transaction reverted".into(),
                        tx_hash: Some(approval_hash),
                        suggestion: None,
                    });
                }
            }
            Ok(Err(e)) => {
                return Err(receipt_unknown(
                    approval_hash,
                    format!("Approval receipt error: {e}"),
                ))
            }
            Err(_) => {
                return Err(receipt_unknown(
                    approval_hash,
                    "Approval sent but confirmation timed out after 120s".into(),
                ))
            }
        }

        on_status("Approval confirmed");
        Ok(Some(approval_hash))
    }

    /// Check allowance, optionally approve, simulate, and send a swap transaction.
    /// `chain_id` binds the signed transaction to a specific chain — this both
    /// prevents replay onto a different chain and guards against a misconfigured
    /// `--rpc-url` pointing at the wrong network (we verify the RPC reports the
    /// same chain id before sending anything).
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_swap(
        rpc_url: &str,
        chain_id: u64,
        signer: PrivateKeySigner,
        sell_token: &str,
        spender: Option<&str>,
        sell_amount: &str,
        approval_strategy: ApprovalStrategy,
        to: &str,
        data: &str,
        value: &str,
        gas: Option<&str>,
        gas_price: Option<&str>,
        // When Some, post-receipt we scan the logs for ERC-20 Transfer events
        // crediting the signer with this token, and surface the sum as the
        // settled buy amount alongside the quote. Cross-chain pass None
        // (bridge output lands on a different chain — not visible from this
        // origin receipt).
        buy_token: Option<&str>,
        dry_run: bool,
        on_status: &dyn Fn(&str),
    ) -> Result<SwapResult, CliError> {
        // Keep listening across the handoff, including while reporting approval.
        let mut interrupt = std::pin::pin!(interrupted());
        let approval_hash = if let Some(spender_addr_str) = spender {
            Self::approve_if_needed(
                rpc_url,
                chain_id,
                signer.clone(),
                sell_token,
                spender_addr_str,
                sell_amount,
                approval_strategy,
                dry_run,
                on_status,
                &mut interrupt,
            )
            .await?
        } else {
            None
        };

        Self::send_swap(
            rpc_url, chain_id, signer, to, data, value, gas, gas_price, buy_token, dry_run,
            on_status, interrupt,
        )
        .await
        .map_err(|err| err.with_approval(approval_hash))
    }

    /// Send after the caller has handled allowance, using the same signal listener.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_swap(
        rpc_url: &str,
        chain_id: u64,
        signer: PrivateKeySigner,
        to: &str,
        data: &str,
        value: &str,
        gas: Option<&str>,
        gas_price: Option<&str>,
        buy_token: Option<&str>,
        dry_run: bool,
        on_status: &dyn Fn(&str),
        mut interrupt: impl Future<Output = ()> + Unpin,
    ) -> Result<SwapResult, CliError> {
        // Preparation includes Alloy's nonce and gas RPCs. Keep it cancellable
        // until we have a signed envelope ready for a single broadcast.
        let address = signer.address();
        let prepared = tokio::select! {
            biased;
            () = &mut interrupt => return Err(CliError::UserCancelled),
            result = Self::prepare_swap(
                rpc_url, chain_id, signer, to, data, value, gas, gas_price, dry_run, on_status,
            ) => result?,
        };
        let Some((provider, envelope)) = prepared else {
            return Ok(SwapResult::DryRun);
        };

        on_status("Sending swap transaction...");
        let pending = broadcast(&provider, envelope, "transaction", &mut interrupt).await?;

        let tx_hash = format!("{:?}", pending.tx_hash());
        on_status(&format!("Transaction sent: {tx_hash}"));

        // Step 5: Wait for receipt with explicit timeout
        on_status("Waiting for confirmation...");
        let receipt = tokio::select! {
            biased;
            result = tokio::time::timeout(Duration::from_secs(120), pending.get_receipt()) => result,
            () = interrupt => {
                return Err(receipt_unknown(tx_hash, "Transaction sent. Confirmation interrupted.".into()));
            }
        };

        let receipt = match receipt {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return Err(receipt_unknown(
                    tx_hash,
                    format!("Transaction sent but receipt failed: {e}"),
                ))
            }
            Err(_) => {
                return Err(receipt_unknown(
                    tx_hash,
                    "Transaction sent but confirmation timed out after 120s".into(),
                ))
            }
        };

        if !receipt.status() {
            return Err(CliError::Transaction {
                code: ErrorCode::TransactionReverted,
                message: "Swap transaction reverted on-chain".into(),
                tx_hash: Some(tx_hash),
                suggestion: Some(
                    "The swap failed. Possible causes: slippage exceeded, insufficient balance, or token restrictions."
                        .into(),
                ),
            });
        }

        // Decode the actual settled buy amount from the receipt's logs. We
        // scan for ERC-20 Transfer events from any source to the signer's
        // address on the buy_token contract and sum them. A `None` result
        // either means buy_token wasn't passed (cross-chain origin), or no
        // matching Transfer was emitted — common for native-asset buys
        // (the 0x sentinel `0xEeEeE…EEeE` is not a real contract that emits
        // Transfer). In those cases the caller falls back to the quoted
        // amount.
        let settled_buy_amount =
            buy_token
                .and_then(|t| Address::from_str(t).ok())
                .and_then(|buy_addr| {
                    extract_settled_buy_amount(receipt.inner.logs(), buy_addr, address)
                });

        Ok(SwapResult::Success(SwapReceipt {
            tx_hash,
            gas_used: receipt.gas_used,
            effective_gas_price: receipt.effective_gas_price,
            block_number: receipt.block_number,
            settled_buy_amount,
        }))
    }

    /// A dry run ends after simulation, before signing.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_swap(
        rpc_url: &str,
        chain_id: u64,
        signer: PrivateKeySigner,
        to: &str,
        data: &str,
        value: &str,
        gas: Option<&str>,
        gas_price: Option<&str>,
        dry_run: bool,
        on_status: &dyn Fn(&str),
    ) -> Result<Option<(impl Provider, TxEnvelope)>, CliError> {
        let address = signer.address();
        let provider = ProviderBuilder::new()
            .wallet(signer)
            .connect(rpc_url)
            .await
            .map_err(|e| CliError::Api {
                code: ErrorCode::RpcError,
                message: format!("Failed to connect to RPC: {e}"),
                status: None,
                details: None,
                suggestion: Some(format!("Check the RPC URL: {rpc_url}")),
            })?;
        Self::verify_chain_id(&provider, chain_id, rpc_url).await?;

        // Step 2: Build the swap transaction
        let to_addr = Address::from_str(to).map_err(|e| CliError::Api {
            code: ErrorCode::InputInvalid,
            message: format!("Invalid 'to' address: {e}"),
            status: None,
            details: None,
            suggestion: None,
        })?;

        let value_u256 = if value.is_empty() || value == "0" {
            U256::ZERO
        } else {
            U256::from_str(value).map_err(|e| CliError::Api {
                code: ErrorCode::InputInvalid,
                message: format!("Invalid transaction value '{value}': {e}"),
                status: None,
                details: None,
                suggestion: None,
            })?
        };
        let data_bytes = Bytes::from(
            hex::decode(data.strip_prefix("0x").unwrap_or(data)).map_err(|e| CliError::Api {
                code: ErrorCode::InputInvalid,
                message: format!("Invalid transaction data: {e}"),
                status: None,
                details: None,
                suggestion: None,
            })?,
        );

        let mut tx = TransactionRequest::default()
            .to(to_addr)
            .input(data_bytes.into())
            .value(value_u256)
            .from(address)
            .with_chain_id(chain_id);

        if let Some(gas_str) = gas {
            match gas_str.parse::<u64>() {
                Ok(gas_val) => tx = tx.gas_limit(gas_val),
                Err(_) => tracing::warn!(
                    gas = %gas_str,
                    "0x API returned unparseable `gas`; submitting without an explicit limit"
                ),
            }
        }
        if let Some(gp_str) = gas_price {
            match gp_str.parse::<u128>() {
                Ok(gp_val) => tx = tx.gas_price(gp_val),
                Err(_) => tracing::warn!(
                    gas_price = %gp_str,
                    "0x API returned unparseable `gas_price`; submitting without an explicit price"
                ),
            }
        }

        // Step 3: Simulate. Idempotent (eth_call) — retry on transient RPC
        // failures. A real revert and a transport hiccup both come back as
        // `Err` here, indistinguishably; classify_call_error inspects the
        // Display string to tell them apart so a 429 from the public RPC
        // doesn't masquerade as "the transaction would revert".
        on_status("Simulating transaction...");
        with_retry(DEFAULT_RPC_RETRIES, || async {
            provider.call(tx.clone()).await
        })
        .await
        .map_err(|e| {
            let code = classify_call_error(&e);
            let (message, suggestion) = if code == ErrorCode::SimulationFailed {
                (
                    format!("Transaction simulation failed: {e}"),
                    Some(
                        "Simulation failures can be transient (RPC hiccup, stale gas estimate) or real (balance, slippage, reverting route). Check token balance and parameters; one retry is reasonable, but don't retry in a loop."
                            .into(),
                    ),
                )
            } else {
                // RPC-layer failure — leave suggestion empty; the
                // `enrich_rpc_error` helper at the command layer will append
                // a "configure a private RPC" hint when the URL came from
                // the built-in public default.
                (format!("RPC error during simulation: {e}"), None)
            };
            CliError::Transaction { code, message, tx_hash: None, suggestion }
        })?;

        if dry_run {
            return Ok(None);
        }

        let signed = provider
            .fill(tx)
            .await
            .map_err(|e| send_error("transaction", e))?;
        let envelope = signed
            .try_into_envelope()
            .map_err(|_| send_error("transaction", "missing signed transaction"))?;
        Ok(Some((provider, envelope)))
    }
}

/// The signed hash is known before the node replies. Once the request is in
/// flight, losing the reply does not tell us whether the node accepted it.
async fn broadcast(
    provider: &impl Provider,
    envelope: TxEnvelope,
    operation: &str,
    interrupt: impl Future<Output = ()>,
) -> Result<PendingTransactionBuilder<Ethereum>, CliError> {
    let hash = *envelope.tx_hash();
    let unknown = |reason: &str| {
        receipt_unknown(
            format!("{hash:?}"),
            format!("The {operation} broadcast {reason}. It may have been submitted."),
        )
    };
    // A signal can arrive while the caller writes the pre-send status line.
    let mut started = false;
    let result = tokio::select! {
        biased;
        () = interrupt => return Err(if started {
            unknown("was interrupted")
        } else {
            CliError::UserCancelled
        }),
        result = async {
            started = true;
            provider.send_tx_envelope(envelope).await
        } => result,
        () = tokio::time::sleep(Duration::from_secs(120)) => return Err(unknown("timed out after 120s")),
    };
    match result {
        Ok(pending) if *pending.tx_hash() == hash => Ok(pending),
        Ok(_) => Err(unknown("returned a different hash")),
        Err(e)
            if e.as_error_resp()
                .is_some_and(|rpc| ambiguous_broadcast_reply(rpc.code, &rpc.message)) =>
        {
            Err(unknown("could not be confirmed by the node"))
        }
        Err(e) if e.is_transport_error() || e.is_null_resp() || e.is_deser_error() => {
            Err(unknown("did not return a usable response"))
        }
        Err(e) => Err(send_error(operation, e)),
    }
}

// Nodes use different codes for timeouts, and can report an already-imported
// transaction with the same code as a definite rejection (e.g. insufficient funds).
fn ambiguous_broadcast_reply(code: i64, message: &str) -> bool {
    let message = message.trim().to_ascii_lowercase();
    if message.starts_with("execution reverted") {
        return false;
    }
    code == -32002
        || message.contains("timed out")
        || message.contains("timeout")
        || message.contains("already known")
        || message.contains("already imported")
}

fn send_error(operation: &str, err: impl std::fmt::Display) -> CliError {
    CliError::Transaction {
        code: ErrorCode::SigningFailed,
        message: format!("Failed to send {operation}: {err}"),
        tx_hash: None,
        suggestion: None,
    }
}

fn receipt_unknown(tx_hash: String, message: String) -> CliError {
    CliError::Transaction {
        code: ErrorCode::TransactionTimeout,
        message,
        suggestion: Some(format!(
            "Do not resubmit. Check {tx_hash} on the block explorer."
        )),
        tx_hash: Some(tx_hash),
    }
}

/// Classify an alloy `Provider::call` error as RPC-layer (rate-limit /
/// timeout / 5xx / connect) vs. a real simulation revert. Both come back
/// as `Err` indistinguishably from the caller's perspective, and alloy's
/// error tree doesn't expose a clean transport-vs-payload discriminant
/// across versions — so we string-match on Display. False negatives just
/// fall back to "SimulationFailed", which is the existing behavior.
fn classify_call_error(err: &impl std::fmt::Display) -> ErrorCode {
    let s = err.to_string().to_ascii_lowercase();
    if s.contains("429") || s.contains("rate limit") || s.contains("over rate") {
        return ErrorCode::ApiRateLimited;
    }
    if s.contains(" 500")
        || s.contains(" 502")
        || s.contains(" 503")
        || s.contains(" 504")
        || s.contains("internal server error")
        || s.contains("bad gateway")
        || s.contains("service unavailable")
    {
        return ErrorCode::InternalServerError;
    }
    if s.contains("timeout") || s.contains("timed out") {
        return ErrorCode::NetworkTimeout;
    }
    if s.contains("connection refused")
        || s.contains("connection reset")
        || s.contains("dns")
        || s.contains("transport error")
    {
        return ErrorCode::NetworkError;
    }
    ErrorCode::SimulationFailed
}

/// Sum ERC-20 Transfer events on `buy_token` that credit `recipient`. The
/// 0x router can route through multiple AMMs, so several Transfers can land
/// in the same receipt — we sum rather than picking one. Returns `None`
/// when no matching event is present (e.g. native-asset buys, or
/// non-standard tokens that don't emit Transfer); the caller should
/// fall back to the quoted amount.
fn extract_settled_buy_amount(
    logs: &[alloy::rpc::types::Log],
    buy_token: Address,
    recipient: Address,
) -> Option<U256> {
    let mut total = U256::ZERO;
    let mut any = false;
    for log in logs {
        if log.inner.address != buy_token {
            continue;
        }
        let topics = log.inner.data.topics();
        if topics.len() < 3 || topics[0] != IERC20::Transfer::SIGNATURE_HASH {
            continue;
        }
        // topics[2] is the `to` address, left-padded to 32 bytes.
        let to_bytes = topics[2].as_slice();
        if to_bytes.len() != 32 {
            continue;
        }
        let to = Address::from_slice(&to_bytes[12..]);
        if to != recipient {
            continue;
        }
        // Data is a single uint256 value.
        if log.inner.data.data.len() < 32 {
            continue;
        }
        let value = U256::from_be_slice(&log.inner.data.data[..32]);
        total = total.saturating_add(value);
        any = true;
    }
    if any {
        Some(total)
    } else {
        None
    }
}

/// Result of a swap execution. Either we sent and got a receipt, or we
/// stopped at simulation (`DryRun`). "Preview" is not a real executor
/// outcome — the swap command handles its needs-confirmation preview path
/// without ever calling into the executor.
pub enum SwapResult {
    Success(SwapReceipt),
    DryRun,
}

/// Receipt from a successful swap transaction.
#[derive(Debug)]
pub struct SwapReceipt {
    pub tx_hash: String,
    pub gas_used: u64,
    pub effective_gas_price: u128,
    pub block_number: Option<u64>,
    /// Actual buy-token amount the signer received, summed from the
    /// receipt's ERC-20 Transfer events. `None` when no Transfer credited
    /// the signer (e.g. native-asset buys, non-standard tokens, or when
    /// the caller didn't pass `buy_token` — cross-chain origin path).
    pub settled_buy_amount: Option<U256>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::consensus::{SignableTransaction, TxLegacy};
    use alloy::primitives::Signature;
    use alloy::transports::mock::Asserter;

    fn signed_tx() -> TxEnvelope {
        TxEnvelope::Legacy(TxLegacy::default().into_signed(Signature::test_signature()))
    }

    #[tokio::test]
    async fn cancellation_queued_before_broadcast_never_sends() {
        let rpc = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(rpc.clone());
        let tx = signed_tx();
        rpc.push_success(tx.tx_hash());

        let result = broadcast(&provider, tx, "transaction", std::future::ready(())).await;
        assert!(matches!(result, Err(CliError::UserCancelled)));
        assert_eq!(rpc.read_q().len(), 1, "the RPC reply must remain unused");
    }

    #[tokio::test]
    async fn only_ambiguous_rpc_errors_keep_the_signed_hash() {
        for (code, message, ambiguous) in [
            (-32002, "request timed out", true),
            (-32000, "request timed out", true),
            (-32015, "remote endpoint request timeout", true),
            (
                -32016,
                "eth_sendRawTransaction request was canceled due to enabled timeout.",
                true,
            ),
            (-32000, "already known", true),
            (-32003, "transaction already imported", true),
            (
                -32010,
                "Transaction with the same hash was already imported.",
                true,
            ),
            (-32000, "insufficient funds", false),
            (-32003, "Insufficient funds for gas * price + value", false),
            (3, "execution reverted: timeout", false),
        ] {
            let rpc = Asserter::new();
            let error = serde_json::json!({ "code": code, "message": message });
            rpc.push_failure(serde_json::from_value(error).unwrap());
            let provider = ProviderBuilder::new().connect_mocked_client(rpc);
            let tx = signed_tx();
            let hash = format!("{:?}", tx.tx_hash());

            let err = broadcast(&provider, tx, "transaction", std::future::pending())
                .await
                .unwrap_err();
            if ambiguous {
                assert_eq!(err.code(), ErrorCode::TransactionTimeout);
                assert!(matches!(err, CliError::Transaction { tx_hash: Some(h), .. } if h == hash));
            } else {
                assert_eq!(err.code(), ErrorCode::SigningFailed);
                assert!(matches!(err, CliError::Transaction { tx_hash: None, .. }));
            }
        }
    }
}
