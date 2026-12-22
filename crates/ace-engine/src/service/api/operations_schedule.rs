use crate::core::{NetworkBlockId, ScheduleEntryId};

use crate::service::api::{AppState, error::ApiError, schemas::*};

pub(super) async fn get_schedule_entries(
    state: AppState,
    network_block_id: uuid::Uuid,
) -> Result<GetScheduleEntriesResponse, ApiError> {
    let manager = state.network_manager.read().await;
    let list_id = NetworkBlockId::from(network_block_id);
    let entries_core = manager.get_schedule_entries_of(&list_id)?;

    let entries = entries_core.iter().map(ScheduleEntrySchema::from).collect();

    Ok(GetScheduleEntriesResponse {
        schedule_entries: entries,
    })
}

pub(super) async fn add_schedule_entries(
    state: AppState,
    network_block_id: uuid::Uuid,
    payload: AddScheduleEntriesRequest,
) -> Result<(), ApiError> {
    let mut manager = state.policy_write().await?;
    let list_id = NetworkBlockId::from(network_block_id);

    let mut core_entries = Vec::with_capacity(payload.schedule_entries.len());
    for entry in payload.schedule_entries {
        let schedule_entry = super::schemas::schedule_entry_from_schema(
            &entry,
            ScheduleEntryId::from(uuid::Uuid::now_v7()),
            list_id.clone(),
        )
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
        core_entries.push(schedule_entry);
    }

    manager.add_schedule_entries(&list_id, core_entries)?;
    Ok(())
}

pub(super) async fn edit_schedule_entry(
    state: AppState,
    schedule_entry_id: uuid::Uuid,
    entry: BaseScheduleEntrySchema,
) -> Result<(), ApiError> {
    let mut manager = state.policy_write().await?;

    let schedule_entry = super::schemas::schedule_entry_from_schema(
        &entry,
        ScheduleEntryId::from(schedule_entry_id),
        NetworkBlockId::from(uuid::Uuid::nil()),
    )
    .map_err(|error| ApiError::BadRequest(error.to_string()))?;

    manager.edit_schedule_entry(schedule_entry)?;
    Ok(())
}

pub(super) async fn delete_schedule_entry(
    state: AppState,
    schedule_entry_id: uuid::Uuid,
) -> Result<(), ApiError> {
    let mut manager = state.policy_write().await?;
    manager.delete_schedule_entry(ScheduleEntryId::from(schedule_entry_id))?;
    Ok(())
}
