use super::ApiClient;
use crate::error::CliError;
use serde::{Deserialize, Serialize};

/// Response from GET /cross-chain/quotes
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainQuotesResponse {
    #[serde(default)]
    pub liquidity_available: bool,
    pub quotes: Vec<CrossChainQuote>,
    #[serde(default)]
    pub zid: Option<String>,
    #[serde(default)]
    pub origin_chain: Option<String>,
    #[serde(default)]
    pub destination_chain: Option<String>,
    #[serde(default)]
    pub allowance_target: Option<String>,
    #[serde(default)]
    pub sell_token: Option<serde_json::Value>,
    #[serde(default)]
    pub buy_token: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainQuote {
    pub sell_amount: String,
    pub buy_amount: String,
    pub min_buy_amount: String,
    pub steps: Vec<CrossChainStep>,
    pub transaction: CrossChainTransaction,
    pub gas_costs: Option<serde_json::Value>,
    pub issues: Option<CrossChainIssues>,
    pub estimated_time_seconds: Option<u64>,
    pub quote_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainStep {
    #[serde(rename = "type")]
    pub step_type: String,
    pub chain_id: Option<serde_json::Value>, // Can be number or string
    pub sell_token: Option<String>,
    pub buy_token: Option<String>,
    pub sell_amount: Option<String>,
    pub buy_amount: Option<String>,
    pub provider: Option<String>,
    pub estimated_time_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainTransaction {
    pub chain_type: String, // "evm", "svm", or "tvm"
    pub details: CrossChainTxDetails,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainTxDetails {
    // EVM fields
    pub to: Option<String>,
    pub data: Option<String>,
    pub gas: Option<String>,
    pub gas_price: Option<String>,
    pub value: Option<String>,

    // SVM fields
    pub serialized_transaction: Option<String>,

    // TVM (Tron) field
    pub owner_address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainIssues {
    pub allowance: Option<CrossChainAllowance>,
    pub balance: Option<super::types::BalanceIssue>,
    #[serde(default)]
    pub simulation_incomplete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossChainAllowance {
    pub actual: String,
    pub spender: String,
}

/// Response from GET /cross-chain/status
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainStatusResponse {
    pub status: String,
    #[serde(default)]
    pub transactions: Vec<CrossChainStatusTx>,
    #[serde(default)]
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub bridge: Option<String>,
    #[serde(default)]
    pub steps: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub zid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossChainStatusTx {
    pub chain_id: Option<serde_json::Value>,
    pub tx_hash: Option<String>,
    pub timestamp: Option<u64>,
}

impl CrossChainStatusResponse {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "bridge_filled" | "bridge_failed" | "origin_tx_reverted"
        )
    }

    pub fn is_successful(&self) -> bool {
        self.status == "bridge_filled"
    }
}

impl CrossChainQuote {
    /// Get the bridge provider name from the steps.
    pub fn bridge_provider(&self) -> String {
        self.steps
            .iter()
            .find(|s| s.step_type == "bridge")
            .and_then(|s| s.provider.clone())
            .unwrap_or_else(|| "unknown".to_string())
    }

    pub fn estimated_time_display(&self) -> String {
        match self.estimated_time_seconds {
            Some(s) if s < 60 => format!("~{s}s"),
            Some(s) if s < 3600 => format!("~{} min", s / 60),
            Some(s) => format!("~{} hr", s / 3600),
            None => "unknown".to_string(),
        }
    }
}

/// Inputs for `GET /cross-chain/quotes`. Bundled into a struct because the
/// endpoint takes many parameters; a positional signature was a footgun
/// (several adjacent same-typed args).
///
/// `destination_address` is always sent: the API requires it for any
/// Solana-side leg (the protocol can't derive a Solana pubkey from an EVM
/// signer) and for EVM-to-EVM in some versions. Callers default it to the
/// signer's address on the destination chain.
pub struct CrossChainQuoteParams<'a> {
    pub origin_chain: &'a str,
    pub destination_chain: &'a str,
    pub sell_token: &'a str,
    pub buy_token: &'a str,
    pub sell_amount: &'a str,
    pub origin_address: &'a str,
    pub destination_address: &'a str,
    pub slippage_bps: Option<u32>,
    pub sort_by: Option<&'a str>,
    pub max_quotes: Option<u8>,
    pub solana_ephemeral_signer_pubkey: Option<&'a str>,
    /// Allow-list of bridge providers; empty → not sent. Mutually exclusive
    /// with `excluded_bridges` (enforced at the CLI layer).
    pub included_bridges: &'a [String],
    /// Block-list of bridge providers; empty → not sent.
    pub excluded_bridges: &'a [String],
    /// DEX sources to exclude on both legs; empty → not sent.
    pub excluded_swap_sources: &'a [String],
}

impl CrossChainQuoteParams<'_> {
    /// Build the query-string pairs for the request. Returns owned values so
    /// the caller can borrow them into `&[(&str, &str)]`. Optional filters are
    /// only included when non-empty; comma-separated lists are joined here.
    fn query_pairs(&self) -> Vec<(&'static str, String)> {
        let mut params: Vec<(&'static str, String)> = vec![
            ("originChain", self.origin_chain.to_string()),
            ("destinationChain", self.destination_chain.to_string()),
            ("sellToken", self.sell_token.to_string()),
            ("buyToken", self.buy_token.to_string()),
            ("sellAmount", self.sell_amount.to_string()),
            ("originAddress", self.origin_address.to_string()),
            ("destinationAddress", self.destination_address.to_string()),
            ("slippageBps", self.slippage_bps.unwrap_or(100).to_string()),
            ("sortQuotesBy", self.sort_by.unwrap_or("price").to_string()),
            ("maxNumQuotes", self.max_quotes.unwrap_or(3).to_string()),
        ];
        // Unlocks Solana-origin routes that need a one-shot extra signer
        // (e.g. CCTP's event account); the holder of the keypair must
        // co-sign the returned transaction.
        if let Some(pubkey) = self.solana_ephemeral_signer_pubkey {
            params.push(("solanaEphemeralSignerPubkey", pubkey.to_string()));
        }
        if !self.included_bridges.is_empty() {
            params.push(("includedBridges", self.included_bridges.join(",")));
        }
        if !self.excluded_bridges.is_empty() {
            params.push(("excludedBridges", self.excluded_bridges.join(",")));
        }
        if !self.excluded_swap_sources.is_empty() {
            params.push(("excludedSwapSources", self.excluded_swap_sources.join(",")));
        }
        params
    }
}

impl ApiClient {
    /// Get cross-chain quotes.
    pub async fn get_cross_chain_quotes(
        &self,
        params: &CrossChainQuoteParams<'_>,
    ) -> Result<CrossChainQuotesResponse, CliError> {
        // `query_pairs` owns its values so we can borrow them into the
        // `&[(&str, &str)]` shape `get` expects without lifetime juggling.
        let owned = params.query_pairs();
        let borrowed: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.get("/cross-chain/quotes", &borrowed).await
    }

    /// Get cross-chain status
    pub async fn get_cross_chain_status(
        &self,
        origin_chain: &str,
        origin_tx_hash: &str,
    ) -> Result<CrossChainStatusResponse, CliError> {
        self.get(
            "/cross-chain/status",
            &[
                ("originChain", origin_chain),
                ("originTxHash", origin_tx_hash),
            ],
        )
        .await
    }
}

#[cfg(test)]
mod query_pairs_tests {
    use super::*;

    /// A params struct with the required fields set and all optional
    /// filters empty. Tests override only what they exercise.
    fn base<'a>(
        included: &'a [String],
        excluded: &'a [String],
        sources: &'a [String],
    ) -> CrossChainQuoteParams<'a> {
        CrossChainQuoteParams {
            origin_chain: "8453",
            destination_chain: "42161",
            sell_token: "0xsell",
            buy_token: "0xbuy",
            sell_amount: "1000000",
            origin_address: "0xorigin",
            destination_address: "0xdest",
            slippage_bps: Some(100),
            sort_by: Some("price"),
            max_quotes: Some(3),
            solana_ephemeral_signer_pubkey: None,
            included_bridges: included,
            excluded_bridges: excluded,
            excluded_swap_sources: sources,
        }
    }

    fn value_for<'a>(pairs: &'a [(&'static str, String)], key: &str) -> Option<&'a str> {
        pairs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn omits_filter_keys_when_empty() {
        let empty: Vec<String> = Vec::new();
        let params = base(&empty, &empty, &empty);
        let pairs = params.query_pairs();
        assert!(value_for(&pairs, "includedBridges").is_none());
        assert!(value_for(&pairs, "excludedBridges").is_none());
        assert!(value_for(&pairs, "excludedSwapSources").is_none());
        // Required params are always present.
        assert_eq!(value_for(&pairs, "originChain"), Some("8453"));
        assert_eq!(value_for(&pairs, "sellAmount"), Some("1000000"));
    }

    #[test]
    fn joins_excluded_bridges_with_comma() {
        let empty: Vec<String> = Vec::new();
        let excluded = vec!["across".to_string(), "stargate".to_string()];
        let params = base(&empty, &excluded, &empty);
        let pairs = params.query_pairs();
        assert_eq!(
            value_for(&pairs, "excludedBridges"),
            Some("across,stargate")
        );
        assert!(value_for(&pairs, "includedBridges").is_none());
    }

    #[test]
    fn included_bridges_and_swap_sources_sent_when_set() {
        let empty: Vec<String> = Vec::new();
        let included = vec!["relay".to_string()];
        let sources = vec!["Uniswap_V3".to_string(), "Curve".to_string()];
        let params = base(&included, &empty, &sources);
        let pairs = params.query_pairs();
        assert_eq!(value_for(&pairs, "includedBridges"), Some("relay"));
        assert_eq!(
            value_for(&pairs, "excludedSwapSources"),
            Some("Uniswap_V3,Curve")
        );
    }
}
