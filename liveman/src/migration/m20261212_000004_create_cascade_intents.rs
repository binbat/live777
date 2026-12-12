use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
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
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(CascadeIntents::Table).to_owned())
            .await
    }
}

#[derive(Iden)]
enum CascadeIntents {
    #[iden = "liveman_cascade_intents"]
    Table,
    Stream,
    DestinationNode,
    SourceNode,
    UpdatedAt,
}
