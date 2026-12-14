//! Per-repository SQLite persistence for Blueprints (`blueprints`, `blueprint_challenges`,
//! `blueprint_brief_links`).

use rusqlite::Connection;

use crate::adapters::hub::types::HubError;
use crate::core::blueprint::{
    BlueprintBriefLink, BlueprintRecord, BlueprintSpec, BlueprintStatus, ChallengeFinding,
    ChallengeVerdict,
};

use super::AdvisorStore;

pub(super) fn init_blueprints_schema(conn: &Connection) -> Result<(), HubError> {
    conn.execute_batch("")?;
    Ok(())
}

impl AdvisorStore {
    pub fn create_blueprint(&self, _spec: &BlueprintSpec) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::create_blueprint")
    }

    pub fn get_blueprint(&self, _blueprint_id: &str) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::get_blueprint")
    }

    pub fn list_blueprints(&self) -> Result<Vec<BlueprintRecord>, HubError> {
        todo!("AdvisorStore::list_blueprints")
    }

    pub fn update_blueprint_spec(
        &self,
        _blueprint_id: &str,
        _spec: &BlueprintSpec,
    ) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::update_blueprint_spec")
    }

    pub fn transition_blueprint_status(
        &self,
        _blueprint_id: &str,
        _from: BlueprintStatus,
        _to: BlueprintStatus,
    ) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::transition_blueprint_status")
    }

    pub fn record_blueprint_challenge(
        &self,
        _blueprint_id: &str,
        _model: &str,
        _verdict: ChallengeVerdict,
        _summary: &str,
        _findings: &[ChallengeFinding],
    ) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::record_blueprint_challenge")
    }

    pub fn record_blueprint_materialization(
        &self,
        _blueprint_id: &str,
        _links: &[BlueprintBriefLink],
        _applied_files: &[String],
    ) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::record_blueprint_materialization")
    }

    pub fn list_blueprint_brief_links(
        &self,
        _blueprint_id: Option<&str>,
    ) -> Result<Vec<BlueprintBriefLink>, HubError> {
        todo!("AdvisorStore::list_blueprint_brief_links")
    }

    pub fn dismiss_blueprint(&self, _blueprint_id: &str) -> Result<BlueprintRecord, HubError> {
        todo!("AdvisorStore::dismiss_blueprint")
    }
}
