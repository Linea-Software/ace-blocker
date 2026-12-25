//! Diesel/SQLite persistence layer, pool configuration, and migrations.

pub mod db;
pub mod schema_main_db;

pub use db::*;

impl TryFrom<db::models::UserDefinedRuleModel> for ace_engine_protocol::schemas::UserDefinedRuleSchema {
    type Error = String;

    fn try_from(model: db::models::UserDefinedRuleModel) -> Result<Self, Self::Error> {
        Ok(Self {
            id: model
                .id
                .parse()
                .map_err(|error| format!("invalid user rule id: {error}"))?,
            network_block_id: model
                .network_block_id
                .parse()
                .map_err(|error| format!("invalid network block id on user rule: {error}"))?,
            rule: model.rule,
            rule_type: model
                .rule_type
                .parse()
                .map_err(|error| format!("invalid user rule type: {error}"))?,
        })
    }
}
