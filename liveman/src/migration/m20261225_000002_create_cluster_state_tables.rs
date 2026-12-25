use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(NodePolicies::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(NodePolicies::Alias)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(NodePolicies::PubMax).integer().null())
                    .col(ColumnDef::new(NodePolicies::SubMax).integer().null())
                    .col(
                        ColumnDef::new(NodePolicies::UpdatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(SessionRoutes::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(SessionRoutes::SessionPath)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(SessionRoutes::NodeAlias).string().not_null())
                    .col(ColumnDef::new(SessionRoutes::Stream).string().not_null())
                    .col(ColumnDef::new(SessionRoutes::Owner).string().null())
                    .col(
                        ColumnDef::new(SessionRoutes::UpdatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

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
                    .name("idx_liveman_session_routes_node_updated")
                    .table(SessionRoutes::Table)
                    .col(SessionRoutes::NodeAlias)
                    .col(SessionRoutes::UpdatedAt)
                    .col(SessionRoutes::SessionPath)
                    .if_not_exists()
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_liveman_session_routes_stream")
                    .table(SessionRoutes::Table)
                    .col(SessionRoutes::Stream)
                    .if_not_exists()
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(CascadeIntents::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(CascadeIntents::Stream).string().not_null())
                    .col(
                        ColumnDef::new(CascadeIntents::DestinationNode)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(CascadeIntents::SourceNode)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(CascadeIntents::RecordingRequired)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(CascadeIntents::UpdatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .primary_key(
                        Index::create()
                            .col(CascadeIntents::Stream)
                            .col(CascadeIntents::DestinationNode),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(LeaderLeases::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(LeaderLeases::Role)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(LeaderLeases::HolderId).string().not_null())
                    .col(
                        ColumnDef::new(LeaderLeases::LeaseUntil)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(LeaderLeases::UpdatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(RecordSyncCursors::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(RecordSyncCursors::NodeAlias)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(RecordSyncCursors::LastTs)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(RecordSyncCursors::UpdatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(RecordSyncCursors::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(LeaderLeases::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(CascadeIntents::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(SessionRoutes::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(NodePolicies::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(Iden)]
enum NodePolicies {
    #[iden = "liveman_node_policies"]
    Table,
    Alias,
    PubMax,
    SubMax,
    UpdatedAt,
}

#[derive(Iden)]
enum SessionRoutes {
    #[iden = "liveman_session_routes"]
    Table,
    SessionPath,
    NodeAlias,
    Stream,
    Owner,
    UpdatedAt,
}

#[derive(Iden)]
enum CascadeIntents {
    #[iden = "liveman_cascade_intents"]
    Table,
    Stream,
    DestinationNode,
    SourceNode,
    RecordingRequired,
    UpdatedAt,
}

#[derive(Iden)]
enum LeaderLeases {
    #[iden = "liveman_leader_leases"]
    Table,
    Role,
    HolderId,
    LeaseUntil,
    UpdatedAt,
}

#[derive(Iden)]
enum RecordSyncCursors {
    #[iden = "liveman_record_sync_cursors"]
    Table,
    NodeAlias,
    LastTs,
    UpdatedAt,
}
