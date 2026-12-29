# Project agents

One local agent owns each enrolled repository. Both peers can decide their own run cards and publish their own feature PRs. The Hub keeps the existing scheduler and GitHub watcher. No peer vote or human action is required for an operational card.

## Assign a project

The private binding lives at `<hub_home>/project-agents/<repo-id>.json`. Give the folder mode 0700 and the file mode 0600 under the Hub user. Use the registered repository ID, a stable profile name, an independent random 64-character hex token and a boolean `held`. Keep credentials outside the repository. The host adapter reads the matching binding and gives only the Hub MCP subprocess `SWARM_PROJECT_TOKEN=<repo-id>.<token>`. Never combine this credential with a private or dispatcher token.

In not-Hermes set `trust[profile].projectAgent` to the Hub repo ID and match the profile's `hubEvents.repoId`. Its normal Neon and Astra sessions use the same adapter. The profile's local handoff and review turns have no project controls. The binding is rechecked on every call. While held the six read tools remain available. Setting the hold does not cancel a running job, stop an in-flight push or remove a separate operator pause. When revoking access keep the held binding and rotate its secret. Removing the binding restores the legacy repository policy, including any configured automatic publication.

## Day-to-day operation

- `list_repos` returns only the assigned repository, the principal and the hold. The Hub scopes nested run and watcher IDs as well. Monitor run cards in `list_decisions` and recheck the current card on the run. Use `resolve_decision` with the displayed option and a short reason. The scheduler preserves the agent's identity and reason, validates each choice and records waivers as waivers. Rejecting a card cancels the run. A project agent may change the cost or turn ceiling explicitly on a budget card.
- `launch_run` and `steer_run` require a `work_kind`. Use `routine` for existing patterns, repairs, refactors and agreed designs. Declare `new_ui`, `new_architecture` or `new_ui_and_architecture` when a new decision is needed. The Hub saves the exact proposal and returns a reference before dispatch. Show the owner the proposal and reference. A verified direct `/approve <id>` records only that revision. The host wakes the project agent to reconcile and retry with `decision_id`. A changed scope needs its own decision. A previously agreed design should cite the original decision. This mechanism relies on the agent to classify the work accurately.
- `open_pr` publishes a named feature branch at an exact commit to the registered base. It accepts drafts, needs no completed run and starts a watcher. `land_pr` publishes a completed run using its original delivery checks. Enrolled projects skip automatic publication on completion. Neither operation merges or marks the issue complete. On `watch_error` use the returned URL and start the missing watch. Publishing a PR does not certify the code or waive the evidence needed for delivery.
- The watcher handles CI fixes and conflicts in an isolated checkout. Inspect the current head, correct a failed repair before restarting, and report green to the human. The service offers no merge tool, repository administration or direct application of a run to the base. As with other local integrations, the same user's unrestricted shell can access local credentials.
- Protected design admission, required proof inputs, locked tests, review independence, release and cutover remain separate. A normal project credential cannot mint an independent proof or impersonate a private respondent.

## Verification

Run `cargo nextest run -p swarm-app project_agents`, `cargo nextest run -p swarm-core assigned_peer` and `python3 -B evals/coordination/check_project_authority.py`. The Rust fixtures exercise the scheduler, loopback transport, temporary Git remotes and fake GitHub state. The bounded model tests the authority rules and reachable outcomes under explicit inputs. It does not model interpretation of prose, the OS or real GitHub availability.
