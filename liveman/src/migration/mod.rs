pub use sea_orm_migration::prelude::*;

mod m20250810_000001_create_recordings_index_table;
mod m20261212_000002_create_cluster_state_tables;
mod m20261212_000003_cluster_state_lifecycle;
mod m20261212_000004_create_cascade_intents;
mod m20261213_000005_cascade_recording_lease;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20250810_000001_create_recordings_index_table::Migration),
            Box::new(m20261212_000002_create_cluster_state_tables::Migration),
            Box::new(m20261212_000003_cluster_state_lifecycle::Migration),
            Box::new(m20261212_000004_create_cascade_intents::Migration),
            Box::new(m20261213_000005_cascade_recording_lease::Migration),
        ]
    }
}
