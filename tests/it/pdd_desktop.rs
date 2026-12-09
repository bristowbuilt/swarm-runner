//! PDD Layer 1 executable proof obligations for Phase 2: Native Desktop App (Tauri v2).
//!
//! Spec ID: `phase2-desktop` (Tier: `Stateful`).
//!
//! Covers:
//! - INV-D1: Startup mode selection (`Attach` iff healthy `swarm-runner-hub` on non-zero port,
//!   else `Embed`) & loopback embedded endpoint fallback resolution.
//! - INV-D2: Multi-repo tray summary exact count conservation (`running`, `needs_you =
//!   needs_signoff + needs_human`, `interrupted`) & menu-bar / status-header formatting.
//! - INV-D3: Stateful notification transition detector (cold-start baseline seeding, post-hydration
//!   historical guard, duplicate suppression, state-exit & `run_id`-change re-arming, WS+poll
//!   convergence, and removed-repo pruning).
//! - INV-D4: Deterministic click-to-focus deep-link mapping matching exact `ui/hub.html` tabs,
//!   lossless fragment round-trip, and fail-closed fragment parsing.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "PDD proof suite uses expect/unwrap and explicit model checks for clear counterexamples"
)]

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::json;

use swarm_runner::core::desktop::{
    DEFAULT_HUB_PORT, DaemonMode, DeepLinkTarget, EXPECTED_HUB_SERVICE, EmbeddedBindOutcome,
    HealthProbeOutcome, LOOPBACK_HOST, NavigationTab, NotificationKind, NotificationTracker,
    RepoAttentionState, RepoStatusSnapshot, StartupDecision, classify_repo_state,
    deep_link_for_notification, format_deep_link_fragment, loopback_base_url,
    parse_deep_link_fragment, resolve_embedded_endpoint, select_startup_mode, summarize_tray,
};

// =========================================================================
// INV-D1: Startup Mode Selector & Loopback Embedded Endpoint Fallback
// =========================================================================

fn arb_http_status() -> impl Strategy<Value = u16> {
    prop_oneof![
        4 => Just(200u16),
        1 => Just(201u16),
        1 => Just(204u16),
        1 => Just(301u16),
        1 => Just(400u16),
        1 => Just(404u16),
        1 => Just(500u16),
        1 => Just(503u16),
        2 => any::<u16>(),
    ]
}

fn arb_port() -> impl Strategy<Value = u16> {
    prop_oneof![
        3 => Just(DEFAULT_HUB_PORT),
        1 => Just(0u16),
        1 => Just(1u16),
        1 => Just(65535u16),
        4 => 1024u16..=65000u16,
    ]
}

#[derive(Debug, Clone)]
enum ProbeBodyCase {
    ValidObj {
        status: Option<String>,
        service: Option<String>,
        extra_field: bool,
    },
    NonStringService,
    JsonArray,
    JsonNull,
    InvalidJson(String),
}

