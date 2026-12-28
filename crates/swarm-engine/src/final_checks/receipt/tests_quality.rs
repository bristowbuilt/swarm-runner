use super::*;
use crate::execution::{AdmitRunRequest, Cursor, VerificationMethod};
use serde_json::json;
use swarm_core::{
    baseline::BaselineState,
    council::{CouncilRound, CouncilScopeDisposition, ReviewCoverage},
    delivery::{Assessments, DeliveryScope, EQUIVALENCE, Review, Verdict, Verification},
    gates::ProofRecord,
    ids::{MemberName, RepoId, RunId, TicketId, TreeOid},
    types::{BudgetConfig, ModelFamily, Rigour},
};
type Res<T = ()> = Result<T, Box<dyn std::error::Error>>;
const A: &str = "12345678-1234-4321-8123-123456789abc";
const B: &str = "71a29442-b59a-4508-99cf-0865702f6301";

struct Trial {
    snap: RunSnapshot,
    request: AdmitRunRequest,
    binding: BoundRigourMetadata,
}

fn accepted_round(head: CommitSha, tree: TreeOid) -> Res<CouncilRound> {
    let judges = vec![
        (MemberName::parse("one")?, ModelFamily::Claude),
        (MemberName::parse("two")?, ModelFamily::OpenAi),
    ];
    let mut round = CouncilRound::new("round-1".into(), head, tree, 1, 3, judges.clone(), false)?;
    round.scope_disposition = Some(CouncilScopeDisposition::InitialFull);
    for (judge, family) in judges {
        let mut coverage =
            ReviewCoverage::from_submission(vec!["a.rs".into()], vec![], &["a.rs".into()]);
        coverage.assessments.record(Some(Review {
            maintainability: Verdict::Approved,
            reuse: Verdict::Approved,
            regression: Verdict::Approved,
        }));
        round.record_judge_submission(&judge, &family, vec![], Some(coverage))?;
    }
    Ok(round)
}

