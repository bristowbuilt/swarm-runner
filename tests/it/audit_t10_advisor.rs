//! Ticket 10: the Mechanic is reachable with a dirty tree, an empty Advisor turn is retried
//! once, and the Advisor can raise its own Decision Card.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test assertions fail loudly"
)]

use crate::isolated;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::git;
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::core::advisor::is_read_only_acp_tool_allowed;
use swarm_runner::core::escalation::{EscalationCategory, EscalationOption, EscalationStatus};
use swarm_runner::core::mechanic::MechanicStatus;
use swarm_runner::core::types::ProofTier;

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=T", "-c", "user.email=t@t.local"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git_ok(dir, &["init", "-q"]);
    fs::write(dir.join(".gitignore"), ".swarm/\n").unwrap();
    fs::write(dir.join("README.md"), "# demo\n").unwrap();
    fs::write(dir.join("other.txt"), "other\n").unwrap();
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-q", "-m", "initial"]);
}

/// Mechanic turns edit README.md; when `move_head_in` is set, the turn also commits an unrelated
/// change in that (main) checkout, so HEAD moves while the Mechanic runs. Any other member
/// (a swarm coordinator) never finishes its turn, keeping the swarm active.
#[derive(Debug, Default)]
struct MechanicExec {
    move_head_in: Option<PathBuf>,
    mechanic_turns: Mutex<usize>,
}

impl TurnExecutor for MechanicExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            if req.member.as_str() != "mechanic" {
                std::future::pending::<()>().await;
            }
            *self.mechanic_turns.lock().unwrap() += 1;
            fs::write(req.cwd.join("README.md"), "# demo\nby mechanic\n").unwrap();
            if let Some(main) = &self.move_head_in {
                fs::write(main.join("later.txt"), "moved head\n").unwrap();
                git_ok(main, &["add", "later.txt"]);
                git_ok(main, &["commit", "-q", "-m", "someone else"]);
            }
            Ok(TurnOutcome {
                session_id: None,
                final_text: "Edited README.".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn hub_with(tmp: &TempDir, exec: MechanicExec) -> (Arc<SwarmHub<MechanicExec>>, Arc<MechanicExec>) {
    let exec = Arc::new(exec);
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub")),
            Arc::clone(&exec),
        )
        .unwrap(),
    );
    (hub, exec)
}

async fn dispatch(
    hub: &Arc<SwarmHub<MechanicExec>>,
    repo_id: &str,
) -> swarm_runner::core::mechanic::MechanicRun {
    hub.dispatch_mechanic(
        repo_id,
        "README line",
        "Add a line to README.md",
        &["README.md".to_owned()],
        false,
    )
    .await
    .expect("dispatch")
}

#[tokio::test]
async fn mechanic_runs_with_unrelated_uncommitted_changes_and_leaves_them_alone() {
    if !isolated::rerun(
        "audit_t10_advisor::mechanic_runs_with_unrelated_uncommitted_changes_and_leaves_them_alone",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    fs::write(repo.join("other.txt"), "my unsaved edit\n").unwrap();
    fs::write(repo.join("notes.txt"), "untracked notes\n").unwrap();

    let (hub, _) = hub_with(&tmp, MechanicExec::default());
    let reg = hub.register_repo(&repo).unwrap();
    let run = dispatch(&hub, &reg.id).await;

    assert_eq!(run.status, MechanicStatus::Merged, "{:?}", run.error);
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "# demo\nby mechanic\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("other.txt")).unwrap(),
        "my unsaved edit\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "untracked notes\n"
    );
    let status = git_ok(&repo, &["status", "--porcelain"]);
    assert!(status.contains("M other.txt"), "{status}");
    assert!(status.contains("?? notes.txt"), "{status}");
}

#[tokio::test]
async fn mechanic_refuses_cleanly_when_user_has_unsaved_edits_to_the_same_file() {
    if !isolated::rerun(
        "audit_t10_advisor::mechanic_refuses_cleanly_when_user_has_unsaved_edits_to_the_same_file",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    fs::write(repo.join("README.md"), "# my own unsaved readme\n").unwrap();
    let head_before = git_ok(&repo, &["rev-parse", "HEAD"]);

    let (hub, _) = hub_with(&tmp, MechanicExec::default());
    let reg = hub.register_repo(&repo).unwrap();
    let run = dispatch(&hub, &reg.id).await;

    assert_eq!(run.status, MechanicStatus::MergeConflict);
    let err = run.error.unwrap_or_default();
    assert!(err.contains("unsaved edits to README.md"), "{err}");
    assert!(err.contains("Nothing was merged"), "{err}");
    assert!(err.contains("untouched"), "{err}");
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "# my own unsaved readme\n"
    );
    assert_eq!(git_ok(&repo, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git::operation_in_progress(&repo).unwrap(), None);
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]), "M README.md");
}

