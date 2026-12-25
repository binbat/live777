//! The center-side usage journal, on liveman's configured database via
//! Sea-ORM — one database stack for the whole process. The SQL is
//! backend-agnostic: numbered `?N` placeholders are rewritten to `$N` for
//! Postgres, and SQLite pragmas are applied only on the SQLite backend.
//! Schema is self-healed (IF NOT EXISTS): cumulative records, idempotent
//! replay by (id, revision), and source cursor/identity state committed in
//! the same transaction as the data. `usage_totals` is the cluster rollup:
//! per-import deltas accumulated in the same transaction, so all-time
//! totals are O(1) reads instead of replays of the record stream.
use anyhow::{Context as _, Result, ensure};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait, Value};
use serde::Serialize;
use std::{collections::HashMap, sync::Arc};

use live777_usage::{Page, Record};

#[derive(Clone)]
pub struct Journal {
    db: DatabaseConnection,
    identity: Arc<str>,
}

fn v_u64(x: u64) -> Value {
    Value::BigInt(Some(x as i64))
}
fn v_str(s: String) -> Value {
    Value::String(Some(Box::new(s)))
}
/// Rewrite numbered `?N` placeholders to `$N` for Postgres; SQLite accepts
/// `?N` natively.
fn placeholders(backend: DbBackend, sql: &str) -> String {
    match backend {
        DbBackend::Postgres => (1..=8).fold(sql.to_string(), |s, i| {
            s.replace(&format!("?{i}"), &format!("${i}"))
        }),
        _ => sql.to_string(),
    }
}