impl Trial {
    fn new() -> Res<Self> {
        let head = CommitSha::parse(&"b".repeat(40))?;
        let tree = TreeOid::parse(&"c".repeat(40))?;
        let request: AdmitRunRequest = serde_json::from_value(json!({
            "workspace_id":"ws","repo_id":"alpha","issue_uuid":A,"brief_revision":"rev",
            "base_sha":"a".repeat(40),"attempt":1,"correlation_id":"corr","policy_version":"v1",
            "title":"Conversions","goal":"Test contract","issue_requirements":{(A):["JSON"],(B):["CSV"]},
            "rigour":"standard","approval_ref":"apr-1","design_revision":"rev"
        }))?;
        let mut snap = RunSnapshot::new(
            RepoId::parse("alpha")?,
            RunId::parse("run-1")?,
            Rigour::Standard,
            head.clone(),
            tree.clone(),
            vec![ModelFamily::Claude, ModelFamily::OpenAi],
            vec![],
            BudgetConfig::default(),
        )?;
        snap.state = RunState::Completed;
        snap.minimum_rigour = Some(Rigour::Standard);
        snap.approval_ref = Some("apr-1".to_string().try_into()?);
        snap.delivery_scope = Some(Box::new(DeliveryScope {
            base_sha: request.context.base_sha.clone(),
            policy_version: "v1".into(),
            design_revision: "rev".into(),
            issues: serde_json::from_value(json!({(A):["JSON"],(B):["CSV"]}))?,
            verification: Verification::Feature,
        }));
        let binding = BoundRigourMetadata {
            minimum_rigour: Rigour::Standard,
            actual_rigour: Rigour::Standard,
            approval_ref: snap.approval_ref.clone(),
            design_revision: Some("rev".into()),
            delivery_scope: snap.delivery_scope.clone(),
            formal_proof: None,
            supersedes_approval_ref: None,
        };
        let proof = |kind: ProofKind,
                     ticket_id: Option<TicketId>,
                     commit_sha: CommitSha|
         -> Res<ProofRecord> {
            Ok(ProofRecord {
                ticket_id,
                kind,
                commit_sha,
                code_tree_oid: tree.clone(),
                actor: MemberName::parse("hub")?,
                passed: true,
                status: CheckStatus::Passed,
                summary: "passed".into(),
                output: None,
                duration_ms: 1,
                env_keys: vec![],
                inherited_from_baseline: false,
                created_at_utc: "2026-01-01T00:00:00Z".into(),
            })
        };
        for (id, req) in [("one", "JSON"), ("two", "CSV")] {
            let tid = TicketId::parse(id)?;
            let test = format!("tests/{id}.rs");
            let red = CommitSha::parse(&"d".repeat(40))?;
            let hash = "e".repeat(40);
            snap.tickets.push(serde_json::from_value(json!({
                "id":id,"title":id,"goal":id,"owned_paths":[id,test],"state":"merged","depends_on":[],
                "head_sha":head,"merged_sha":head,"revision_count":0,"covers_requirements":[req]
            }))?);
            snap.ticket_builders
                .insert(tid.clone(), MemberName::parse("builder")?);
            snap.current_spec_file_hashes
                .insert(test.clone(), hash.clone());
            snap.specs.push(serde_json::from_value(json!({
                "ticket_id":tid,"id":format!("spec-{id}"),"version":1,"author":"author","state":"locked",
                "commit_sha":red,"test_paths":[test],"non_goals":[],"locked_hashes":{(test):hash},
                "red_test":{"compiled":true,"total_tests":2,"failed_tests":1,"non_hollow":true,"detail":"failed"},
                "verdict":{"correctness":"pass","simplicity":"pass","scope_fit":"pass","reviewer":"review",
                    "reviewed_at_utc":"2026-01-01T00:00:00Z"}
            }))?);
            snap.proofs
                .push(proof(ProofKind::RedTest, Some(tid.clone()), red)?);
            snap.proofs
                .push(proof(ProofKind::FastCheck, Some(tid), head.clone())?);
        }
        snap.proofs
            .push(proof(ProofKind::FullCheck, None, head.clone())?);
        snap.proofs
            .push(proof(ProofKind::SpecTests, None, head.clone())?);
        snap.council = Some(accepted_round(head, tree)?);
        Ok(Self {
            snap,
            request,
            binding,
        })
    }

    fn view(&self, landed: bool) -> Res<ExecutionSnapshotReply> {
        Ok(ExecutionSnapshotReply {
            run_id: self.snap.run_id.clone(),
            state: ExecutionState::Completed,
            cursor: Cursor::try_from(0)?,
            leases: vec![],
            decisions: vec![],
            receipt: build_with_binding(
                &self.snap,
                &self.request.context.base_sha,
                landed,
                &self.request.issue_requirements,
                Some(&self.binding),
            ),
        })
    }
    fn delivered(&self, landed: bool) -> Res<bool> {
        Ok(self.view(landed)?.verified_for(
            &self.request,
            &self.snap.run_id,
            self.snap.run_root_head.as_ref().ok_or("head")?,
        ))
    }
}

