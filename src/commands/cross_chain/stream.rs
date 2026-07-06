//! Streaming (`--stream`) quote fetch for `0x cross-chain`. Drives the
//! `/cross-chain/quotes/stream` SSE endpoint via [`SseParser`], surfacing
//! per-quote progress on stderr, and assembles the collected quotes into the
//! same [`CrossChainQuotesResponse`] shape the buffered path returns so the
//! rest of the command flow is untouched.

use crate::api::cross_chain::{
    CrossChainQuote, CrossChainQuoteParams, CrossChainQuotesResponse, CrossChainStreamEvent,
    CrossChainStreamMessage, SseParser,
};
use crate::api::ApiClient;
use crate::error::{CliError, ErrorCode};
use crate::output::{OutputHandler, SpinnerGuard};
use std::time::Duration;

/// A dropped connection with no terminal event and zero quotes is retried
/// exactly once, after this pause, with the same params (the API issues a
/// fresh zid per request).
const RETRY_DELAY: Duration = Duration::from_millis(1500);

/// Bytes of the raw body kept for the "no SSE events" error preview. Matches
/// the buffered path's parse-failure preview bound.
const BODY_PREVIEW_MAX: usize = 512;

/// Outcome of consuming a single stream connection.
enum ConsumeResult {
    /// Terminal `result` event seen — the assembled response is final.
    Completed(CrossChainQuotesResponse),
    /// Non-recoverable: a terminal `error` event, or a 2xx body that carried
    /// no SSE events at all. Never retried.
    Failed(CliError),
    /// The connection ended (clean EOF or read error) before any terminal
    /// event. Carries whatever was collected so far and, for a read error,
    /// the mapped cause to surface if there's nothing to fall back to.
    Dropped {
        quotes: Vec<CrossChainQuote>,
        zid: Option<String>,
        allowance_target: Option<String>,
        source: Option<CliError>,
    },
}

