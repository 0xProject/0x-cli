//! A standalone status lookup can return a retryable error. After submission
//! only the lookup may be retried, and the caller must retain the identifier.

use crate::error::{CliError, ErrorCode};
use std::future::Future;
use std::time::Duration;

/// Listen for cancellation during execution and confirmation. GNU timeout
/// sends SIGTERM on Unix, while Ctrl-C uses the platform interrupt handler.
pub(crate) async fn interrupted() {
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        signal(SignalKind::terminate()).ok()?.recv().await
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<Option<()>>();

    tokio::select! {
        Ok(()) = tokio::signal::ctrl_c() => {}
        Some(()) = terminate => {}
        // A missing signal handler must not cancel the confirmation.
        else => std::future::pending().await,
    }
}

/// Polling parameters. Defaults to 5 s interval, 10 min max-elapsed — the
/// historical cross-chain / gasless behaviour. Override either field as
/// needed; e.g. `0x status` honours the user's `--poll-interval` flag.
#[derive(Debug, Clone, Copy)]
pub struct PollConfig {
    pub interval: Duration,
    pub max_elapsed: Duration,
    /// Error code to use on timeout. Cross-chain wants `BridgeTimeout`;
    /// gasless / status want `TransactionTimeout`.
    pub timeout_code: ErrorCode,
}

impl PollConfig {
    pub fn new(interval_secs: u64, max_elapsed_secs: u64, timeout_code: ErrorCode) -> Self {
        Self {
            interval: Duration::from_secs(interval_secs),
            max_elapsed: Duration::from_secs(max_elapsed_secs),
            timeout_code,
        }
    }
}

/// Repeatedly call `fetch` until either `is_terminal` returns `true` (success)
/// or `cfg.max_elapsed` has been reached (returns `CliError::Timeout` with
/// `cfg.timeout_code` and `timeout_message`).
///
/// `on_status` is invoked with `(seconds_elapsed, &latest_response)` after
/// every successful fetch — typically used to update a spinner.
pub async fn poll_until_terminal<T, F, Fut>(
    cfg: PollConfig,
    on_status: impl Fn(u64, &T),
    mut fetch: F,
    is_terminal: impl Fn(&T) -> bool,
    timeout_message: impl FnOnce() -> String,
) -> Result<T, CliError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, CliError>>,
{
    let mut elapsed = Duration::ZERO;
    loop {
        let resp = fetch().await?;
        on_status(elapsed.as_secs(), &resp);
        if is_terminal(&resp) {
            return Ok(resp);
        }
        if elapsed >= cfg.max_elapsed {
            return Err(CliError::Timeout {
                code: cfg.timeout_code,
                message: timeout_message(),
            });
        }
        tokio::time::sleep(cfg.interval).await;
        elapsed += cfg.interval;
    }
}

/// Keep the lookup key with the submitted operation, including on errors.
pub(crate) enum Submitted<'a> {
    Bridge { tx_hash: &'a str, chain: &'a str },
    Gasless { trade_hash: &'a str, chain_id: u64 },
}

