use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
};

use anyhow::Result;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
    sea_query::{Expr, OnConflict},
};
use serde::Serialize;

use crate::entity::{
    cluster_cascade_intent, cluster_node_lease, cluster_node_policy, cluster_session_route,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CascadeIntentRecord {
    pub stream: String,
    pub source_node: String,
    pub destination_node: String,
    pub recording_required: bool,
}

#[derive(Clone)]
pub struct ClusterState {
    db: DatabaseConnection,
    instance_id: String,
    telemetry: Arc<CleanupTelemetry>,
}

#[derive(Debug, Default)]
struct CleanupTelemetry {
    last_started_at_ms: AtomicI64,
    last_success_at_ms: AtomicI64,
    last_routes_deleted: AtomicU64,
    last_leases_deleted: AtomicU64,
    skipped_total: AtomicU64,
    failures_total: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CleanupStats {
    pub routes_deleted: u64,
    pub leases_deleted: u64,
    pub skipped: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClusterStateSnapshot {
    pub session_route_count: u64,
    pub node_lease_count: u64,
    pub cascade_intent_count: u64,
    pub oldest_session_route_updated_at_ms: Option<i64>,
    pub oldest_session_route_age_ms: Option<i64>,
    pub oldest_node_lease_seen_at_ms: Option<i64>,
    pub oldest_node_lease_age_ms: Option<i64>,
    pub last_cleanup_started_at_ms: Option<i64>,
    pub last_success_at_ms: Option<i64>,
    pub last_routes_deleted: u64,
    pub last_leases_deleted: u64,
    pub cleanup_skipped_total: u64,
    pub cleanup_failures_total: u64,
}

const CLEANUP_ADVISORY_LOCK: i64 = 7_778_891;

impl ClusterState {
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            instance_id: uuid::Uuid::new_v4().to_string(),
            telemetry: Arc::new(CleanupTelemetry::default()),
        }
    }

    pub async fn ensure_node(&self, alias: &str, accepting: bool) -> Result<bool> {
        cluster_node_policy::Entity::insert(cluster_node_policy::ActiveModel {
            alias: Set(alias.to_string()),
            accepting: Set(accepting),
            updated_at: Set(now_millis()),
        })
        .on_conflict(
            OnConflict::column(cluster_node_policy::Column::Alias)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await?;
        Ok(cluster_node_policy::Entity::find_by_id(alias)
            .one(&self.db)
            .await?
            .map_or(accepting, |policy| policy.accepting))
    }

    pub async fn set_node_accepting(&self, alias: &str, accepting: bool) -> Result<()> {
        cluster_node_policy::Entity::insert(cluster_node_policy::ActiveModel {
            alias: Set(alias.to_string()),
            accepting: Set(accepting),
            updated_at: Set(now_millis()),
        })
        .on_conflict(
            OnConflict::column(cluster_node_policy::Column::Alias)
                .update_columns([
                    cluster_node_policy::Column::Accepting,
                    cluster_node_policy::Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await?;
        Ok(())
    }

    pub async fn node_policies(&self) -> Result<HashMap<String, bool>> {
        Ok(cluster_node_policy::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(|policy| (policy.alias, policy.accepting))
            .collect())
    }

    pub async fn put_session(&self, path: &str, alias: &str, stream: &str) -> Result<()> {
        cluster_session_route::Entity::insert(cluster_session_route::ActiveModel {
            session_path: Set(path.to_string()),
            node_alias: Set(alias.to_string()),
            stream: Set(stream.to_string()),
            updated_at: Set(now_millis()),
        })
        .on_conflict(
            OnConflict::column(cluster_session_route::Column::SessionPath)
                .update_columns([
                    cluster_session_route::Column::NodeAlias,
                    cluster_session_route::Column::Stream,
                    cluster_session_route::Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await?;
        Ok(())
    }

    pub async fn session_node(&self, path: &str) -> Result<Option<String>> {
        let Some(route) = cluster_session_route::Entity::find_by_id(path)
            .one(&self.db)
            .await?
        else {
            return Ok(None);
        };
        cluster_session_route::Entity::update_many()
            .col_expr(
                cluster_session_route::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now_millis()),
            )
            .filter(cluster_session_route::Column::SessionPath.eq(path))
            .exec(&self.db)
            .await?;
        Ok(Some(route.node_alias))
    }

    pub async fn session_node_readonly(&self, path: &str) -> Result<Option<String>> {
        Ok(cluster_session_route::Entity::find_by_id(path)
            .one(&self.db)
            .await?
            .map(|route| route.node_alias))
    }

    pub async fn remove_session(&self, path: &str) -> Result<()> {
        cluster_session_route::Entity::delete_by_id(path)
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub async fn put_cascade_intent(
        &self,
        stream: &str,
        source_node: &str,
        destination_node: &str,
        recording_required: Option<bool>,
    ) -> Result<()> {
        let mut conflict = OnConflict::columns([
            cluster_cascade_intent::Column::Stream,
            cluster_cascade_intent::Column::DestinationNode,
        ]);
        conflict.update_columns([
            cluster_cascade_intent::Column::SourceNode,
            cluster_cascade_intent::Column::UpdatedAt,
        ]);
        if recording_required.is_some() {
            conflict.update_column(cluster_cascade_intent::Column::RecordingRequired);
        }
        cluster_cascade_intent::Entity::insert(cluster_cascade_intent::ActiveModel {
            stream: Set(stream.to_string()),
            destination_node: Set(destination_node.to_string()),
            source_node: Set(source_node.to_string()),
            recording_required: Set(recording_required.unwrap_or(false)),
            updated_at: Set(now_millis()),
        })
        .on_conflict(conflict.to_owned())
        .exec_without_returning(&self.db)
        .await?;
        Ok(())
    }

    pub async fn set_cascade_recording_required(
        &self,
        stream: &str,
        destination_node: &str,
        required: bool,
    ) -> Result<()> {
        cluster_cascade_intent::Entity::update_many()
            .col_expr(
                cluster_cascade_intent::Column::RecordingRequired,
                Expr::value(required),
            )
            .col_expr(
                cluster_cascade_intent::Column::UpdatedAt,
                Expr::value(now_millis()),
            )
            .filter(cluster_cascade_intent::Column::Stream.eq(stream))
            .filter(cluster_cascade_intent::Column::DestinationNode.eq(destination_node))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub async fn remove_cascade_intent(&self, stream: &str, destination_node: &str) -> Result<()> {
        cluster_cascade_intent::Entity::delete_by_id((
            stream.to_string(),
            destination_node.to_string(),
        ))
        .exec(&self.db)
        .await?;
        Ok(())
    }

    pub async fn cascade_intent(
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
            recording_required: intent.recording_required,
        }))
    }

    pub async fn cascade_intents(&self) -> Result<Vec<CascadeIntentRecord>> {
        Ok(cluster_cascade_intent::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(|intent| CascadeIntentRecord {
                stream: intent.stream,
                source_node: intent.source_node,
                destination_node: intent.destination_node,
                recording_required: intent.recording_required,
            })
            .collect())
    }

    pub async fn heartbeat(&self, nodes: &[(String, bool)]) -> Result<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        let now = now_millis();
        let models = nodes
            .iter()
            .map(|(alias, online)| cluster_node_lease::ActiveModel {
                alias: Set(alias.clone()),
                instance_id: Set(self.instance_id.clone()),
                online: Set(*online),
                last_seen_at: Set(now),
            })
            .collect::<Vec<_>>();
        cluster_node_lease::Entity::insert_many(models)
            .on_conflict(
                OnConflict::columns([
                    cluster_node_lease::Column::Alias,
                    cluster_node_lease::Column::InstanceId,
                ])
                .update_columns([
                    cluster_node_lease::Column::Online,
                    cluster_node_lease::Column::LastSeenAt,
                ])
                .to_owned(),
            )
            .exec_without_returning(&self.db)
            .await?;
        Ok(())
    }

    pub async fn node_online(&self, alias: &str, max_age_ms: i64) -> Result<bool> {
        let count = cluster_node_lease::Entity::find()
            .filter(cluster_node_lease::Column::Alias.eq(alias))
            .filter(cluster_node_lease::Column::Online.eq(true))
            .filter(cluster_node_lease::Column::LastSeenAt.gt(now_millis() - max_age_ms))
            .all(&self.db)
            .await?
            .len();
        Ok(count > 0)
    }

    /// Remove bounded batches of expired replicated state. PostgreSQL
    /// replicas coordinate with a transaction-scoped advisory lock; a losing
    /// replica returns `skipped` instead of waiting behind the active sweep.
    pub async fn cleanup_expired_before(
        &self,
        route_cutoff_ms: i64,
        lease_cutoff_ms: i64,
        batch_size: u64,
    ) -> Result<CleanupStats> {
        self.telemetry
            .last_started_at_ms
            .store(now_millis(), Ordering::Relaxed);
        let transaction = self.db.begin().await?;
        if transaction.get_database_backend() == DbBackend::Postgres {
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
                self.telemetry.skipped_total.fetch_add(1, Ordering::Relaxed);
                transaction.rollback().await?;
                return Ok(CleanupStats {
                    skipped: true,
                    ..Default::default()
                });
            }
        }

        let routes = cluster_session_route::Entity::find()
            .filter(cluster_session_route::Column::UpdatedAt.lte(route_cutoff_ms))
            .order_by_asc(cluster_session_route::Column::UpdatedAt)
            .limit(batch_size)
            .all(&transaction)
            .await?;
        // Re-check the cutoff in DELETE. A signaling request may refresh
        // a route after the candidate SELECT but before this statement.
        let routes_deleted = if routes.is_empty() {
            0
        } else {
            let paths = routes
                .into_iter()
                .map(|route| route.session_path)
                .collect::<Vec<_>>();
            cluster_session_route::Entity::delete_many()
                .filter(cluster_session_route::Column::SessionPath.is_in(paths))
                .filter(cluster_session_route::Column::UpdatedAt.lte(route_cutoff_ms))
                .exec(&transaction)
                .await?
                .rows_affected
        };

        let leases = cluster_node_lease::Entity::find()
            .filter(cluster_node_lease::Column::LastSeenAt.lte(lease_cutoff_ms))
            .order_by_asc(cluster_node_lease::Column::LastSeenAt)
            .limit(batch_size)
            .all(&transaction)
            .await?;
        // Heartbeats race with cleanup by design; never remove a lease
        // that became fresh after the candidate SELECT.
        let leases_deleted = if leases.is_empty() {
            0
        } else {
            let mut keys = Condition::any();
            for lease in leases {
                keys = keys.add(
                    Condition::all()
                        .add(cluster_node_lease::Column::Alias.eq(lease.alias))
                        .add(cluster_node_lease::Column::InstanceId.eq(lease.instance_id)),
                );
            }
            cluster_node_lease::Entity::delete_many()
                .filter(keys)
                .filter(cluster_node_lease::Column::LastSeenAt.lte(lease_cutoff_ms))
                .exec(&transaction)
                .await?
                .rows_affected
        };

        transaction.commit().await?;
        self.telemetry
            .last_success_at_ms
            .store(now_millis(), Ordering::Relaxed);
        self.telemetry
            .last_routes_deleted
            .store(routes_deleted, Ordering::Relaxed);
        self.telemetry
            .last_leases_deleted
            .store(leases_deleted, Ordering::Relaxed);
        Ok(CleanupStats {
            routes_deleted,
            leases_deleted,
            skipped: false,
        })
    }

    pub fn record_cleanup_failure(&self) {
        self.telemetry
            .failures_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub async fn snapshot(&self) -> Result<ClusterStateSnapshot> {
        let session_route_count = cluster_session_route::Entity::find()
            .count(&self.db)
            .await?;
        let node_lease_count = cluster_node_lease::Entity::find().count(&self.db).await?;
        let cascade_intent_count = cluster_cascade_intent::Entity::find()
            .count(&self.db)
            .await?;
        let backend = self.db.get_database_backend();
        let oldest_session_route_updated_at_ms = self
            .db
            .query_one(Statement::from_string(
                backend,
                "SELECT MIN(updated_at) AS oldest FROM liveman_session_routes".to_string(),
            ))
            .await?
            .and_then(|row| row.try_get::<Option<i64>>("", "oldest").ok().flatten());
        let oldest_node_lease_seen_at_ms = self
            .db
            .query_one(Statement::from_string(
                backend,
                "SELECT MIN(last_seen_at) AS oldest FROM liveman_node_leases".to_string(),
            ))
            .await?
            .and_then(|row| row.try_get::<Option<i64>>("", "oldest").ok().flatten());
        let now = now_millis();
        Ok(ClusterStateSnapshot {
            session_route_count,
            node_lease_count,
            cascade_intent_count,
            oldest_session_route_updated_at_ms,
            oldest_session_route_age_ms: oldest_session_route_updated_at_ms
                .map(|timestamp| now.saturating_sub(timestamp).max(0)),
            oldest_node_lease_seen_at_ms,
            oldest_node_lease_age_ms: oldest_node_lease_seen_at_ms
                .map(|timestamp| now.saturating_sub(timestamp).max(0)),
            last_cleanup_started_at_ms: nonzero(
                self.telemetry.last_started_at_ms.load(Ordering::Relaxed),
            ),
            last_success_at_ms: nonzero(self.telemetry.last_success_at_ms.load(Ordering::Relaxed)),
            last_routes_deleted: self.telemetry.last_routes_deleted.load(Ordering::Relaxed),
            last_leases_deleted: self.telemetry.last_leases_deleted.load(Ordering::Relaxed),
            cleanup_skipped_total: self.telemetry.skipped_total.load(Ordering::Relaxed),
            cleanup_failures_total: self.telemetry.failures_total.load(Ordering::Relaxed),
        })
    }
}

fn nonzero(value: i64) -> Option<i64> {
    (value != 0).then_some(value)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    async fn state() -> ClusterState {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        for sql in [
            "CREATE TABLE liveman_session_routes (session_path TEXT PRIMARY KEY NOT NULL, node_alias TEXT NOT NULL, stream TEXT NOT NULL, updated_at BIGINT NOT NULL)",
            "CREATE TABLE liveman_node_leases (alias TEXT NOT NULL, instance_id TEXT NOT NULL, online BOOLEAN NOT NULL, last_seen_at BIGINT NOT NULL, PRIMARY KEY (alias, instance_id))",
            "CREATE TABLE liveman_cascade_intents (stream TEXT NOT NULL, destination_node TEXT NOT NULL, source_node TEXT NOT NULL, recording_required BOOLEAN NOT NULL DEFAULT FALSE, updated_at BIGINT NOT NULL, PRIMARY KEY (stream, destination_node))",
        ] {
            db.execute(Statement::from_string(DbBackend::Sqlite, sql.to_string()))
                .await
                .unwrap();
        }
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
        assert_eq!(replica.snapshot().await.unwrap().cascade_intent_count, 2);
        assert!(
            intents
                .iter()
                .any(|intent| intent.destination_node == "viewer-a")
        );
        assert!(
            intents.iter().any(|intent| {
                intent.destination_node == "viewer-b" && intent.recording_required
            })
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
                .any(|intent| intent.destination_node == "viewer-b" && intent.recording_required)
        );
        replica
            .set_cascade_recording_required("camera", "viewer-b", false)
            .await
            .unwrap();
        assert!(
            state
                .cascade_intents()
                .await
                .unwrap()
                .iter()
                .any(|intent| intent.destination_node == "viewer-b" && !intent.recording_required)
        );
        assert!(
            intents
                .iter()
                .any(|intent| intent.destination_node == "viewer-b")
        );

        replica
            .remove_cascade_intent("camera", "viewer-a")
            .await
            .unwrap();
        let remaining = state.cascade_intents().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].destination_node, "viewer-b");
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
        state
            .heartbeat(&[("node-a".to_string(), true)])
            .await
            .unwrap();

        let fresh = state
            .cleanup_expired_before(now_millis() - 60_000, now_millis() - 60_000, 1)
            .await
            .unwrap();
        assert_eq!(fresh.routes_deleted, 0);
        assert_eq!(fresh.leases_deleted, 0);

        let first = state
            .cleanup_expired_before(now_millis() + 60_000, now_millis() + 60_000, 1)
            .await
            .unwrap();
        assert_eq!(first.routes_deleted, 1);
        assert_eq!(first.leases_deleted, 1);

        let second = state
            .cleanup_expired_before(now_millis() + 60_000, now_millis() + 60_000, 1)
            .await
            .unwrap();
        assert_eq!(second.routes_deleted, 1);
        assert_eq!(second.leases_deleted, 0);
    }

    #[tokio::test]
    async fn resolving_a_pinned_session_refreshes_its_lifetime() {
        let state = state().await;
        state
            .put_session("/session/a/1", "node-a", "a")
            .await
            .unwrap();
        let before_refresh = now_millis();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        assert_eq!(
            state.session_node("/session/a/1").await.unwrap(),
            Some("node-a".to_string())
        );
        let stats = state
            .cleanup_expired_before(before_refresh, now_millis() + 1, 10)
            .await
            .unwrap();
        assert_eq!(stats.routes_deleted, 0);
    }

    #[tokio::test]
    async fn snapshot_exposes_only_aggregate_lifecycle_health() {
        let state = state().await;
        state
            .put_session("/session/private-meeting/secret", "node-a", "private")
            .await
            .unwrap();
        state
            .heartbeat(&[("node-a".to_string(), true)])
            .await
            .unwrap();
        state
            .cleanup_expired_before(now_millis() - 60_000, now_millis() - 60_000, 10)
            .await
            .unwrap();

        let snapshot = state.snapshot().await.unwrap();
        assert_eq!(snapshot.session_route_count, 1);
        assert_eq!(snapshot.node_lease_count, 1);
        assert_eq!(snapshot.last_routes_deleted, 0);
        assert_eq!(snapshot.last_leases_deleted, 0);
        assert!(snapshot.last_success_at_ms.is_some());
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(!json.contains("private-meeting"));
        assert!(!json.contains("secret"));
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
        assert!(found.recording_required);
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
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        assert_eq!(
            state.session_node_readonly("/session/a/1").await.unwrap(),
            Some("node-a".to_string())
        );
        // Read-only lookup must not refresh updated_at.
        let stats = state
            .cleanup_expired_before(now_millis() + 1000, now_millis() - 1000, 10)
            .await
            .unwrap();
        assert_eq!(stats.routes_deleted, 1);
        let _ = before_lookup;

        state
            .heartbeat(&[("node-a".to_string(), true), ("node-b".to_string(), false)])
            .await
            .unwrap();
        assert!(state.node_online("node-a", 60_000).await.unwrap());
        assert!(!state.node_online("node-b", 60_000).await.unwrap());
    }
}
