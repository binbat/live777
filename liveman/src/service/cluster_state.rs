use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
    sea_query::{Expr, OnConflict},
};

use crate::entity::{
    cluster_cascade_intent, cluster_leader_lease, cluster_node_policy, cluster_record_sync_cursor,
    cluster_session_route,
};

pub(crate) const SESSION_ROUTE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
pub(crate) const SESSION_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const SESSION_CLEANUP_BATCH_SIZE: u64 = 500;
pub(crate) const LEADER_LEASE_TTL_MS: i64 = 30_000;
const SESSION_REFRESH_INTERVAL_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionRouteRecord {
    pub(crate) node_alias: String,
    pub(crate) owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CascadeIntentRecord {
    pub(crate) stream: String,
    pub(crate) source_node: String,
    pub(crate) destination_node: String,
    pub(crate) persistent: bool,
    pub(crate) generation: String,
}

pub(crate) const RECORDER_LEADER_ROLE: &str = "recorder";
#[cfg(any(feature = "usage", all(test, feature = "sqlite")))]
pub(crate) const USAGE_LEADER_ROLE: &str = "usage";

#[derive(Debug, Default)]
pub(crate) struct LeaderState {
    is_leader: AtomicBool,
    lease_deadline: std::sync::Mutex<Option<Instant>>,
}

impl LeaderState {
    pub(crate) fn is_valid(&self) -> bool {
        if !self.is_leader.load(Ordering::Acquire) {
            return false;
        }
        let guard = self
            .lease_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.is_some_and(|deadline| Instant::now() < deadline)
    }

    fn set_acquired(&self, deadline: Instant) {
        let mut guard = self
            .lease_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(deadline);
        self.is_leader.store(true, Ordering::Release);
    }

    fn clear(&self) {
        self.is_leader.store(false, Ordering::Release);
        let mut guard = self
            .lease_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

/// Runs a singleton leader-lease renewal loop.
///
/// The initial lease attempt runs before `spawn_workers` is invoked so worker
/// startup ticks never race ahead of leadership acquisition. On cancellation,
/// leadership is cleared and workers are drained (with a bounded timeout)
/// before the database lease is released so standbys cannot overlap with an
/// exiting holder.
pub(crate) async fn run_leader_lease_loop<F>(
    cluster: ClusterState,
    cancel: tokio_util::sync::CancellationToken,
    role: &'static str,
    lease_ttl_ms: i64,
    spawn_workers: F,
) where
    F: FnOnce(Arc<LeaderState>) -> Vec<tokio::task::JoinHandle<()>>,
{
    let leader = Arc::new(LeaderState::default());
    if cancel.is_cancelled() {
        return;
    }
    cluster
        .refresh_leader_lease(role, lease_ttl_ms, &leader)
        .await;
    let worker_handles = spawn_workers(leader.clone());

    let ttl_ms = lease_ttl_ms.max(1) as u64;
    let renew_interval = Duration::from_millis((ttl_ms / 3).clamp(200, 1_500));
    let mut interval =
        tokio::time::interval_at(tokio::time::Instant::now() + renew_interval, renew_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                leader.clear();
                let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                for mut handle in worker_handles {
                    tokio::select! {
                        biased;
                        res = &mut handle => {
                            if let Err(error) = res
                                && !error.is_cancelled()
                            {
                                tracing::warn!(role, ?error, "leader worker exited with error");
                            }
                        }
                        _ = tokio::time::sleep_until(drain_deadline) => {
                            handle.abort();
                            tracing::warn!(role, "aborted leader worker after shutdown drain timeout");
                        }
                    }
                }
                if let Err(error) = cluster.release_leader_lease(role).await {
                    tracing::warn!(role, ?error, "failed to release leader lease");
                }
                return;
            }
            _ = interval.tick() => {
                cluster.refresh_leader_lease(role, lease_ttl_ms, &leader).await;
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct ClusterState {
    db: DatabaseConnection,
    instance_id: String,
}

const CLEANUP_ADVISORY_LOCK: i64 = 7_778_891;
const RECONCILE_ADVISORY_LOCK: i64 = 7_778_892;
const SQL_BIND_CHUNK_SIZE: usize = 500;
const PG_NOW_MS_EXPR: &str = "(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT";

impl ClusterState {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            instance_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    pub(crate) async fn db_now_millis(&self) -> Result<i64> {
        if self.db.get_database_backend() == DbBackend::Postgres {
            let row = self
                .db
                .query_one(Statement::from_string(
                    DbBackend::Postgres,
                    format!("SELECT {PG_NOW_MS_EXPR} AS now_ms"),
                ))
                .await?
                .ok_or_else(|| anyhow::anyhow!("database clock query returned no row"))?;
            return Ok(row.try_get::<i64>("", "now_ms")?);
        }
        Ok(now_millis())
    }

    pub(crate) fn reconcile_cutoff_ms(
        db_now_ms: i64,
        snapshot_age: Duration,
        grace: Duration,
    ) -> i64 {
        let age_ms = snapshot_age.as_millis().min(i64::MAX as u128) as i64;
        let grace_ms = grace.as_millis().min(i64::MAX as u128) as i64;
        db_now_ms.saturating_sub(age_ms).saturating_sub(grace_ms)
    }

    pub(crate) async fn set_node_policy(
        &self,
        alias: &str,
        pub_max: Option<u16>,
        sub_max: Option<u16>,
    ) -> Result<()> {
        cluster_node_policy::Entity::insert(cluster_node_policy::ActiveModel {
            alias: Set(alias.to_string()),
            pub_max: Set(pub_max.map(i32::from)),
            sub_max: Set(sub_max.map(i32::from)),
        })
        .on_conflict(
            OnConflict::column(cluster_node_policy::Column::Alias)
                .update_columns([
                    cluster_node_policy::Column::PubMax,
                    cluster_node_policy::Column::SubMax,
                ])
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await?;
        Ok(())
    }

    pub(crate) async fn clear_node_policy(&self, alias: &str) -> Result<bool> {
        Ok(cluster_node_policy::Entity::delete_by_id(alias)
            .exec(&self.db)
            .await?
            .rows_affected
            > 0)
    }

    pub(crate) async fn node_policies(
        &self,
    ) -> Result<HashMap<String, (Option<u16>, Option<u16>)>> {
        Ok(cluster_node_policy::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(|policy| {
                (
                    policy.alias,
                    (
                        policy.pub_max.and_then(|v| u16::try_from(v).ok()),
                        policy.sub_max.and_then(|v| u16::try_from(v).ok()),
                    ),
                )
            })
            .collect())
    }

    #[cfg(all(test, any(feature = "sqlite", feature = "postgres")))]
    pub(crate) async fn put_session(&self, path: &str, alias: &str, stream: &str) -> Result<()> {
        self.put_session_with_owner(path, alias, stream, None).await
    }

    /// Upsert a session route. Passing `owner = Some(explicit)` overwrites the
    /// stored owner (including clearing it with `Some(None)`); passing
    /// `owner = None` preserves any existing owner on conflict (e.g. snapshot
    /// recovery or refresh without an authenticated principal).
    pub(crate) async fn put_session_with_owner(
        &self,
        path: &str,
        alias: &str,
        stream: &str,
        owner: Option<Option<&str>>,
    ) -> Result<()> {
        if self.db.get_database_backend() == DbBackend::Postgres {
            let sql = if owner.is_some() {
                format!(
                    "INSERT INTO liveman_session_routes (session_path, node_alias, stream, owner, updated_at) \
                     VALUES ($1, $2, $3, $4, {PG_NOW_MS_EXPR}) \
                     ON CONFLICT (session_path) DO UPDATE SET \
                         node_alias = EXCLUDED.node_alias, \
                         stream = EXCLUDED.stream, \
                         owner = EXCLUDED.owner, \
                         updated_at = EXCLUDED.updated_at"
                )
            } else {
                format!(
                    "INSERT INTO liveman_session_routes (session_path, node_alias, stream, owner, updated_at) \
                     VALUES ($1, $2, $3, $4, {PG_NOW_MS_EXPR}) \
                     ON CONFLICT (session_path) DO UPDATE SET \
                         node_alias = EXCLUDED.node_alias, \
                         stream = EXCLUDED.stream, \
                         updated_at = EXCLUDED.updated_at"
                )
            };
            let owner_val: sea_orm::Value = owner.flatten().map(str::to_string).into();
            self.db
                .execute(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    sql,
                    [path.into(), alias.into(), stream.into(), owner_val],
                ))
                .await?;
        } else {
            let mut conflict = OnConflict::column(cluster_session_route::Column::SessionPath);
            conflict.update_columns([
                cluster_session_route::Column::NodeAlias,
                cluster_session_route::Column::Stream,
                cluster_session_route::Column::UpdatedAt,
            ]);
            if owner.is_some() {
                conflict.update_column(cluster_session_route::Column::Owner);
            }
            cluster_session_route::Entity::insert(cluster_session_route::ActiveModel {
                session_path: Set(path.to_string()),
                node_alias: Set(alias.to_string()),
                stream: Set(stream.to_string()),
                owner: Set(owner.flatten().map(str::to_string)),
                updated_at: Set(now_millis()),
            })
            .on_conflict(conflict.to_owned())
            .exec_without_returning(&self.db)
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn session_route(&self, path: &str) -> Result<Option<SessionRouteRecord>> {
        if self.db.get_database_backend() == DbBackend::Postgres {
            let Some(row) = self
                .db
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT node_alias, owner, updated_at, {PG_NOW_MS_EXPR} AS now_ms \
                         FROM liveman_session_routes WHERE session_path = $1"
                    ),
                    [path.into()],
                ))
                .await?
            else {
                return Ok(None);
            };
            let node_alias: String = row.try_get("", "node_alias")?;
            let owner: Option<String> = row.try_get("", "owner")?;
            let updated_at: i64 = row.try_get("", "updated_at")?;
            let now_ms: i64 = row.try_get("", "now_ms")?;
            if now_ms.saturating_sub(updated_at) >= SESSION_REFRESH_INTERVAL_MS {
                self.db
                    .execute(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        format!(
                            "UPDATE liveman_session_routes \
                             SET updated_at = {PG_NOW_MS_EXPR} \
                             WHERE session_path = $1"
                        ),
                        [path.into()],
                    ))
                    .await?;
            }
            return Ok(Some(SessionRouteRecord { node_alias, owner }));
        }

        let Some(route) = cluster_session_route::Entity::find_by_id(path)
            .one(&self.db)
            .await?
        else {
            return Ok(None);
        };
        let now = now_millis();
        if now.saturating_sub(route.updated_at) >= SESSION_REFRESH_INTERVAL_MS {
            cluster_session_route::Entity::update_many()
                .col_expr(cluster_session_route::Column::UpdatedAt, Expr::value(now))
                .filter(cluster_session_route::Column::SessionPath.eq(path))
                .exec(&self.db)
                .await?;
        }
        Ok(Some(SessionRouteRecord {
            node_alias: route.node_alias,
            owner: route.owner,
        }))
    }

    pub(crate) async fn session_route_readonly(
        &self,
        path: &str,
    ) -> Result<Option<SessionRouteRecord>> {
        Ok(cluster_session_route::Entity::find_by_id(path)
            .one(&self.db)
            .await?
            .map(|route| SessionRouteRecord {
                node_alias: route.node_alias,
                owner: route.owner,
            }))
    }

    #[cfg(all(test, any(feature = "sqlite", feature = "postgres")))]
    pub(crate) async fn session_node_readonly(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .session_route_readonly(path)
            .await?
            .map(|route| route.node_alias))
    }

    pub(crate) async fn remove_session(&self, path: &str) -> Result<()> {
        cluster_session_route::Entity::delete_by_id(path)
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn session_nodes_for_stream(&self, stream: &str) -> Result<Vec<String>> {
        let rows = cluster_session_route::Entity::find()
            .filter(cluster_session_route::Column::Stream.eq(stream))
            .all(&self.db)
            .await?;
        let aliases: std::collections::BTreeSet<String> =
            rows.into_iter().map(|row| row.node_alias).collect();
        Ok(aliases.into_iter().collect())
    }

    pub(crate) async fn remove_sessions_for_stream_on_node(
        &self,
        stream: &str,
        node_alias: &str,
    ) -> Result<u64> {
        Ok(cluster_session_route::Entity::delete_many()
            .filter(cluster_session_route::Column::Stream.eq(stream))
            .filter(cluster_session_route::Column::NodeAlias.eq(node_alias))
            .exec(&self.db)
            .await?
            .rows_affected)
    }

    pub(crate) async fn has_absent_node_sessions(
        &self,
        alias: &str,
        active_paths: &HashSet<String>,
    ) -> Result<bool> {
        let rows = cluster_session_route::Entity::find()
            .filter(cluster_session_route::Column::NodeAlias.eq(alias))
            .all(&self.db)
            .await?;
        Ok(rows
            .into_iter()
            .any(|row| !active_paths.contains(&row.session_path)))
    }

    /// Remove routes owned by `alias` that are absent from its authoritative
    /// node snapshot. The cutoff protects routes created after the snapshot
    /// was taken from being mistaken for stale state.
    pub(crate) async fn reconcile_node_sessions(
        &self,
        alias: &str,
        active_paths: &HashSet<String>,
        absent_before_ms: i64,
        batch_size: u64,
    ) -> Result<u64> {
        if batch_size == 0 {
            return Ok(0);
        }
        if self.db.get_database_backend() == DbBackend::Postgres {
            let transaction = self.db.begin().await?;
            let acquired = transaction
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT pg_try_advisory_xact_lock($1) AS acquired",
                    [RECONCILE_ADVISORY_LOCK.into()],
                ))
                .await?
                .and_then(|row| row.try_get::<bool>("", "acquired").ok())
                .unwrap_or(false);
            if !acquired {
                transaction.rollback().await?;
                return Ok(0);
            }
            let stale = find_stale_routes(
                &transaction,
                alias,
                active_paths,
                absent_before_ms,
                batch_size,
            )
            .await?;
            let deleted =
                delete_stale_routes(&transaction, Some(alias), &stale, absent_before_ms).await?;
            transaction.commit().await?;
            return Ok(deleted);
        }

        // On SQLite, avoid wrapping candidate SELECT + DELETE in a single
        // `BEGIN DEFERRED` transaction, which would fail immediately with
        // SQLITE_BUSY_SNAPSHOT if a concurrent write commits before DELETE.
        let stale =
            find_stale_routes(&self.db, alias, active_paths, absent_before_ms, batch_size).await?;
        delete_stale_routes(&self.db, Some(alias), &stale, absent_before_ms).await
    }

    pub(crate) async fn put_cascade_intent(
        &self,
        stream: &str,
        source_node: &str,
        destination_node: &str,
        persistent: Option<bool>,
    ) -> Result<String> {
        let backend = self.db.get_database_backend();
        let values = if backend == DbBackend::Postgres {
            "$1, $2, $3, $4, $5"
        } else {
            "?, ?, ?, ?, ?"
        };
        let persistent_update = if persistent.is_some() {
            "persistent = EXCLUDED.persistent,"
        } else {
            ""
        };
        let sql = format!(
            "INSERT INTO liveman_cascade_intents \
             (stream, destination_node, source_node, persistent, generation) \
             VALUES ({values}) \
             ON CONFLICT (stream, destination_node) DO UPDATE SET \
                 source_node = EXCLUDED.source_node, \
                 {persistent_update} \
                 generation = EXCLUDED.generation \
             RETURNING generation"
        );
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                backend,
                sql,
                [
                    stream.into(),
                    destination_node.into(),
                    source_node.into(),
                    persistent.unwrap_or(false).into(),
                    uuid::Uuid::new_v4().to_string().into(),
                ],
            ))
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("put_cascade_intent RETURNING generation returned no row")
            })?;
        Ok(row.try_get("", "generation")?)
    }

    pub(crate) async fn set_cascade_persistent(
        &self,
        stream: &str,
        destination_node: &str,
        persistent: bool,
        expected_generation: Option<&str>,
    ) -> Result<Option<String>> {
        let backend = self.db.get_database_backend();
        let (sql, values) = match (backend, expected_generation) {
            (DbBackend::Postgres, Some(expected)) => (
                "UPDATE liveman_cascade_intents \
                 SET persistent = $1, generation = $2 \
                 WHERE stream = $3 AND destination_node = $4 AND generation = $5 \
                 RETURNING generation",
                vec![
                    persistent.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                    stream.into(),
                    destination_node.into(),
                    expected.into(),
                ],
            ),
            (DbBackend::Postgres, None) => (
                "UPDATE liveman_cascade_intents \
                 SET persistent = $1, generation = $2 \
                 WHERE stream = $3 AND destination_node = $4 \
                 RETURNING generation",
                vec![
                    persistent.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                    stream.into(),
                    destination_node.into(),
                ],
            ),
            (_, Some(expected)) => (
                "UPDATE liveman_cascade_intents \
                 SET persistent = ?, generation = ? \
                 WHERE stream = ? AND destination_node = ? AND generation = ? \
                 RETURNING generation",
                vec![
                    persistent.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                    stream.into(),
                    destination_node.into(),
                    expected.into(),
                ],
            ),
            (_, None) => (
                "UPDATE liveman_cascade_intents \
                 SET persistent = ?, generation = ? \
                 WHERE stream = ? AND destination_node = ? \
                 RETURNING generation",
                vec![
                    persistent.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                    stream.into(),
                    destination_node.into(),
                ],
            ),
        };
        self.db
            .query_one(Statement::from_sql_and_values(backend, sql, values))
            .await?
            .map(|row| row.try_get("", "generation").map_err(Into::into))
            .transpose()
    }

    pub(crate) async fn remove_cascade_intent_if_unmodified(
        &self,
        stream: &str,
        destination_node: &str,
        expected_generation: Option<&str>,
        require_not_persistent: bool,
    ) -> Result<bool> {
        let mut query = cluster_cascade_intent::Entity::delete_many()
            .filter(cluster_cascade_intent::Column::Stream.eq(stream))
            .filter(cluster_cascade_intent::Column::DestinationNode.eq(destination_node));
        if let Some(generation) = expected_generation {
            query = query.filter(cluster_cascade_intent::Column::Generation.eq(generation));
        }
        if require_not_persistent {
            query = query.filter(cluster_cascade_intent::Column::Persistent.eq(false));
        }
        Ok(query.exec(&self.db).await?.rows_affected > 0)
    }

    pub(crate) async fn remove_cascade_intents_for_stream(&self, stream: &str) -> Result<()> {
        cluster_cascade_intent::Entity::delete_many()
            .filter(cluster_cascade_intent::Column::Stream.eq(stream))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn cascade_intent(
        &self,
        stream: &str,
        destination_node: &str,
    ) -> Result<Option<CascadeIntentRecord>> {
        Ok(cluster_cascade_intent::Entity::find_by_id((
            stream.to_string(),
            destination_node.to_string(),
        ))
        .one(&self.db)
        .await?
        .map(|intent| CascadeIntentRecord {
            stream: intent.stream,
            source_node: intent.source_node,
            destination_node: intent.destination_node,
            persistent: intent.persistent,
            generation: intent.generation,
        }))
    }

    pub(crate) async fn cascade_intents(&self) -> Result<Vec<CascadeIntentRecord>> {
        Ok(cluster_cascade_intent::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(|intent| CascadeIntentRecord {
                stream: intent.stream,
                source_node: intent.source_node,
                destination_node: intent.destination_node,
                persistent: intent.persistent,
                generation: intent.generation,
            })
            .collect())
    }

    async fn refresh_leader_lease(
        &self,
        role: &str,
        lease_ttl_ms: i64,
        leader: &LeaderState,
    ) -> bool {
        let was_leader = leader.is_valid();
        let ttl_ms = lease_ttl_ms.max(1) as u64;
        let started = Instant::now();
        match self.try_acquire_leader_lease(role, lease_ttl_ms).await {
            Ok(true) => {
                let ttl = Duration::from_millis(ttl_ms);
                if started.elapsed() >= ttl {
                    leader.clear();
                    tracing::warn!(role, "leader lease acquisition exceeded TTL; ignoring");
                    false
                } else {
                    leader.set_acquired(started + ttl);
                    if !was_leader {
                        tracing::info!(role, "acquired leader lease");
                    }
                    true
                }
            }
            Ok(false) => {
                leader.clear();
                if was_leader {
                    tracing::warn!(role, "lost leader lease");
                }
                false
            }
            Err(error) => {
                leader.clear();
                if was_leader {
                    tracing::warn!(role, ?error, "leader lease renewal failed");
                } else {
                    tracing::error!(role, ?error, "leader lease check failed");
                }
                false
            }
        }
    }

    async fn try_acquire_leader_lease(&self, role: &str, lease_ttl_ms: i64) -> Result<bool> {
        let lease_ttl_ms = lease_ttl_ms.max(1);
        let row = if self.db.get_database_backend() == DbBackend::Postgres {
            self.db
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "INSERT INTO liveman_leader_leases (role, holder_id, lease_until) \
                         VALUES ($1, $2, {PG_NOW_MS_EXPR} + $3) \
                         ON CONFLICT (role) DO UPDATE SET \
                             holder_id = EXCLUDED.holder_id, \
                             lease_until = EXCLUDED.lease_until \
                         WHERE liveman_leader_leases.holder_id = EXCLUDED.holder_id \
                            OR liveman_leader_leases.lease_until <= {PG_NOW_MS_EXPR} \
                         RETURNING holder_id"
                    ),
                    [
                        role.into(),
                        self.instance_id.clone().into(),
                        lease_ttl_ms.into(),
                    ],
                ))
                .await?
        } else {
            let now = now_millis();
            let lease_until = now.saturating_add(lease_ttl_ms);
            self.db
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "INSERT INTO liveman_leader_leases (role, holder_id, lease_until) \
                     VALUES (?, ?, ?) \
                     ON CONFLICT (role) DO UPDATE SET \
                         holder_id = excluded.holder_id, \
                         lease_until = excluded.lease_until \
                     WHERE liveman_leader_leases.holder_id = excluded.holder_id \
                        OR liveman_leader_leases.lease_until <= ? \
                     RETURNING holder_id",
                    [
                        role.into(),
                        self.instance_id.clone().into(),
                        lease_until.into(),
                        now.into(),
                    ],
                ))
                .await?
        };
        Ok(row.is_some())
    }

    async fn release_leader_lease(&self, role: &str) -> Result<bool> {
        let deleted = cluster_leader_lease::Entity::delete_many()
            .filter(cluster_leader_lease::Column::Role.eq(role))
            .filter(cluster_leader_lease::Column::HolderId.eq(&self.instance_id))
            .exec(&self.db)
            .await?
            .rows_affected;
        Ok(deleted > 0)
    }

    pub(crate) async fn record_sync_cursor(&self, node_alias: &str) -> Result<Option<i64>> {
        Ok(cluster_record_sync_cursor::Entity::find_by_id(node_alias)
            .one(&self.db)
            .await?
            .map(|row| row.last_ts))
    }

    pub(crate) async fn set_record_sync_cursor(
        &self,
        node_alias: &str,
        last_ts: i64,
    ) -> Result<()> {
        if self.db.get_database_backend() == DbBackend::Postgres {
            self.db
                .execute(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO liveman_record_sync_cursors (node_alias, last_ts) \
                     VALUES ($1, $2) \
                     ON CONFLICT (node_alias) DO UPDATE SET \
                         last_ts = GREATEST(liveman_record_sync_cursors.last_ts, EXCLUDED.last_ts)",
                    [node_alias.into(), last_ts.into()],
                ))
                .await?;
        } else {
            self.db
                .execute(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "INSERT INTO liveman_record_sync_cursors (node_alias, last_ts) \
                     VALUES (?, ?) \
                     ON CONFLICT (node_alias) DO UPDATE SET \
                         last_ts = MAX(liveman_record_sync_cursors.last_ts, excluded.last_ts)",
                    [node_alias.into(), last_ts.into()],
                ))
                .await?;
        }
        Ok(())
    }

    /// Remove bounded batches of expired replicated state. PostgreSQL
    /// replicas coordinate with a transaction-scoped advisory lock; a losing
    /// replica returns `Ok(None)` instead of waiting behind the active sweep.
    pub(crate) async fn cleanup_expired_before(
        &self,
        route_cutoff_ms: i64,
        batch_size: u64,
    ) -> Result<Option<u64>> {
        if self.db.get_database_backend() == DbBackend::Postgres {
            let transaction = self.db.begin().await?;
            let acquired = transaction
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT pg_try_advisory_xact_lock($1) AS acquired",
                    [CLEANUP_ADVISORY_LOCK.into()],
                ))
                .await?
                .and_then(|row| row.try_get::<bool>("", "acquired").ok())
                .unwrap_or(false);
            if !acquired {
                transaction.rollback().await?;
                return Ok(None);
            }
            let deleted =
                cleanup_expired_with_conn(&transaction, route_cutoff_ms, batch_size).await?;
            transaction.commit().await?;
            return Ok(Some(deleted));
        }

        let deleted = cleanup_expired_with_conn(&self.db, route_cutoff_ms, batch_size).await?;
        Ok(Some(deleted))
    }
}