impl Journal {
    fn stmt(&self, sql: &str, values: Vec<Value>) -> Statement {
        Statement::from_sql_and_values(
            self.db.get_database_backend(),
            placeholders(self.db.get_database_backend(), sql),
            sea_orm::Values(values),
        )
    }
    async fn exec(&self, sql: &str, values: Vec<Value>) -> Result<u64> {
        Ok(self
            .db
            .execute(self.stmt(sql, values))
            .await?
            .rows_affected())
    }
    async fn query(&self, sql: &str, values: Vec<Value>) -> Result<Vec<sea_orm::QueryResult>> {
        Ok(self.db.query_all(self.stmt(sql, values)).await?)
    }
    pub async fn open(db: DatabaseConnection) -> Result<Self> {
        let backend = db.get_database_backend();
        if backend == DbBackend::Sqlite {
            for pragma in [
                "PRAGMA journal_mode=WAL",
                "PRAGMA synchronous=FULL",
                "PRAGMA busy_timeout=5000",
            ] {
                db.execute(Statement::from_string(backend, pragma)).await?;
            }
        }
        let schema = [
            "CREATE TABLE IF NOT EXISTS usage_meta (id INTEGER PRIMARY KEY, sequence BIGINT NOT NULL)",
            "INSERT INTO usage_meta (id,sequence) VALUES(1,0) ON CONFLICT(id) DO NOTHING",
            "CREATE TABLE IF NOT EXISTS usage_records (id TEXT PRIMARY KEY, revision BIGINT NOT NULL, sequence BIGINT NOT NULL, body TEXT NOT NULL)",
            "CREATE INDEX IF NOT EXISTS usage_sequence ON usage_records(sequence)",
            "CREATE TABLE IF NOT EXISTS usage_state (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS usage_totals (node_id TEXT NOT NULL, stream_id TEXT NOT NULL, measure_key TEXT NOT NULL, total BIGINT NOT NULL, PRIMARY KEY (node_id,stream_id,measure_key))",
        ];
        let candidate_id = uuid::Uuid::new_v4().to_string();
        let identity: String = if backend == DbBackend::Postgres {
            let txn = db.begin().await?;
            txn.execute(Statement::from_string(
                DbBackend::Postgres,
                "SELECT pg_advisory_xact_lock(7778893)".to_string(),
            ))
            .await?;
            for s in schema {
                txn.execute(Statement::from_string(backend, s)).await?;
            }
            txn.execute(Statement::from_sql_and_values(
                backend,
                placeholders(
                    backend,
                    "INSERT INTO usage_state (key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",
                ),
                sea_orm::Values(vec![v_str("journal-id".into()), v_str(candidate_id)]),
            ))
            .await?;
            let row = txn
                .query_one(Statement::from_sql_and_values(
                    backend,
                    placeholders(backend, "SELECT value FROM usage_state WHERE key=?1"),
                    sea_orm::Values(vec![v_str("journal-id".into())]),
                ))
                .await?
                .context("usage_state journal-id missing after bootstrap")?;
            let id: String = row.try_get("", "value")?;
            txn.commit().await?;
            id
        } else {
            for s in schema {
                db.execute(Statement::from_string(backend, s)).await?;
            }
            db.execute(Statement::from_sql_and_values(
                backend,
                "INSERT INTO usage_state (key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",
                sea_orm::Values(vec![v_str("journal-id".into()), v_str(candidate_id)]),
            ))
            .await?;
            let row = db
                .query_one(Statement::from_sql_and_values(
                    backend,
                    "SELECT value FROM usage_state WHERE key=?1",
                    sea_orm::Values(vec![v_str("journal-id".into())]),
                ))
                .await?
                .context("usage_state journal-id missing after bootstrap")?;
            row.try_get("", "value")?
        };
        Ok(Self {
            db,
            identity: identity.into(),
        })
    }
    pub async fn set_state(&self, key: &str, value: &str) -> Result<()> {
        self.exec(
            "INSERT INTO usage_state VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            vec![v_str(key.into()), v_str(value.into())],
        )
        .await?;
        Ok(())
    }
    pub async fn delete_state(&self, key: &str) -> Result<u64> {
        self.exec(
            "DELETE FROM usage_state WHERE key=?1",
            vec![v_str(key.into())],
        )
        .await
    }
    pub async fn get(&self, id: &str) -> Result<Option<Record>> {
        self.query(
            "SELECT body FROM usage_records WHERE id=?1",
            vec![v_str(id.into())],
        )
        .await?
        .first()
        .map(|row| -> Result<Record, sea_orm::DbErr> {
            let body: String = row.try_get("", "body")?;
            serde_json::from_str(&body).map_err(|error| {
                sea_orm::DbErr::Custom(format!("invalid usage record JSON: {error}"))
            })
        })
        .transpose()
        .map_err(Into::into)
    }
    pub async fn states(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let rows = self
            .query(
                "SELECT key,value FROM usage_state WHERE substr(key,1,length(?1))=?1",
                vec![v_str(prefix.into())],
            )
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("", "key")?, r.try_get("", "value")?)))
            .collect::<Result<Vec<(String, String)>, sea_orm::DbErr>>()
            .map_err(Into::into)
    }
    /// Drop keys under `prefix` that do not also start with `keep` — e.g. a
    /// node's journal warnings from a generation that has been replaced.
    pub async fn prune_states(&self, prefix: &str, keep: &str) -> Result<u64> {
        self.exec(
            "DELETE FROM usage_state WHERE substr(key,1,length(?1))=?1 AND substr(key,1,length(?2))<>?2",
            vec![v_str(prefix.into()), v_str(keep.into())],
        )
        .await
    }
    /// Import source revisions atomically; replays and out-of-order updates
    /// are ignored. Node cursors ride `usage_state` via `import_with_state`.
    pub async fn import_with_state(
        &self,
        records: Vec<Record>,
        state: Vec<(String, String)>,
    ) -> Result<()> {
        if records.is_empty() && state.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin().await?;
        let backend = self.db.get_database_backend();
        let stmt = |sql: &str, values: Vec<Value>| {
            Statement::from_sql_and_values(
                backend,
                placeholders(backend, sql),
                sea_orm::Values(values),
            )
        };
        // Accepted writes already serialize on this sequence row. Lock it
        // before reading records so concurrent first imports of the same id
        // cannot both calculate a delta from an absent row.
        if backend == DbBackend::Postgres {
            txn.query_one(stmt(
                "SELECT id FROM usage_meta WHERE id=1 FOR UPDATE",
                vec![],
            ))
            .await?
            .context("usage_meta row missing")?;
        } else if backend == DbBackend::Sqlite {
            // Promote SQLite's `BEGIN DEFERRED` transaction to a RESERVED
            // write lock before any SELECT so concurrent pooled writers wait
            // on `busy_timeout` instead of failing with SQLITE_BUSY_SNAPSHOT.
            let touched = txn
                .execute(stmt(
                    "UPDATE usage_meta SET sequence=sequence WHERE id=1",
                    vec![],
                ))
                .await?
                .rows_affected();
            ensure!(touched == 1, "usage_meta row missing");
        }
        for (key, value) in state {
            txn.execute(stmt(
                "INSERT INTO usage_state VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                vec![v_str(key), v_str(value)],
            ))
            .await?;
        }
        // Accepted per-key deltas, grouped so one import flushes one upsert
        // per (node, stream, key) instead of one per record.
        let mut deltas: HashMap<(String, String, String), u64> = HashMap::new();
        for record in records {
            ensure!(
                !record.id.is_empty() && record.revision > 0,
                "invalid usage record identity"
            );
            record.context.validate()?;
            let select_sql = if backend == DbBackend::Postgres {
                "SELECT revision,body FROM usage_records WHERE id=?1 FOR UPDATE"
            } else {
                "SELECT revision,body FROM usage_records WHERE id=?1"
            };
            let old = txn
                .query_one(stmt(select_sql, vec![v_str(record.id.clone())]))
                .await?;
            let old_revision = old
                .as_ref()
                .map(|r| r.try_get("", "revision"))
                .transpose()?;
            if old_revision.is_some_and(|v: i64| v >= record.revision as i64) {
                continue;
            }
            // Roll the accepted delta into the totals: measurements are
            // cumulative per record (the node keeps the per-key max), so the
            // excess over the stored body is the traffic moved since the
            // last import. Replays hit the `continue` above and never
            // double-count.
            let old_body: Option<String> =
                old.as_ref().map(|r| r.try_get("", "body")).transpose()?;
            let old_record: Option<Record> =
                old_body.as_deref().map(serde_json::from_str).transpose()?;
            for (key, value) in &record.measurements {
                let previous = old_record
                    .as_ref()
                    .and_then(|o| o.measurements.get(key))
                    .copied()
                    .unwrap_or(0);
                let delta = value.saturating_sub(previous);
                if delta > 0 {
                    *deltas
                        .entry((
                            record.node_id.clone(),
                            record.stream_id.clone(),
                            key.clone(),
                        ))
                        .or_default() += delta;
                }
            }
            let seq: u64 = txn
                .query_one(stmt(
                    "UPDATE usage_meta SET sequence=sequence+1 WHERE id=1 RETURNING sequence",
                    vec![],
                ))
                .await?
                .map(|r| r.try_get::<i64>("", "sequence"))
                .context("usage_meta row missing")?? as u64;
            let body = serde_json::to_string(&record)?;
            txn.execute(stmt(
                "INSERT INTO usage_records(id,revision,sequence,body) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,sequence=excluded.sequence,body=excluded.body",
                vec![
                    v_str(record.id),
                    v_u64(record.revision),
                    v_u64(seq),
                    v_str(body),
                ],
            ))
            .await?;
        }
        for ((node_id, stream_id, measure_key), total) in deltas {
            txn.execute(stmt(
                "INSERT INTO usage_totals VALUES(?1,?2,?3,?4) ON CONFLICT(node_id,stream_id,measure_key) DO UPDATE SET total=usage_totals.total+excluded.total",
                vec![
                    v_str(node_id),
                    v_str(stream_id),
                    v_str(measure_key),
                    v_u64(total),
                ],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }
    pub async fn import(&self, records: Vec<Record>) -> Result<()> {
        self.import_with_state(records, vec![]).await
    }
    pub async fn page(&self, after: u64, limit: usize) -> Result<Page> {
        ensure!(after <= i64::MAX as u64, "invalid cursor");
        let limit = limit.clamp(1, 1000);
        let rows = self
            .query(
                "SELECT sequence,body FROM usage_records WHERE sequence>?1 ORDER BY sequence LIMIT ?2",
                vec![v_u64(after), v_u64((limit + 1) as u64)],
            )
            .await?;
        let more = rows.len() > limit;
        let mut page = Page {
            cursor: after,
            has_more: more,
            records: Vec::new(),
            journal_id: self.identity.to_string(),
            warnings: Vec::new(),
        };
        for row in rows.into_iter().take(limit) {
            let seq = row.try_get::<i64>("", "sequence")? as u64;
            let body: String = row.try_get("", "body")?;
            page.cursor = seq;
            page.records.push(serde_json::from_str(&body)?);
        }
        Ok(page)
    }
    /// The accumulated all-time totals, grouped by node/stream/measurement
    /// key. Summing an edge feed is meaningless after ack truncation — this
    /// rollup, maintained in the import transaction, is the only honest
    /// total the cluster has.
    pub async fn totals(&self) -> Result<Vec<TotalRow>> {
        let rows = self
            .query(
                "SELECT node_id,stream_id,measure_key,total FROM usage_totals ORDER BY node_id,stream_id,measure_key",
                vec![],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(TotalRow {
                    node_id: r.try_get("", "node_id")?,
                    stream_id: r.try_get("", "stream_id")?,
                    measure_key: r.try_get("", "measure_key")?,
                    total: r.try_get::<i64>("", "total")? as u64,
                })
            })
            .collect::<Result<Vec<TotalRow>, sea_orm::DbErr>>()
            .map_err(Into::into)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TotalRow {
    pub node_id: String,
    pub stream_id: String,
    pub measure_key: String,
    pub total: u64,
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use sea_orm::Database;

    async fn journal() -> Journal {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        Journal::open(db).await.unwrap()
    }
    fn record(id: &str, revision: u64) -> Record {
        Record {
            id: id.into(),
            revision,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn journal_pages_cap_limits_and_rolls_back_invalid_batches() {
        let db = journal().await;
        db.import_with_state(
            vec![record("a", 1), record("b", 1), record("c", 1)],
            vec![("identity".into(), "old".into())],
        )
        .await
        .unwrap();
        let page = db.page(0, 1).await.unwrap();
        assert_eq!(page.records.len(), 1);
        assert!(page.has_more);
        assert!(db.page(u64::MAX, 5).await.is_err());
        assert!(db.page(0, 0).await.unwrap().records.len() <= 1);
        assert_eq!(
            db.states("ident").await.unwrap(),
            vec![("identity".into(), "old".into())]
        );
        assert!(
            db.import_with_state(
                vec![record("bad", 0)],
                vec![("identity".into(), "new".into())]
            )
            .await
            .is_err()
        );
        assert_eq!(db.states("identity").await.unwrap()[0].1, "old");
    }

    #[tokio::test]
    async fn prune_states_drops_only_keys_outside_the_kept_prefix() {
        let db = journal().await;
        for key in [
            "node-warning:edge-a:gen-1:lost",
            "node-warning:edge-a:gen-2:lost",
            "node-warning:edge-b:gen-1:lost",
        ] {
            db.set_state(key, "1").await.unwrap();
        }
        let pruned = db
            .prune_states("node-warning:edge-a:", "node-warning:edge-a:gen-2:")
            .await
            .unwrap();
        assert_eq!(pruned, 1);
        let remaining: Vec<String> = db
            .states("node-warning:")
            .await
            .unwrap()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            remaining,
            [
                "node-warning:edge-a:gen-2:lost".to_string(),
                "node-warning:edge-b:gen-1:lost".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn replay_and_restart_are_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = crate::service::database::normalize_sqlite_url(&format!(
            "sqlite://{}?mode=rwc",
            tmp.path().join("usage.db").display()
        ))
        .unwrap();
        let db = Database::connect(&path).await.unwrap();
        let db = Journal::open(db).await.unwrap();
        db.import_with_state(vec![record("one", 1)], vec![])
            .await
            .unwrap();
        db.import_with_state(vec![record("one", 1)], vec![])
            .await
            .unwrap();
        let page = db.page(0, 10).await.unwrap();
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].revision, 1);
        let first = db.page(0, 1).await.unwrap();
        assert_eq!(first.records.len(), 1);
        let mut r = record("one", 2);
        r.measurements.insert("bytes".into(), 42);
        db.import_with_state(vec![r], vec![]).await.unwrap();
        drop(db);
        let db = Database::connect(&path).await.unwrap();
        let db = Journal::open(db).await.unwrap();
        let next = db.page(first.cursor, 1).await.unwrap();
        assert_eq!(next.records.len(), 1);
        assert_eq!(next.records[0].measurements["bytes"], 42);
        assert_eq!(db.page(next.cursor, 1).await.unwrap().records.len(), 0);
    }

    fn metered(id: &str, revision: u64, bytes: u64) -> Record {
        let mut r = record(id, revision);
        r.node_id = "edge".into();
        r.stream_id = "cam".into();
        r.measurements
            .insert("sfu.transport.ingress.bytes".into(), bytes);
        r
    }

    #[tokio::test]
    async fn totals_accumulate_deltas_and_survive_replay() {
        let db = journal().await;
        db.import_with_state(vec![metered("s1", 1, 100)], vec![])
            .await
            .unwrap();
        // New revisions add only their delta; a brand-new id adds in full.
        db.import_with_state(vec![metered("s1", 2, 160), metered("s2", 1, 40)], vec![])
            .await
            .unwrap();
        // Replaying already-imported revisions must not double-count.
        db.import_with_state(vec![metered("s1", 2, 160), metered("s2", 1, 40)], vec![])
            .await
            .unwrap();
        let totals = db.totals().await.unwrap();
        let ingress: u64 = totals
            .iter()
            .filter(|t| t.measure_key == "sfu.transport.ingress.bytes")
            .map(|t| t.total)
            .sum();
        assert_eq!(ingress, 200);
        let per_node: u64 = totals
            .iter()
            .filter(|t| t.node_id == "edge")
            .map(|t| t.total)
            .sum();
        assert_eq!(per_node, 200);
        // A record rollback must not leave a partial delta behind.
        let mut bad = vec![metered("s1", 3, 500)];
        bad.push(Record::default());
        assert!(db.import_with_state(bad, vec![]).await.is_err());
        let after: u64 = db.totals().await.unwrap().iter().map(|t| t.total).sum();
        assert_eq!(after, 200);
    }

    #[tokio::test]
    async fn sqlite_concurrent_pool_imports_do_not_double_count_or_fail_busy_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let url = crate::service::database::normalize_sqlite_url(&format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("journal.db").display()
        ))
        .unwrap();
        let mut opt = sea_orm::ConnectOptions::new(url);
        opt.max_connections(4);
        let db = Database::connect(opt).await.unwrap();
        let journal = Journal::open(db).await.unwrap();

        let (j1, j2, j3, j4) = (
            journal.clone(),
            journal.clone(),
            journal.clone(),
            journal.clone(),
        );
        tokio::try_join!(
            j1.import(vec![metered("s1", 1, 100)]),
            j2.import(vec![metered("s1", 1, 100)]),
            j3.import(vec![metered("s1", 1, 100)]),
            j4.import(vec![metered("s1", 1, 100)]),
        )
        .unwrap();
        let totals = journal.totals().await.unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].total, 100);

        tokio::try_join!(
            j1.import(vec![metered("s1", 2, 160)]),
            j2.import(vec![metered("s1", 2, 160)]),
            j3.import(vec![metered("s1", 2, 160)]),
            j4.import(vec![metered("s1", 2, 160)]),
        )
        .unwrap();
        let totals = journal.totals().await.unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].total, 160);
    }
}