#[tokio::test]
async fn mechanic_undo_works_after_head_moved_and_merge_made_a_merge_commit() {
    if !isolated::rerun(
        "audit_t10_advisor::mechanic_undo_works_after_head_moved_and_merge_made_a_merge_commit",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (hub, _) = hub_with(
        &tmp,
        MechanicExec {
            move_head_in: Some(repo.clone()),
            ..MechanicExec::default()
        },
    );
    let reg = hub.register_repo(&repo).unwrap();
    let run = dispatch(&hub, &reg.id).await;
    assert_eq!(run.status, MechanicStatus::Merged, "{:?}", run.error);
    let merged = run.merged_sha.clone().unwrap();
    let parents = git_ok(&repo, &["rev-list", "--parents", "-n", "1", &merged]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "expected a merge commit"
    );

    let reverted = hub.revert_mechanic(&reg.id, &run.id).expect("undo");
    assert_eq!(reverted.status, MechanicStatus::Reverted);
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "# demo\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("later.txt")).unwrap(),
        "moved head\n",
        "undo must keep the other commit's work"
    );
}

#[test]
fn merge_never_aborts_a_merge_the_user_already_has_in_progress() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    git_ok(&repo, &["checkout", "-q", "-b", "theirs"]);
    fs::write(repo.join("other.txt"), "theirs\n").unwrap();
    git_ok(&repo, &["commit", "-q", "-am", "theirs"]);
    git_ok(&repo, &["checkout", "-q", "-"]);
    fs::write(repo.join("other.txt"), "ours\n").unwrap();
    git_ok(&repo, &["commit", "-q", "-am", "ours"]);
    git_ok(&repo, &["branch", "tweak"]);
    // The user's own merge stops on a conflict.
    let conflicted = Command::new("git")
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t.local",
            "merge",
            "theirs",
        ])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(!conflicted.status.success());

    assert!(git::merge_branch(&repo, "tweak", "mechanic").is_err());
    assert_eq!(
        git::operation_in_progress(&repo).unwrap(),
        Some("a merge is in progress"),
        "the user's merge must still be in progress"
    );
}

#[tokio::test]
async fn mechanic_refuses_with_guidance_while_a_swarm_runs() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (hub, exec) = hub_with(&tmp, MechanicExec::default());
    let reg = hub.register_repo(&repo).unwrap();
    let brief = hub
        .create_brief_proposal(&reg.id, "Swarm", "Do work", &[], ProofTier::None)
        .expect("brief");
    hub.launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch");
    assert!(hub.has_active_swarm(&reg.id));

    let err = hub
        .dispatch_mechanic(&reg.id, "README line", "Add a line", &[], false)
        .await
        .expect_err("refused while a swarm runs")
        .to_string();
    assert!(err.contains("A swarm is running"), "{err}");
    assert!(err.contains("Wait for the swarm to finish"), "{err}");
    assert_eq!(*exec.mechanic_turns.lock().unwrap(), 0);
    assert!(
        !repo.join(".swarm/mechanics").exists()
            || fs::read_dir(repo.join(".swarm/mechanics"))
                .unwrap()
                .next()
                .is_none()
    );
    let _ = hub.stop_active_swarm(&reg.id);
}

// ---------------------------------------------------------------------------
// Advisor turns
// ---------------------------------------------------------------------------

/// Plays back scripted final texts in order and records every user message it was sent.
#[derive(Debug, Default)]
struct ScriptExec {
    replies: Mutex<VecDeque<String>>,
    seen: Mutex<Vec<String>>,
    /// Report no session id, like a driver that exited before it had one.
    no_session: bool,
}

