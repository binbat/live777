//! The center-side usage journal, on liveman's configured database via
//! Sea-ORM — one database stack for the whole process. The SQL is
//! backend-agnostic: numbered `?N` placeholders are rewritten to `$N` for
//! Postgres, and SQLite pragmas are applied only on the SQLite backend.
//! Schema is self-healed (IF NOT EXISTS) like the rest of the journal
//! contract: cumulative records, atomic cursor+data commits, idempotent
//! replay by (id, revision).
use anyhow::{Context as _, Result, ensure};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait, Value};
use std::sync::Arc;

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
            "CREATE TABLE IF NOT EXISTS usage_records (id TEXT PRIMARY KEY, revision BIGINT NOT NULL, sequence BIGINT NOT NULL, resource TEXT NOT NULL, body TEXT NOT NULL)",
            "CREATE INDEX IF NOT EXISTS usage_sequence ON usage_records(sequence)",
            "CREATE INDEX IF NOT EXISTS usage_resource ON usage_records(resource)",
            "CREATE TABLE IF NOT EXISTS usage_state (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS usage_cursors (source TEXT PRIMARY KEY, cursor BIGINT NOT NULL)",
        ];
        for s in schema {
            db.execute(Statement::from_string(backend, s)).await?;
        }
        let journal = Self {
            db,
            identity: String::new().into(),
        };
        let identity: String = match journal
            .query(
                "SELECT value FROM usage_state WHERE key=?1",
                vec![v_str("journal-id".into())],
            )
            .await?
            .first()
        {
            Some(row) => row.try_get("", "value")?,
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                journal
                    .exec(
                        "INSERT INTO usage_state VALUES(?1,?2)",
                        vec![v_str("journal-id".into()), v_str(id.clone())],
                    )
                    .await?;
                id
            }
        };
        Ok(Self {
            identity: identity.into(),
            ..journal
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
    pub async fn get(&self, id: &str) -> Result<Option<Record>> {
        let row = self
            .query(
                "SELECT body FROM usage_records WHERE id=?1",
                vec![v_str(id.into())],
            )
            .await?;
        match row.first() {
            Some(r) => {
                let body: String = r.try_get("", "body")?;
                Ok(Some(
                    serde_json::from_str(&body).context("invalid stored usage")?,
                ))
            }
            None => Ok(None),
        }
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
        let txn = self.db.begin().await?;
        let backend = self.db.get_database_backend();
        let stmt = |sql: &str, values: Vec<Value>| {
            Statement::from_sql_and_values(
                backend,
                placeholders(backend, sql),
                sea_orm::Values(values),
            )
        };
        for (key, value) in state {
            txn.execute(stmt(
                "INSERT INTO usage_state VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                vec![v_str(key), v_str(value)],
            ))
            .await?;
        }
        for record in records {
            ensure!(
                !record.id.is_empty() && record.revision > 0,
                "invalid usage record identity"
            );
            record.context.validate()?;
            let old = txn
                .query_one(stmt(
                    "SELECT revision FROM usage_records WHERE id=?1",
                    vec![v_str(record.id.clone())],
                ))
                .await?
                .map(|r| r.try_get("", "revision"))
                .transpose()?;
            if old.is_some_and(|v: i64| v >= record.revision as i64) {
                continue;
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
                "INSERT INTO usage_records VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,sequence=excluded.sequence,resource=excluded.resource,body=excluded.body",
                vec![
                    v_str(record.id),
                    v_u64(record.revision),
                    v_u64(seq),
                    v_str(record.context.resource_id),
                    v_str(body),
                ],
            ))
            .await?;
        }
        if let Some((source, cursor)) = source_cursor {
            txn.execute(stmt(
                "INSERT INTO usage_cursors VALUES(?1,?2) ON CONFLICT(source) DO UPDATE SET cursor=MAX(cursor,excluded.cursor)",
                vec![v_str(source), v_u64(cursor)],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }
    /// Part of the shared journal contract; liveman tracks node cursors via
    /// `states` instead, so this is unused here but kept for parity.
    #[allow(dead_code)]
    pub async fn cursor(&self, source: &str) -> Result<u64> {
        let row = self
            .query(
                "SELECT cursor FROM usage_cursors WHERE source=?1",
                vec![v_str(source.into())],
            )
            .await?;
        match row.first() {
            Some(r) => Ok(r.try_get::<i64>("", "cursor")? as u64),
            None => Ok(0),
        }
    }
    pub async fn page(&self, after: u64, resource: Option<String>, limit: usize) -> Result<Page> {
        ensure!(after <= i64::MAX as u64, "invalid cursor");
        let limit = limit.clamp(1, 1000);
        let resource_values = resource.map(v_str);
        let mut values = vec![v_u64(after)];
        let res_value = resource_values.clone().unwrap_or(Value::String(None));
        values.push(res_value.clone());
        values.push(v_u64((limit + 1) as u64));
        let rows = self
            .query(
                "SELECT sequence,body FROM usage_records WHERE sequence>?1 AND (?2 IS NULL OR resource=?2) ORDER BY sequence LIMIT ?3",
                values,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use live777_usage::Context;
    use sea_orm::Database;

    async fn journal() -> Journal {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        Journal::open(db).await.unwrap()
    }
    fn record(id: &str, revision: u64, resource: &str) -> Record {
        Record {
            id: id.into(),
            revision,
            context: Context {
                resource_id: resource.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn journal_filters_pages_caps_limits_and_rolls_back_invalid_batches() {
        let db = journal().await;
        db.import_with_state(
            vec![
                record("a", 1, "one"),
                record("b", 1, "two"),
                record("c", 1, "one"),
            ],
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
        assert!(
            db.import_with_state(
                vec![record("bad", 0, "one")],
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
        let path = format!(
            "sqlite://{}?mode=rwc",
            tmp.path().join("usage.db").display()
        );
        let db = Database::connect(&path).await.unwrap();
        let db = Journal::open(db).await.unwrap();
        db.import(vec![record("one", 1, "one")], Some(("node".into(), 7)))
            .await
            .unwrap();
        db.import(vec![record("one", 1, "one")], Some(("node".into(), 6)))
            .await
            .unwrap();
        assert_eq!(db.cursor("node").await.unwrap(), 7);
        let first = db.page(0, None, 1).await.unwrap();
        assert_eq!(first.records.len(), 1);
        let mut r = record("one", 2, "one");
        r.measurements.insert("bytes".into(), 42);
        db.import(vec![r], None).await.unwrap();
        drop(db);
        let db = Database::connect(&path).await.unwrap();
        let db = Journal::open(db).await.unwrap();
        let next = db.page(first.cursor, None, 1).await.unwrap();
        assert_eq!(next.records.len(), 1);
        assert_eq!(next.records[0].measurements["bytes"], 42);
        assert_eq!(
            db.page(next.cursor, None, 1).await.unwrap().records.len(),
            0
        );
    }
}
