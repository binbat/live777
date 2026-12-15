use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(CascadeIntents::Table)
                    .add_column(
                        ColumnDef::new(CascadeIntents::RecordingRequired)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(CascadeIntents::Table)
                    .drop_column(CascadeIntents::RecordingRequired)
                    .to_owned(),
            )
            .await
    }
}

#[derive(Iden)]
enum CascadeIntents {
    #[iden = "liveman_cascade_intents"]
    Table,
    RecordingRequired,
}