/// Fetch cross-chain quotes over SSE. Prints per-quote progress to stderr
/// (suppressed under `--quiet`) and returns once a terminal event arrives, the
/// connection closes with usable quotes, or the retry budget is spent.
pub(super) async fn fetch_quotes_via_stream(
    client: &ApiClient,
    params: &CrossChainQuoteParams<'_>,
    output: &OutputHandler,
) -> Result<CrossChainQuotesResponse, CliError> {
    let spinner = output.spinner_guard("Streaming cross-chain quotes...");
    let mut retried = false;
    loop {
        // Status errors (auth, rate-limit, 5xx) propagate straight out — the
        // middleware already retried transient failures, and a 403 is not a
        // dropped connection to retry here.
        let response = client.open_cross_chain_quotes_stream(params).await?;

        match consume_stream(response, &spinner).await {
            ConsumeResult::Completed(resp) => return Ok(resp),
            ConsumeResult::Failed(err) => return Err(err),
            ConsumeResult::Dropped {
                quotes,
                zid,
                allowance_target,
                source,
            } => {
                if !quotes.is_empty() {
                    // Partial success: proceed with what we have rather than
                    // discarding real quotes to retry — but say so, since the
                    // set (and therefore the best price) may be incomplete.
                    spinner.suspend(|| {
                        output.info(&format!(
                            "Warning: quote stream ended early; proceeding with {} quote(s), the set may be incomplete.",
                            quotes.len()
                        ));
                    });
                    return Ok(assemble(quotes, true, zid, allowance_target));
                }
                if !retried {
                    retried = true;
                    spinner.suspend(|| {
                        output.info("Quote stream ended before any quotes; retrying once...");
                    });
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
                // Second drop, still nothing. A read error surfaces its cause;
                // a clean EOF with no quotes falls through to the caller's
                // shared "no liquidity" path via an empty response.
                return match source {
                    Some(err) => Err(err),
                    None => Ok(assemble(Vec::new(), false, zid, None)),
                };
            }
        }
    }
}

/// Accumulated per-connection stream state, mutated by [`handle_payload`].
struct StreamState {
    quotes: Vec<CrossChainQuote>,
    zid: Option<String>,
    allowance_target: Option<String>,
}

/// Read one stream connection to completion, driving the SSE parser and
/// decoding each `data:` payload.
async fn consume_stream(mut response: reqwest::Response, spinner: &SpinnerGuard) -> ConsumeResult {
    let status = response.status().as_u16();
    let mut parser = SseParser::new();
    let mut state = StreamState {
        quotes: Vec::new(),
        zid: None,
        allowance_target: None,
    };
    let mut payloads_seen: usize = 0;
    let mut body_bytes: usize = 0;
    let mut body_preview: Vec<u8> = Vec::new();

    loop {
        match response.chunk().await {
            Ok(Some(bytes)) => {
                body_bytes += bytes.len();
                if body_preview.len() < BODY_PREVIEW_MAX {
                    let take = (BODY_PREVIEW_MAX - body_preview.len()).min(bytes.len());
                    body_preview.extend_from_slice(&bytes[..take]);
                }
                for payload in parser.feed(bytes.as_ref()) {
                    payloads_seen += 1;
                    if let Some(done) = handle_payload(&payload, &mut state, spinner) {
                        return done;
                    }
                }
            }
            Ok(None) => {
                // Flush an event whose terminating blank line never arrived.
                if let Some(payload) = parser.finish() {
                    payloads_seen += 1;
                    if let Some(done) = handle_payload(&payload, &mut state, spinner) {
                        return done;
                    }
                }
                // A 2xx body with no SSE data events at all (e.g. a proxy
                // answering 200 with an HTML page) is a malformed response,
                // not an empty quote set — surface it like the buffered
                // parse failure instead of misreporting "no liquidity".
                if payloads_seen == 0 && body_bytes > 0 {
                    let preview = String::from_utf8_lossy(&body_preview);
                    return ConsumeResult::Failed(CliError::Api {
                        code: ErrorCode::ApiError,
                        message: "Failed to parse API response: quote stream body contained no SSE events".into(),
                        status: Some(status),
                        details: Some(serde_json::json!({
                            "body_preview": crate::api::truncate_for_error(&preview)
                        })),
                        suggestion: None,
                    });
                }
                return ConsumeResult::Dropped {
                    quotes: state.quotes,
                    zid: state.zid,
                    allowance_target: state.allowance_target,
                    source: None,
                };
            }
            Err(e) => {
                let source = Some(CliError::Api {
                    code: if e.is_timeout() {
                        ErrorCode::NetworkTimeout
                    } else {
                        ErrorCode::NetworkError
                    },
                    message: format!("Cross-chain quote stream connection failed: {e}"),
                    status: None,
                    details: None,
                    suggestion: None,
                });
                return ConsumeResult::Dropped {
                    quotes: state.quotes,
                    zid: state.zid,
                    allowance_target: state.allowance_target,
                    source,
                };
            }
        }
    }
}

/// Decode and apply one SSE payload. Returns `Some` when the event is
/// terminal. Malformed / unmodeled payloads are skipped, not fatal: the
/// endpoint may interleave frames we don't map, and one bad line shouldn't
/// abort a stream mid-discovery.
fn handle_payload(
    payload: &str,
    state: &mut StreamState,
    spinner: &SpinnerGuard,
) -> Option<ConsumeResult> {
    let msg: CrossChainStreamMessage = match serde_json::from_str(payload) {
        Ok(m) => m,
        Err(e) => {
            tracing::debug!("skipping undecodable stream payload: {e}");
            return None;
        }
    };
    if msg.zid.is_some() {
        state.zid = msg.zid;
    }
    match msg.event {
        CrossChainStreamEvent::Quote { data } => {
            let data = *data;
            if data.allowance_target.is_some() {
                state.allowance_target = data.allowance_target;
            }
            let bridge = data.quote.bridge_provider();
            let buy = data.quote.buy_amount.clone();
            state.quotes.push(data.quote);
            spinner.set_message(format!(
                "Received {} quote(s) — latest: {bridge} → buy {buy}",
                state.quotes.len()
            ));
            None
        }
        CrossChainStreamEvent::Result { data } => Some(ConsumeResult::Completed(assemble(
            std::mem::take(&mut state.quotes),
            data.liquidity_available,
            state.zid.take(),
            state.allowance_target.take(),
        ))),
        CrossChainStreamEvent::Error { data } => {
            Some(ConsumeResult::Failed(map_stream_error(data)))
        }
    }
}

/// Assemble collected stream quotes into the buffered response shape so the
/// existing selection / confirm / execute path can consume them unchanged.
fn assemble(
    mut quotes: Vec<CrossChainQuote>,
    liquidity_available: bool,
    zid: Option<String>,
    allowance_target: Option<String>,
) -> CrossChainQuotesResponse {
    sort_quotes_best_price_first(&mut quotes);
    CrossChainQuotesResponse {
        // A terminal `result` with a missing/false liquidityAvailable must
        // not discard quotes that actually arrived.
        liquidity_available: liquidity_available || !quotes.is_empty(),
        quotes,
        zid,
        origin_chain: None,
        destination_chain: None,
        allowance_target,
        sell_token: None,
        buy_token: None,
    }
}

/// Streamed quotes arrive in discovery order, but the selection layer assumes
/// index 0 is the best price (the buffered endpoint pre-sorts). Re-sort by
/// buy amount descending. If any buyAmount fails to parse as a base-unit
/// integer, leave the arrival order untouched rather than sorting on garbage.
/// The sort is stable, so equal buy amounts keep their discovery order.
fn sort_quotes_best_price_first(quotes: &mut [CrossChainQuote]) {
    if quotes.iter().all(|q| q.buy_amount.parse::<u128>().is_ok()) {
        quotes.sort_by_key(|q| std::cmp::Reverse(q.buy_amount.parse::<u128>().unwrap_or(0)));
    }
}

/// Map a terminal `error` event to a `CliError` using the same name→code and
/// suggestion tables as the buffered path's `map_api_error`, so streaming
/// errors classify and advise identically.
fn map_stream_error(data: crate::api::cross_chain::CrossChainStreamErrorData) -> CliError {
    let code = data
        .code
        .as_deref()
        .and_then(crate::api::error_code_for_api_name)
        .unwrap_or(ErrorCode::ApiError);
    let suggestion =
        crate::api::suggestion_for_error_code(code, crate::api::EndpointKind::CrossChain);
    let message = data
        .message
        .unwrap_or_else(|| "Cross-chain quote stream returned an error".to_string());
    CliError::Api {
        code,
        message,
        status: None,
        details: data.code.map(|c| serde_json::json!({ "code": c })),
        suggestion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::cross_chain::{
        CrossChainStreamErrorData, CrossChainTransaction, CrossChainTxDetails,
    };

    fn quote(buy: &str) -> CrossChainQuote {
        CrossChainQuote {
            sell_amount: "1000".into(),
            buy_amount: buy.into(),
            min_buy_amount: "0".into(),
            steps: vec![],
            transaction: CrossChainTransaction {
                chain_type: "evm".into(),
                details: CrossChainTxDetails {
                    to: None,
                    data: None,
                    gas: None,
                    gas_price: None,
                    value: None,
                    serialized_transaction: None,
                    owner_address: None,
                },
            },
            gas_costs: None,
            issues: None,
            estimated_time_seconds: None,
            quote_id: None,
        }
    }

    fn buy_amounts(resp: &CrossChainQuotesResponse) -> Vec<&str> {
        resp.quotes.iter().map(|q| q.buy_amount.as_str()).collect()
    }

    #[test]
    fn assemble_sorts_best_price_first() {
        // Streamed quotes arrive in discovery order; index 0 must end up as
        // the best (highest) buy amount for the selection layer.
        let resp = assemble(
            vec![quote("100"), quote("300"), quote("200")],
            true,
            None,
            None,
        );
        assert_eq!(buy_amounts(&resp), ["300", "200", "100"]);
    }

    #[test]
    fn assemble_keeps_arrival_order_when_amounts_unparseable() {
        let resp = assemble(
            vec![quote("100"), quote("not-a-number"), quote("200")],
            true,
            None,
            None,
        );
        assert_eq!(buy_amounts(&resp), ["100", "not-a-number", "200"]);
    }

    #[test]
    fn assemble_infers_liquidity_from_quotes() {
        // A terminal `result` with `{}` data deserializes to
        // liquidity_available=false; collected quotes must not be discarded.
        let resp = assemble(vec![quote("100")], false, None, None);
        assert!(resp.liquidity_available);
        assert_eq!(resp.quotes.len(), 1);
        // An empty set stays unavailable.
        assert!(!assemble(Vec::new(), false, None, None).liquidity_available);
    }

    #[test]
    fn stream_error_maps_through_shared_tables() {
        // Same code and suggestion as the buffered path's NO_LIQUIDITY.
        let err = map_stream_error(CrossChainStreamErrorData {
            message: Some("no routes".into()),
            code: Some("NO_LIQUIDITY".into()),
        });
        assert_eq!(err.code(), ErrorCode::NoLiquidity);
        assert!(err.suggestion().unwrap().contains("different token pair"));

        let err = map_stream_error(CrossChainStreamErrorData {
            message: None,
            code: Some("SOMETHING_UNMAPPED".into()),
        });
        assert_eq!(err.code(), ErrorCode::ApiError);
    }
}