impl ScriptExec {
    fn new(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().map(|s| (*s).to_owned()).collect()),
            ..Self::default()
        }
    }
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl TurnExecutor for ScriptExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.seen.lock().unwrap().push(req.user_message.clone());
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "unexpected extra turn".to_owned());
        let session_id = (!self.no_session).then(|| "sess-1".to_owned());
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id,
                final_text: text,
                quota_exhausted: false,
            })
        })
    }
}

struct AdvisorSetup {
    tmp: TempDir,
    hub: Arc<SwarmHub<ScriptExec>>,
    exec: Arc<ScriptExec>,
    repo_id: String,
}

fn advisor_setup(replies: &[&str]) -> AdvisorSetup {
    advisor_setup_with(ScriptExec::new(replies))
}

fn advisor_setup_with(exec: ScriptExec) -> AdvisorSetup {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let exec = Arc::new(exec);
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub")),
            Arc::clone(&exec),
        )
        .unwrap(),
    );
    let repo_id = hub.register_repo(&repo).unwrap().id;
    AdvisorSetup {
        tmp,
        hub,
        exec,
        repo_id,
    }
}

async fn wait_idle(s: &AdvisorSetup) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while s
        .hub
        .repo_snapshot(&s.repo_id)
        .unwrap()
        .attention
        .advisor_busy
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "advisor stayed busy"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Messages after the user's own, as (role, content).
fn chat_after_user(s: &AdvisorSetup) -> Vec<(String, String)> {
    let msgs = s.hub.repo_snapshot(&s.repo_id).unwrap().messages;
    let start = msgs
        .iter()
        .rposition(|m| m.role == "user")
        .map_or(0, |i| i + 1);
    msgs[start..]
        .iter()
        .map(|m| (m.role.clone(), m.content.clone()))
        .collect()
}

#[tokio::test]
async fn empty_advisor_turn_is_retried_once_and_the_second_reply_is_shown() {
    if !isolated::rerun(
        "audit_t10_advisor::empty_advisor_turn_is_retried_once_and_the_second_reply_is_shown",
    ) {
        return;
    }
    for silent in ["", "end_turn"] {
        let s = advisor_setup(&[silent, "Here is my answer."]);
        s.hub.send_advisor_message(&s.repo_id, "hello").unwrap();
        wait_idle(&s).await;
        let seen = s.exec.seen();
        assert_eq!(seen.len(), 2, "one retry for {silent:?}");
        assert_eq!(seen[0], "hello");
        assert_ne!(seen[1], "hello", "the retry is a nudge");
        assert_eq!(
            chat_after_user(&s),
            vec![("advisor".to_owned(), "Here is my answer.".to_owned())]
        );
    }
}

#[tokio::test]
async fn empty_advisor_turn_twice_gives_one_notice() {
    if !isolated::rerun("audit_t10_advisor::empty_advisor_turn_twice_gives_one_notice") {
        return;
    }
    let s = advisor_setup(&["", "end_turn"]);
    s.hub.send_advisor_message(&s.repo_id, "hello").unwrap();
    wait_idle(&s).await;
    assert_eq!(s.exec.seen().len(), 2, "only one retry");
    let after = chat_after_user(&s);
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].0, "system");
    assert!(after[0].1.contains("no message"), "{after:?}");
}

#[tokio::test]
async fn silent_turn_with_no_session_to_resume_is_not_retried() {
    if !isolated::rerun("audit_t10_advisor::silent_turn_with_no_session_to_resume_is_not_retried") {
        return;
    }
    let s = advisor_setup_with(ScriptExec {
        no_session: true,
        ..ScriptExec::new(&["", "a nudge reached a model that never saw the request"])
    });
    s.hub.send_advisor_message(&s.repo_id, "hello").unwrap();
    wait_idle(&s).await;
    assert_eq!(s.exec.seen(), vec!["hello".to_owned()]);
    let after = chat_after_user(&s);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(after[0].1.contains("no message"), "{after:?}");
}

#[tokio::test]
async fn cancelled_advisor_turn_is_not_retried() {
    if !isolated::rerun("audit_t10_advisor::cancelled_advisor_turn_is_not_retried") {
        return;
    }
    let s = advisor_setup(&["cancelled"]);
    s.hub.send_advisor_message(&s.repo_id, "hello").unwrap();
    wait_idle(&s).await;
    assert_eq!(s.exec.seen().len(), 1);
    let after = chat_after_user(&s);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(after[0].1.contains("cancelled"), "{after:?}");
    assert!(!after[0].1.contains("swarm"), "{after:?}");
}

