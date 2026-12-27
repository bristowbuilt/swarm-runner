//! Pure domain model, workflow state machine, verification gates, and blind
//! council logic for `swarm-runner` v2.
//!
//! This crate intentionally contains zero I/O, networking, process spawning,
//! or async runtime dependencies.

pub mod approved_design;
pub mod baseline;
pub mod config;
mod config_env;
mod config_run_models;
mod config_validate;
pub mod controls;
pub mod council;
mod council_coverage;
mod council_repair;
pub mod delivery;
pub mod error;
pub mod gates;
pub mod hollow;
pub mod ids;
pub mod paths;
pub mod ports;
pub mod rigour_contract;
pub mod scenario_trace;
pub mod scheduler;
mod scheduler_baseline;
mod scheduler_budget;
mod scheduler_card_prune;
mod scheduler_control_rules;
mod scheduler_controls;
mod scheduler_council;
mod scheduler_council_cards;
mod scheduler_council_rerun;
mod scheduler_fence;
mod scheduler_final;
mod scheduler_final_override;
mod scheduler_followups;
mod scheduler_merge;
mod scheduler_messages;
mod scheduler_pause;
mod scheduler_pause_classify;
mod scheduler_plan_review;
mod scheduler_rerun;
mod scheduler_rerun_guard;
mod scheduler_snapshot_ops;
mod scheduler_ticket_ops;
mod scheduler_tickets;
mod scheduler_types;
pub mod spec;
pub mod spec_brief;
mod spec_exceptions;
pub mod ticket;
pub mod types;
