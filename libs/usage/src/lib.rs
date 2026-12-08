//! Provider-neutral, replayable resource measurements and standard usage costs.
//! No wallets, retail markups, currency conversion or invoice allocation.
//!
//! Two storage backends share these types:
//! - [`wal`]: the thin edge journal — append-only segments, one fsync per
//!   batch, self-cleaning via consumer acks. Used by liveion nodes.
//! - [`Journal`] (`sqlite-journal` feature): the thick center database —
//!   upsert/idempotent imports, indexed paging, cursor+data atomic commits.
//!   Used by liveman.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "sqlite-journal")]
mod journal;
pub mod wal;
#[cfg(feature = "sqlite-journal")]
pub use journal::Journal;

pub fn load_rates(path: Option<&str>) -> Result<Vec<Rate>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let rates: Vec<Rate> = serde_json::from_slice(&std::fs::read(path)?)?;
    for rate in &rates {
        rate.validate()?;
    }
    let mut keys = std::collections::HashSet::new();
    for rate in &rates {
        ensure!(
            keys.insert((&rate.provider, &rate.model, &rate.feature, &rate.metric)),
            "duplicate rate selector"
        );
    }
    Ok(rates)
}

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rate {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub feature: String,
    pub metric: String,
    pub currency: String,
    pub unit_quantity: u64,
    /// Billionths of one currency unit, never floating point.
    pub unit_cost_nanos: u64,
}
impl Rate {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.id.is_empty() && self.unit_quantity > 0,
            "invalid rate identity or unit quantity"
        );
        ensure!(
            self.currency.len() == 3 && self.currency.bytes().all(|b| b.is_ascii_uppercase()),
            "currency must be a three-letter uppercase code"
        );
        Ok(())
    }
    fn matches(&self, record: &Record) -> bool {
        self.provider == record.provider
            && (self.model.is_empty() || self.model == record.model)
            && (self.feature.is_empty() || self.feature == record.feature)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostLine {
    pub rate: Rate,
    pub quantity: u64,
    /// Decimal integer string to avoid JSON/JavaScript integer precision loss.
    pub amount_nanos: String,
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
    /// Frozen on the first measurement; an empty list means unpriced, not free.
    pub rates: Vec<Rate>,
    pub costs: Vec<CostLine>,
    pub cost_status: String,
}
impl Record {
    pub fn price(&mut self) {
        self.costs.clear();
        for rate in &self.rates {
            if let Some(quantity) = self.measurements.get(&rate.metric) {
                let numerator = u128::from(*quantity) * u128::from(rate.unit_cost_nanos);
                let amount = numerator.div_ceil(u128::from(rate.unit_quantity.max(1)));
                self.costs.push(CostLine {
                    rate: rate.clone(),
                    quantity: *quantity,
                    amount_nanos: amount.to_string(),
                });
            }
        }
        self.cost_status = if self.costs.is_empty() {
            "unpriced"
        } else if self.completeness != "complete"
            || self
                .rates
                .iter()
                .any(|r| !self.measurements.contains_key(&r.metric))
        {
            "incomplete"
        } else {
            "standard"
        }
        .into();
    }
    pub fn freeze_rates(&mut self, rates: &[Rate]) {
        let mut selected = BTreeMap::<String, Rate>::new();
        for rate in rates.iter().filter(|r| r.matches(self)) {
            let specificity =
                |r: &Rate| usize::from(!r.model.is_empty()) + usize::from(!r.feature.is_empty());
            if selected
                .get(&rate.metric)
                .is_none_or(|old| specificity(rate) > specificity(old))
            {
                selected.insert(rate.metric.clone(), rate.clone());
            }
        }
        self.rates = selected.into_values().collect();
        self.price();
    }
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
    fn rate(id: &str, model: &str, feature: &str, metric: &str) -> Rate {
        Rate {
            id: id.into(),
            provider: "qwen".into(),
            model: model.into(),
            feature: feature.into(),
            metric: metric.into(),
            currency: "CNY".into(),
            unit_quantity: 100,
            unit_cost_nanos: 25,
        }
    }

    #[test]
    fn rates_validate_and_select_the_most_specific_metric() {
        assert!(load_rates(None).unwrap().is_empty());
        assert!(rate("", "", "", "bytes").validate().is_err());
        assert!(rate("v1", "", "", "bytes").validate().is_ok());
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rates.json");
        let broad = rate("broad", "", "", "bytes");
        let specific = rate("specific", "m", "media", "bytes");
        std::fs::write(
            &path,
            serde_json::to_vec(&vec![broad.clone(), specific.clone()]).unwrap(),
        )
        .unwrap();
        let loaded = load_rates(path.to_str()).unwrap();
        let mut record = Record {
            provider: "qwen".into(),
            model: "m".into(),
            feature: "media".into(),
            completeness: "complete".into(),
            ..Default::default()
        };
        record.measurements.insert("bytes".into(), 10);
        record.freeze_rates(&loaded);
        assert_eq!(record.rates, vec![specific]);
        assert_eq!(record.costs[0].amount_nanos, "3");
        let tied = rate("tie", "", "media", "bytes");
        record.freeze_rates(&[broad, tied.clone()]);
        assert_eq!(record.rates, vec![tied]);
        let duplicate = vec![rate("a", "", "", "bytes"), rate("b", "", "", "bytes")];
        std::fs::write(&path, serde_json::to_vec(&duplicate).unwrap()).unwrap();
        assert!(load_rates(path.to_str()).is_err());
        std::fs::write(&path, b"not-json").unwrap();
        assert!(load_rates(path.to_str()).is_err());
    }

    #[test]
    fn context_bounds_and_record_cost_states_are_explicit() {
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

        let r = rate("v1", "", "", "bytes");
        let mut record = Record {
            completeness: "complete".into(),
            rates: vec![r.clone()],
            ..Default::default()
        };
        record.measurements.insert("bytes".into(), 0);
        record.price();
        assert_eq!(record.cost_status, "standard");
        assert_eq!(record.costs[0].amount_nanos, "0");
        record.measurements.remove("bytes");
        record.price();
        assert_eq!(record.cost_status, "unpriced");
        record.rates.clear();
        record.price();
        assert_eq!(record.cost_status, "unpriced");
        record.rates = vec![r];
        record.completeness = "incomplete".into();
        record.measurements.insert("bytes".into(), 1);
        record.price();
        assert_eq!(record.cost_status, "incomplete");
    }

    #[test]
    fn costs_freeze_rates_and_do_not_sum_token_subsets() {
        let r = Rate {
            id: "v1".into(),
            provider: "p".into(),
            model: "m".into(),
            feature: String::new(),
            metric: "input.uncached.tokens".into(),
            currency: "CNY".into(),
            unit_quantity: 1000,
            unit_cost_nanos: 2_000_000_000,
        };
        r.validate().unwrap();
        let mut record = Record {
            provider: "p".into(),
            model: "m".into(),
            completeness: "complete".into(),
            ..Default::default()
        };
        record
            .measurements
            .insert("input.uncached.tokens".into(), 1500);
        record.measurements.insert("total.tokens".into(), 9999);
        record.freeze_rates(&[r]);
        assert_eq!(record.costs[0].amount_nanos, "3000000000");
        record.freeze_rates(&[]);
        assert_eq!(record.cost_status, "unpriced");
    }
}
