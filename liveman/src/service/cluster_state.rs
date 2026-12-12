use std::collections::HashMap;

use anyhow::Result;
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set, sea_query::OnConflict,
};

use crate::entity::{cluster_node_lease, cluster_node_policy, cluster_session_route};

#[derive(Clone)]
pub struct ClusterState {
    db: DatabaseConnection,
    instance_id: String,
}

impl ClusterState {
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            instance_id: uuid::Uuid::new_v4().to_string(),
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

    pub async fn heartbeat(&self, nodes: &[(String, bool)]) -> Result<()> {
        let now = now_millis();
        for (alias, online) in nodes {
            cluster_node_lease::Entity::insert(cluster_node_lease::ActiveModel {
                alias: Set(alias.clone()),
                instance_id: Set(self.instance_id.clone()),
                online: Set(*online),
                last_seen_at: Set(now),
            })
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
        }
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
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