// ---------------------------------------------------------------------------
// raise_decision
// ---------------------------------------------------------------------------

fn options() -> Vec<EscalationOption> {
    vec![
        EscalationOption {
            label: "Keep it simple".to_owned(),
            recommended: true,
        },
        EscalationOption {
            label: "Add a setting".to_owned(),
            recommended: false,
        },
    ]
}

#[tokio::test]
async fn advisor_raised_decision_waits_for_user_and_answer_starts_an_advisor_turn() {
    if !isolated::rerun(
        "audit_t10_advisor::advisor_raised_decision_waits_for_user_and_answer_starts_an_advisor_turn",
    ) {
        return;
    }
    let s = advisor_setup(&["Got it, keeping it simple."]);
    let card = s
        .hub
        .raise_advisor_decision(&s.repo_id, "Which way?", "Two ways to do this.", &options())
        .expect("raise");
    assert_eq!(card.status, EscalationStatus::AwaitingUser);
    let snap = s.hub.repo_snapshot(&s.repo_id).unwrap();
    assert!(!snap.attention.advisor_busy, "no triage turn");
    assert!(snap.escalations.iter().any(|e| e.id == card.id));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        s.exec.seen().is_empty(),
        "raising a decision runs no Advisor turn"
    );

    // Too few options is refused and creates nothing.
    assert!(
        s.hub
            .raise_advisor_decision(&s.repo_id, "t", "s", &options()[..1])
            .is_err()
    );
    assert_eq!(
        s.hub.repo_snapshot(&s.repo_id).unwrap().escalations.len(),
        1
    );

    let resolved = s
        .hub
        .resolve_escalation_by_user(
            &s.repo_id,
            &card.id,
            None,
            Some("Add a setting"),
            None,
            false,
        )
        .expect("resolve");
    assert_eq!(resolved.status, EscalationStatus::ResolvedByUser);
    wait_idle(&s).await;
    let seen = s.exec.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("Add a setting"), "{seen:?}");
    assert!(seen[0].contains("Which way?"), "{seen:?}");
    let after = chat_after_user(&s);
    assert_eq!(
        after,
        vec![(
            "advisor".to_owned(),
            "Got it, keeping it simple.".to_owned()
        )]
    );
}

#[tokio::test]
async fn answer_that_cannot_reach_the_advisor_leaves_the_card_open() {
    if !isolated::rerun(
        "audit_t10_advisor::answer_that_cannot_reach_the_advisor_leaves_the_card_open",
    ) {
        return;
    }
    let s = advisor_setup(&["First reply.", "Thanks for deciding."]);
    let card = s
        .hub
        .raise_advisor_decision(&s.repo_id, "Which way?", "Two ways to do this.", &options())
        .expect("raise");
    let awaiting = |s: &AdvisorSetup| {
        let snap = s.hub.repo_snapshot(&s.repo_id).unwrap();
        snap.escalations
            .iter()
            .any(|e| e.id == card.id && e.status == EscalationStatus::AwaitingUser)
    };

    // "Let the swarm decide" has no swarm to go to.
    assert!(
        s.hub
            .dismiss_escalation(&s.repo_id, &card.id, None)
            .is_err()
    );
    assert!(awaiting(&s), "a refused dismiss leaves the card open");

    let answer = |s: &AdvisorSetup| {
        s.hub
            .resolve_escalation_by_user(
                &s.repo_id,
                &card.id,
                None,
                Some("Add a setting"),
                None,
                false,
            )
            .ok()
            .map(|e| e.status)
    };

    // The Advisor's turn cannot start (unreadable model settings): the answer is refused.
    let models = s.tmp.path().join("repo/.swarm/models.toml");
    std::fs::create_dir_all(models.parent().unwrap()).unwrap();
    std::fs::write(&models, "this is [not toml").unwrap();
    assert_eq!(answer(&s), None, "Advisor turn could not start");
    assert!(
        awaiting(&s),
        "the card stays open when the turn cannot start"
    );
    std::fs::remove_file(&models).unwrap();

    // The Advisor is mid-turn: the answer is refused, not recorded and dropped.
    s.hub.send_advisor_message(&s.repo_id, "hello").unwrap();
    assert_eq!(answer(&s), None, "busy Advisor");
    assert!(
        awaiting(&s),
        "the card stays open while the Advisor is busy"
    );
    wait_idle(&s).await;
    assert_eq!(s.exec.seen(), vec!["hello".to_owned()]);

    // Once the Advisor is free the same answer goes through and starts its turn.
    assert_eq!(answer(&s), Some(EscalationStatus::ResolvedByUser));
    wait_idle(&s).await;
    let seen = s.exec.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[1].contains("Add a setting"), "{seen:?}");
}

