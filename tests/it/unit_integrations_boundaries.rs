#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "boundary unit tests assert explicitly"
)]

use swarm_runner::core::github::{
    GitHubMergeMethod, UpdateIssueInput, build_swarm_pr_body, build_swarm_pr_branch,
    validate_safe_branch_name, validate_update_issue,
};
use swarm_runner::core::integrations::{
    GitHubRepoBinding, IntegrationProvider, LinearRepoBinding, is_valid_github_owner,
    is_valid_github_repo, parse_github_remote_url, validate_github_binding,
    validate_linear_binding,
};
use swarm_runner::core::linear::{
    CreateLinearCommentInput, CreateLinearIssueInput, LinearCycle, LinearIssue, LinearLabel,
    UpdateLinearIssueInput, build_linear_brief_seed, linear_priority_label,
    validate_create_linear_comment, validate_create_linear_issue, validate_update_linear_issue,
};

const COMMON_INVALID_BRANCHES: &[&str] = &[
    "",
    "/main",
    "main/",
    ".main",
    "main.",
    "main.lock",
    "main.LOCK",
    "feat..bar",
    "feat//bar",
    "feat@{0}",
    "feat branch",
    "feat\x01branch",
    "feat~1",
    "feat^1",
    "feat:1",
    "feat?1",
    "feat*1",
    "feat[1",
    "feat\\1",
];

fn base_github_binding(base_branch: Option<String>) -> GitHubRepoBinding {
    GitHubRepoBinding {
        owner: "acme".to_owned(),
        repo: "widgets".to_owned(),
        pr_per_swarm: true,
        draft_pr_default: false,
        base_branch,
        auto_detected: false,
        ..Default::default()
    }
}

fn base_linear_binding() -> LinearRepoBinding {
    LinearRepoBinding {
        team_id: "team-1".to_owned(),
        team_key: "ENG".to_owned(),
        team_name: "Engineering".to_owned(),
        project_id: None,
        project_name: None,
        auto_sync_lifecycle: true,
        in_progress_state_id: None,
        in_review_state_id: None,
        done_state_id: None,
    }
}

fn base_linear_issue() -> LinearIssue {
    LinearIssue {
        id: "iss-1".to_owned(),
        identifier: "ENG-42".to_owned(),
        title: "Ship boundary checks".to_owned(),
        description: None,
        priority: 2,
        url: "https://linear.app/acme/issue/ENG-42".to_owned(),
        state: None,
        assignee: None,
        cycle: None,
        project: None,
        labels: Vec::new(),
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
    }
}

// ============================================================================
// T1: src/core/integrations.rs boundary tests
// ============================================================================

#[test]
fn integration_provider_parse_and_github_remote_boundaries() {
    assert_eq!(
        IntegrationProvider::parse("github"),
        Some(IntegrationProvider::GitHub)
    );
    assert_eq!(
        IntegrationProvider::parse("  GitHub "),
        Some(IntegrationProvider::GitHub)
    );
    assert_eq!(
        IntegrationProvider::parse("linear"),
        Some(IntegrationProvider::Linear)
    );
    assert_eq!(IntegrationProvider::parse("gitlab"), None);

    let (owner_39, owner_40) = ("a".repeat(39), "a".repeat(40));
    assert!(is_valid_github_owner(&owner_39));
    assert!(!is_valid_github_owner(&owner_40));
    assert_eq!(
        parse_github_remote_url(&format!("https://github.com/{owner_39}/repo.git")),
        Some((owner_39, "repo".to_owned()))
    );
    assert_eq!(
        parse_github_remote_url(&format!("https://github.com/{owner_40}/repo.git")),
        None
    );

    let (repo_100, repo_101) = ("r".repeat(100), "r".repeat(101));
    assert!(!is_valid_github_repo(""));
    assert!(is_valid_github_repo(&repo_100));
    assert!(!is_valid_github_repo(&repo_101));
    assert!(!is_valid_github_repo("."));
    assert!(!is_valid_github_repo(".."));
    assert_eq!(
        parse_github_remote_url(&format!("git@github.com:acme/{repo_100}.git")),
        Some(("acme".to_owned(), repo_100))
    );
    assert_eq!(
        parse_github_remote_url(&format!("git@github.com:acme/{repo_101}.git")),
        None
    );
    for bad in [
        "",
        "https://github.com/acme/repo name",
        "https://github.com/acme/repo\x01",
    ] {
        assert_eq!(parse_github_remote_url(bad), None);
    }
}

