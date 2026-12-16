//! Single integration-test target for `swarm-drivers`; fake agents are `/bin/sh` scripts, so
//! the subprocess suites are Unix-only.

#[cfg(unix)]
mod acp_pool;
#[cfg(unix)]
mod cli_drivers;
mod driver_args;
mod limiter;
#[cfg(unix)]
mod pi_pool;
mod recovery_providers;
mod support;
mod wire_parsers;
