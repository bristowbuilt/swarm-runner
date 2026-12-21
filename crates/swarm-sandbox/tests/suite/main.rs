//! Single integration-test target for `swarm-sandbox`; modules live alongside this file.
//! Seatbelt/bwrap rendering is Unix-only: their policies need Unix absolute paths.

#[cfg(unix)]
mod bwrap_args;
mod env_sanitization;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod live_sandbox;
mod process;
mod sccache_guard;
#[cfg(unix)]
mod seatbelt_profile;
mod support;
mod win_shim;