#[test]
fn github_binding_base_branch_rule_boundaries() {
    assert!(validate_github_binding(&base_github_binding(Some("a".repeat(255)))).is_ok());
    assert!(validate_github_binding(&base_github_binding(Some("a".repeat(256)))).is_err());

    for branch in COMMON_INVALID_BRANCHES {
        let res = validate_github_binding(&base_github_binding(Some((*branch).to_owned())));
        assert!(res.is_err(), "expected invalid branch to fail: {branch:?}");
    }
}

#[test]
fn linear_binding_identifier_and_optional_field_boundaries() {
    let mut valid_max = base_linear_binding();
    valid_max.team_id = "t".repeat(128);
    valid_max.team_key = "K".repeat(32);
    valid_max.team_name = "N".repeat(128);
    valid_max.project_id = Some("p".repeat(128));
    valid_max.project_name = Some("P".repeat(128));
    valid_max.in_progress_state_id = Some("s".repeat(128));
    valid_max.in_review_state_id = Some("r".repeat(128));
    valid_max.done_state_id = Some("d".repeat(128));
    assert!(validate_linear_binding(&valid_max).is_ok());

    for mutate in [
        (|b: &mut LinearRepoBinding| b.team_id = "t".repeat(129)) as fn(&mut LinearRepoBinding),
        |b| b.team_id = "team id".to_owned(),
        |b| b.team_id = "team\x01id".to_owned(),
        |b| b.team_key = "K".repeat(33),
        |b| b.team_key = "EN G".to_owned(),
        |b| b.team_key = "EN\x02G".to_owned(),
        |b| b.team_name = "   ".to_owned(),
        |b| b.team_name = "N".repeat(129),
        |b| b.team_name = "Eng\x01Team".to_owned(),
        |b| b.project_id = Some("   ".to_owned()),
        |b| b.project_id = Some("p".repeat(129)),
        |b| b.project_id = Some("proj\x01".to_owned()),
        |b| b.project_name = Some("   ".to_owned()),
        |b| b.in_progress_state_id = Some("s".repeat(129)),
        |b| b.in_review_state_id = Some("rev\x01".to_owned()),
        |b| b.done_state_id = Some(String::new()),
    ] {
        let mut binding = base_linear_binding();
        mutate(&mut binding);
        assert!(validate_linear_binding(&binding).is_err());
    }
}

// ============================================================================
// T2: src/core/github.rs boundary tests
// ============================================================================

#[test]
fn github_merge_method_and_pr_branch_boundaries() {
    assert_eq!(GitHubMergeMethod::Merge.as_str(), "merge");
    assert_eq!(GitHubMergeMethod::Squash.as_str(), "squash");
    assert_eq!(GitHubMergeMethod::Rebase.as_str(), "rebase");

    assert_eq!(
        build_swarm_pr_branch("run1", "  ---Fix   Bug_123---  "),
        "swarm/run1-fix-bug-123"
    );
    assert_eq!(build_swarm_pr_branch("!!!", "!!!"), "swarm/run-ca866be2");

    let exact_48 = "a".repeat(48);
    assert_eq!(
        build_swarm_pr_branch(&exact_48, ""),
        format!("swarm/{exact_48}")
    );

    let short_sanitized_long_raw = format!("{}{}", "a".repeat(40), "!".repeat(10));
    assert_eq!(
        build_swarm_pr_branch(&short_sanitized_long_raw, ""),
        format!("swarm/{}", "a".repeat(40))
    );

    let sep_at_47 = format!("{}-z", "a".repeat(47));
    assert_eq!(
        build_swarm_pr_branch(&sep_at_47, ""),
        format!("swarm/{}", "a".repeat(47))
    );

    let long_a = format!("{}a", "x".repeat(48));
    let long_b = format!("{}b", "x".repeat(48));
    let branch_a = build_swarm_pr_branch(&long_a, "");
    let branch_b = build_swarm_pr_branch(&long_b, "");
    assert_eq!(branch_a, format!("swarm/{}-7ed1bb4c", "x".repeat(39)));
    assert_eq!(branch_b, format!("swarm/{}-7ed1c065", "x".repeat(39)));
    assert_ne!(branch_a, branch_b);

    let capped = build_swarm_pr_branch("r1", &"z".repeat(120));
    assert_eq!(capped.len(), 100);
    assert_eq!(capped, format!("swarm/r1-{}", "z".repeat(91)));
}

