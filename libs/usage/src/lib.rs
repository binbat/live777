//! Provider-neutral, replayable resource measurements. live777 only meters
//! traffic; pricing and billing belong to the consuming application.
//!
//! Storage backends sharing these types:
//! - [`wal`]: the thin edge journal — append-only segments, one fsync per
//!   batch, self-cleaning via consumer acks. Used by liveion nodes and the
//!   coturn-usage companion outbox.
//! - `liveman::usage::journal`: the thick center journal on liveman's
//!   configured database via Sea-ORM — upsert/idempotent imports, indexed
//!   paging, cursor+data atomic commits. The process has exactly one
//!   database stack.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

pub mod wal;

pub const CONTEXT_HEADER: &str = "x-live777-usage";
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Context {
    pub resource_id: String,
    pub participant_id: String,
    pub purpose: String,
    pub operation_id: String,
}
impl Context {
    pub fn validate(&self) -> Result<()> {
        for s in [
            &self.resource_id,
            &self.participant_id,
            &self.purpose,
            &self.operation_id,
        ] {
            ensure!(
                s.len() <= 128
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)),
                "invalid usage correlation metadata"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PathUsage {
    pub id: String,
    pub local_type: String,
    pub remote_type: String,
    pub protocol: String,
    pub relay_protocol: Option<String>,
    pub ingress_bytes: u64,
    pub egress_bytes: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    pub revision: u64,
    pub context: Context,
    pub category: String,
    pub feature: String,
    pub provider: String,
    pub model: String,
    pub provider_request_id: String,
    pub node_id: String,
    pub boot_id: String,
    pub session_id: String,
    pub stream_id: String,
    pub role: String,
    pub cascade_source: Option<String>,
    pub cascade_target: Option<String>,
    pub started_at_ms: i64,
    pub observed_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub status: String,
    pub completeness: String,
    pub accounting_boundary: String,
    pub measurements: BTreeMap<String, u64>,
    pub paths: Vec<PathUsage>,
    /// Only an allowlisted usage object; never prompts, audio or credentials.
    pub provider_usage: serde_json::Value,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub records: Vec<Record>,
    pub cursor: u64,
    pub has_more: bool,
    #[serde(default)]
    pub journal_id: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_bounds_are_explicit() {
        let mut context = Context {
            resource_id: "meeting:one".into(),
            ..Default::default()
        };
        assert!(context.validate().is_ok());
        context.purpose = "unsafe value".into();
        assert!(context.validate().is_err());
        context.purpose = String::new();
        context.operation_id = "x".repeat(129);
        assert!(context.validate().is_err());
    }
}
