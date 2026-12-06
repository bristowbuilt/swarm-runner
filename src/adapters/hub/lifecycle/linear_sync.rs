//! Bidirectional, strictly non-fatal Swarm -> Linear lifecycle synchronization.
//!
//! Transitions linked Linear issues and posts status comments when single-brief
//! or Batch campaigns launch, complete, or stop. Respects `auto_sync_lifecycle`
//! and never blocks or fails a swarm run on network, timeout, HTTP, or GraphQL errors.

use std::collections::HashSet;

use chrono::Utc;
use tokio::time::timeout;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::linear::{LINEAR_SYNC_TIMEOUT, LinearClient};
use crate::core::integrations::{ExternalIssueLink, IntegrationProvider};
use crate::core::linear::{
    CreateLinearCommentInput, SwarmLifecycleEvent, UpdateLinearIssueInput,
    format_linear_sync_comment, resolve_lifecycle_target_state,
};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Synchronizes all Linear issues linked to `run_id` (and/or `brief_ids`) for a
    /// swarm lifecycle transition. Strictly non-fatal with bounded timeouts.
    pub async fn sync_linear_lifecycle_for_run(
        &self,
        repo_id: &str,
        run_id: &str,
        run_title: &str,
        brief_ids: &[String],
        event: SwarmLifecycleEvent,
        summary: &str,
    ) {
        let Ok((_repo, store)) = self.open_store(repo_id) else {
            return;
        };

        for brief_id in brief_ids {
            super::github_pr::attach_run_to_brief_issue_link(&store, brief_id, run_id);
        }

        let Ok(cfg) = store.get_repo_integrations() else {
            return;
        };
        let Some(binding) = cfg.linear else {
            return;
        };
        if !binding.auto_sync_lifecycle {
            return;
        }

        let links = collect_linear_links_for_run(&store, run_id, brief_ids);
        if links.is_empty() {
            return;
        }

        let endpoints = self.integration_endpoints();
        let Ok(client) = LinearClient::from_hub(self.hub_home(), &endpoints, LINEAR_SYNC_TIMEOUT)
        else {
            return;
        };

        let target_state = if matches!(event, SwarmLifecycleEvent::Stopped) {
            None
        } else {
            match timeout(
                LINEAR_SYNC_TIMEOUT,
                client.fetch_team_metadata(&binding.team_id),
            )
            .await
            {
                Ok(Ok(meta)) => resolve_lifecycle_target_state(&meta.states, &binding, &event),
                Ok(Err(_)) | Err(_) => return,
            }
        };

        let comment_body = format_linear_sync_comment(run_id, run_title, &event, summary);
        let comment_input = CreateLinearCommentInput { body: comment_body };

        for mut link in links {
            if let Some(ref state_id) = target_state {
                let patch = UpdateLinearIssueInput {
                    state_id: Some(state_id.clone()),
                    ..Default::default()
                };
                let _ = timeout(
                    LINEAR_SYNC_TIMEOUT,
                    client.update_issue(&link.external_id, &patch),
                )
                .await;
            }
            let _ = timeout(
                LINEAR_SYNC_TIMEOUT,
                client.create_comment(&link.external_id, &comment_input),
            )
            .await;

            if let SwarmLifecycleEvent::Completed {
                pr_url: Some(ref url),
            } = event
            {
                if link.pr_url.as_deref() != Some(url.as_str()) {
                    link.pr_url = Some(url.clone());
                    link.updated_at_utc = Utc::now().to_rfc3339();
                    let _ = store.upsert_external_issue_link(&link);
                }
            }
        }
    }
}

fn collect_linear_links_for_run(
    store: &AdvisorStore,
    run_id: &str,
    brief_ids: &[String],
) -> Vec<ExternalIssueLink> {
    let brief_set: HashSet<&str> = brief_ids.iter().map(String::as_str).collect();
    let mut seen_external = HashSet::new();
    let mut out = Vec::new();
    for link in store.list_external_issue_links().unwrap_or_default() {
        if link.provider != IntegrationProvider::Linear {
            continue;
        }
        let matches_run = link.run_id.as_deref() == Some(run_id);
        let matches_brief = link
            .brief_id
            .as_deref()
            .is_some_and(|b| brief_set.contains(b));
        if (matches_run || matches_brief) && seen_external.insert(link.external_id.clone()) {
            out.push(link);
        }
    }
    out
}
