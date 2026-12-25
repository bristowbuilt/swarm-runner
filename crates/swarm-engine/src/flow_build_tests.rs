use std::path::Path;
use std::process::{Command, Stdio};

use swarm_core::ids::CommitSha;

use super::{diff_base, non_empty_summary};

type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) -> R<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn commit(dir: &Path, file: &str, msg: &str) -> R<CommitSha> {
    std::fs::write(dir.join(file), msg)?;
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-q", "-m", msg])?;
    Ok(CommitSha::parse(&git(dir, &["rev-parse", "HEAD"])?)?)
}

/// The ticket merged run-root once (conflict retarget), then a sibling landed: the
/// ticket's own changes start at the run-root it merged, not at its original base.
#[tokio::test]
async fn diff_base_after_a_sibling_merge_is_the_merge_base() -> R {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path();
    git(repo, &["init", "-q", "-b", "run"])?;
    let base = commit(repo, "base.txt", "base")?;
    let first_sibling = commit(repo, "a.txt", "sibling a")?;
    git(repo, &["checkout", "-q", "-b", "ticket", base.as_str()])?;
    commit(repo, "t.txt", "ticket work")?;
    git(repo, &["merge", "-q", "--no-edit", "run"])?;
    let head = commit(repo, "t.txt", "ticket fix")?;
    git(repo, &["checkout", "-q", "run"])?;
    let run_head = commit(repo, "b.txt", "sibling b")?;
    let from = diff_base(repo, &head, Some(&run_head), base.clone()).await?;
    assert_eq!(from, first_sibling);
    let changed = git(repo, &["diff", "--name-only", from.as_str(), head.as_str()])?;
    assert_eq!(changed, "t.txt", "sibling files are not the ticket's");
    assert_eq!(diff_base(repo, &head, None, base.clone()).await?, base);
    Ok(())
}

#[test]
fn non_empty_summary_trims_and_maps_blank_to_none() {
    assert_eq!(
        non_empty_summary("  Added POST /x with X-Command-Id  "),
        Some("Added POST /x with X-Command-Id".to_owned())
    );
    assert_eq!(non_empty_summary(""), None);
    assert_eq!(non_empty_summary("   \t\n  "), None);
}

#[test]
fn builder_avoids_actual_spec_family_after_failover() -> R {
    use crate::model_router::{RouteRequest, route};
    use swarm_core::{
        config::EffectiveConfig,
        ports::DriverKind,
        types::{ModelFamily, RoleId},
    };
    let cfg = EffectiveConfig::default();
    let drivers = [DriverKind::Acp, DriverKind::ClaudeCli];
    let mut build = RouteRequest::author(RoleId::Builder, None);
    let intended = route(&cfg, &drivers, &build)?;
    let mut spec = RouteRequest::author(RoleId::SpecAuthor, None);
    spec.avoid_family = Some(&intended.family);
    let first = route(&cfg, &drivers, &spec)?;
    assert_eq!(first.family, ModelFamily::Claude);
    spec.exclude = std::slice::from_ref(&first);
    let actual = route(&cfg, &drivers, &spec)?;
    assert!(actual.same_model(&intended));
    build.avoid_family = Some(&actual.family);
    assert_eq!(route(&cfg, &drivers, &build)?.family, ModelFamily::Claude);
    build.override_choice = Some(&actual);
    assert_eq!(route(&cfg, &drivers, &build)?, actual);
    assert_eq!(route(&cfg, &drivers[..1], &build)?, actual);
    Ok(())
}

#[test]
fn builder_shows_formal_hint_only_with_locked_tests() -> R {
    use crate::prompt_slicing::JigPromptHint;
    use crate::prompts::{PromptInput, compose_prompt};
    use swarm_core::{ids::TicketId, scheduler::SchedulerAction, types::RoleId};

    let ticket_id = TicketId::parse("api")?;
    let mut turn = super::TurnSpec::new(
        super::builder_name(&ticket_id)?,
        RoleId::Builder,
        "workspace".into(),
        SchedulerAction::DispatchBuilder { ticket_id },
    );
    let hints = [JigPromptHint {
        source: swarm_checks::JigSource::BuiltIn,
        body: "#### Build only\nbuild advice\n#### Formal tests only\nformal advice".into(),
    }];
    let paths = ["tests/api.rs".to_owned()];
    for locked in [Some(paths.as_slice()), None] {
        let mut brief = String::new();
        super::apply_locked_tests(&mut turn, &mut brief, locked);
        let prompt = compose_prompt(&PromptInput {
            role: turn.role,
            lens: turn.lens,
            coordinator_stage: turn.coordinator_stage,
            builder_preamble_only: turn.builder_preamble_only,
            has_locked_spec: turn.has_locked_spec,
            rules: &[],
            jig_hints: &hints,
            brief: &brief,
            contract: &turn.contract,
        })?;
        assert!(prompt.contains("build advice"));
        assert_eq!(prompt.contains("formal advice"), locked.is_some());
        assert_eq!(prompt.contains("tests/api.rs"), locked.is_some());
    }
    Ok(())
}