#[tokio::test]
async fn accepted_multi_issue_delivery_survives_reopen_and_needs_landing() -> Res {
    let mut trial = Trial::new()?;
    let root = tempfile::tempdir()?;
    let path = root.path().join("run.db");
    let db = swarm_store::RunStore::open(&path).await?;
    db.save_snapshot(&trial.snap).await?;
    drop(db);
    trial.snap = swarm_store::RunStore::open(&path)
        .await?
        .load_snapshot()
        .await?
        .ok_or("snapshot")?;
    assert_eq!(trial.snap.delivery_blocker(), None);
    assert!(!trial.delivered(false)?);
    assert!(trial.delivered(true)?);
    let view = trial.view(true)?;
    let good = view.receipt.as_ref().ok_or("receipt")?;
    let q = good.quality.as_ref().ok_or("quality")?;
    assert_eq!(q.independent_tests.len(), 2);
    assert_eq!(q.reviewers.len(), 2);
    assert_eq!(q.verification, VerificationMethod::IndependentRed);
    for fault in 0..9 {
        let mut view = trial.view(true)?;
        let r = view.receipt.as_mut().ok_or("receipt")?;
        let q = r.quality.as_mut().ok_or("quality")?;
        match fault {
            0 => {
                r.issue_evidence.pop();
            }
            1 => {
                r.verdicts.pop();
            }
            2 => q.reviewers[1] = q.reviewers[0].clone(),
            3 => {
                q.independent_tests.pop();
            }
            4 => q.tested_head = trial.request.context.base_sha.clone(),
            5 => q.design_revision = Identifier::try_from("other".to_owned())?,
            6 => q.policy_version = Identifier::try_from("other".to_owned())?,
            7 => q.independent_tests[0].proof = q.independent_tests[1].proof.clone(),
            _ => r.quality = None,
        }
        assert!(
            !view.verified_for(&trial.request, &trial.snap.run_id, &good.result_sha),
            "fault {fault}"
        );
    }
    Ok(())
}

#[test]
fn legacy_subtest_recount_preserves_original_proof_and_refuses_stale_results() -> Res {
    use swarm_core::scheduler::{SchedulerEvent, WorkflowScheduler};
    use swarm_core::spec::RedTestEvidence;
    let mut t = Trial::new()?;
    let s = &mut t.snap;
    s.state = RunState::FinalVerification;
    let spec = &mut s.specs[0];
    let old = spec.test_paths[0].clone();
    let path = "test_one.py".to_owned();
    let hash = spec.locked_hashes.remove(&old).ok_or("hash")?;
    s.current_spec_file_hashes
        .insert(path.clone(), hash.clone());
    spec.locked_hashes.insert(path.clone(), hash);
    spec.test_paths = vec![path];
    let red = spec.red_test.as_mut().ok_or("red")?;
    red.failed_tests = 34;
    s.proofs[0].summary = "red test failed (exit 1) (2 tests, 34 failed, compiled: true)".into();
    let head = s.run_root_head.clone().ok_or("head")?;
    let retry = SchedulerEvent::UnittestRecounted {
        head: head.clone(),
        spec_id: spec.id.clone(),
        commit_sha: spec.commit_sha.clone(),
        code_tree_oid: s.proofs[0].code_tree_oid.clone(),
        failure_events: 34,
        evidence: RedTestEvidence {
            failed_tests: 1,
            ..red.clone()
        },
    };
    assert!(s.delivery_blocker().is_some());
    for fault in 0..15 {
        let mut prior = s.clone();
        let mut event = retry.clone();
        let SchedulerEvent::UnittestRecounted {
            evidence,
            failure_events,
            code_tree_oid,
            commit_sha,
            ..
        } = &mut event
        else {
            return Err("event".into());
        };
        match fault {
            0 => prior.state = RunState::Paused,
            1 => prior.current_spec_file_hashes.clear(),
            2 => prior.proofs[0].actor = MemberName::parse("author")?,
            3 => prior.proofs[0].inherited_from_baseline = true,
            4 => prior.proofs[0].passed = false,
            5 => prior.proofs[0].summary.clear(),
            6 => prior.run_root_head = None,
            7 => *code_tree_oid = TreeOid::parse(&"f".repeat(40))?,
            8 => *commit_sha = head.clone(),
            9 => *failure_events -= 1,
            10 => evidence.non_hollow = false,
            11 => evidence.total_tests += 1,
            12 => evidence.failed_tests = 0,
            13 => evidence.failed_tests = 3,
            _ => {
                prior.proofs.remove(0);
            }
        }
        let before = prior.specs.clone();
        assert!(
            WorkflowScheduler::advance(&mut prior, event).is_err(),
            "fault {fault}"
        );
        assert_eq!(prior.specs, before);
    }
    let proofs = s.proofs.clone();
    assert_eq!(WorkflowScheduler::advance(s, retry.clone())?, Vec::new());
    assert!(WorkflowScheduler::advance(s, retry).is_err());
    assert_eq!(s.proofs, proofs);
    let red = s.specs[0].red_test.as_ref().ok_or("recount")?;
    assert_eq!(red.failed_tests, 1);
    assert!(red.detail.contains("34 unittest failure events"));
    assert_eq!(s.delivery_blocker(), None);
    Ok(())
}

