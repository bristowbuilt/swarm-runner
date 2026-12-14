//! PDD Layer 1 executable proof suite for Ticket T2 (`campaign-t2-blueprint-workshop-t2-challen`):
//! Hub Blueprint Orchestrator, Independent Adversarial Challenger, Advisor & Challenger MCP,
//! Fail-Closed Atomic Materializer, Board/Snapshot/Levers Wiring, and Autonomous `hub-mcp`.
//!
//! - INV-T2.1 (`pdd_t2_blueprints_challenge.rs`): Concurrency barrier test (`tokio::sync::Barrier`
//!   and `tokio::spawn`) for simultaneous `POST .../challenge` (`202` vs `409 Conflict` /
//!   `BlueprintBusy`), token & slot cleanup (`401` on stale token), and compound-fault recovery.
//! - INV-T2.2 (`pdd_t2_blueprints_isolation.rs`): Challenger isolation (`RoleId::Reviewer` model,
//!   `resume_session_id: None`, `read_only: true`, zero Advisor leakage), fail-closed
//!   `/challenger-mcp`, Advisor MCP Blueprint tools, and `address-findings` read-only dispatch.
//! - INV-T2.3 (`pdd_t2_blueprints_materialize.rs`): Fail-closed materialization (`pr_per_swarm`,
//!   dirty tree, clean local apply/commit, brownfield `.swarm.toml` preservation, cold SQLite reopen,
//!   board/snapshot/attention + greenfield/spec repo levers).
//! - INV-T2.4 (`pdd_t2_blueprints_hub_mcp.rs`): `hub-mcp` stdio JSON-RPC round-trip (`tools/list`
//!   9 strictly flat tools, `hub_repos(create)` + `hub_blueprints` end-to-end proxy).

#[path = "pdd_t2_blueprints_challenge.rs"]
mod challenge;
#[path = "pdd_t2_blueprints_fixtures.rs"]
mod fixtures;
#[path = "pdd_t2_blueprints_hub_mcp.rs"]
mod hub_mcp;
#[path = "pdd_t2_blueprints_isolation.rs"]
mod isolation;
#[path = "pdd_t2_blueprints_materialize.rs"]
mod materialize;
