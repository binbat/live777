use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_index(
                Index::create()
                    .name("idx_liveman_session_routes_updated_at")
                    .table(SessionRoutes::Table)
                    .col(SessionRoutes::UpdatedAt)
                    .if_not_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_liveman_node_leases_last_seen_at")
                    .table(NodeLeases::Table)
                    .col(NodeLeases::LastSeenAt)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("idx_liveman_node_leases_last_seen_at")
                    .table(NodeLeases::Table)
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("idx_liveman_session_routes_updated_at")
                    .table(SessionRoutes::Table)
                    .to_owned(),
            )
            .await
    }
}

#[derive(Iden)]
enum SessionRoutes {
    #[iden = "liveman_session_routes"]
    Table,
    UpdatedAt,
}

#[derive(Iden)]
enum NodeLeases {
    #[iden = "liveman_node_leases"]
    Table,
    LastSeenAt,
}