async fn find_stale_routes<C: ConnectionTrait>(
    conn: &C,
    alias: &str,
    active_paths: &HashSet<String>,
    absent_before_ms: i64,
    batch_size: u64,
) -> Result<Vec<String>> {
    let limit = batch_size as usize;
    if active_paths.len() <= SQL_BIND_CHUNK_SIZE {
        let mut query = cluster_session_route::Entity::find()
            .filter(cluster_session_route::Column::NodeAlias.eq(alias))
            .filter(cluster_session_route::Column::UpdatedAt.lte(absent_before_ms))
            .order_by_asc(cluster_session_route::Column::UpdatedAt)
            .order_by_asc(cluster_session_route::Column::SessionPath);
        if !active_paths.is_empty() {
            query = query.filter(
                cluster_session_route::Column::SessionPath.is_not_in(active_paths.iter().cloned()),
            );
        }
        return Ok(query
            .limit(batch_size)
            .all(conn)
            .await?
            .into_iter()
            .map(|route| route.session_path)
            .collect());
    }

    let page_size = batch_size.max(SQL_BIND_CHUNK_SIZE as u64);
    let mut collected = Vec::with_capacity(limit.min(SQL_BIND_CHUNK_SIZE));
    let mut cursor: Option<(i64, String)> = None;
    loop {
        let mut query = cluster_session_route::Entity::find()
            .filter(cluster_session_route::Column::NodeAlias.eq(alias))
            .filter(cluster_session_route::Column::UpdatedAt.lte(absent_before_ms))
            .order_by_asc(cluster_session_route::Column::UpdatedAt)
            .order_by_asc(cluster_session_route::Column::SessionPath);
        if let Some((last_ts, last_path)) = &cursor {
            query = query.filter(
                Condition::any()
                    .add(cluster_session_route::Column::UpdatedAt.gt(*last_ts))
                    .add(
                        Condition::all()
                            .add(cluster_session_route::Column::UpdatedAt.eq(*last_ts))
                            .add(cluster_session_route::Column::SessionPath.gt(last_path.clone())),
                    ),
            );
        }
        let page = query.limit(page_size).all(conn).await?;
        let page_len = page.len();
        cursor = page
            .last()
            .map(|route| (route.updated_at, route.session_path.clone()));
        for route in page {
            if !active_paths.contains(&route.session_path) {
                collected.push(route.session_path);
                if collected.len() >= limit {
                    break;
                }
            }
        }
        if collected.len() >= limit || page_len < page_size as usize {
            break;
        }
    }
    Ok(collected)
}