#[test]
fn github_pr_body_and_update_issue_boundaries() {
    let body_zero_only = build_swarm_pr_body("T", "run-1", "Summary", &[0]);
    assert!(!body_zero_only.contains("Linked Issues"));
    assert!(!body_zero_only.contains("Closes #0"));

    let body_dedup = build_swarm_pr_body("T", "run-1", "Summary", &[0, 1, 1, 7]);
    assert!(!body_dedup.contains("Closes #0"));
    assert_eq!(body_dedup.matches("Closes #1").count(), 1);
    assert_eq!(body_dedup.matches("Closes #7").count(), 1);

    let base = UpdateIssueInput {
        number: 5,
        ..UpdateIssueInput::default()
    };
    assert!(validate_update_issue(&base).is_err());

    for set_field in [
        (|u: &mut UpdateIssueInput| u.title = Some("New title".to_owned()))
            as fn(&mut UpdateIssueInput),
        |u| u.body = Some("New body".to_owned()),
        |u| u.state = Some("closed".to_owned()),
        |u| u.labels = Some(vec!["bug".to_owned()]),
    ] {
        let mut update = base.clone();
        set_field(&mut update);
        assert!(validate_update_issue(&update).is_ok());
    }
}

#[test]
fn github_safe_branch_name_rule_boundaries() {
    assert!(validate_safe_branch_name(&"a".repeat(200)).is_ok());
    assert!(validate_safe_branch_name(&"a".repeat(201)).is_err());

    for branch in COMMON_INVALID_BRANCHES.iter().chain(&["   ", "-feat"]) {
        assert!(
            validate_safe_branch_name(branch).is_err(),
            "expected invalid safe branch to fail: {branch:?}"
        );
    }
}

// ============================================================================
// T3: src/core/linear.rs boundary tests
// ============================================================================

#[test]
fn linear_priority_labels_and_brief_seed_branches() {
    assert_eq!(linear_priority_label(0), "No priority (P0)");
    assert_eq!(linear_priority_label(1), "Urgent (P1)");
    assert_eq!(linear_priority_label(2), "High (P2)");
    assert_eq!(linear_priority_label(3), "Medium (P3)");
    assert_eq!(linear_priority_label(4), "Low (P4)");
    assert_eq!(linear_priority_label(9), "No priority (P0)");

    let mut plain = base_linear_issue();
    plain.url = String::new();
    plain.cycle = Some(LinearCycle {
        id: "cyc-7".to_owned(),
        number: 7,
        name: Some("   ".to_owned()),
        starts_at: None,
        ends_at: None,
        is_active: true,
    });
    let (_, plain_goal, plain_decisions) = build_linear_brief_seed(&plain);
    assert!(!plain_goal.contains("- **URL:**"));
    assert!(plain_goal.contains("- **Cycle:** Cycle 7"));
    assert!(!plain_goal.contains("## Linear Description"));
    assert!(
        !plain_decisions
            .iter()
            .any(|d| d.starts_with("Linear labels:"))
    );

    let mut rich = base_linear_issue();
    rich.priority = 1;
    rich.description = Some("Fix edge case".to_owned());
    rich.cycle = Some(LinearCycle {
        id: "cyc-42".to_owned(),
        number: 42,
        name: Some("Sprint 42".to_owned()),
        starts_at: None,
        ends_at: None,
        is_active: true,
    });
    rich.labels = vec![LinearLabel {
        id: "lbl-1".to_owned(),
        name: "bug".to_owned(),
        color: "#ff0000".to_owned(),
    }];
    let (_, rich_goal, rich_decisions) = build_linear_brief_seed(&rich);
    assert!(rich_goal.contains("- **Priority:** Urgent (P1)"));
    assert!(rich_goal.contains("- **URL:** https://linear.app/acme/issue/ENG-42"));
    assert!(rich_goal.contains("- **Cycle:** Sprint 42"));
    assert!(rich_goal.contains("- **Labels:** bug"));
    assert!(rich_goal.contains("## Linear Description\nFix edge case"));
    assert!(rich_decisions.iter().any(|d| d == "Linear labels: bug"));
}

