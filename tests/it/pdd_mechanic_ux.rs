#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "Mechanic end-to-end and plain-English Hub UX tests assert failures explicitly"
)]

use crate::isolated;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::advisor::is_read_only_acp_tool_allowed;
use swarm_runner::core::escalation::EscalationCategory;
use swarm_runner::core::mechanic::MechanicStatus;
use swarm_runner::core::types::{RoleId, WorkflowMode};

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd@test.local"][..],
        &["config", "user.name", "PDD Test"][..],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .expect("git")
                .success()
        );
    }
    fs::write(dir.join("README.md"), "# demo\n").expect("write README");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );
}

#[derive(Debug)]
struct ScriptedMechanicExecutor {
    mode: &'static str,
    turns: AtomicUsize,
}

impl TurnExecutor for ScriptedMechanicExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let mode = self.mode;
        let turn_num = self.turns.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match mode {
                "clean_edit" => {
                    fs::write(req.cwd.join("README.md"), "# demo\nUpdated by mechanic.\n")
                        .expect("edit README");
                    Ok(TurnOutcome {
                        session_id: Some("mech-sess-1".to_owned()),
                        final_text: "Updated README copy cleanly.".to_owned(),
                        quota_exhausted: false,
                    })
                }
                "scope_overrun" => {
                    for i in 0..10 {
                        fs::write(req.cwd.join(format!("file_{i}.txt")), "too many files\n")
                            .expect("write file");
                    }
                    Ok(TurnOutcome {
                        session_id: Some("mech-sess-2".to_owned()),
                        final_text: "Edited 10 files".to_owned(),
                        quota_exhausted: false,
                    })
                }
                "check_fail_then_fix" => {
                    if turn_num == 0 {
                        fs::create_dir_all(req.cwd.join("src")).expect("mkdir src");
                        fs::write(req.cwd.join("src/lib.rs"), "fn broken() { todo!() }\n")
                            .expect("write deferral");
                    } else {
                        fs::write(req.cwd.join("src/lib.rs"), "fn fixed() -> u32 { 42 }\n")
                            .expect("fix deferral");
                    }
                    Ok(TurnOutcome {
                        session_id: Some("mech-sess-3".to_owned()),
                        final_text: "Fixed deferral and verified.".to_owned(),
                        quota_exhausted: false,
                    })
                }
                "always_fail_check" => {
                    fs::create_dir_all(req.cwd.join("src")).expect("mkdir src");
                    fs::write(req.cwd.join("src/bad.rs"), "fn oops() { todo!() }\n")
                        .expect("write deferral");
                    Ok(TurnOutcome {
                        session_id: Some("mech-sess-4".to_owned()),
                        final_text: "Left todo!".to_owned(),
                        quota_exhausted: false,
                    })
                }
                _ => Ok(TurnOutcome {
                    session_id: Some("mech-noop".to_owned()),
                    final_text: "No edits needed.".to_owned(),
                    quota_exhausted: false,
                }),
            }
        })
    }
}