fn arb_probe_body_case() -> impl Strategy<Value = ProbeBodyCase> {
    let status_opt = prop_oneof![
        4 => Just(Some("ok".to_owned())),
        1 => Just(Some("degraded".to_owned())),
        1 => Just(Some("OK".to_owned())),
        1 => Just(Some(String::new())),
        1 => Just(None),
    ];
    let service_opt = prop_oneof![
        4 => Just(Some(EXPECTED_HUB_SERVICE.to_owned())),
        1 => Just(Some("swarm-runner".to_owned())),
        1 => Just(Some("other-service".to_owned())),
        1 => Just(Some(String::new())),
        1 => Just(None),
    ];
    prop_oneof![
        6 => (status_opt, service_opt, any::<bool>()).prop_map(|(status, service, extra_field)| {
            ProbeBodyCase::ValidObj { status, service, extra_field }
        }),
        1 => Just(ProbeBodyCase::NonStringService),
        1 => Just(ProbeBodyCase::JsonArray),
        1 => Just(ProbeBodyCase::JsonNull),
        1 => prop_oneof![
            Just(String::new()),
            Just("<html>ok</html>".to_owned()),
            Just("{broken".to_owned()),
        ].prop_map(ProbeBodyCase::InvalidJson),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_D001_0001),
        .. ProptestConfig::default()
    })]

    /// INV-D1a: `select_startup_mode` returns `Attach { base_url }` if and only if
    /// `preferred_port != 0`, HTTP status is exactly 200, and the JSON object has
    /// `status == "ok"` and `service == "swarm-runner-hub"`. Every other probe fails closed
    /// to `Embed { preferred_port }`.
    #[test]
    fn inv_d1_startup_mode_proptest(
        unreachable in any::<bool>(),
        status_code in arb_http_status(),
        body_case in arb_probe_body_case(),
        preferred_port in arb_port(),
    ) {
        let (probe, body_is_healthy_hub) = if unreachable {
            (
                HealthProbeOutcome::Unreachable {
                    reason: "connection refused".to_owned(),
                },
                false,
            )
        } else {
            let (body, ok) = match body_case {
                ProbeBodyCase::ValidObj {
                    status,
                    service,
                    extra_field,
                } => {
                    let mut map = serde_json::Map::new();
                    if let Some(ref s) = status {
                        map.insert("status".to_owned(), json!(s));
                    }
                    if let Some(ref svc) = service {
                        map.insert("service".to_owned(), json!(svc));
                    }
                    if extra_field {
                        map.insert("version".to_owned(), json!("0.1.0"));
                    }
                    let healthy = status.as_deref() == Some("ok")
                        && service.as_deref() == Some(EXPECTED_HUB_SERVICE);
                    (serde_json::Value::Object(map).to_string(), healthy)
                }
                ProbeBodyCase::NonStringService => (
                    json!({ "status": "ok", "service": 42 }).to_string(),
                    false,
                ),
                ProbeBodyCase::JsonArray => (json!(["ok", EXPECTED_HUB_SERVICE]).to_string(), false),
                ProbeBodyCase::JsonNull => ("null".to_owned(), false),
                ProbeBodyCase::InvalidJson(raw) => (raw, false),
            };
            (HealthProbeOutcome::HttpResponse { status_code, body }, ok)
        };

        let expected_url = format!("http://{LOOPBACK_HOST}:{preferred_port}");
        prop_assert_eq!(loopback_base_url(preferred_port), expected_url.clone());

        let decision = select_startup_mode(&probe, preferred_port);
        let should_attach = !unreachable
            && preferred_port != 0
            && status_code == 200
            && body_is_healthy_hub;

        if should_attach {
            prop_assert_eq!(
                decision.clone(),
                StartupDecision::Attach {
                    base_url: expected_url,
                }
            );
            prop_assert_eq!(decision.daemon_mode(), DaemonMode::Attached);
        } else {
            prop_assert_eq!(
                decision.clone(),
                StartupDecision::Embed { preferred_port }
            );
            prop_assert_eq!(decision.daemon_mode(), DaemonMode::Embedded);
        }
    }

    /// INV-D1b: `resolve_embedded_endpoint` binds `preferred_port` iff available and non-zero,
    /// otherwise falls back to non-zero `ephemeral_port` (`used_fallback_port == true`), and
    /// fails closed (`None`) when `ephemeral_port == 0`.
    #[test]
    fn inv_d1_embedded_endpoint_fallback_proptest(
        preferred_port in arb_port(),
        preferred_port_available in any::<bool>(),
        ephemeral_port in arb_port(),
    ) {
        let outcome = resolve_embedded_endpoint(
            preferred_port,
            preferred_port_available,
            ephemeral_port,
        );

        if preferred_port_available && preferred_port != 0 {
            prop_assert_eq!(
                outcome,
                Some(EmbeddedBindOutcome {
                    preferred_port,
                    actual_port: preferred_port,
                    used_fallback_port: false,
                    base_url: format!("http://{LOOPBACK_HOST}:{preferred_port}"),
                })
            );
        } else if ephemeral_port != 0 {
            prop_assert_eq!(
                outcome,
                Some(EmbeddedBindOutcome {
                    preferred_port,
                    actual_port: ephemeral_port,
                    used_fallback_port: true,
                    base_url: format!("http://{LOOPBACK_HOST}:{ephemeral_port}"),
                })
            );
        } else {
            prop_assert_eq!(outcome, None);
        }
    }
}

#[test]
fn inv_d1_startup_mode_boundary_cases() {
    assert_eq!(DEFAULT_HUB_PORT, 7742);
    assert_eq!(EXPECTED_HUB_SERVICE, "swarm-runner-hub");
    assert_eq!(LOOPBACK_HOST, "127.0.0.1");
    assert_eq!(DaemonMode::Attached.as_str(), "attached");
    assert_eq!(DaemonMode::Embedded.as_str(), "embedded");

    let healthy = HealthProbeOutcome::HttpResponse {
        status_code: 200,
        body: json!({ "status": "ok", "service": "swarm-runner-hub" }).to_string(),
    };
    assert_eq!(
        select_startup_mode(&healthy, DEFAULT_HUB_PORT),
        StartupDecision::Attach {
            base_url: "http://127.0.0.1:7742".to_owned(),
        }
    );

    // Non-200 even with matching JSON body must embed, never attach.
    let non_200 = HealthProbeOutcome::HttpResponse {
        status_code: 503,
        body: json!({ "status": "ok", "service": "swarm-runner-hub" }).to_string(),
    };
    assert_eq!(
        select_startup_mode(&non_200, DEFAULT_HUB_PORT),
        StartupDecision::Embed {
            preferred_port: DEFAULT_HUB_PORT,
        }
    );

    // Wrong service on 7742 (e.g. unrelated local dev server) must embed.
    let foreign = HealthProbeOutcome::HttpResponse {
        status_code: 200,
        body: json!({ "status": "ok", "service": "grafana" }).to_string(),
    };
    assert_eq!(
        select_startup_mode(&foreign, DEFAULT_HUB_PORT),
        StartupDecision::Embed {
            preferred_port: DEFAULT_HUB_PORT,
        }
    );

    // Port 0 is never a valid attach endpoint.
    assert_eq!(
        select_startup_mode(&healthy, 0),
        StartupDecision::Embed { preferred_port: 0 }
    );

    // Fallback when 7742 is occupied by another service.
    let fallback = resolve_embedded_endpoint(DEFAULT_HUB_PORT, false, 51234)
        .expect("non-zero ephemeral port must succeed");
    assert_eq!(fallback.actual_port, 51234);
    assert!(fallback.used_fallback_port);
    assert_eq!(fallback.base_url, "http://127.0.0.1:51234");
}

