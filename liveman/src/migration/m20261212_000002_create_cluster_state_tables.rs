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
                    .col(ColumnDef::new(NodePolicies::Accepting).boolean().not_null())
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
                    .col(
                        ColumnDef::new(SessionRoutes::UpdatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(NodeLeases::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(NodeLeases::Alias).string().not_null())
                    .col(ColumnDef::new(NodeLeases::InstanceId).string().not_null())
                    .col(ColumnDef::new(NodeLeases::Online).boolean().not_null())
                    .col(
                        ColumnDef::new(NodeLeases::LastSeenAt)
                            .big_integer()
                            .not_null(),
                    )
                    .primary_key(
                        Index::create()
                            .col(NodeLeases::Alias)
                            .col(NodeLeases::InstanceId),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(NodeLeases::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(SessionRoutes::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(NodePolicies::Table).to_owned())
            .await
    }
}

#[derive(Iden)]
enum NodePolicies {
    #[iden = "liveman_node_policies"]
    Table,
    Alias,
    Accepting,
    UpdatedAt,
}

#[derive(Iden)]
enum SessionRoutes {
    #[iden = "liveman_session_routes"]
    Table,
    SessionPath,
    NodeAlias,
    Stream,
    UpdatedAt,
}

#[derive(Iden)]
enum NodeLeases {
    #[iden = "liveman_node_leases"]
    Table,
    Alias,
    InstanceId,
    Online,
    LastSeenAt,
}