async fn delete_stale_routes<C: ConnectionTrait>(
    conn: &C,
    alias: Option<&str>,
    paths: &[String],
    max_updated_at_ms: i64,
) -> Result<u64> {
    let mut deleted = 0u64;
    for chunk in paths.chunks(SQL_BIND_CHUNK_SIZE) {
        let mut query = cluster_session_route::Entity::delete_many()
            .filter(cluster_session_route::Column::SessionPath.is_in(chunk.to_vec()))
            .filter(cluster_session_route::Column::UpdatedAt.lte(max_updated_at_ms));
        if let Some(alias) = alias {
            query = query.filter(cluster_session_route::Column::NodeAlias.eq(alias));
        }
        deleted += query.exec(conn).await?.rows_affected;
    }
    Ok(deleted)
}

async fn cleanup_expired_with_conn<C: ConnectionTrait>(
    conn: &C,
    route_cutoff_ms: i64,
    batch_size: u64,
) -> Result<u64> {
    let routes = cluster_session_route::Entity::find()
        .filter(cluster_session_route::Column::UpdatedAt.lte(route_cutoff_ms))
        .order_by_asc(cluster_session_route::Column::UpdatedAt)
        .limit(batch_size)
        .all(conn)
        .await?;
    if routes.is_empty() {
        return Ok(0);
    }
    let paths: Vec<String> = routes.into_iter().map(|route| route.session_path).collect();
    // Re-check the cutoff in DELETE. A signaling request may refresh a route
    // after the candidate SELECT but before this statement.
    delete_stale_routes(conn, None, &paths, route_cutoff_ms).await
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use sea_orm::Database;
    use sea_orm_migration::MigratorTrait;

    async fn state() -> ClusterState {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::migration::Migrator::up(&db, None).await.unwrap();
        ClusterState::new(db)
    }

    #[tokio::test]
    async fn cascade_intents_persist_per_destination() {
        let state = state().await;
        let replica = ClusterState::new(state.db.clone());
        state
            .put_cascade_intent("camera", "anchor", "viewer-a", None)
            .await
            .unwrap();
        state
            .put_cascade_intent("camera", "anchor", "viewer-b", Some(true))
            .await
            .unwrap();
        let intents = replica.cascade_intents().await.unwrap();
        assert_eq!(intents.len(), 2);
        assert!(
            intents
                .iter()
                .any(|intent| intent.destination_node == "viewer-a")
        );
        assert!(
            intents
                .iter()
                .any(|intent| { intent.destination_node == "viewer-b" && intent.persistent })
        );
        replica
            .put_cascade_intent("camera", "anchor", "viewer-b", None)
            .await
            .unwrap();
        assert!(
            state
                .cascade_intents()
                .await
                .unwrap()
                .iter()
                .any(|intent| intent.destination_node == "viewer-b" && intent.persistent)
        );
        replica
            .set_cascade_persistent("camera", "viewer-b", false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            state
                .cascade_intents()
                .await
                .unwrap()
                .iter()
                .any(|intent| intent.destination_node == "viewer-b" && !intent.persistent)
        );

        assert!(
            replica
                .remove_cascade_intent_if_unmodified("camera", "viewer-a", None, false)
                .await
                .unwrap()
        );
        let remaining = state.cascade_intents().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].destination_node, "viewer-b");
        state
            .remove_cascade_intents_for_stream("camera")
            .await
            .unwrap();
        assert!(state.cascade_intents().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cleanup_preserves_fresh_state_and_removes_expired_state_in_batches() {
        let state = state().await;
        state
            .put_session("/session/a/1", "node-a", "a")
            .await
            .unwrap();
        state
            .put_session("/session/b/1", "node-a", "b")
            .await
            .unwrap();

        let fresh = state
            .cleanup_expired_before(now_millis() - 60_000, 1)
            .await
            .unwrap();
        assert_eq!(fresh, Some(0));

        let first = state
            .cleanup_expired_before(now_millis() + 60_000, 1)
            .await
            .unwrap();
        assert_eq!(first, Some(1));

        let second = state
            .cleanup_expired_before(now_millis() + 60_000, 1)
            .await
            .unwrap();
        assert_eq!(second, Some(1));
    }

    #[tokio::test]
    async fn resolving_a_pinned_session_refreshes_its_lifetime() {
        let state = state().await;
        state
            .put_session("/session/a/1", "node-a", "a")
            .await
            .unwrap();
        let before_refresh = now_millis();
        state
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE liveman_session_routes SET updated_at = ? WHERE session_path = ?",
                [(before_refresh - 65_000).into(), "/session/a/1".into()],
            ))
            .await
            .unwrap();

        assert_eq!(
            state
                .session_route("/session/a/1")
                .await
                .unwrap()
                .map(|route| route.node_alias),
            Some("node-a".to_string())
        );
        let deleted = state
            .cleanup_expired_before(before_refresh - 1, 10)
            .await
            .unwrap();
        assert_eq!(deleted, Some(0));
    }

    #[tokio::test]
    async fn session_nodes_and_remove_sessions_for_stream_on_node_are_scoped() {
        let state = state().await;
        state
            .put_session("/session/cam-a/1", "node-a", "cam-a")
            .await
            .unwrap();
        state
            .put_session("/session/cam-a/2", "node-b", "cam-a")
            .await
            .unwrap();
        state
            .put_session("/session/cam-b/1", "node-a", "cam-b")
            .await
            .unwrap();

        assert_eq!(
            state.session_nodes_for_stream("cam-a").await.unwrap(),
            vec!["node-a", "node-b"]
        );
        assert_eq!(
            state
                .remove_sessions_for_stream_on_node("cam-a", "node-a")
                .await
                .unwrap(),
            1
        );
        assert!(
            state
                .session_node_readonly("/session/cam-a/1")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            state
                .session_node_readonly("/session/cam-a/2")
                .await
                .unwrap(),
            Some("node-b".to_string())
        );
        assert_eq!(
            state
                .session_node_readonly("/session/cam-b/1")
                .await
                .unwrap(),
            Some("node-a".to_string())
        );
    }

    #[tokio::test]
    async fn snapshot_reconciliation_removes_only_old_absent_routes_for_its_node() {
        let state = state().await;
        for (path, alias) in [
            ("/session/active/1", "node-a"),
            ("/session/absent-old/1", "node-a"),
            ("/session/absent-fresh/1", "node-a"),
            ("/session/other-node/1", "node-b"),
        ] {
            state.put_session(path, alias, "stream").await.unwrap();
        }
        let cutoff = now_millis() - 10_000;
        state
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE liveman_session_routes SET updated_at = ? WHERE session_path != ?",
                [(cutoff - 1).into(), "/session/absent-fresh/1".into()],
            ))
            .await
            .unwrap();

        let active = HashSet::from(["/session/active/1".to_string()]);
        assert_eq!(
            state
                .reconcile_node_sessions("node-a", &active, cutoff, 100)
                .await
                .unwrap(),
            1
        );
        assert!(
            state
                .session_route("/session/active/1")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            state
                .session_route("/session/absent-old/1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .session_route("/session/absent-fresh/1")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            state
                .session_route("/session/other-node/1")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            state
                .reconcile_node_sessions("node-a", &active, cutoff, 100)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn snapshot_reconciliation_batches_and_paginates_large_active_sets() {
        let state = state().await;
        let mut active = HashSet::new();
        for index in 0..1_100 {
            let path = format!("/session/active/{index:04}");
            state.put_session(&path, "node-a", "stream").await.unwrap();
            active.insert(path);
        }
        for index in 0..5 {
            state
                .put_session(&format!("/session/stale/{index:04}"), "node-a", "stream")
                .await
                .unwrap();
        }
        let cutoff = now_millis() + 10_000;

        assert_eq!(
            state
                .reconcile_node_sessions("node-a", &active, cutoff, 3)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            state
                .reconcile_node_sessions("node-a", &active, cutoff, 10)
                .await
                .unwrap(),
            2
        );
        assert!(
            state
                .session_node_readonly("/session/active/0000")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            state
                .session_node_readonly("/session/stale/0000")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn single_cascade_intent_and_readonly_session_lookup_work() {
        let state = state().await;
        state
            .put_cascade_intent("camera", "anchor", "viewer-a", Some(true))
            .await
            .unwrap();
        let found = state
            .cascade_intent("camera", "viewer-a")
            .await
            .unwrap()
            .expect("cascade intent should exist");
        assert_eq!(found.source_node, "anchor");
        assert!(found.persistent);
        assert!(
            state
                .cascade_intent("camera", "missing")
                .await
                .unwrap()
                .is_none()
        );

        state
            .put_session("/session/a/1", "node-a", "a")
            .await
            .unwrap();
        let before_lookup = now_millis();
        tokio::time::sleep(Duration::from_millis(2)).await;
        assert_eq!(
            state.session_node_readonly("/session/a/1").await.unwrap(),
            Some("node-a".to_string())
        );
        // Read-only lookup must not refresh updated_at.
        let deleted = state
            .cleanup_expired_before(before_lookup, 10)
            .await
            .unwrap();
        assert_eq!(deleted, Some(1));
    }

    #[tokio::test]
    async fn conditional_cascade_delete_preserves_refreshed_or_persistent_intents() {
        let state = state().await;
        let first_generation = state
            .put_cascade_intent("camera", "anchor", "viewer-a", None)
            .await
            .unwrap();
        let refreshed_generation = state
            .put_cascade_intent("camera", "anchor", "viewer-a", None)
            .await
            .unwrap();
        assert_ne!(refreshed_generation, first_generation);

        assert!(
            !state
                .remove_cascade_intent_if_unmodified(
                    "camera",
                    "viewer-a",
                    Some(first_generation.as_str()),
                    true
                )
                .await
                .unwrap()
        );
        assert!(
            state
                .cascade_intent("camera", "viewer-a")
                .await
                .unwrap()
                .is_some()
        );

        state
            .set_cascade_persistent("camera", "viewer-a", true, None)
            .await
            .unwrap()
            .unwrap();
        let locked = state
            .cascade_intent("camera", "viewer-a")
            .await
            .unwrap()
            .unwrap();
        assert!(
            !state
                .remove_cascade_intent_if_unmodified(
                    "camera",
                    "viewer-a",
                    Some(locked.generation.as_str()),
                    true,
                )
                .await
                .unwrap()
        );
        assert!(
            state
                .set_cascade_persistent(
                    "camera",
                    "viewer-a",
                    false,
                    Some(first_generation.as_str()),
                )
                .await
                .unwrap()
                .is_none()
        );
        let still_locked = state
            .cascade_intent("camera", "viewer-a")
            .await
            .unwrap()
            .unwrap();
        assert!(still_locked.persistent);
        assert_eq!(still_locked.generation, locked.generation);
        let released_generation = state
            .set_cascade_persistent(
                "camera",
                "viewer-a",
                false,
                Some(locked.generation.as_str()),
            )
            .await
            .unwrap()
            .unwrap();
        let released = state
            .cascade_intent("camera", "viewer-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(released.generation, released_generation);
        assert_ne!(released.generation, locked.generation);
        assert!(!released.persistent);
        assert!(
            state
                .remove_cascade_intent_if_unmodified(
                    "camera",
                    "viewer-a",
                    Some(released.generation.as_str()),
                    true,
                )
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn session_route_throttles_frequent_updated_at_writes() {
        let state = state().await;
        state
            .put_session("/session/a/1", "node-a", "a")
            .await
            .unwrap();
        let stale_ts = now_millis() - 5_000;
        state
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE liveman_session_routes SET updated_at = ? WHERE session_path = ?",
                [stale_ts.into(), "/session/a/1".into()],
            ))
            .await
            .unwrap();

        assert_eq!(
            state
                .session_route("/session/a/1")
                .await
                .unwrap()
                .map(|route| route.node_alias),
            Some("node-a".to_string())
        );
        let row = cluster_session_route::Entity::find_by_id("/session/a/1")
            .one(&state.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.updated_at, stale_ts);

        let expired_ts = now_millis() - 65_000;
        state
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE liveman_session_routes SET updated_at = ? WHERE session_path = ?",
                [expired_ts.into(), "/session/a/1".into()],
            ))
            .await
            .unwrap();
        assert_eq!(
            state
                .session_route("/session/a/1")
                .await
                .unwrap()
                .map(|route| route.node_alias),
            Some("node-a".to_string())
        );
        let refreshed = cluster_session_route::Entity::find_by_id("/session/a/1")
            .one(&state.db)
            .await
            .unwrap()
            .unwrap();
        assert!(refreshed.updated_at > expired_ts);
    }

    #[tokio::test]
    async fn db_now_millis_and_reconcile_cutoff_handle_snapshot_age() {
        let state = state().await;
        let db_now = state.db_now_millis().await.unwrap();
        assert!(db_now > 0);
        assert_eq!(
            ClusterState::reconcile_cutoff_ms(
                100_000,
                Duration::from_millis(2_500),
                Duration::from_millis(30_000),
            ),
            67_500
        );
        assert_eq!(
            ClusterState::reconcile_cutoff_ms(
                10_000,
                Duration::from_millis(2_500),
                Duration::from_millis(30_000),
            ),
            -22_500
        );
    }

    #[tokio::test]
    async fn migrations_create_five_final_tables_without_node_leases() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::migration::Migrator::up(&db, None).await.unwrap();

        let leases_table = db
            .query_one(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'liveman_node_leases'"
                    .to_string(),
            ))
            .await
            .unwrap();
        assert!(leases_table.is_none());

        for table in [
            "liveman_node_policies",
            "liveman_session_routes",
            "liveman_cascade_intents",
            "liveman_leader_leases",
            "liveman_record_sync_cursors",
        ] {
            let row = db
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
                    [table.into()],
                ))
                .await
                .unwrap();
            assert!(row.is_some(), "missing table {table}");
        }

        for index in [
            "idx_liveman_session_routes_updated_at",
            "idx_liveman_session_routes_node_updated",
            "idx_liveman_session_routes_stream",
        ] {
            let row = db
                .query_one(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?",
                    [index.into()],
                ))
                .await
                .unwrap();
            assert!(row.is_some(), "missing index {index}");
        }

        for table in [
            "liveman_node_policies",
            "liveman_leader_leases",
            "liveman_record_sync_cursors",
        ] {
            let cols = db
                .query_all(Statement::from_string(
                    DbBackend::Sqlite,
                    format!("PRAGMA table_info('{table}')"),
                ))
                .await
                .unwrap();
            assert!(
                !cols
                    .iter()
                    .any(|row| row.try_get::<String>("", "name").ok().as_deref()
                        == Some("updated_at")),
                "unexpected updated_at column on {table}"
            );
        }

        assert!(
            cluster_session_route::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            cluster_cascade_intent::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );

        crate::migration::Migrator::down(&db, None).await.unwrap();
        crate::migration::Migrator::up(&db, None).await.unwrap();
    }

    #[tokio::test]
    async fn cleanup_expired_before_chunks_large_batches() {
        let state = state().await;
        for i in 0..1_200 {
            state
                .put_session(&format!("/session/cam/{i}"), "node-a", "cam")
                .await
                .unwrap();
        }
        let deleted = state.cleanup_expired_before(i64::MAX, 1_500).await.unwrap();
        assert_eq!(deleted, Some(1_200));
        assert!(
            cluster_session_route::Entity::find()
                .all(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn node_policy_overrides_set_update_and_clear() {
        let state = state().await;
        assert!(state.node_policies().await.unwrap().is_empty());
        state
            .set_node_policy("node-a", Some(0), Some(0))
            .await
            .unwrap();
        assert_eq!(
            state.node_policies().await.unwrap().get("node-a"),
            Some(&(Some(0), Some(0)))
        );
        state
            .set_node_policy("node-a", Some(10), None)
            .await
            .unwrap();
        assert_eq!(
            state.node_policies().await.unwrap().get("node-a"),
            Some(&(Some(10), None))
        );
        assert!(state.clear_node_policy("node-a").await.unwrap());
        assert!(!state.clear_node_policy("node-a").await.unwrap());
        assert!(state.node_policies().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn leader_lease_provides_mutual_exclusion_release_and_expiry_failover() {
        let state_a = state().await;
        let state_b = ClusterState::new(state_a.db.clone());

        assert!(
            state_a
                .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );
        assert!(
            !state_b
                .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );
        assert!(
            state_a
                .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );

        assert!(
            !state_b
                .release_leader_lease(RECORDER_LEADER_ROLE)
                .await
                .unwrap()
        );
        assert!(
            state_a
                .release_leader_lease(RECORDER_LEADER_ROLE)
                .await
                .unwrap()
        );
        assert!(
            state_b
                .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );

        state_b
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE liveman_leader_leases SET lease_until = ? WHERE role = ?",
                [(now_millis() - 10).into(), RECORDER_LEADER_ROLE.into()],
            ))
            .await
            .unwrap();
        assert!(
            state_a
                .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );
        assert!(
            !state_b
                .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn run_leader_lease_loop_acquires_before_spawn_and_drains_before_release() {
        let state_a = state().await;
        let state_b = ClusterState::new(state_a.db.clone());
        let cancel_a = tokio_util::sync::CancellationToken::new();
        let (worker_started_tx, worker_started_rx) = tokio::sync::oneshot::channel();
        let (worker_done_tx, worker_done_rx) = tokio::sync::oneshot::channel();
        let worker_finished = Arc::new(AtomicBool::new(false));
        let worker_finished_clone = worker_finished.clone();
        let cancel_worker = cancel_a.clone();

        let state_b_check = state_b.clone();
        let loop_a = tokio::spawn(run_leader_lease_loop(
            state_a.clone(),
            cancel_a.clone(),
            USAGE_LEADER_ROLE,
            5_000,
            move |leader| {
                assert!(
                    leader.is_valid(),
                    "lease must be acquired before workers are spawned"
                );
                let handle = tokio::spawn(async move {
                    let _ = worker_started_tx.send(());
                    cancel_worker.cancelled().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    // While draining, the standby must still be unable to acquire.
                    assert!(
                        !state_b_check
                            .try_acquire_leader_lease(USAGE_LEADER_ROLE, 5_000)
                            .await
                            .unwrap()
                    );
                    worker_finished_clone.store(true, Ordering::Release);
                    let _ = worker_done_tx.send(());
                });
                vec![handle]
            },
        ));

        worker_started_rx.await.unwrap();
        assert!(
            !state_b
                .try_acquire_leader_lease(USAGE_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );

        cancel_a.cancel();
        loop_a.await.unwrap();
        worker_done_rx.await.unwrap();
        assert!(worker_finished.load(Ordering::Acquire));
        assert!(
            state_b
                .try_acquire_leader_lease(USAGE_LEADER_ROLE, 5_000)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn record_sync_cursor_persists_and_advances_monotonically() {
        let state = state().await;
        assert_eq!(state.record_sync_cursor("node-a").await.unwrap(), None);
        state.set_record_sync_cursor("node-a", 1_000).await.unwrap();
        assert_eq!(
            state.record_sync_cursor("node-a").await.unwrap(),
            Some(1_000)
        );
        state.set_record_sync_cursor("node-a", 500).await.unwrap();
        assert_eq!(
            state.record_sync_cursor("node-a").await.unwrap(),
            Some(1_000)
        );
        state.set_record_sync_cursor("node-a", 2_500).await.unwrap();
        assert_eq!(
            state.record_sync_cursor("node-a").await.unwrap(),
            Some(2_500)
        );
    }

    #[tokio::test]
    async fn session_route_owner_persists_preserves_and_clears() {
        let state = state().await;
        state
            .put_session_with_owner("/session/cam/1", "node-a", "cam", Some(Some("owner-a")))
            .await
            .unwrap();
        assert_eq!(
            state
                .session_route_readonly("/session/cam/1")
                .await
                .unwrap()
                .and_then(|route| route.owner),
            Some("owner-a".to_string())
        );

        // Passing `owner = None` (via `put_session`) preserves the existing owner.
        state
            .put_session("/session/cam/1", "node-b", "cam")
            .await
            .unwrap();
        let preserved = state
            .session_route("/session/cam/1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(preserved.node_alias, "node-b");
        assert_eq!(preserved.owner.as_deref(), Some("owner-a"));

        // Explicit `Some(None)` clears the stored owner.
        state
            .put_session_with_owner("/session/cam/1", "node-b", "cam", Some(None))
            .await
            .unwrap();
        assert_eq!(
            state
                .session_route_readonly("/session/cam/1")
                .await
                .unwrap()
                .and_then(|route| route.owner),
            None
        );
    }

    #[tokio::test]
    async fn has_absent_node_sessions_detects_orphaned_route_before_cutoff_advances() {
        let state = state().await;
        state
            .put_session("/session/room/s1", "node-a", "room")
            .await
            .unwrap();
        state
            .put_session("/session/room/s2", "node-b", "room")
            .await
            .unwrap();

        let active_a = HashSet::from(["/session/room/s1".to_string()]);
        assert!(
            !state
                .has_absent_node_sessions("node-a", &active_a)
                .await
                .unwrap()
        );
        assert!(
            state
                .has_absent_node_sessions("node-a", &HashSet::new())
                .await
                .unwrap()
        );
        assert!(
            !state
                .has_absent_node_sessions("node-c", &HashSet::new())
                .await
                .unwrap()
        );
    }
}

#[cfg(all(test, feature = "postgres"))]
mod postgres_tests {
    use super::*;
    use crate::{config::Database as DatabaseConfig, service::database};
    use sea_orm_migration::MigratorTrait;

    #[tokio::test]
    async fn postgres_migrations_clock_sql_and_advisory_locks_work() {
        let Some(admin_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL")
            .ok()
            .filter(|v| !v.is_empty())
        else {
            return;
        };
        let (database_url, db_name) = database::create_test_postgres_database(&admin_url)
            .await
            .unwrap();
        let handle = tokio::spawn(async move {
            let service = database::DatabaseService::new(&DatabaseConfig {
                url: database_url,
                max_connections: 5,
                connect_timeout: 10,
            })
            .await
            .unwrap();
            let db = service.connection;

            let leases_table = db
                .query_one(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT table_name FROM information_schema.tables \
                     WHERE table_schema = 'public' AND table_name = 'liveman_node_leases'"
                        .to_string(),
                ))
                .await
                .unwrap();
            assert!(leases_table.is_none());

            for index in [
                "idx_liveman_session_routes_updated_at",
                "idx_liveman_session_routes_node_updated",
                "idx_liveman_session_routes_stream",
            ] {
                let exists = db
                    .query_one(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "SELECT indexname FROM pg_indexes \
                         WHERE schemaname = 'public' AND indexname = $1",
                        [index.into()],
                    ))
                    .await
                    .unwrap();
                assert!(exists.is_some(), "missing index {index}");
            }

            for table in [
                "liveman_node_policies",
                "liveman_session_routes",
                "liveman_cascade_intents",
                "liveman_leader_leases",
                "liveman_record_sync_cursors",
            ] {
                let exists = db
                    .query_one(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "SELECT table_name FROM information_schema.tables \
                         WHERE table_schema = 'public' AND table_name = $1",
                        [table.into()],
                    ))
                    .await
                    .unwrap();
                assert!(exists.is_some(), "missing table {table}");
            }

            for table in [
                "liveman_node_policies",
                "liveman_leader_leases",
                "liveman_record_sync_cursors",
            ] {
                let col = db
                    .query_one(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "SELECT column_name FROM information_schema.columns \
                         WHERE table_schema = 'public' AND table_name = $1 \
                           AND column_name = 'updated_at'",
                        [table.into()],
                    ))
                    .await
                    .unwrap();
                assert!(col.is_none(), "unexpected updated_at column on {table}");
            }

            let state = ClusterState::new(db.clone());
            let replica_b = ClusterState::new(db.clone());
            let db_now = state.db_now_millis().await.unwrap();
            assert!(db_now > 0);

            assert!(state.node_policies().await.unwrap().is_empty());
            state
                .set_node_policy("node-a", Some(0), Some(0))
                .await
                .unwrap();
            assert_eq!(
                state.node_policies().await.unwrap().get("node-a"),
                Some(&(Some(0), Some(0)))
            );
            state
                .set_node_policy("node-a", Some(8), None)
                .await
                .unwrap();
            assert_eq!(
                state.node_policies().await.unwrap().get("node-a"),
                Some(&(Some(8), None))
            );
            assert!(state.clear_node_policy("node-a").await.unwrap());
            assert!(state.node_policies().await.unwrap().is_empty());

            assert!(
                state
                    .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 10_000)
                    .await
                    .unwrap()
            );
            assert!(
                !replica_b
                    .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 10_000)
                    .await
                    .unwrap()
            );
            assert!(
                state
                    .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 10_000)
                    .await
                    .unwrap()
            );
            assert!(
                !replica_b
                    .release_leader_lease(RECORDER_LEADER_ROLE)
                    .await
                    .unwrap()
            );
            assert!(
                state
                    .release_leader_lease(RECORDER_LEADER_ROLE)
                    .await
                    .unwrap()
            );
            assert!(
                replica_b
                    .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 10_000)
                    .await
                    .unwrap()
            );
            db.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE liveman_leader_leases SET lease_until = 0 WHERE role = $1",
                [RECORDER_LEADER_ROLE.into()],
            ))
            .await
            .unwrap();
            assert!(
                state
                    .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 10_000)
                    .await
                    .unwrap()
            );
            assert!(
                !replica_b
                    .try_acquire_leader_lease(RECORDER_LEADER_ROLE, 10_000)
                    .await
                    .unwrap()
            );

            assert_eq!(state.record_sync_cursor("node-a").await.unwrap(), None);
            state.set_record_sync_cursor("node-a", 1_000).await.unwrap();
            state.set_record_sync_cursor("node-a", 500).await.unwrap();
            assert_eq!(
                replica_b.record_sync_cursor("node-a").await.unwrap(),
                Some(1_000)
            );
            replica_b
                .set_record_sync_cursor("node-a", 2_000)
                .await
                .unwrap();
            assert_eq!(
                state.record_sync_cursor("node-a").await.unwrap(),
                Some(2_000)
            );

            state
                .put_session("/session/a/1", "node-a", "cam-a")
                .await
                .unwrap();
            let stale_ts = db_now - 5_000;
            db.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE liveman_session_routes SET updated_at = $1 WHERE session_path = $2",
                [stale_ts.into(), "/session/a/1".into()],
            ))
            .await
            .unwrap();
            assert_eq!(
                state
                    .session_route("/session/a/1")
                    .await
                    .unwrap()
                    .map(|route| route.node_alias),
                Some("node-a".to_string())
            );
            let after_throttled = cluster_session_route::Entity::find_by_id("/session/a/1")
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after_throttled.updated_at, stale_ts);

            let expired_ts = db_now - 65_000;
            db.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE liveman_session_routes SET updated_at = $1 WHERE session_path = $2",
                [expired_ts.into(), "/session/a/1".into()],
            ))
            .await
            .unwrap();
            assert_eq!(
                state
                    .session_route("/session/a/1")
                    .await
                    .unwrap()
                    .map(|route| route.node_alias),
                Some("node-a".to_string())
            );
            let refreshed = cluster_session_route::Entity::find_by_id("/session/a/1")
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert!(refreshed.updated_at > expired_ts);

            assert_eq!(
                state.session_node_readonly("/session/a/1").await.unwrap(),
                Some("node-a".to_string())
            );
            let after_readonly = cluster_session_route::Entity::find_by_id("/session/a/1")
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after_readonly.updated_at, refreshed.updated_at);

            state
                .put_session_with_owner(
                    "/session/owner/1",
                    "node-a",
                    "cam-a",
                    Some(Some("owner-a")),
                )
                .await
                .unwrap();
            state
                .put_session("/session/owner/1", "node-a", "cam-a")
                .await
                .unwrap();
            assert_eq!(
                state
                    .session_route_readonly("/session/owner/1")
                    .await
                    .unwrap()
                    .and_then(|route| route.owner),
                Some("owner-a".to_string())
            );
            state
                .put_session_with_owner("/session/owner/1", "node-a", "cam-a", Some(None))
                .await
                .unwrap();
            assert_eq!(
                state
                    .session_route_readonly("/session/owner/1")
                    .await
                    .unwrap()
                    .and_then(|route| route.owner),
                None
            );
            state.remove_session("/session/owner/1").await.unwrap();

            state
                .put_session("/session/drop-stream/1", "node-a", "drop-stream")
                .await
                .unwrap();
            assert_eq!(
                state.session_nodes_for_stream("drop-stream").await.unwrap(),
                vec!["node-a"]
            );
            assert_eq!(
                state
                    .remove_sessions_for_stream_on_node("drop-stream", "node-a")
                    .await
                    .unwrap(),
                1
            );

            let first_generation = state
                .put_cascade_intent("cam-a", "anchor", "viewer-a", Some(true))
                .await
                .unwrap();
            let second_generation = state
                .put_cascade_intent("cam-a", "anchor", "viewer-a", None)
                .await
                .unwrap();
            assert_ne!(second_generation, first_generation);
            let preserved = state
                .cascade_intent("cam-a", "viewer-a")
                .await
                .unwrap()
                .unwrap();
            assert!(preserved.persistent);

            state
                .set_cascade_persistent("cam-a", "viewer-a", false, None)
                .await
                .unwrap()
                .unwrap();
            let released = state
                .cascade_intent("cam-a", "viewer-a")
                .await
                .unwrap()
                .unwrap();
            assert_ne!(released.generation, second_generation);
            assert!(!released.persistent);

            state
                .set_cascade_persistent("cam-a", "viewer-a", true, None)
                .await
                .unwrap()
                .unwrap();
            let reacquired = state
                .cascade_intent("cam-a", "viewer-a")
                .await
                .unwrap()
                .unwrap();
            assert_ne!(reacquired.generation, second_generation);
            assert!(reacquired.persistent);

            assert!(
                state
                    .set_cascade_persistent(
                        "cam-a",
                        "viewer-a",
                        false,
                        Some(first_generation.as_str()),
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
            let still_reacquired = state
                .cascade_intent("cam-a", "viewer-a")
                .await
                .unwrap()
                .unwrap();
            assert!(still_reacquired.persistent);
            assert_eq!(still_reacquired.generation, reacquired.generation);

            let final_generation = state
                .set_cascade_persistent(
                    "cam-a",
                    "viewer-a",
                    false,
                    Some(reacquired.generation.as_str()),
                )
                .await
                .unwrap()
                .unwrap();
            assert!(
                !state
                    .remove_cascade_intent_if_unmodified(
                        "cam-a",
                        "viewer-a",
                        Some(first_generation.as_str()),
                        true
                    )
                    .await
                    .unwrap()
            );
            assert!(
                state
                    .remove_cascade_intent_if_unmodified(
                        "cam-a",
                        "viewer-a",
                        Some(final_generation.as_str()),
                        true,
                    )
                    .await
                    .unwrap()
            );

            state
                .put_session("/session/absent-old/1", "node-a", "cam-a")
                .await
                .unwrap();
            let old_ts = db_now - 60_000;
            db.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE liveman_session_routes SET updated_at = $1 WHERE session_path = $2",
                [old_ts.into(), "/session/absent-old/1".into()],
            ))
            .await
            .unwrap();

            let active = HashSet::from(["/session/a/1".to_string()]);
            assert_eq!(
                state
                    .reconcile_node_sessions("node-a", &active, db_now - 10_000, 10)
                    .await
                    .unwrap(),
                1
            );
            assert!(
                state
                    .session_node_readonly("/session/absent-old/1")
                    .await
                    .unwrap()
                    .is_none()
            );

            let lock_tx = db.begin().await.unwrap();
            lock_tx
                .execute(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT pg_advisory_xact_lock($1)",
                    [CLEANUP_ADVISORY_LOCK.into()],
                ))
                .await
                .unwrap();
            let skipped = state
                .cleanup_expired_before(db_now + 60_000, 10)
                .await
                .unwrap();
            assert_eq!(skipped, None);
            lock_tx.rollback().await.unwrap();

            let cleaned = state
                .cleanup_expired_before(db_now + 60_000, 10)
                .await
                .unwrap();
            assert_eq!(cleaned, Some(1));

            assert!(
                cluster_session_route::Entity::find()
                    .all(&db)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                cluster_cascade_intent::Entity::find()
                    .all(&db)
                    .await
                    .unwrap()
                    .is_empty()
            );

            state
                .put_session("/session/to-remove/1", "node-a", "cam-a")
                .await
                .unwrap();
            state.remove_session("/session/to-remove/1").await.unwrap();
            assert!(
                state
                    .session_node_readonly("/session/to-remove/1")
                    .await
                    .unwrap()
                    .is_none()
            );

            crate::migration::Migrator::down(&db, None).await.unwrap();
            crate::migration::Migrator::up(&db, None).await.unwrap();

            let _ = db.close().await;
        });
        let result = handle.await;
        database::drop_test_postgres_database(&admin_url, &db_name)
            .await
            .unwrap();
        if let Err(err) = result {
            std::panic::resume_unwind(err.into_panic());
        }
    }
}