// =========================================================================
// INV-D2: Tray Summary Conservation & Formatting
// =========================================================================

fn arb_stage() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("idle".to_owned()),
        Just("needs_interview".to_owned()),
        Just("brief_ready".to_owned()),
        Just("planning".to_owned()),
        Just("spec".to_owned()),
        Just("building".to_owned()),
        Just("reviewing".to_owned()),
        Just("running".to_owned()),
        Just("needs_signoff".to_owned()),
        Just("needs_human".to_owned()),
        Just("interrupted".to_owned()),
        Just("completed".to_owned()),
        Just("ready".to_owned()),
        Just("unknown_stage".to_owned()),
    ]
}

fn arb_opt_run_id() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        2 => Just(None),
        1 => Just(Some("run-alpha".to_owned())),
        1 => Just(Some("run-beta".to_owned())),
        1 => Just(Some("run-gamma".to_owned())),
    ]
}

fn arb_repo_snapshot() -> impl Strategy<Value = RepoStatusSnapshot> {
    (
        "[a-z][a-z0-9-]{1,10}",
        "[A-Za-z][A-Za-z0-9 _-]{1,14}",
        arb_stage(),
        arb_opt_run_id(),
        arb_opt_run_id(),
        arb_opt_run_id(),
        0usize..=3,
        0usize..=3,
    )
        .prop_map(
            |(
                repo_id,
                repo_name,
                stage,
                active_run_id,
                interrupted_run_id,
                completed_run_id,
                pending_pdd_approvals,
                pending_human_mentions,
            )| RepoStatusSnapshot {
                repo_id,
                repo_name,
                stage,
                active_run_id,
                interrupted_run_id,
                completed_run_id,
                pending_pdd_approvals,
                pending_human_mentions,
            },
        )
}

fn arb_daemon_mode() -> impl Strategy<Value = DaemonMode> {
    prop_oneof![Just(DaemonMode::Attached), Just(DaemonMode::Embedded)]
}

fn oracle_classify_repo(snap: &RepoStatusSnapshot) -> RepoAttentionState {
    if snap.pending_pdd_approvals > 0 || snap.stage == "needs_signoff" {
        RepoAttentionState::NeedsSignoff
    } else if snap.pending_human_mentions > 0 || snap.stage == "needs_human" {
        RepoAttentionState::NeedsHuman
    } else if snap.active_run_id.is_some()
        || matches!(
            snap.stage.as_str(),
            "planning" | "spec" | "building" | "reviewing" | "running"
        )
    {
        RepoAttentionState::Running
    } else if snap.stage == "interrupted" || snap.interrupted_run_id.is_some() {
        RepoAttentionState::Interrupted
    } else if snap.stage == "completed"
        || (snap.stage == "ready" && snap.completed_run_id.is_some())
    {
        RepoAttentionState::Completed
    } else {
        RepoAttentionState::Idle
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_D002_0001),
        .. ProptestConfig::default()
    })]

    /// INV-D2: `classify_repo_state` and `summarize_tray` obey exact count conservation
    /// (`needs_you == needs_signoff + needs_human`, `running + needs_you + interrupted <= total`),
    /// clean idle formatting, and daemon-mode status header formatting.
    #[test]
    fn inv_d2_tray_summary_conservation_and_formatting_proptest(
        repos in prop::collection::vec(arb_repo_snapshot(), 0..=16),
        daemon_mode in arb_daemon_mode(),
    ) {
        let mut exp_running = 0usize;
        let mut exp_signoff = 0usize;
        let mut exp_human = 0usize;
        let mut exp_interrupted = 0usize;

        for repo in &repos {
            let expected = oracle_classify_repo(repo);
            prop_assert_eq!(classify_repo_state(repo), expected);
            match expected {
                RepoAttentionState::Running => exp_running += 1,
                RepoAttentionState::NeedsSignoff => exp_signoff += 1,
                RepoAttentionState::NeedsHuman => exp_human += 1,
                RepoAttentionState::Interrupted => exp_interrupted += 1,
                RepoAttentionState::Completed | RepoAttentionState::Idle => {}
            }
        }
        let exp_needs_you = exp_signoff + exp_human;

        let summary = summarize_tray(&repos, daemon_mode);
        prop_assert_eq!(summary.total_repos, repos.len());
        prop_assert_eq!(summary.running, exp_running);
        prop_assert_eq!(summary.needs_signoff, exp_signoff);
        prop_assert_eq!(summary.needs_human, exp_human);
        prop_assert_eq!(summary.needs_you, exp_needs_you);
        prop_assert_eq!(summary.interrupted, exp_interrupted);
        prop_assert_eq!(summary.daemon_mode, daemon_mode);
        prop_assert!(
            summary.running + summary.needs_you + summary.interrupted <= summary.total_repos
        );

        let expected_title = match (exp_running, exp_needs_you) {
            (0, 0) => "Idle".to_owned(),
            (r, 0) => format!("{r} running"),
            (0, n) => format!("{n} needs you"),
            (r, n) => format!("{r} running · {n} needs you"),
        };
        prop_assert_eq!(&summary.tray_title, &expected_title);
        prop_assert!(
            !summary
                .tray_title
                .split(" · ")
                .any(|part| part == "0 running" || part == "0 needs you")
        );
        prop_assert!(!summary.tray_title.contains('\n'));
        prop_assert!(!summary.tray_title.contains('\r'));

        let mode_str = daemon_mode.as_str();
        let opposite_mode = match daemon_mode {
            DaemonMode::Attached => "embedded",
            DaemonMode::Embedded => "attached",
        };
        prop_assert!(
            summary.status_header.contains(mode_str),
            "status_header '{}' must contain daemon mode '{}'",
            summary.status_header,
            mode_str
        );
        prop_assert!(
            !summary.status_header.contains(opposite_mode),
            "status_header '{}' must not contain opposite mode '{}'",
            summary.status_header,
            opposite_mode
        );
        prop_assert!(
            summary.status_header.contains(&summary.tray_title),
            "status_header '{}' must contain tray_title '{}'",
            summary.status_header,
            summary.tray_title
        );
        prop_assert!(!summary.status_header.contains('\n'));
    }
}

