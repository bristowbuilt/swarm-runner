use crate::common::{
    Harness, Res, Script, WAIT, git, manifest_review_files, open_engine, respond, write,
};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use swarm_core::{
    controls::Actor,
    scheduler::RunState,
    types::{RoleId, UsageMetrics, VerifierLens},
};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::{
    EngineError, EngineManager,
    execution::{
        Admission, AdmissionPermit, AdmitRunRequest, AuthenticatedScope, Call, Policy,
        ResourceLifecycle,
    },
};

struct Guard<'a>(&'a EngineManager, &'a Policy);
impl Admission for Guard<'_> {
    fn reserve<'a>(
        &'a self,
        _: &'a AuthenticatedScope,
        r: &'a AdmitRunRequest,
    ) -> Call<'a, AdmissionPermit> {
        Box::pin(async move {
            let key = r.claim_key()?;
            let binding = self
                .0
                .hub()
                .execution_read(move |reader| reader.by_key(&key))
                .await?
                .ok_or_else(|| EngineError::Conflict("missing claim".into()))?
                .binding;
            let reservation = self.0.reserve_resources(&binding).await?;
            Ok(AdmissionPermit {
                binding,
                reservation,
                policy: self.1.clone(),
                context: r.context.clone(),
            })
        })
    }
    fn revalidate<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.0.prepare(p)
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.0.cleanup(p)
    }
}

async fn harness() -> Res<Harness> {
    let script = Script {
        cost_per_turn: 0.01,
        ..Script::default()
    };
    let fixes = AtomicUsize::new(0);
    let handler = move |req: &swarm_core::ports::TurnRequest| {
        let member = req.member.as_str();
        let reply = match (req.role, req.lens) {
            (RoleId::Builder, _) if member.starts_with("fix-") => {
                let n = fixes.fetch_add(1, Ordering::SeqCst);
                // First fix changes nothing and bounces. The retry lands.
                if n > 0 {
                    write(
                        Path::new(&req.workspace_path),
                        "src/filter.txt",
                        &format!("patch {n}\n"),
                    )
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
                }
                json!({"summary":"patched"})
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                let findings = if member.ends_with("-1") {
                    json!([{"severity":"P1","file_path":"src/filter.txt","summary":format!("filter defect {member}")}])
                } else {
                    json!([])
                };
                json!({"findings":findings,"reviewed_files":manifest_review_files(&req.prompt)})
            }
            (RoleId::Verifier, Some(VerifierLens::TraceAudit))
                if req.prompt.contains("comes from a predecessor") =>
            {
                // The mock judge names the same filter defect again on the replacement.
                // Its two historical reports must both reach audit and stay blocked.
                assert!(req.prompt.contains("Finding 2 comes from a predecessor"));
                assert!(req.prompt.contains("Finding 3 comes from a predecessor"));
                json!({"verdicts":[
                    {"finding_id":1, "verdict":"confirmed", "note":"traced filter defect"},
                    {"finding_id":2, "verdict":"duplicate", "duplicate_of":1},
                    {"finding_id":3, "verdict":"duplicate", "duplicate_of":1}
                ]})
            }
            _ => return respond(req, &script),
        };
        Ok(MockDriverExecutor::completed(
            &format!("sess-{member}"),
            &reply.to_string(),
            UsageMetrics {
                cost_usd: Some(0.01),
                ..UsageMetrics::default()
            },
        ))
    };
    Harness::with_handler(
        true,
        swarm_checks::ProjectCheckRegistry::new(),
        handler,
        |_| {},
    )
    .await
}

