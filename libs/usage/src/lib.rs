//! Provider-neutral, replayable resource measurements and standard usage costs.
//! No wallets, retail markups, currency conversion or invoice allocation.
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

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

/// Current cumulative records, ordered by the last committed change. Updates
/// replace a record; consumers upsert by id/revision, never add snapshots.
#[derive(Clone)]
pub struct Journal(Arc<Mutex<Connection>>, Arc<str>);
impl Journal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path != Path::new(":memory:")
            && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
          CREATE TABLE IF NOT EXISTS usage_meta (id INTEGER PRIMARY KEY CHECK(id=1), sequence INTEGER NOT NULL);
          INSERT OR IGNORE INTO usage_meta VALUES(1,0);
          CREATE TABLE IF NOT EXISTS usage_records (id TEXT PRIMARY KEY, revision INTEGER NOT NULL, sequence INTEGER NOT NULL, resource TEXT NOT NULL, body TEXT NOT NULL);
          CREATE INDEX IF NOT EXISTS usage_sequence ON usage_records(sequence);
          CREATE INDEX IF NOT EXISTS usage_resource ON usage_records(resource);
          CREATE TABLE IF NOT EXISTS usage_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS usage_cursors (source TEXT PRIMARY KEY, cursor INTEGER NOT NULL);")?;
        db.execute(
            "INSERT OR IGNORE INTO usage_state VALUES('journal-id',lower(hex(randomblob(16))))",
            [],
        )?;
        let identity: String = db.query_row(
            "SELECT value FROM usage_state WHERE key='journal-id'",
            [],
            |r| r.get(0),
        )?;
        Ok(Self(Arc::new(Mutex::new(db)), identity.into()))
    }
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            f(&mut *db
                .lock()
                .map_err(|_| anyhow::anyhow!("usage database poisoned"))?)
        })
        .await?
    }
    pub async fn set_state(&self, key: &str, value: &str) -> Result<()> {
        let key = key.to_string();
        let value = value.to_string();
        self.run(move |db| {db.execute("INSERT INTO usage_state VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?;Ok(())}).await
    }
    pub async fn states(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let prefix = prefix.to_string();
        self.run(move |db| {
            let mut stmt =
                db.prepare("SELECT key,value FROM usage_state WHERE substr(key,1,length(?1))=?1")?;
            Ok(stmt
                .query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }
    pub async fn get(&self, id: &str) -> Result<Option<Record>> {
        let id = id.to_string();
        self.run(move |db| {
            let body: Option<String> = db
                .query_row("SELECT body FROM usage_records WHERE id=?", [id], |r| {
                    r.get(0)
                })
                .optional()?;
            body.map(|s| serde_json::from_str(&s).context("invalid stored usage"))
                .transpose()
        })
        .await
    }
    /// Import source revisions atomically. Replays and out-of-order updates are
    /// ignored; the cursor is advanced in the SAME transaction as the records.
    pub async fn import(
        &self,
        records: Vec<Record>,
        source_cursor: Option<(String, u64)>,
    ) -> Result<()> {
        self.import_with_state(records, source_cursor, Vec::new())
            .await
    }
    pub async fn import_with_state(
        &self,
        records: Vec<Record>,
        source_cursor: Option<(String, u64)>,
        state: Vec<(String, String)>,
    ) -> Result<()> {
        self.run(move |db| {
            let tx = db.transaction()?;
            for (key,value) in state {tx.execute("INSERT INTO usage_state VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?;}
            for record in records {
                ensure!(!record.id.is_empty() && record.revision > 0, "invalid usage record identity");
                record.context.validate()?;
                let old: Option<u64> = tx.query_row("SELECT revision FROM usage_records WHERE id=?", [&record.id], |r| r.get(0)).optional()?;
                if old.is_some_and(|v| v >= record.revision) { continue; }
                let seq: u64 = tx.query_row("UPDATE usage_meta SET sequence=sequence+1 WHERE id=1 RETURNING sequence", [], |r| r.get(0))?;
                tx.execute("INSERT INTO usage_records VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,sequence=excluded.sequence,resource=excluded.resource,body=excluded.body", params![record.id, record.revision, seq, record.context.resource_id, serde_json::to_string(&record)?])?;
            }
            if let Some((source,cursor)) = source_cursor { tx.execute("INSERT INTO usage_cursors VALUES(?1,?2) ON CONFLICT(source) DO UPDATE SET cursor=MAX(cursor,excluded.cursor)", params![source,cursor])?; }
            tx.commit()?; Ok(())
        }).await
    }
    pub async fn cursor(&self, source: &str) -> Result<u64> {
        let source = source.to_string();
        self.run(move |db| {
            Ok(db
                .query_row(
                    "SELECT cursor FROM usage_cursors WHERE source=?",
                    [source],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0))
        })
        .await
    }
    pub async fn page(&self, after: u64, resource: Option<String>, limit: usize) -> Result<Page> {
        ensure!(after <= i64::MAX as u64, "invalid cursor");
        let limit = limit.clamp(1, 1000);
        let identity = self.1.to_string();
        self.run(move |db| {
            let mut statement = db.prepare("SELECT sequence,body FROM usage_records WHERE sequence>?1 AND (?2 IS NULL OR resource=?2) ORDER BY sequence LIMIT ?3")?;
            let rows = statement.query_map(params![after,resource,limit+1], |r| Ok((r.get::<_,u64>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let more = rows.len()>limit; let mut page = Page { cursor: after, has_more: more, records: Vec::new(), journal_id: identity, warnings: Vec::new() };
            for (seq, body) in rows.into_iter().take(limit) { page.cursor=seq; page.records.push(serde_json::from_str(&body)?); }
            Ok(page)
        }).await
    }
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

    #[tokio::test]
    async fn journal_filters_pages_caps_limits_and_rolls_back_invalid_batches() {
        let db = Journal::open(":memory:").unwrap();
        let mut records = Vec::new();
        for (id, resource) in [("a", "one"), ("b", "two"), ("c", "one")] {
            records.push(Record {
                id: id.into(),
                revision: 1,
                context: Context {
                    resource_id: resource.into(),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        db.import_with_state(
            records,
            Some(("source".into(), 10)),
            vec![("identity".into(), "old".into())],
        )
        .await
        .unwrap();
        let page = db.page(0, Some("one".into()), 1).await.unwrap();
        assert_eq!(page.records.len(), 1);
        assert!(page.has_more);
        assert!(db.page(u64::MAX, None, 5).await.is_err());
        assert!(db.page(0, None, 0).await.unwrap().records.len() <= 1);
        assert_eq!(
            db.states("ident").await.unwrap(),
            vec![("identity".into(), "old".into())]
        );
        let bad = Record {
            id: "bad".into(),
            revision: 0,
            ..Default::default()
        };
        assert!(
            db.import_with_state(
                vec![bad],
                Some(("source".into(), 99)),
                vec![("identity".into(), "new".into())]
            )
            .await
            .is_err()
        );
        assert_eq!(db.cursor("source").await.unwrap(), 10);
        assert_eq!(db.states("identity").await.unwrap()[0].1, "old");
    }
    #[tokio::test]
    async fn replay_restart_and_cursor_are_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usage.db");
        let db = Journal::open(&path).unwrap();
        let mut record = Record {
            id: "one".into(),
            revision: 1,
            ..Default::default()
        };
        db.import(vec![record.clone()], Some(("node".into(), 7)))
            .await
            .unwrap();
        db.import(vec![record.clone()], Some(("node".into(), 6)))
            .await
            .unwrap();
        assert_eq!(db.cursor("node").await.unwrap(), 7);
        let first = db.page(0, None, 1).await.unwrap();
        assert_eq!(first.records.len(), 1);
        record.revision = 2;
        record.measurements.insert("bytes".into(), 42);
        db.import(vec![record], None).await.unwrap();
        drop(db);
        let db = Journal::open(path).unwrap();
        let next = db.page(first.cursor, None, 1).await.unwrap();
        assert_eq!(next.records.len(), 1);
        assert_eq!(next.records[0].measurements["bytes"], 42);
        assert_eq!(
            db.page(next.cursor, None, 1).await.unwrap().records.len(),
            0
        );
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
