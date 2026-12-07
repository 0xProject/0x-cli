//! A failed bridge as reported by `status` and by `cross-chain`'s inline
//! tracking: the JSON fields and the human-readable block.

use crate::api::cross_chain::{CrossChainRecovery, CrossChainStatusResponse};
use crate::chain;
use crate::commands::status::{status_transaction, StatusTransaction};
use serde::Serialize;
use std::io::{self, Write};

const MANUAL_ACTION_REQUIRED: &str = "manual_action_required";
const REFUND_SUCCEEDED: &str = "refund_succeeded";

/// Flattened into the command's output; empty unless the API reported a failure.
#[derive(Debug, Default, Serialize)]
pub struct BridgeFailure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureDetail>,
}

#[derive(Debug, Serialize)]
pub struct FailureDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub transactions: Vec<StatusTransaction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<CrossChainRecovery>,
}

impl BridgeFailure {
    pub fn from_response(resp: &CrossChainStatusResponse) -> Self {
        Self {
            failure_reason: resp.failure_reason().map(str::to_string),
            failure: resp.failure.as_ref().map(|f| FailureDetail {
                status: f.status.clone(),
                reason: f.reason.clone(),
                transactions: f.transactions.iter().map(status_transaction).collect(),
                recovery: f.recovery.clone(),
            }),
        }
    }

    fn status(&self) -> Option<&str> {
        self.failure.as_ref()?.status.as_deref()
    }

    fn reason(&self) -> Option<&str> {
        self.failure
            .as_ref()
            .and_then(|failure| failure.reason.as_deref())
            .or(self.failure_reason.as_deref())
    }

    /// Whether `tx_hash` is the transaction that returned the funds.
    pub fn is_refund(&self, tx_hash: Option<&str>) -> bool {
        self.status() == Some(REFUND_SUCCEEDED)
            && tx_hash.is_some()
            && self
                .failure
                .iter()
                .flat_map(|f| &f.transactions)
                .any(|t| t.tx_hash.as_deref() == tx_hash)
    }

    /// What the failure means for the funds, when the status is a known one.
    pub fn outcome(&self) -> Option<&'static str> {
        match self.status()? {
            MANUAL_ACTION_REQUIRED => Some("MANUAL ACTION REQUIRED to recover funds"),
            "refund_pending" => Some("refund is pending"),
            REFUND_SUCCEEDED => Some("funds were refunded"),
            "no_actions_required" => Some("no action required"),
            "failed" => Some("no recovery action is available"),
            _ => None,
        }
    }

    /// One line for places that can only carry a message, such as warnings.
    pub fn summary(&self) -> Option<String> {
        let outcome = self.outcome().or_else(|| self.status());
        match (outcome, self.reason()) {
            (Some(o), Some(r)) => Some(format!("Bridge failed: {o} (reason: {r})")),
            (Some(o), None) => Some(format!("Bridge failed: {o}")),
            (None, Some(r)) => Some(format!("Bridge failed (reason: {r})")),
            (None, None) => None,
        }
    }

    /// Writes nothing when there is no failure to report.
    pub fn display_human(
        &self,
        writer: &mut dyn Write,
        color: bool,
        already_shown: impl Fn(&str) -> bool,
    ) -> io::Result<()> {
        use colored::Colorize;

        let bold = |s: &str| {
            if color {
                s.bold().to_string()
            } else {
                s.to_string()
            }
        };
        let red = |s: &str| {
            if color {
                s.red().bold().to_string()
            } else {
                s.to_string()
            }
        };

        let status = self.status();
        let reason = self.reason();
        if status.is_some() || reason.is_some() {
            writeln!(writer, "\n  {}", bold("Failure"))?;
            if let Some(status) = status {
                writeln!(writer, "    {:<10} {}", "Status:", red(status))?;
            }
            if let Some(reason) = reason {
                writeln!(writer, "    {:<10} {}", "Reason:", red(reason))?;
            }
        }

        let role = if status == Some(REFUND_SUCCEEDED) {
            "Refund"
        } else {
            "Failure Transaction"
        };
        for tx in self
            .failure
            .iter()
            .flat_map(|failure| &failure.transactions)
        {
            let Some(hash) = tx.tx_hash.as_deref() else {
                continue;
            };
            if !already_shown(hash) {
                tx.display_human(writer, color, Some(role))?;
            }
        }

        let recovery = self.failure.as_ref().and_then(|f| f.recovery.as_ref());
        if let Some(r) = recovery {
            writeln!(writer, "\n  {}", bold("Recovery"))?;
            if let Some(id) = &r.chain_id {
                let name = chain::resolve_chain(id).map_or(id.as_str(), |c| c.display_name);
                writeln!(writer, "    {:<10} {name}", "Chain:")?;
            }
            if let Some(token) = &r.token {
                writeln!(writer, "    {:<10} {token}", "Token:")?;
            }
            if let Some(amount) = &r.amount {
                writeln!(writer, "    {:<10} {amount} (base units)", "Amount:")?;
            }
            if let Some(settled) = &r.settled_amount {
                writeln!(writer, "    {:<10} {settled} (base units)", "Settled:")?;
            }
            if let Some(seconds) = r.estimated_time_seconds {
                writeln!(writer, "    {:<10} {seconds} seconds", "Estimate:")?;
            }
            if let Some(deadline) = r.deadline {
                writeln!(writer, "    {:<10} {deadline} (unix time)", "Deadline:")?;
            }
        }

        match status {
            Some(MANUAL_ACTION_REQUIRED) => {
                writeln!(
                    writer,
                    "\n  {}",
                    red("ACTION REQUIRED: your funds will not be recovered automatically.")
                )?;
                if recovery.is_some_and(|r| r.manual_transaction.is_some()) {
                    let by = if recovery.is_some_and(|r| r.deadline.is_some()) {
                        " before the deadline"
                    } else {
                        ""
                    };
                    writeln!(
                        writer,
                        "  Submit the recovery transaction{by}.\n  Get it with `-o json`: failure.recovery.manual_transaction"
                    )?;
                } else {
                    writeln!(
                        writer,
                        "  No recovery transaction was returned. Contact 0x support with the\n  origin transaction hash."
                    )?;
                }
            }
            Some("refund_pending") => {
                writeln!(
                    writer,
                    "\n  The refund has not landed yet. Run `0x status` again to confirm it."
                )?;
            }
            _ => {}
        }

        Ok(())
    }
}
