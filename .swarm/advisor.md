## Architecture
- Pure core (`src/core/**`): zero I/O or adapter/cli imports (enforced by `.swarm.toml`). Includes `advisor.rs`, `board.rs`, `mentions.rs`, `pdd.rs`, `providers.rs`, `service.rs`, `desktop.rs`, `impact.rs`, `campaign.rs`, `visual_qa.rs`, `secrets.rs`, `update.rs`, `remote_auth.rs`, `checks.rs`.
- Modular Hub runtime (`src/adapters/hub/**`, `hub_web.rs`, `hub_system.rs`, `advisor_mcp.rs`, `broker.rs`, `mcp.rs`, `web_ui.rs`): multi-repo Hub (`~/.swarm-runner/{repos.json,user.md,models.toml,secrets.json,remote.json,attachments/<repo_id>/}`), per-repo SQLite (`<repo>/.swarm/advisor.db`), live `/ws`, Setup/Auth/Remote/Board/Batch-Launch/Self-Update APIs, and `/runs/{repo_id}/{run_id}/*` proxy.
- Modular Hub UI (`ui/hub/**` assembled at build time by zero-dep `build.rs` into `$OUT_DIR/hub.html`, exposed as `hub_web::HUB_HTML`): 100% self-contained single-file HTML (`INV-A7`).
- Embedded packs (`src/adapters/packs_loader.rs`, `jigs.rs`): built-in roles (incl. `seam-reviewer`), profiles, and executable jigs (`rust`, `typescript`, `python`) via `include_str!`.
- Drivers (`src/adapters/drivers/{mod,acp,claude_cli,codex_cli,pi_rpc}.rs`): universal harnesses (`omp`, `pi`, `claude`, `codex`, `antigravity`, `opencode`, custom ACP).
- Native Desktop (`desktop/`): standalone Tauri v2 workspace (`desktop/Cargo.toml`) wrapping `HUB_HTML`, daemon-attach/embedded handoff, menu-bar tray, folder picker, OS notifications.

## Conventions
- Rust 2024 (`rust-version = "1.85"`), `unsafe_code = "forbid"`, strict clippy (`unwrap_used`, `expect_used`, `panic`, `todo`, `map_err_ignore`, `clone_on_ref_ptr`, `allow_attributes_without_reason` denied; `pedantic = warn`).
- `.swarm.toml` sets `[blast_radius]` `max_file_lines = 500` (advisory, never fails) and `max_files_per_worker = 20`. Keep every module `<= 500` lines; extract new route routers (`hub_*.rs`) and UI partials (`ui/hub/{js,css}/*`) instead of bloating existing files.
- `HUB_HTML` MUST stay 100% self-contained (`INV-A7`): zero literal `http://`, `https://`, `@import`, or `cdn.` strings anywhere in `ui/hub/**`.
- Terminology: multi-ticket parallel swarms are **Batches** (`New Batch`, `Add to Batch`, `In Batch #N`, `Launch Batch`, `Batch Tracks`).
- Escalation Hierarchy: `Workers -> Coordinator -> Advisor -> User` (structured `escalate` tool -> Advisor triage -> plain-English Decision Cards; no raw `@human` prose scraping).
- External Integrations (GitHub & Linear): authenticate via Secrets Vault (`GITHUB_TOKEN`, `LINEAR_API_KEY`) + `gh auth token` / `git remote origin` auto-detection; per-repo toggle for PR-per-swarm vs local `main` merge; bidirectional Linear lifecycle auto-sync on swarm launch/completion; zero new Cargo HTTP deps (reuse `reqwest` + `rustls-tls`).
- Verification: `cargo fmt --check`, `cargo test`, `cargo clippy --all-targets -- -D warnings`, `swarm-runner check --target .`, plus `desktop/` tests/clippy when desktop/attention code changes.

## Active Focus
- Pending Batch-ready briefs: (1) 4-Tier Escalation Hierarchy, (2) Advisor Chat GFM Markdown & Editorial Layout, (3) 3-part Linear & GitHub Full In-App Integrations (Core/Settings, GitHub, Linear).

## Pitfalls
- UI is compiled via `build.rs` + `include_str!`; use Settings -> Diagnostics & Daemon **Update & Restart** (or rebuild/reinstall) after landing UI changes.
- Integration tests live in `tests/it/<name>.rs` and must be declared in `tests/it/main.rs`, or they are not compiled. A file directly under `tests/` becomes its own slow binary.
- `tests/it/pdd_t3_modularize.rs` enforces the `.swarm.toml` layer boundaries and zero intra-layer cycles in `src/adapters/hub/**`; `max_file_lines` is advisory and never fails.
- Keep mockable base URLs on external API clients (GitHub/Linear) so all PDD tests run 100% offline against local Axum mock servers.