impl Submitted<'_> {
    pub(crate) fn suggestion(&self, profile: Option<&str>) -> String {
        let lookup = match self {
            Self::Bridge { tx_hash, chain } => {
                format!("{tx_hash} --type cross-chain --chain {chain}")
            }
            Self::Gasless {
                trade_hash,
                chain_id,
            } => {
                if super::gasless::validate_trade_hash(trade_hash).is_err() {
                    return "Do not resubmit. Verify the trade status manually.".into();
                }
                format!("{trade_hash} --type gasless --chain {chain_id}")
            }
        };
        let mut hint = format!("Do not resubmit. Track with 0x status {lookup} --poll");
        if let Some(name) = profile {
            // A hand-edited config can contain names unsuitable for a shell command.
            if crate::config::validate_profile_name(name).is_ok() {
                hint.push_str(&format!(" --profile={name}"));
            } else {
                hint.push_str(" (reuse your original --profile)");
            }
        }
        hint
    }

    /// Retry only the status GET. Bound requests, HTTP retries and sleeps
    /// together, even if the status service stalls.
    pub(crate) async fn poll<T, F, Fut>(
        self,
        profile: Option<&str>,
        mut on_status: impl FnMut(u64, &T),
        mut fetch: F,
        is_terminal: impl Fn(&T) -> bool,
        interrupt: impl Future<Output = ()>,
    ) -> Result<T, CliError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, CliError>>,
    {
        let budget = match self {
            Self::Bridge { .. } => Duration::from_secs(3600),
            Self::Gasless { .. } => Duration::from_secs(600),
        };
        let start = tokio::time::Instant::now();
        let poll = async {
            loop {
                match fetch().await {
                    Ok(status) => {
                        on_status(start.elapsed().as_secs(), &status);
                        if is_terminal(&status) {
                            return Ok(status);
                        }
                    }
                    Err(CliError::Api {
                        status: Some(status),
                        ..
                    }) if super::EDGE_ERRORS.contains(&status) => {
                        return Err(format!("status lookup failed (HTTP {status}). Wait a few minutes before checking again"));
                    }
                    Err(err) if err.code().retryable() => {}
                    Err(err) => return Err(format!("status lookup failed ({})", err.code())),
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        };
        let reason = tokio::select! {
            biased;
            result = poll => match result {
                Ok(status) => return Ok(status),
                Err(reason) => reason,
            },
            () = tokio::time::sleep(budget) => format!("status still unknown after {}s", budget.as_secs()),
            () = interrupt => "tracking interrupted before confirmation".into(),
        };
        let suggestion = Some(self.suggestion(profile));
        Err(match self {
            Self::Bridge { tx_hash, .. } => CliError::Transaction {
                code: ErrorCode::BridgeTimeout,
                message: format!("Origin transaction {tx_hash} submitted. Bridge {reason}."),
                tx_hash: Some(tx_hash.into()),
                suggestion,
            },
            Self::Gasless { trade_hash, .. } => CliError::Api {
                code: ErrorCode::TransactionTimeout,
                message: format!("Gasless trade {trade_hash} submitted. Trade {reason}."),
                status: None,
                details: Some(serde_json::json!({ "trade_hash": trade_hash })),
                suggestion,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorDetail;

    fn unavailable(status: u16) -> CliError {
        CliError::Api {
            code: ErrorCode::InternalServerError,
            message: "Status unavailable".into(),
            status: Some(status),
            details: None,
            suggestion: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn submitted_bridge_keeps_polling_after_a_transient_status_error() {
        let mut reads = [Err(unavailable(503)), Ok(false), Ok(true)].into_iter();
        let result = Submitted::Bridge {
            tx_hash: "0xabc",
            chain: "base",
        }
        .poll(
            None,
            |_, _| {},
            || std::future::ready(reads.next().unwrap()),
            |done| *done,
            std::future::pending(),
        )
        .await;
        assert!(result.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn only_submitted_bridge_retries_transaction_not_found() {
        use crate::api::{ApiClient, EndpointKind};
        let client = ApiClient::new("test".into(), 30).unwrap();
        let missing = r#"{"name":"TRANSACTION_NOT_FOUND"}"#;
        let unknown = r#"{"name":"BRIDGE_UNKNOWN"}"#;
        let tracking = EndpointKind::SubmittedBridgeStatus;
        for (endpoint, status, body) in [
            (EndpointKind::CrossChain, 404, missing),
            (tracking, 404, unknown),
            (tracking, 400, missing),
        ] {
            assert_eq!(
                client.map_api_error(endpoint, status, body).code(),
                ErrorCode::ApiError
            );
        }

        let mut reads = [Err(client.map_api_error(tracking, 404, missing)), Ok(true)].into_iter();
        let start = tokio::time::Instant::now();
        let result = Submitted::Bridge {
            tx_hash: "0xabc",
            chain: "base",
        }
        .poll(
            None,
            |_, _| {},
            || std::future::ready(reads.next().unwrap()),
            |done| *done,
            std::future::pending(),
        )
        .await;
        assert!(result.unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn edge_error_stops_after_one_lookup_and_keeps_the_profile() {
        let start = tokio::time::Instant::now();
        let error = Submitted::Bridge {
            tx_hash: "0xabc",
            chain: "base",
        }
        .poll(
            Some("stg"),
            |_, _: &()| {},
            || std::future::ready(Err(unavailable(522))),
            |_| false,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(error.exit_code(), 12);
        let detail = ErrorDetail::from(&error);
        assert!(!detail.retryable);
        assert!(detail.message.contains("522"));
        assert_eq!(detail.details.unwrap()["tx_hash"], "0xabc");
        assert!(detail.suggestion.unwrap().ends_with("--poll --profile=stg"));
    }

    #[tokio::test(start_paused = true)]
    async fn bridge_deadline_includes_unavailable_and_stalled_reads() {
        let start = tokio::time::Instant::now();
        let mut reads = 0;
        let error = Submitted::Bridge {
            tx_hash: "0xabc",
            chain: "base",
        }
        .poll(
            None,
            |_, _| {},
            || {
                reads += 1;
                let first = reads == 1;
                async move {
                    if first {
                        return Err(unavailable(503));
                    }
                    std::future::pending::<Result<(), CliError>>().await
                }
            },
            |_| false,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(reads, 2);
        assert_eq!(start.elapsed(), Duration::from_secs(3600));
        assert_eq!(error.exit_code(), 12);
        let detail = ErrorDetail::from(&error);
        assert!(!detail.retryable);
        assert_eq!(detail.code, ErrorCode::BridgeTimeout);
        assert_eq!(detail.details.unwrap()["tx_hash"], "0xabc");
        assert!(detail
            .suggestion
            .unwrap()
            .contains("0x status 0xabc --type cross-chain --chain base --poll"));
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_lookup_error_stops_without_inviting_a_second_trade() {
        let start = tokio::time::Instant::now();
        let error = Submitted::Gasless {
            trade_hash: "0xdef",
            chain_id: 8453,
        }
        .poll(
            Some("stage"),
            |_, _: &()| {},
            || std::future::ready(Err(CliError::api_key_missing())),
            |_| false,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(error.exit_code(), 12);
        let detail = ErrorDetail::from(&error);
        assert!(!detail.retryable);
        assert_eq!(detail.code, ErrorCode::TransactionTimeout);
        assert_eq!(detail.details.unwrap()["trade_hash"], "0xdef");
        assert!(detail
            .suggestion
            .unwrap()
            .contains("0x status 0xdef --type gasless --chain 8453 --poll --profile=stage"));
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_gasless_hash_is_retained_without_suggesting_a_command() {
        let client = crate::api::ApiClient::new("test".into(), 30).unwrap();
        let trade_hash = "not a hash";
        let error = Submitted::Gasless {
            trade_hash,
            chain_id: 8453,
        }
        .poll(
            Some("stage"),
            |_, _| {},
            || client.get_gasless_status(trade_hash, 8453),
            |_| false,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        let detail = ErrorDetail::from(&error);
        assert_eq!(error.exit_code(), 12);
        assert!(!detail.retryable);
        assert_eq!(detail.details.unwrap()["trade_hash"], trade_hash);
        assert_eq!(
            detail.suggestion.unwrap(),
            "Do not resubmit. Verify the trade status manually."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interrupt_during_status_read_keeps_the_original_transaction() {
        let error = Submitted::Bridge {
            tx_hash: "0xabc",
            chain: "base",
        }
        .poll(
            None,
            |_, _: &()| {},
            std::future::pending,
            |_| false,
            std::future::ready(()),
        )
        .await
        .unwrap_err();
        let detail = ErrorDetail::from(&error);
        assert_eq!(error.exit_code(), 12);
        assert!(detail.message.contains("interrupted"));
        assert!(!detail.retryable);
        assert_eq!(detail.details.unwrap()["tx_hash"], "0xabc");
    }
}