#[tokio::test]
async fn swarm_raised_decision_answer_still_runs_no_advisor_turn() {
    let s = advisor_setup(&[]);
    let (_, store) = s.hub.open_store(&s.repo_id).unwrap();
    let pending = store
        .create_escalation(
            "run-x",
            "main",
            EscalationCategory::ProductAmbiguity,
            "Coordinator asks",
            None,
        )
        .unwrap();
    s.hub
        .escalate_to_user(&s.repo_id, &pending.id, "Pick", "Summary", &options())
        .unwrap();
    s.hub
        .resolve_escalation_by_user(
            &s.repo_id,
            &pending.id,
            None,
            Some("Keep it simple"),
            None,
            false,
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.exec.seen().len(), 0);
    let last = s.hub.repo_snapshot(&s.repo_id).unwrap().messages;
    let last = last.last().unwrap();
    assert_eq!(last.role, "user");
    assert_eq!(last.card_type.as_deref(), Some("escalation_resolved"));
    assert!(last.content.contains("Keep it simple"));
}

#[test]
fn read_only_acp_guard_allows_every_advisor_tool_and_still_denies_writes() {
    let defs = advisor_tool_definitions();
    let names: Vec<&str> = defs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert!(names.contains(&"raise_decision"));
    for name in names {
        for kind in [Some("other"), None] {
            assert!(
                is_read_only_acp_tool_allowed(kind, Some(name)),
                "{name} denied with kind {kind:?}"
            );
        }
    }
    assert!(!is_read_only_acp_tool_allowed(
        Some("edit"),
        Some("Edit src/main.rs")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("write_file")
    ));

    // The ways an agent may title a call to one of the Advisor's tools. A server or tool name
    // that happens to contain "edit" or "patch" is still that tool.
    for title in [
        "raise_decision (swarm-advisor MCP Server)",
        "raise_decision: {\"title\":\"Which way?\"}",
        "mcp__swarm-advisor__raise_decision",
        "mcp_swarm-advisor_raise_decision",
        "mcp_editor_raise_decision",
        "mcp__patchwork__dispatch_mechanic",
        "mcp_dispatcher_advisor_memory {\"action\":\"write\"}",
    ] {
        assert!(
            is_read_only_acp_tool_allowed(Some("other"), Some(title)),
            "{title} denied"
        );
    }
    // Merely mentioning a tool's name does not make an edit or a command read-only.
    for (kind, title) in [
        (Some("edit"), "Edit src/raise_decision.rs"),
        (Some("delete"), "resolve_escalation.rs"),
        (Some("execute"), "git commit -m 'fix resolve_escalation'"),
        (Some("execute"), "sed -i s/a/b/ src/impact_scan.rs"),
        (Some("other"), "write_file raise_decision.rs"),
        (Some("other"), "write_file src/raise_decision_notes.md"),
        (None, "apply_patch impact_scan.rs"),
        (None, "apply_patch impact_scan"),
        (Some("other"), "write_file raise_decision"),
        (Some("other"), "write_file src/raise_decision"),
        (Some("other"), "write_file my_raise_decision"),
        (Some("other"), "delete_file advisor_memory"),
        (Some("other"), "edit_file src/raise_decision:10"),
        (Some("other"), "raise_decision.rs"),
        (Some("other"), "move_file src/a raise_decision"),
        (Some("other"), "mv_raise_decision"),
        (Some("other"), "run_impact_scan"),
        (Some("other"), "touch raise_decision"),
        (Some("other"), "save_file raise_decision"),
        (Some("other"), "run_command rm -rf . # raise_decision"),
        (Some("other"), "bash: rm raise_decision"),
        (None, "bash git reset --hard # impact_scan"),
    ] {
        assert!(
            !is_read_only_acp_tool_allowed(kind, Some(title)),
            "{title} allowed with kind {kind:?}"
        );
    }
}
