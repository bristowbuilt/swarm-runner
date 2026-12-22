//! Real temp-repo, temp-script integration tests for `swarm-checks`.

#[cfg(unix)]
mod baseline_go_jig;
#[cfg(unix)]
mod baseline_jigs;
mod cache;
mod common;
mod config;
mod counts;
#[cfg(unix)]
mod golden;
mod jigs;
mod plugins;
mod spec;
mod spec_style;