fn inventory(
    h: &Harness,
) -> Res<(
    AdmitRunRequest,
    AuthenticatedScope,
    Policy,
    serde_json::Value,
)> {
    let repo = &h.repo_entry.id;
    let request: AdmitRunRequest =
        serde_json::from_value(json!({"workspace_id":"ws","repo_id":repo,
        "issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"one",
        "base_sha":git(&h.repo,&["rev-parse","HEAD"])?,"attempt":1,
        "correlation_id":"corr","policy_version":"v1","title":"test","goal":"tickets: f1"}))?;
    let scope = AuthenticatedScope {
        workspace_id: request.context.workspace_id.clone(),
        repo_id: repo.clone(),
        principal: "dispatcher".into(),
        actions: vec![],
    };
    let policy: Policy = serde_json::from_value(
        json!({"policy_version":"v1","max_retries":2,"actions":[],"max_concurrent":4}),
    )?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = h.repo.metadata()?;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = (0, 0);
    let slots = json!({"provider":1,"xcode":0,"simulator":0});
    let bundle = json!({"policy":policy,"paths":["."],"slots":slots,"max_cost_usd":100,"mount":h.repo,"mount_identity":identity,"large_build":false,"prerequisites":[]});
    std::fs::write(
        h.home.join("resources.json"),
        json!({"capacity":slots,"repos":{repo.as_str():bundle}}).to_string(),
    )?;
    Ok((request, scope, policy, bundle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounced_repair_survives_replacement_and_restart() -> Res<()> {
    for explicit in [true, false] {
        Box::pin(replacement(explicit)).await?;
    }
    Ok(())
}

async fn replacement(explicit: bool) -> Res<()> {
    let h = harness().await?;
    git(&h.repo, &["config", "core.eol", "lf"])?;
    let (mut request, scope, policy, bundle) = inventory(&h)?;
    let e = &h.engine;
    let guard = Guard(e, &policy);
    // Stop with durable P1 follow-ups at two attempts, then restore the standard cap.
    let config = h.home.join("owner-config.toml");
    let original = std::fs::read_to_string(&config)?;
    std::fs::write(
        &config,
        format!("{original}\n[budget]\nmax_council_fix_rounds=2\n"),
    )?;
    let first = e
        .admit_run_v1(&scope, &request, &policy, "scope", &bundle, (&guard, e))
        .await?
        .run_id;
    assert_eq!(
        e.wait_for_run(&first, WAIT).await?,
        RunState::Paused,
        "{:?}",
        e.snapshot(&first).await?.decisions
    );
    let prior = e.snapshot(&first).await?;
    std::fs::write(config, original)?;
    assert_eq!(
        prior.completed_council_fix_rounds, 2,
        "{:?}",
        prior.decisions
    );
    let defects = &prior.unresolved_defects;
    assert_eq!(defects.len(), 2);
    assert_ne!(defects[0].round_id, defects[1].round_id);
    assert!(defects.iter().all(|d| d.origin_run_id == first));
    assert!(prior.prev_council_head.is_some());

    e.cancel_run(&first, Actor::Owner).await?;
    tokio::time::timeout(WAIT, async {
        while e.hub().scoped_owner(first.clone()).await?.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<_, swarm_store::StoreError>(())
    })
    .await??;
    request.context.attempt = 2.try_into()?;
    request.predecessor_run_id = explicit.then_some(first);
    let next = e
        .admit_run_v1(&scope, &request, &policy, "scope", &bundle, (&guard, e))
        .await?
        .run_id;
    let seed = e.snapshot(&next).await?;
    assert_eq!(seed.completed_council_fix_rounds, 2);
    assert_eq!(seed.unresolved_defects, prior.unresolved_defects);
    assert_eq!(seed.prev_council_head, prior.prev_council_head);
    assert_eq!(prior.repair_attempts.len(), 1, "the first attempt bounced");
    let mut history = prior.repair_attempts.clone();
    for entry in &mut history {
        entry.predecessor = Some(prior.run_id.clone());
        assert!(
            seed.last_repair_failure(&entry.round_id, &entry.finding_ids)
                .is_none()
        );
        assert!(seed.interrupted_repair(&entry.round_id).is_none());
    }
    assert_eq!(seed.repair_attempts, history);
    assert_eq!(
        e.wait_for_run(&next, WAIT).await?,
        RunState::Completed,
        "{:?}",
        e.snapshot(&next).await?.decisions
    );
    let done = e.snapshot(&next).await?;
    assert_eq!(done.completed_council_fix_rounds, 3);
    verify_historical_audit(e, &next).await?;
    let fixes: Vec<_> = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member.as_str().starts_with("fix-"))
        .collect();
    assert_eq!(fixes.len(), 3);
    assert!(fixes[1].prompt.contains("the fix changed nothing"));
    e.shutdown().await;
    let reopened = open_engine(
        &h.home,
        &h.home.join("owner-config.toml"),
        Arc::clone(&h.mock),
    )
    .await?;
    let restored = reopened.snapshot(&next).await?;
    assert_eq!(restored.completed_council_fix_rounds, 3);
    assert_eq!(restored.unresolved_defects, done.unresolved_defects);
    assert_eq!(restored.prev_council_head, done.prev_council_head);
    assert!(restored.repair_attempts.starts_with(&history));
    assert_eq!(restored.repair_attempts, done.repair_attempts);
    reopened.shutdown().await;
    Ok(())
}

async fn verify_historical_audit(e: &EngineManager, id: &swarm_core::ids::RunId) -> Res<()> {
    let historical = e.list_council_rounds(id).await?;
    let first_review = historical
        .iter()
        .find(|r| r.id == "council-1")
        .ok_or("first review")?;
    assert_eq!(
        first_review
            .findings
            .iter()
            .filter(|f| f.is_inherited_check()
                && f.audit_verdict == Some(swarm_core::council::AuditVerdict::Duplicate))
            .count(),
        2
    );
    assert_eq!(
        first_review.submitted_judges.len(),
        first_review.expected_judges.len()
    );
    Ok(())
}
