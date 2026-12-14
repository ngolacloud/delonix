//! Risk classification for MCP tools (ADR-0025 §5) — scoped to this crate only,
//! never wired into `delonix-mgmt` or the shared model in this pass.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RiskLevel {
    Read,
    SafeWrite,
    Disruptive,
    Destructive,
    Privileged,
}

impl RiskLevel {
    /// Anything above `SafeWrite` must not execute without the caller explicitly
    /// setting `confirm: true` on the call.
    pub fn requires_confirm(self) -> bool {
        !matches!(self, RiskLevel::Read | RiskLevel::SafeWrite)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RiskLevel::Read => "READ",
            RiskLevel::SafeWrite => "SAFE_WRITE",
            RiskLevel::Disruptive => "DISRUPTIVE",
            RiskLevel::Destructive => "DESTRUCTIVE",
            RiskLevel::Privileged => "PRIVILEGED",
        }
    }
}

/// One row per MCP tool this server exposes — what `delonix mcp capabilities` prints,
/// and the table every mutation is gated against. A tool not listed here is treated
/// as `Privileged` (fail closed), never as `Read`.
pub const TOOL_RISK: &[(&str, RiskLevel)] = &[
    ("runtime.info", RiskLevel::Read),
    ("runtime.health", RiskLevel::Read),
    ("resource.list", RiskLevel::Read),
    ("resource.get", RiskLevel::Read),
    ("resource.describe", RiskLevel::Read),
    ("metrics.query", RiskLevel::Read),
    ("resources.get", RiskLevel::Read),
    ("workload.usage", RiskLevel::Read),
    ("logs.query", RiskLevel::Read),
    ("network.inspect", RiskLevel::Read),
    ("storage.inspect", RiskLevel::Read),
    ("finops.usage", RiskLevel::Read),
    ("finops.recommend", RiskLevel::Read),
    ("container.restart", RiskLevel::Disruptive),
    // DISRUPTIVE and not SafeWrite, even though both knobs it turns are soft and
    // reversible: it changes how a RUNNING workload is scheduled, and the whole
    // point of the level is that the operator, not the model, decides that
    // (ADR-0129 D7).
    ("finops.apply", RiskLevel::Disruptive),
    ("task.get", RiskLevel::Read),
    ("task.cancel", RiskLevel::SafeWrite),
    ("audit.query", RiskLevel::Read),
];

pub fn risk_of(tool: &str) -> RiskLevel {
    TOOL_RISK
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, r)| *r)
        .unwrap_or(RiskLevel::Privileged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_tools_have_the_expected_risk() {
        assert_eq!(risk_of("runtime.info"), RiskLevel::Read);
        assert_eq!(risk_of("task.cancel"), RiskLevel::SafeWrite);
        assert_eq!(risk_of("container.restart"), RiskLevel::Disruptive);
    }

    /// The two FinOps reads are reads, and the one that turns a knob is not
    /// (ADR-0129 D7). Asserted by NAME: a row added to the table in the wrong
    /// column is the failure this guards against, not a missing row.
    #[test]
    fn finops_reads_are_reads_and_the_apply_is_disruptive() {
        assert_eq!(risk_of("finops.usage"), RiskLevel::Read);
        assert_eq!(risk_of("finops.recommend"), RiskLevel::Read);
        assert_eq!(risk_of("finops.apply"), RiskLevel::Disruptive);
        assert!(!risk_of("finops.usage").requires_confirm());
        assert!(!risk_of("finops.recommend").requires_confirm());
        assert!(risk_of("finops.apply").requires_confirm());
    }

    #[test]
    fn an_unknown_tool_fails_closed_to_privileged() {
        assert_eq!(risk_of("resource.apply"), RiskLevel::Privileged);
        assert!(risk_of("resource.apply").requires_confirm());
    }

    #[test]
    fn only_read_and_safe_write_skip_confirmation() {
        assert!(!RiskLevel::Read.requires_confirm());
        assert!(!RiskLevel::SafeWrite.requires_confirm());
        assert!(RiskLevel::Disruptive.requires_confirm());
        assert!(RiskLevel::Destructive.requires_confirm());
        assert!(RiskLevel::Privileged.requires_confirm());
    }
}
