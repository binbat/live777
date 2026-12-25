use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "liveman_session_routes")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub session_path: String,
    pub node_alias: String,
    pub stream: String,
    pub owner: Option<String>,
    pub updated_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