#[test]
fn linear_create_issue_and_comment_boundaries() {
    let valid_max = CreateLinearIssueInput {
        team_id: "t".repeat(128),
        title: "T".repeat(512),
        description: Some("d".repeat(65_536)),
        priority: Some(4),
        state_id: Some("s".repeat(128)),
        assignee_id: Some("u".repeat(128)),
        cycle_id: Some("c".repeat(128)),
        project_id: Some("p".repeat(128)),
        label_ids: (0..50).map(|i| format!("lbl-{i}")).collect(),
    };
    assert!(validate_create_linear_issue(&valid_max).is_ok());

    let valid_p0 = CreateLinearIssueInput {
        team_id: "team-1".to_owned(),
        title: "Valid".to_owned(),
        priority: Some(0),
        ..CreateLinearIssueInput::default()
    };
    assert!(validate_create_linear_issue(&valid_p0).is_ok());

    for mutate in [
        (|i: &mut CreateLinearIssueInput| i.team_id = "   ".to_owned())
            as fn(&mut CreateLinearIssueInput),
        |i| i.team_id = "t".repeat(129),
        |i| i.team_id = "team id".to_owned(),
        |i| i.team_id = "team\x01id".to_owned(),
        |i| i.title = "T".repeat(513),
        |i| i.description = Some("d".repeat(65_537)),
        |i| i.priority = Some(5),
        |i| i.state_id = Some(String::new()),
        |i| i.assignee_id = Some("bad id".to_owned()),
        |i| i.cycle_id = Some("cyc\x01".to_owned()),
        |i| i.project_id = Some("p".repeat(129)),
        |i| i.label_ids = (0..51).map(|n| format!("lbl-{n}")).collect(),
        |i| i.label_ids = vec!["   ".to_owned()],
    ] {
        let mut input = CreateLinearIssueInput {
            team_id: "team-1".to_owned(),
            title: "Valid".to_owned(),
            ..CreateLinearIssueInput::default()
        };
        mutate(&mut input);
        assert!(validate_create_linear_issue(&input).is_err());
    }

    let ok_comment = CreateLinearCommentInput {
        body: "c".repeat(65_536),
    };
    let bad_comment = CreateLinearCommentInput {
        body: "c".repeat(65_537),
    };
    assert!(validate_create_linear_comment(&ok_comment).is_ok());
    assert!(validate_create_linear_comment(&bad_comment).is_err());
}

#[test]
fn linear_update_issue_boundaries() {
    assert!(validate_update_linear_issue(&UpdateLinearIssueInput::default()).is_err());

    for set_valid in [
        (|u: &mut UpdateLinearIssueInput| u.title = Some("T".repeat(512)))
            as fn(&mut UpdateLinearIssueInput),
        |u| u.description = Some("short".to_owned()),
        |u| u.description = Some("d".repeat(65_536)),
        |u| u.priority = Some(0),
        |u| u.priority = Some(4),
        |u| u.state_id = Some("st-1".to_owned()),
        |u| u.assignee_id = Some("usr-1".to_owned()),
        |u| u.assignee_id = Some(String::new()),
        |u| u.cycle_id = Some("cyc-1".to_owned()),
        |u| u.project_id = Some("prj-1".to_owned()),
        |u| u.label_ids = Some(vec!["lbl-1".to_owned()]),
    ] {
        let mut update = UpdateLinearIssueInput::default();
        set_valid(&mut update);
        assert!(validate_update_linear_issue(&update).is_ok());
    }

    for set_invalid in [
        (|u: &mut UpdateLinearIssueInput| u.description = Some("d".repeat(65_537)))
            as fn(&mut UpdateLinearIssueInput),
        |u| u.priority = Some(5),
        |u| u.state_id = Some(String::new()),
        |u| u.assignee_id = Some("bad id".to_owned()),
        |u| u.label_ids = Some((0..51).map(|n| format!("lbl-{n}")).collect()),
    ] {
        let mut update = UpdateLinearIssueInput::default();
        set_invalid(&mut update);
        assert!(validate_update_linear_issue(&update).is_err());
    }
}
