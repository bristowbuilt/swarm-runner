use std::sync::Arc;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{AddedBatchTicket, HubError};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Appends a pending brief proposal as a new ticket (`t<N+1>`) to an already-running Batch,
    /// enforcing all mid-run refusal guards with zero side effects on refusal and reusing the
    /// launch-time per-ticket broker/plan/store/board steps on success.
    pub fn add_ticket_to_running_batch(
        self: &Arc<Self>,
        _repo_id: &str,
        _run_id: &str,
        _brief_id: &str,
        _depends_on: Option<Vec<String>>,
    ) -> Result<AddedBatchTicket, HubError> {
        todo!("append validated pending brief ticket to running batch on live broker")
    }
}