#[test]
fn dropped_tests_unreviewed_edits_and_duplicate_infrastructure_fail_closed() -> Res {
    for fault in 0..18 {
        let mut t = Trial::new()?;
        let s = &mut t.snap;
        let r = s.council.as_mut().ok_or("round")?;
        let c = r.judge_coverage.values_mut().next().ok_or("coverage")?;
        match fault {
            0 => c.assessments.record(None),
            1 => c.assessments.record(Some(Review {
                reuse: Verdict::Blocked,
                regression: Verdict::Approved,
                maintainability: Verdict::Approved,
            })),
            2 => s.current_spec_file_hashes.clear(),
            3 => s.specs[0].red_test = None,
            4 => s.specs[0].author = MemberName::parse("builder")?,
            5 => s.tickets[1].covers_requirements = vec!["JSON".into()],
            6 => s.proofs.swap(0, 1),
            7 => s.proofs[4].inherited_from_baseline = true,
            8 => s.run_root_head = Some(CommitSha::parse(&"f".repeat(40))?),
            9 => s.code_tree_oid = Some(TreeOid::parse(&"a".repeat(40))?),
            10 => c.reviewed_files.clear(),
            11 => r.degraded_single_family = true,
            12 => r.scope_disposition = Some(CouncilScopeDisposition::Scoped),
            13 => {
                s.proofs.pop();
            }
            14 => {
                s.tickets[1].covers_requirements.push("EXTRA".into());
            }
            15 => s
                .reduced_councils
                .push(swarm_core::controls::ReducedCouncilRecord {
                    round_id: r.id.clone(),
                    configured_judges: 3,
                    active_judges: 2,
                    dropped_judges: vec![],
                    degraded_single_family: false,
                }),
            16 => {
                s.delivery_scope
                    .as_mut()
                    .ok_or("scope")?
                    .issues
                    .insert("not-a-uuid".into(), vec!["NEW".into()]);
            }
            _ => s.specs[0].verdict = None,
        }
        assert!(s.delivery_refusal().is_some(), "apply fault {fault}");
        assert!(
            s.delivery_status().evidence_gap.is_some(),
            "status fault {fault}"
        );
        assert!(!t.delivered(true)?, "fault {fault}");
    }
    Ok(())
}

/// Q05-R1. Require every independent reviewer to pass every axis, even
/// when a later follow-up on the same diff looks clean.
#[test]
fn delivery_requires_each_independent_verdict() -> Res {
    for member in ["one", "two"] {
        for missing in ["all", "maintainability", "reuse", "regression"] {
            let mut trial = Trial::new()?;
            assert!(trial.delivered(true)?);
            let round = trial.snap.council.as_mut().ok_or("round")?;
            let vote = &mut round
                .judge_coverage
                .get_mut(&MemberName::parse(member)?)
                .ok_or("member")?
                .assessments;
            let mut review = Review {
                maintainability: Verdict::Approved,
                reuse: Verdict::Approved,
                regression: Verdict::Approved,
            };
            if missing == "all" {
                *vote = Assessments::default();
            } else {
                let clean = review;
                match missing {
                    "maintainability" => review.maintainability = Verdict::Blocked,
                    "reuse" => review.reuse = Verdict::Blocked,
                    _ => review.regression = Verdict::Blocked,
                }
                vote.record(Some(review));
                vote.record(Some(clean));
            }
            assert!(
                trial.snap.delivery_blocker().is_some(),
                "{member} {missing}"
            );
            assert!(!trial.delivered(true)?, "{member} {missing}");
        }
    }
    Ok(())
}