#[tokio::test]
async fn mechanic_isolates_verifies_merges_and_reverts_cleanly() {
    if !isolated::rerun("pdd_mechanic_ux::mechanic_isolates_verifies_merges_and_reverts_cleanly") {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("demo-repo");
    init_git_repo(&repo_dir);

    let hub = Arc::new(
        SwarmHub::open(
            tmp.path().join("hub"),
            Arc::new(ScriptedMechanicExecutor {
                mode: "clean_edit",
                turns: AtomicUsize::new(0),
            }),
        )
        .expect("open hub"),
    );
    let reg = hub.register_repo(&repo_dir).expect("register");
    let run = hub
        .dispatch_mechanic(
            &reg.id,
            "Update README intro",
            "Add a second line to README.md",
            &["README.md".to_owned()],
            false,
        )
        .await
        .expect("dispatch mechanic");
    assert_eq!(run.status, MechanicStatus::Merged);
    assert!(run.check_passed);
    assert!(run.merged_sha.is_some());
    assert_eq!(run.files_changed, vec!["README.md".to_owned()]);
    assert!(
        fs::read_to_string(repo_dir.join("README.md"))
            .expect("read README")
            .contains("Updated by mechanic.")
    );

    let snap = hub.repo_snapshot(&reg.id).expect("snapshot");
    assert_eq!(snap.mechanic_runs.len(), 1);
    assert!(
        snap.messages
            .iter()
            .any(|m| m.card_type.as_deref() == Some("mechanic"))
    );

    let reverted = hub.revert_mechanic(&reg.id, &run.id).expect("revert");
    assert_eq!(reverted.status, MechanicStatus::Reverted);
    assert!(reverted.revert_sha.is_some());
    assert_eq!(
        fs::read_to_string(repo_dir.join("README.md")).expect("read reverted"),
        "# demo\n"
    );

    // Scope overrun (>8 files) leaves main repo untouched.
    let hub_scope = Arc::new(
        SwarmHub::open(
            tmp.path().join("hub-scope"),
            Arc::new(ScriptedMechanicExecutor {
                mode: "scope_overrun",
                turns: AtomicUsize::new(0),
            }),
        )
        .expect("hub"),
    );
    let reg_scope = hub_scope.register_repo(&repo_dir).expect("reg");
    let scope_run = hub_scope
        .dispatch_mechanic(&reg_scope.id, "Too wide", "Edit 10 files", &[], false)
        .await
        .expect("run");
    assert_eq!(scope_run.status, MechanicStatus::ScopeExceeded);
    assert!(!repo_dir.join("file_0.txt").exists());

    // Check failure with 1 auto-retry fixes deferral and merges cleanly.
    let hub_retry = Arc::new(
        SwarmHub::open(
            tmp.path().join("hub-retry"),
            Arc::new(ScriptedMechanicExecutor {
                mode: "check_fail_then_fix",
                turns: AtomicUsize::new(0),
            }),
        )
        .expect("hub"),
    );
    let reg_retry = hub_retry.register_repo(&repo_dir).expect("reg");
    let retry_run = hub_retry
        .dispatch_mechanic(&reg_retry.id, "Add helper", "Add clean helper", &[], false)
        .await
        .expect("retry run");
    assert_eq!(retry_run.status, MechanicStatus::Merged);
    assert!(
        fs::read_to_string(repo_dir.join("src/lib.rs"))
            .expect("read lib.rs")
            .contains("42")
    );

    // Persistent check failure leaves main repo completely untouched.
    let hub_fail = Arc::new(
        SwarmHub::open(
            tmp.path().join("hub-fail"),
            Arc::new(ScriptedMechanicExecutor {
                mode: "always_fail_check",
                turns: AtomicUsize::new(0),
            }),
        )
        .expect("hub"),
    );
    let reg_fail = hub_fail.register_repo(&repo_dir).expect("reg");
    let fail_run = hub_fail
        .dispatch_mechanic(
            &reg_fail.id,
            "Broken helper",
            "Add broken helper",
            &[],
            false,
        )
        .await
        .expect("fail run");
    assert_eq!(fail_run.status, MechanicStatus::CheckFailed);
    assert!(!repo_dir.join("src/bad.rs").exists());
}

#[test]
fn advisor_tools_embedded_packs_and_plain_english_ui_contracts_hold() {
    assert!(is_read_only_acp_tool_allowed(
        Some("other"),
        Some("dispatch_mechanic")
    ));
    assert!(is_read_only_acp_tool_allowed(
        Some("other"),
        Some("revert_mechanic")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("write_file")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("execute"),
        Some("git commit -m hi")
    ));

    let defs = advisor_tool_definitions();
    let arr = defs.as_array().expect("tools array");
    assert!(arr.iter().any(|t| t["name"] == "dispatch_mechanic"));
    assert!(arr.iter().any(|t| t["name"] == "revert_mechanic"));
    let propose = arr
        .iter()
        .find(|t| t["name"] == "propose_swarm_brief")
        .expect("propose_swarm_brief");
    assert!(propose["inputSchema"]["properties"]["workflow_mode"].is_object());

    assert_eq!(
        serde_json::to_string(&EscalationCategory::VisualCheckpoint).expect("ser"),
        "\"visual_checkpoint\""
    );

    assert!(PacksLoader::verify_embedded_packs_available());
    let loader = PacksLoader::new(PathBuf::from("nonexistent-packs-dir"));
    assert!(
        loader
            .load_role_persona(Path::new("."), RoleId::Qa)
            .contains("QA Engineer")
    );
    assert!(
        loader
            .load_role_persona(Path::new("."), RoleId::Mechanic)
            .contains("Mechanic")
    );

    for mode in [
        WorkflowMode::Standard,
        WorkflowMode::DesignIteration,
        WorkflowMode::QuickFix,
    ] {
        assert_eq!(WorkflowMode::parse(mode.as_str()), Some(mode));
    }
}