fn make_repo(
    repo_id: &str,
    repo_name: &str,
    stage: &str,
    active_run_id: Option<&str>,
    interrupted_run_id: Option<&str>,
    completed_run_id: Option<&str>,
    pending: (usize, usize),
) -> RepoStatusSnapshot {
    RepoStatusSnapshot {
        repo_id: repo_id.to_owned(),
        repo_name: repo_name.to_owned(),
        stage: stage.to_owned(),
        active_run_id: active_run_id.map(ToOwned::to_owned),
        interrupted_run_id: interrupted_run_id.map(ToOwned::to_owned),
        completed_run_id: completed_run_id.map(ToOwned::to_owned),
        pending_pdd_approvals: pending.0,
        pending_human_mentions: pending.1,
    }
}

#[test]
fn inv_d2_tray_summary_edge_cases() {
    let empty_attached = summarize_tray(&[], DaemonMode::Attached);
    assert_eq!(empty_attached.tray_title, "Idle");
    assert_eq!(empty_attached.status_header, "Swarm Hub (attached) · Idle");

    let empty_embedded = summarize_tray(&[], DaemonMode::Embedded);
    assert_eq!(empty_embedded.tray_title, "Idle");
    assert_eq!(empty_embedded.status_header, "Swarm Hub (embedded) · Idle");

    // Repo with both sign-off and human mention prioritizes NeedsSignoff once (no double count).
    let both = make_repo(
        "r1",
        "Alpha",
        "needs_signoff",
        Some("run-1"),
        None,
        None,
        (2, 3),
    );
    assert_eq!(classify_repo_state(&both), RepoAttentionState::NeedsSignoff);

    let repos = vec![
        both,
        make_repo(
            "r2",
            "Beta",
            "needs_human",
            Some("run-2"),
            None,
            None,
            (0, 1),
        ),
        make_repo("r3", "Gamma", "building", Some("run-3"), None, None, (0, 0)),
        make_repo(
            "r4",
            "Delta",
            "interrupted",
            None,
            Some("run-4"),
            None,
            (0, 0),
        ),
    ];
    let sum = summarize_tray(&repos, DaemonMode::Attached);
    assert_eq!(sum.total_repos, 4);
    assert_eq!(sum.running, 1);
    assert_eq!(sum.needs_signoff, 1);
    assert_eq!(sum.needs_human, 1);
    assert_eq!(sum.needs_you, 2);
    assert_eq!(sum.interrupted, 1);
    assert_eq!(sum.tray_title, "1 running · 2 needs you");
    assert_eq!(
        sum.status_header,
        "Swarm Hub (attached) · 1 running · 2 needs you"
    );
}

// =========================================================================
// INV-D3: Stateful Notification Transition Detector (Proptest State Machine)
// =========================================================================

#[derive(Debug, Clone)]
enum TrackerStep {
    Poll(Vec<RepoStatusSnapshot>),
    WsEvent {
        repo_id: String,
        repo_name: String,
        run_id: String,
        status: String,
    },
}

fn arb_pool_repo_snapshot() -> impl Strategy<Value = RepoStatusSnapshot> {
    let repo_idx = 0usize..=3;
    let state_choice = 0u8..=6;
    let run_choice = prop_oneof![
        Just("run-1".to_owned()),
        Just("run-2".to_owned()),
        Just("run-3".to_owned()),
    ];
    (repo_idx, state_choice, run_choice).prop_map(|(idx, st, run_id)| {
        let repo_id = format!("repo-{idx}");
        let repo_name = format!("Repo {idx}");
        match st {
            0 => make_repo(&repo_id, &repo_name, "idle", None, None, None, (0, 0)),
            1 => make_repo(
                &repo_id,
                &repo_name,
                "building",
                Some(&run_id),
                None,
                None,
                (0, 0),
            ),
            2 => make_repo(
                &repo_id,
                &repo_name,
                "needs_signoff",
                Some(&run_id),
                None,
                None,
                (1, 0),
            ),
            3 => make_repo(
                &repo_id,
                &repo_name,
                "needs_human",
                Some(&run_id),
                None,
                None,
                (0, 1),
            ),
            4 => make_repo(
                &repo_id,
                &repo_name,
                "interrupted",
                None,
                Some(&run_id),
                None,
                (0, 0),
            ),
            5 => make_repo(
                &repo_id,
                &repo_name,
                "completed",
                None,
                None,
                Some(&run_id),
                (0, 0),
            ),
            _ => make_repo(
                &repo_id,
                &repo_name,
                "ready",
                None,
                None,
                Some(&run_id),
                (0, 0),
            ),
        }
    })
}