/// Q05-R2. A plausible receipt from a different set of original issues
/// cannot authorize this request, even when the total coverage is equal.
#[test]
fn delivery_requires_exact_issue_requirement_evidence() -> Res {
    let trial = Trial::new()?;
    let good = trial.view(true)?;
    let head = trial.snap.run_root_head.as_ref().ok_or("head")?;
    let run = &trial.snap.run_id;
    assert!(good.verified_for(&trial.request, run, head));
    for fault in 0..6 {
        let mut request = Trial::new()?.request;
        let a = request.context.issue_uuid.clone();
        match fault {
            0 => request.issue_requirements.clear(),
            1 => request.issue_requirements.retain(|k, _| k == &a),
            2 => {
                request.issue_requirements.insert(a, vec![]);
            }
            3 => {
                request
                    .issue_requirements
                    .insert(a, vec!["JSON".into(), "JSON".into()]);
            }
            4 => {
                request.issue_requirements =
                    serde_json::from_value(json!({(A):["CSV"],(B):["JSON"]}))?;
            }
            _ => {
                request.context.issue_uuid = "33333333-3333-4333-8333-333333333333"
                    .to_owned()
                    .try_into()?;
            }
        }
        assert!(!good.verified_for(&request, run, head), "fault {fault}");
    }
    Ok(())
}

/// Q05-R3. A follow-up commit invalidates sign-off even with an identical
/// tree. Repeating the checks alone must not resuscitate old votes.
#[test]
fn head_change_invalidates_all_delivery_approvals() -> Res {
    for same_tree in [true, false] {
        let mut trial = Trial::new()?;
        let old = trial.view(true)?;
        let head = CommitSha::parse(&"f".repeat(40))?;
        let tree = TreeOid::parse(&if same_tree { "c" } else { "e" }.repeat(40))?;
        trial.snap.run_root_head = Some(head.clone());
        trial.snap.code_tree_oid = Some(tree.clone());
        assert!(!old.verified_for(&trial.request, &trial.snap.run_id, &head));
        assert!(!trial.delivered(true)?);
        for index in 4..trial.snap.proofs.len() {
            let mut proof = trial.snap.proofs[index].clone();
            proof.commit_sha = head.clone();
            proof.code_tree_oid = tree.clone();
            trial.snap.proofs.push(proof);
        }
        assert!(trial.snap.delivery_blocker().is_some());
        assert!(!trial.delivered(true)?);
        let mut next = accepted_round(head, tree)?;
        next.id = "round-2".into();
        trial.snap.council = Some(next);
        assert_eq!(trial.snap.delivery_blocker(), None);
        assert!(!trial.delivered(false)?);
        assert!(trial.delivered(true)?);
    }
    Ok(())
}

#[test]
fn unchanged_extraction_uses_matching_positive_tests_without_a_fake_failure() -> Res {
    let mut t = Trial::new()?;
    let s = &mut t.snap;
    s.delivery_scope.as_mut().ok_or("scope")?.verification = Verification::Extraction {
        tests: BTreeMap::from([("tests/existing.rs".into(), "a".repeat(40))]),
    };
    t.binding.delivery_scope.clone_from(&s.delivery_scope);
    s.specs.clear();
    s.baseline = BaselineState::Passed;
    let mut before = s.proofs[4].clone();
    before.commit_sha = t.request.context.base_sha.clone();
    before.summary = format!("baseline{EQUIVALENCE}spec tests passed, 5 tests, 0 failed");
    s.proofs.push(before);
    s.proofs[5].summary = "spec tests passed, 5 tests, 0 failed".into();
    assert!(t.delivered(true)?);
    t.snap.proofs[5].summary = "spec tests passed, 4 tests, 0 failed".into();
    assert!(!t.delivered(true)?);
    Ok(())
}
