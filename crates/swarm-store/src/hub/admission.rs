use super::{HubRunEntry, HubStore, StoreError};
use crate::execution::{Binding, ExecutionState};

impl HubStore {
    /// Only the transaction inserting the immutable approval owns dispatch.
    /// Existing keys ignore the caller's fresh candidate id.
    pub async fn claim_admission(&self, candidate: Binding) -> Result<(Binding, bool), StoreError> {
        self.execution_write(move |writer| {
            if let Some(record) = writer.reader().by_key(&candidate.claim_key)? {
                let stored = record.binding;
                if stored.identity != candidate.identity || stored.policy != candidate.policy {
                    return Err(StoreError::ConstraintViolation(
                        "admission payload changed".into(),
                    ));
                }
                return Ok((stored, false));
            }
            writer.claim(&candidate, &ExecutionState::default())?;
            Ok((candidate, true))
        })
        .await
    }

    /// A claim survives a missing run row. Never infer acceptance from a workspace.
    pub async fn admission_run(
        &self,
        binding: &Binding,
    ) -> Result<Option<HubRunEntry>, StoreError> {
        let expected = binding.clone();
        self.execution_read(move |reader| reader.checked(&expected))
            .await?;
        self.get_run(&binding.run_id).await
    }
}