fn arb_tracker_step() -> impl Strategy<Value = TrackerStep> {
    prop_oneof![
        4 => prop::collection::vec(arb_pool_repo_snapshot(), 0..=4).prop_map(TrackerStep::Poll),
        1 => (
            0usize..=3,
            prop_oneof![
                Just("run-1".to_owned()),
                Just("run-2".to_owned()),
                Just("run-3".to_owned()),
            ],
            prop_oneof![
                Just("running".to_owned()),
                Just("completed".to_owned()),
                Just("interrupted".to_owned()),
                Just("stopped".to_owned()),
                Just("unknown".to_owned()),
            ],
        )
            .prop_map(|(idx, run_id, status)| TrackerStep::WsEvent {
                repo_id: format!("repo-{idx}"),
                repo_name: format!("Repo {idx}"),
                run_id,
                status,
            }),
    ]
}

fn oracle_relevant_run_id(snap: &RepoStatusSnapshot, state: RepoAttentionState) -> Option<String> {
    let raw = match state {
        RepoAttentionState::NeedsSignoff
        | RepoAttentionState::NeedsHuman
        | RepoAttentionState::Running => snap.active_run_id.as_deref(),
        RepoAttentionState::Interrupted => snap
            .interrupted_run_id
            .as_deref()
            .or(snap.active_run_id.as_deref()),
        RepoAttentionState::Completed => snap.completed_run_id.as_deref(),
        RepoAttentionState::Idle => None,
    };
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn oracle_kind_for_state(state: RepoAttentionState) -> Option<NotificationKind> {
    match state {
        RepoAttentionState::NeedsSignoff => Some(NotificationKind::NeedsSignoff),
        RepoAttentionState::NeedsHuman => Some(NotificationKind::NeedsHuman),
        RepoAttentionState::Interrupted => Some(NotificationKind::Interrupted),
        RepoAttentionState::Completed => Some(NotificationKind::Completed),
        RepoAttentionState::Idle | RepoAttentionState::Running => None,
    }
}

#[derive(Default)]
struct OracleTracker {
    hydrated: bool,
    states: BTreeMap<String, (RepoAttentionState, Option<String>)>,
}

impl OracleTracker {
    fn ingest_snapshot(
        &mut self,
        repos: &[RepoStatusSnapshot],
    ) -> Vec<(NotificationKind, String, String, Option<String>)> {
        let mut present = BTreeSet::new();
        for r in repos {
            present.insert(r.repo_id.clone());
        }

        if !self.hydrated {
            self.hydrated = true;
            self.states.clear();
            for r in repos {
                let st = oracle_classify_repo(r);
                let run_id = oracle_relevant_run_id(r, st);
                self.states.insert(r.repo_id.clone(), (st, run_id));
            }
            return Vec::new();
        }

        self.states.retain(|k, _| present.contains(k));
        let mut emitted = Vec::new();
        for r in repos {
            let new_st = oracle_classify_repo(r);
            let new_run = oracle_relevant_run_id(r, new_st);
            let prev = self.states.get(&r.repo_id).cloned();
            let should_emit = match (oracle_kind_for_state(new_st), prev) {
                (Some(kind), Some((prev_st, prev_run))) => {
                    let transitioned =
                        prev_st != new_st || (new_run.is_some() && prev_run != new_run);
                    transitioned.then_some(kind)
                }
                (Some(kind), None) => match kind {
                    NotificationKind::NeedsSignoff | NotificationKind::NeedsHuman => Some(kind),
                    NotificationKind::Interrupted
                    | NotificationKind::Paused
                    | NotificationKind::Completed => None,
                },
                (None, _) => None,
            };
            self.states
                .insert(r.repo_id.clone(), (new_st, new_run.clone()));
            if let Some(kind) = should_emit {
                emitted.push((kind, r.repo_id.clone(), r.repo_name.clone(), new_run));
            }
        }
        emitted
    }

    fn ingest_ws(
        &mut self,
        repo_id: &str,
        repo_name: &str,
        run_id: &str,
        status: &str,
    ) -> Option<(NotificationKind, String, String, Option<String>)> {
        let trimmed_run = run_id.trim();
        let norm_run = (!trimmed_run.is_empty()).then(|| trimmed_run.to_owned());
        let new_st = match status {
            "running" => RepoAttentionState::Running,
            "completed" => RepoAttentionState::Completed,
            "interrupted" => RepoAttentionState::Interrupted,
            "stopped" => RepoAttentionState::Idle,
            _ => return None,
        };
        let prev = self.states.get(repo_id).cloned();
        self.states
            .insert(repo_id.to_owned(), (new_st, norm_run.clone()));
        let kind = oracle_kind_for_state(new_st)?;
        let is_dup = prev
            .as_ref()
            .is_some_and(|(pst, prun)| *pst == new_st && *prun == norm_run);
        if is_dup {
            None
        } else {
            Some((kind, repo_id.to_owned(), repo_name.to_owned(), norm_run))
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_D003_0001),
        .. ProptestConfig::default()
    })]

    /// INV-D3: Stateful transition detector matches the reference state-machine oracle across
    /// arbitrary sequences of multi-repo snapshot polls and WebSocket status events.
    #[test]
    fn inv_d3_notification_state_machine_proptest(
        steps in prop::collection::vec(arb_tracker_step(), 1..=24),
    ) {
        let mut tracker = NotificationTracker::new();
        let mut oracle = OracleTracker::default();

        prop_assert!(!tracker.is_hydrated());
        prop_assert_eq!(tracker.tracked_repo_count(), 0);

        for step in steps {
            match step {
                TrackerStep::Poll(repos) => {
                    let was_hydrated = oracle.hydrated;
                    let actual = tracker.ingest_snapshot(&repos);
                    let expected = oracle.ingest_snapshot(&repos);

                    if !was_hydrated {
                        prop_assert!(
                            actual.is_empty(),
                            "cold-start baseline hydration must emit 0 notifications"
                        );
                    }
                    prop_assert_eq!(tracker.is_hydrated(), oracle.hydrated);
                    prop_assert_eq!(tracker.tracked_repo_count(), oracle.states.len());
                    prop_assert_eq!(actual.len(), expected.len());

                    for (got, (exp_kind, exp_repo_id, exp_repo_name, exp_run_id)) in
                        actual.iter().zip(expected.iter())
                    {
                        prop_assert_eq!(got.kind, *exp_kind);
                        prop_assert_eq!(&got.repo_id, exp_repo_id);
                        prop_assert_eq!(&got.repo_name, exp_repo_name);
                        prop_assert_eq!(&got.run_id, exp_run_id);
                        prop_assert!(!got.title.trim().is_empty());
                        prop_assert!(got.title.contains(exp_repo_name));
                        prop_assert!(!got.body.trim().is_empty());
                        prop_assert_eq!(
                            &got.target,
                            &deep_link_for_notification(
                                *exp_kind,
                                exp_repo_id,
                                exp_run_id.as_deref()
                            )
                        );
                    }
                }
                TrackerStep::WsEvent {
                    repo_id,
                    repo_name,
                    run_id,
                    status,
                } => {
                    let actual =
                        tracker.ingest_swarm_status_event(&repo_id, &repo_name, &run_id, &status);
                    let expected = oracle.ingest_ws(&repo_id, &repo_name, &run_id, &status);

                    prop_assert_eq!(tracker.is_hydrated(), oracle.hydrated);
                    prop_assert_eq!(tracker.tracked_repo_count(), oracle.states.len());

                    match (actual, expected) {
                        (None, None) => {}
                        (
                            Some(got),
                            Some((exp_kind, exp_repo_id, exp_repo_name, exp_run_id)),
                        ) => {
                            prop_assert_eq!(got.kind, exp_kind);
                            prop_assert_eq!(&got.repo_id, &exp_repo_id);
                            prop_assert_eq!(&got.repo_name, &exp_repo_name);
                            prop_assert_eq!(&got.run_id, &exp_run_id);
                            prop_assert!(!got.title.trim().is_empty());
                            prop_assert!(got.title.contains(&exp_repo_name));
                            prop_assert!(!got.body.trim().is_empty());
                            prop_assert_eq!(
                                &got.target,
                                &deep_link_for_notification(
                                    exp_kind,
                                    &exp_repo_id,
                                    exp_run_id.as_deref()
                                )
                            );
                        }
                        (got, exp) => {
                            prop_assert!(
                                false,
                                "WS notification mismatch: got={got:?}, expected={exp:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn inv_d3_notification_baseline_dedupe_rearm_and_ws_convergence() {
    assert_eq!(NotificationKind::NeedsSignoff.as_str(), "needs_signoff");
    assert_eq!(NotificationKind::NeedsHuman.as_str(), "needs_human");
    assert_eq!(NotificationKind::Interrupted.as_str(), "interrupted");
    assert_eq!(NotificationKind::Completed.as_str(), "completed");

    let mut tracker = NotificationTracker::new();
    assert!(!tracker.is_hydrated());

    // 1. Cold-start baseline with already-completed, already-interrupted, and active blockers
    //    MUST emit 0 notifications (zero historical spam).
    let baseline = vec![
        make_repo(
            "r1",
            "Alpha",
            "completed",
            None,
            None,
            Some("run-old"),
            (0, 0),
        ),
        make_repo(
            "r2",
            "Beta",
            "interrupted",
            None,
            Some("run-int"),
            None,
            (0, 0),
        ),
        make_repo(
            "r3",
            "Gamma",
            "needs_signoff",
            Some("run-3"),
            None,
            None,
            (1, 0),
        ),
        make_repo("r4", "Delta", "building", Some("run-4"), None, None, (0, 0)),
    ];
    assert_eq!(tracker.ingest_snapshot(&baseline), Vec::new());
    assert!(tracker.is_hydrated());
    assert_eq!(tracker.tracked_repo_count(), 4);

    // 2. Repeated identical poll suppresses all duplicates.
    assert_eq!(tracker.ingest_snapshot(&baseline), Vec::new());

    // 3. Genuine transition on r4 into NeedsHuman emits exactly 1 notification targeting Activity.
    let step3 = vec![
        make_repo(
            "r1",
            "Alpha",
            "completed",
            None,
            None,
            Some("run-old"),
            (0, 0),
        ),
        make_repo(
            "r2",
            "Beta",
            "interrupted",
            None,
            Some("run-int"),
            None,
            (0, 0),
        ),
        make_repo("r3", "Gamma", "building", Some("run-3"), None, None, (0, 0)),
        make_repo(
            "r4",
            "Delta",
            "needs_human",
            Some("run-4"),
            None,
            None,
            (0, 1),
        ),
    ];
    let n3 = tracker.ingest_snapshot(&step3);
    assert_eq!(n3.len(), 1);
    assert_eq!(n3[0].kind, NotificationKind::NeedsHuman);
    assert_eq!(n3[0].repo_id, "r4");
    assert_eq!(n3[0].run_id.as_deref(), Some("run-4"));
    assert_eq!(n3[0].target.tab, NavigationTab::Activity);
    assert!(!n3[0].body.contains("@human"));

    // 4. Re-arming: r3 re-enters NeedsSignoff, r1 completes run-new, r4 stays NeedsHuman (deduped).
    let step4 = vec![
        make_repo("r1", "Alpha", "ready", None, None, Some("run-new"), (0, 0)),
        make_repo(
            "r2",
            "Beta",
            "building",
            Some("run-int"),
            None,
            None,
            (0, 0),
        ),
        make_repo(
            "r3",
            "Gamma",
            "needs_signoff",
            Some("run-3"),
            None,
            None,
            (1, 0),
        ),
        make_repo(
            "r4",
            "Delta",
            "needs_human",
            Some("run-4"),
            None,
            None,
            (0, 1),
        ),
    ];
    let n4 = tracker.ingest_snapshot(&step4);
    assert_eq!(n4.len(), 2);
    assert_eq!(n4[0].kind, NotificationKind::Completed);
    assert_eq!(n4[0].repo_id, "r1");
    assert_eq!(n4[0].run_id.as_deref(), Some("run-new"));
    assert_eq!(n4[1].kind, NotificationKind::NeedsSignoff);
    assert_eq!(n4[1].repo_id, "r3");
    assert_eq!(n4[1].target.tab, NavigationTab::Overview);

    // 5. Post-hydration newly added repo starting already Completed emits 0 (no historical spam).
    let mut step5 = step4.clone();
    step5.push(make_repo(
        "r5",
        "Epsilon",
        "ready",
        None,
        None,
        Some("run-ancient"),
        (0, 0),
    ));
    assert_eq!(tracker.ingest_snapshot(&step5), Vec::new());

    // 6. WS + snapshot convergence: WS emits Interrupted for r2, then follow-up poll suppresses it.
    let ws_n = tracker
        .ingest_swarm_status_event("r2", "Beta", "run-int", "interrupted")
        .expect("WS interrupted transition must emit immediately");
    assert_eq!(ws_n.kind, NotificationKind::Interrupted);
    assert_eq!(ws_n.repo_id, "r2");
    assert_eq!(ws_n.run_id.as_deref(), Some("run-int"));
    assert_eq!(ws_n.target.tab, NavigationTab::Overview);

    // Follow-up snapshot reporting r2 as interrupted MUST NOT double-notify.
    let mut step6 = step5;
    step6[1] = make_repo(
        "r2",
        "Beta",
        "interrupted",
        None,
        Some("run-int"),
        None,
        (0, 0),
    );
    assert_eq!(tracker.ingest_snapshot(&step6), Vec::new());

    // All 4 notification kinds produce distinct titles for the same repo.
    let mut distinct_titles = BTreeSet::new();
    distinct_titles.insert(n3[0].title.replace("Delta", "X"));
    distinct_titles.insert(n4[0].title.replace("Alpha", "X"));
    distinct_titles.insert(n4[1].title.replace("Gamma", "X"));
    distinct_titles.insert(ws_n.title.replace("Beta", "X"));
    assert_eq!(
        distinct_titles.len(),
        4,
        "all 4 notification kinds must have distinct human-readable titles"
    );

    // 7. Pre-hydration WS event must be overwritten authoritatively by the baseline snapshot
    //    so a repeated identical poll never emits a delayed pre-existing blocker.
    let mut pre_ws_tracker = NotificationTracker::new();
    assert_eq!(
        pre_ws_tracker.ingest_swarm_status_event("r0", "Zero", "run-1", "running"),
        None
    );
    let pre_baseline = vec![make_repo(
        "r0",
        "Zero",
        "needs_signoff",
        Some("run-1"),
        None,
        None,
        (1, 0),
    )];
    assert_eq!(pre_ws_tracker.ingest_snapshot(&pre_baseline), Vec::new());
    assert!(pre_ws_tracker.is_hydrated());
    assert_eq!(pre_ws_tracker.ingest_snapshot(&pre_baseline), Vec::new());
}

// =========================================================================
// INV-D4: Click-to-Focus Deep-Link Navigation Target & Fragment Round-Trip
// =========================================================================

fn arb_notification_kind() -> impl Strategy<Value = NotificationKind> {
    prop_oneof![
        Just(NotificationKind::NeedsSignoff),
        Just(NotificationKind::NeedsHuman),
        Just(NotificationKind::Interrupted),
        Just(NotificationKind::Paused),
        Just(NotificationKind::Completed),
    ]
}

fn arb_navigation_tab() -> impl Strategy<Value = NavigationTab> {
    prop_oneof![
        Just(NavigationTab::Board),
        Just(NavigationTab::Advisor),
        Just(NavigationTab::Overview),
        Just(NavigationTab::Diff),
        Just(NavigationTab::Activity),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_D004_0001),
        .. ProptestConfig::default()
    })]

    /// INV-D4: Deterministic mapping from NotificationKind to exact `ui/hub.html` tab,
    /// `run_id` blank normalization, JSON schema compliance, and lossless fragment round-trip.
    #[test]
    fn inv_d4_deep_link_mapping_and_fragment_roundtrip_proptest(
        kind in arb_notification_kind(),
        tab in arb_navigation_tab(),
        repo_id in "[a-z][a-z0-9_-]{0,20}",
        raw_run_id in prop_oneof![
            Just(None),
            Just(Some(String::new())),
            Just(Some("   ".to_owned())),
            "run-[a-z0-9-]{4,16}".prop_map(Some),
        ],
    ) {
        let target = deep_link_for_notification(kind, &repo_id, raw_run_id.as_deref());
        let expected_tab = match kind {
            NotificationKind::NeedsSignoff
            | NotificationKind::Interrupted
            | NotificationKind::Paused
            | NotificationKind::Completed => NavigationTab::Overview,
            NotificationKind::NeedsHuman => NavigationTab::Activity,
        };
        let expected_run = raw_run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        prop_assert_eq!(&target.repo_id, &repo_id);
        prop_assert_eq!(target.tab, expected_tab);
        prop_assert_eq!(&target.run_id, &expected_run);

        // JSON representation matches `{ repo_id, tab, run_id? }`.
        let val = serde_json::to_value(&target).expect("serialize DeepLinkTarget");
        prop_assert_eq!(val["repo_id"].as_str(), Some(repo_id.as_str()));
        prop_assert_eq!(val["tab"].as_str(), Some(expected_tab.as_str()));
        prop_assert_eq!(val.get("run_id").and_then(serde_json::Value::as_str), expected_run.as_deref());

        // NavigationTab parse <-> as_str bijection across all 5 variants.
        prop_assert_eq!(NavigationTab::parse(tab.as_str()), Some(tab));

        // Fragment round-trip across all 5 NavigationTab variants.
        let arbitrary_target = DeepLinkTarget {
            repo_id: repo_id.clone(),
            tab,
            run_id: expected_run,
        };
        let frag = format_deep_link_fragment(&arbitrary_target);
        prop_assert!(frag.starts_with("#desktop?"));
        let parsed = parse_deep_link_fragment(&frag);
        prop_assert_eq!(parsed, Some(arbitrary_target));
    }
}

#[test]
fn inv_d4_deep_link_fail_closed_parsing() {
    assert_eq!(NavigationTab::Board.as_str(), "board");
    assert_eq!(NavigationTab::Advisor.as_str(), "advisor");
    assert_eq!(NavigationTab::Overview.as_str(), "overview");
    assert_eq!(NavigationTab::Diff.as_str(), "diff");
    assert_eq!(NavigationTab::Activity.as_str(), "activity");

    for bad_tab in ["", "settings", "OVERVIEW", "swarm", "unknown", "board "] {
        assert_eq!(
            NavigationTab::parse(bad_tab),
            None,
            "unknown tab '{bad_tab}' must fail closed"
        );
    }

    for bad_fragment in [
        "",
        "#",
        "#other?repo=alpha&tab=overview",
        "#desktop?",
        "#desktop?tab=overview",
        "#desktop?repo=&tab=overview",
        "#desktop?repo=alpha",
        "#desktop?repo=alpha&tab=nonexistent",
        "desktop?repo=alpha&tab=overview",
        "#desktop?repo=alpha&tab=overview&run=",
    ] {
        // Note: empty `run=` is either ignored (-> None) or rejected; verify strict invalid cases.
        if bad_fragment == "#desktop?repo=alpha&tab=overview&run=" {
            let parsed = parse_deep_link_fragment(bad_fragment);
            if let Some(t) = parsed {
                assert_eq!(
                    t.run_id, None,
                    "empty run param must never produce Some(\"\")"
                );
            }
        } else {
            assert_eq!(
                parse_deep_link_fragment(bad_fragment),
                None,
                "malformed fragment '{bad_fragment}' must fail closed"
            );
        }
    }
}