#[cfg(all(test, feature = "postgres"))]
mod postgres_tests {
    use super::*;
    use sea_orm::Database;

    #[tokio::test]
    async fn postgres_concurrent_open_and_delta_import_work() {
        let Some(admin_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL")
            .ok()
            .filter(|v| !v.is_empty())
        else {
            return;
        };
        let (database_url, db_name) =
            crate::service::database::create_test_postgres_database(&admin_url)
                .await
                .unwrap();

        let handle = tokio::spawn(async move {
            let db_a = Database::connect(&database_url).await.unwrap();
            let db_b = Database::connect(&database_url).await.unwrap();
            let (ja, jb) = tokio::try_join!(Journal::open(db_a), Journal::open(db_b)).unwrap();
            assert_eq!(ja.identity, jb.identity);

            let mut r1 = Record {
                id: "s1".into(),
                revision: 1,
                node_id: "edge".into(),
                stream_id: "cam".into(),
                ..Default::default()
            };
            r1.measurements
                .insert("sfu.transport.ingress.bytes".into(), 100);
            tokio::try_join!(
                ja.import_with_state(vec![r1.clone()], vec![]),
                jb.import_with_state(vec![r1.clone()], vec![])
            )
            .unwrap();

            let totals = ja.totals().await.unwrap();
            assert_eq!(totals.len(), 1);
            assert_eq!(totals[0].total, 100);

            r1.revision = 2;
            r1.measurements
                .insert("sfu.transport.ingress.bytes".into(), 160);
            tokio::try_join!(
                ja.import_with_state(vec![r1.clone()], vec![]),
                jb.import_with_state(vec![r1], vec![])
            )
            .unwrap();

            let totals = ja.totals().await.unwrap();
            assert_eq!(totals.len(), 1);
            assert_eq!(totals[0].total, 160);
        });

        let result = handle.await;
        crate::service::database::drop_test_postgres_database(&admin_url, &db_name)
            .await
            .unwrap();
        if let Err(err) = result {
            std::panic::resume_unwind(err.into_panic());
        }
    }
}
