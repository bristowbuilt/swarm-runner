use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::types::{MemberName, MemberState, ProofTier, RoleId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignOffMode {
    /// Explicit human sign-off on high-level invariants.
    Interactive,
    /// Independent reviewer sign-off (`Reviewer != SpecAuthor != Builder`).
    Autonomous,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantSignOff {
    pub mode: SignOffMode,
    pub approver: String,
    pub approved_at_utc: String,
}

/// 3-Layer Verification Stack status (`L1` Invariants, `L2` Backtest, `L3` Mutation + E2E/Visual QA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerStatus {
    Pending,
    Pass,
    Fail,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationStack {
    pub l1_invariants: LayerStatus,
    pub l2_empirical_backtest: LayerStatus,
    pub l3_mutation_and_e2e: LayerStatus,
    pub mutation_kill_rate_pct: Option<u8>,
}

impl Default for VerificationStack {
    fn default() -> Self {
        Self {
            l1_invariants: LayerStatus::Pending,
            l2_empirical_backtest: LayerStatus::Pending,
            l3_mutation_and_e2e: LayerStatus::Pending,
            mutation_kill_rate_pct: None,
        }
    }
}

/// State of a PDD specification unit tracked by the harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PddSpec {
    pub spec_id: String,
    pub tier: ProofTier,
    pub author: MemberName,
    pub invariants_summary: Vec<String>,
    pub locked_paths: Vec<String>,
    pub locked_commit: Option<String>,
    pub sign_off: Option<InvariantSignOff>,
    pub assigned_builders: Vec<MemberName>,
    pub verification: VerificationStack,
    /// Runs the spec's tests; at lock it must fail against the outlines (else the spec is hollow).
    #[serde(default)]
    pub test_command: Option<String>,
    /// Builds the spec and outlines; at lock it must succeed before `test_command` runs.
    #[serde(default)]
    pub build_command: Option<String>,
}

impl PddSpec {
    pub fn new(
        spec_id: String,
        tier: ProofTier,
        author: MemberName,
        invariants_summary: Vec<String>,
        locked_paths: Vec<String>,
    ) -> Self {
        Self {
            spec_id,
            tier,
            author,
            invariants_summary,
            locked_paths,
            locked_commit: None,
            sign_off: None,
            assigned_builders: Vec::new(),
            verification: VerificationStack::default(),
            test_command: None,
            build_command: None,
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked_commit.is_some()
    }

    /// Record high-level invariant sign-off. In autonomous mode, approver MUST NOT be the Spec Author
    /// or any assigned Builder.
    pub fn record_sign_off(&mut self, sign_off: InvariantSignOff) -> Result<(), CoreError> {
        // A locked spec keeps the approver it was locked with.
        if self.is_locked() {
            return Err(CoreError::InvalidConfig(format!(
                "PDD spec '{}' is locked; its sign-off cannot be replaced",
                self.spec_id
            )));
        }
        if sign_off.mode == SignOffMode::Autonomous {
            if sign_off.approver == self.author.as_str() {
                return Err(CoreError::PddRoleConflict {
                    member: self.author.clone(),
                    existing: RoleId::SpecAuthor,
                    attempted: RoleId::Reviewer,
                });
            }
            if let Some(builder) = self
                .assigned_builders
                .iter()
                .find(|b| b.as_str() == sign_off.approver)
            {
                return Err(CoreError::PddRoleConflict {
                    member: builder.clone(),
                    existing: RoleId::Builder,
                    attempted: RoleId::Reviewer,
                });
            }
        }
        self.sign_off = Some(sign_off);
        Ok(())
    }

    /// Verify that a candidate builder is strictly distinct from the spec author and reviewer.
    pub fn assign_builder(&mut self, builder: MemberName) -> Result<(), CoreError> {
        if builder == self.author {
            return Err(CoreError::PddRoleConflict {
                member: builder,
                existing: RoleId::SpecAuthor,
                attempted: RoleId::Builder,
            });
        }
        if self
            .sign_off
            .as_ref()
            .is_some_and(|so| so.approver == builder.as_str())
        {
            return Err(CoreError::PddRoleConflict {
                member: builder,
                existing: RoleId::Reviewer,
                attempted: RoleId::Builder,
            });
        }
        if !self.assigned_builders.contains(&builder) {
            self.assigned_builders.push(builder);
        }
        Ok(())
    }

    /// Attempt to lock this spec at `commit_sha`.
    /// Fails closed unless high-level invariant sign-off is present (when `tier.requires_pdd()`).
    pub fn lock(&mut self, commit_sha: String) -> Result<(), CoreError> {
        // The lock pins the proof files at one commit; moving it would hide later edits to them.
        if self.is_locked() {
            return Err(CoreError::InvalidConfig(format!(
                "PDD spec '{}' is already locked",
                self.spec_id
            )));
        }
        if self.tier.requires_pdd() && self.sign_off.is_none() {
            return Err(CoreError::PddSignOffMissing {
                spec_id: self.spec_id.clone(),
            });
        }
        self.locked_commit = Some(commit_sha);
        Ok(())
    }
}

/// Authorize revising, superseding, or withdrawing an existing PDD spec.
///
/// Locked specs are strictly immutable for every caller. Unlocked specs may be mutated only by
/// their original author, another `spec-author`, or the coordinator — never by builders or
/// reviewing/read-only roles.
pub fn authorize_unlocked_spec_mutation(
    existing: &PddSpec,
    actor: &MemberName,
    actor_role: Option<RoleId>,
    action: &'static str,
) -> Result<(), CoreError> {
    if existing.is_locked() {
        return Err(CoreError::InvalidConfig(format!(
            "PDD spec '{}' is already locked at {} and cannot be modified, superseded, or withdrawn; submit a new spec_id if a locked spec must be replaced",
            existing.spec_id,
            existing.locked_commit.as_deref().unwrap_or("locked")
        )));
    }
    if actor_role == Some(RoleId::Builder) || existing.assigned_builders.contains(actor) {
        return Err(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action,
            reason: format!(
                "builder '@{actor}' cannot {action} PDD spec '{}'",
                existing.spec_id
            ),
        });
    }
    if actor.is_coordinator() || actor == &existing.author || actor_role == Some(RoleId::SpecAuthor)
    {
        return Ok(());
    }
    Err(CoreError::PermissionDenied {
        actor: actor.as_str().to_owned(),
        action,
        reason: format!(
            "only the spec author ('@{}'), another spec-author, or the coordinator may {action} unlocked PDD spec '{}'",
            existing.author, existing.spec_id
        ),
    })
}

/// Minimal pure member role/state summary used to decide whether autonomous Phase 1 work
/// is still progressing or human sign-off attention is genuinely required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MemberStatusSummary {
    pub role: RoleId,
    pub state: MemberState,
}

/// Pure decision context for [`spec_needs_human_signoff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PddSignoffContext<'a> {
    /// Whether the spec already has a `locked_commit`.
    pub is_locked: bool,
    /// Whether the spec already has an invariant `sign_off` recorded.
    pub has_sign_off: bool,
    /// Active sign-off policy (`Interactive` vs `Autonomous`).
    pub sign_off_mode: SignOffMode,
    /// Whether an unresolved `@human` / `@owner` board post awaits human input.
    pub has_unresolved_human_escalation: bool,
    /// Current swarm roster roles and lifecycle states.
    pub members: &'a [MemberStatusSummary],
}

/// Pure rule deciding whether a PDD spec currently requires human sign-off attention.
///
/// Universal laws:
/// - Returns `false` (autonomous Phase 1 in progress or already satisfied — NOT needing human
///   sign-off) when:
///   1. `is_locked` or `has_sign_off` is `true`, OR
///   2. `sign_off_mode != SignOffMode::Interactive` AND `!has_unresolved_human_escalation` AND
///      (any Phase 1 member with role `SpecAuthor` | `SpecChallenger` | `Reviewer` | `Coordinator`
///      has `MemberState::Working`, OR any non-`Killed` `Reviewer` exists in `members`).
/// - Returns `true` (genuinely needs human sign-off) when:
///   `!is_locked && !has_sign_off` AND (`sign_off_mode == SignOffMode::Interactive` OR
///   `has_unresolved_human_escalation` OR no Phase 1 member is `Working` and no non-`Killed`
///   `Reviewer` exists on the swarm).
pub fn spec_needs_human_signoff(ctx: &PddSignoffContext<'_>) -> bool {
    if ctx.is_locked || ctx.has_sign_off {
        return false;
    }
    if ctx.sign_off_mode == SignOffMode::Interactive || ctx.has_unresolved_human_escalation {
        return true;
    }
    let phase1_working = ctx.members.iter().any(|m| {
        matches!(
            m.role,
            RoleId::SpecAuthor | RoleId::SpecChallenger | RoleId::Reviewer | RoleId::Coordinator
        ) && m.state == MemberState::Working
    });
    let has_live_reviewer = ctx
        .members
        .iter()
        .any(|m| m.role == RoleId::Reviewer && m.state != MemberState::Killed);
    !(phase1_working || has_live_reviewer)
}

/// Mechanical separation-of-duties guard across any two roles on the same unit.
pub fn validate_role_separation(
    member: &MemberName,
    existing_roles: &[RoleId],
    attempted: RoleId,
) -> Result<(), CoreError> {
    for &existing in existing_roles {
        let conflicts = matches!(
            (existing, attempted),
            (
                RoleId::Builder,
                RoleId::SpecAuthor
                    | RoleId::SpecChallenger
                    | RoleId::Reviewer
                    | RoleId::SeamReviewer
                    | RoleId::Challenger
                    | RoleId::VisualCritic
                    | RoleId::Qa
                    | RoleId::FormalVerifier
                    | RoleId::Tester
            ) | (
                RoleId::SpecAuthor
                    | RoleId::SpecChallenger
                    | RoleId::Reviewer
                    | RoleId::SeamReviewer
                    | RoleId::Challenger
                    | RoleId::VisualCritic
                    | RoleId::Qa
                    | RoleId::FormalVerifier
                    | RoleId::Tester,
                RoleId::Builder
            ) | (RoleId::SpecAuthor, RoleId::SpecChallenger)
                | (RoleId::SpecChallenger, RoleId::SpecAuthor)
        );
        if conflicts {
            return Err(CoreError::PddRoleConflict {
                member: member.clone(),
                existing,
                attempted,
            });
        }
    }
    Ok(())
}

/// Pure git-diff locked-spec checker: verifies that none of `changed_files` match any locked path
/// or simple glob pattern (`*` / `**` / prefix directory).
pub fn verify_locked_spec_unchanged(
    locked_patterns: &[String],
    changed_files: &[String],
) -> Result<(), CoreError> {
    let mut violations = Vec::new();
    for changed in changed_files {
        let norm_changed = normalize_rel_path(changed);
        if locked_patterns
            .iter()
            .any(|pat| matches_simple_glob(&normalize_rel_path(pat), &norm_changed))
        {
            violations.push(changed.clone());
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(CoreError::PddLockedSpecModified { paths: violations })
    }
}

fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

/// Simple deterministic glob matcher supporting `*`, `**`, and directory prefixes (`tests/specs/`).
pub fn matches_simple_glob(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    if let Some(dir_prefix) = pattern.strip_suffix('/') {
        return path == dir_prefix || path.starts_with(pattern);
    }
    glob_match_slice(pattern.as_bytes(), path.as_bytes())
}

fn glob_match_slice(pat: &[u8], text: &[u8]) -> bool {
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;

    while t < text.len() {
        if p + 1 < pat.len() && pat[p] == b'*' && pat[p + 1] == b'*' {
            let mut next_p = p + 2;
            let slash = next_p < pat.len() && pat[next_p] == b'/';
            if slash {
                next_p += 1;
            }
            // Try matching 0 or more path characters with `**`; after `**/` the
            // remainder must begin at a segment boundary.
            for k in t..=text.len() {
                if slash && k > 0 && text[k - 1] != b'/' {
                    continue;
                }
                if glob_match_slice(&pat[next_p..], &text[k..]) {
                    return true;
                }
            }
            return false;
        }
        if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if let Some(sp) = star_p {
            // Single `*` does not cross `/`.
            if text[star_t] == b'/' {
                return false;
            }
            star_t += 1;
            t = star_t;
            p = sp + 1;
        } else {
            return false;
        }
    }

    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str) -> MemberName {
        MemberName::parse_any(name).unwrap_or_else(|_| unreachable!())
    }

    fn spec() -> PddSpec {
        PddSpec::new(
            "auth-invariants".to_owned(),
            ProofTier::Stateful,
            m("spec-author"),
            vec!["Token expiry is strictly monotonic".to_owned()],
            vec!["tests/pdd_invariants.rs".to_owned()],
        )
    }

    #[test]
    fn spec_locks_on_reviewer_approval_alone() {
        let mut spec = spec();
        assert_eq!(
            spec.lock("abc123".to_owned()),
            Err(CoreError::PddSignOffMissing {
                spec_id: "auth-invariants".to_owned(),
            })
        );
        let sign_off = InvariantSignOff {
            mode: SignOffMode::Autonomous,
            approver: "reviewer".to_owned(),
            approved_at_utc: "2026-11-28T00:00:00Z".to_owned(),
        };
        assert_eq!(spec.record_sign_off(sign_off), Ok(()));
        assert_eq!(spec.lock("abc123".to_owned()), Ok(()));
        assert!(spec.is_locked());
    }

    #[test]
    fn approver_cannot_become_builder() {
        for mode in [SignOffMode::Autonomous, SignOffMode::Interactive] {
            let mut spec = spec();
            let sign_off = InvariantSignOff {
                mode,
                approver: "rev".to_owned(),
                approved_at_utc: "2026-11-28T00:00:00Z".to_owned(),
            };
            assert_eq!(spec.record_sign_off(sign_off), Ok(()));
            assert!(spec.assign_builder(m("rev")).is_err(), "{mode:?}");
            assert!(spec.assign_builder(m("spec-author")).is_err());
            assert_eq!(spec.assign_builder(m("builder")), Ok(()));
        }
    }

    #[test]
    fn spec_json_with_legacy_probe_records_still_loads() {
        // Shape written to `pdd_specs` before the vacuity battery was retired.
        let legacy = r#"{
            "spec_id": "auth-invariants",
            "tier": "stateful",
            "author": "spec-author",
            "invariants_summary": ["Token expiry is strictly monotonic"],
            "locked_paths": ["tests/pdd_invariants.rs"],
            "locked_commit": null,
            "sign_off": null,
            "probes": {
                "dummy": {
                    "kind": "dummy",
                    "challenger": "spec-challenger",
                    "seed": 42,
                    "command": "cargo test",
                    "outcome": "rejected_by_spec",
                    "evidence": "log"
                }
            },
            "assigned_builders": [],
            "verification": {
                "l1_invariants": "pending",
                "l2_empirical_backtest": "pending",
                "l3_mutation_and_e2e": "pending",
                "mutation_kill_rate_pct": null
            }
        }"#;
        let loaded = serde_json::from_str::<PddSpec>(legacy).map_err(|e| e.to_string());
        assert_eq!(loaded, Ok(spec()));
    }

    #[test]
    fn locked_spec_glob_catches_modifications() {
        let locked = vec![
            "tests/*acceptance*.rs".to_owned(),
            "tests/pdd/**".to_owned(),
        ];
        assert!(verify_locked_spec_unchanged(&locked, &["src/core/board.rs".to_owned()]).is_ok());
        assert!(verify_locked_spec_unchanged(&locked, &["tests/pdd/auth.rs".to_owned()]).is_err());
        assert!(
            verify_locked_spec_unchanged(&locked, &["tests/auth_acceptance_test.rs".to_owned()])
                .is_err()
        );
    }

    #[test]
    fn authorize_unlocked_spec_mutation_enforces_lock_and_role_rules() {
        let mut locked = spec();
        let so = InvariantSignOff {
            mode: SignOffMode::Autonomous,
            approver: "reviewer".to_owned(),
            approved_at_utc: "2026-11-28T00:00:00Z".to_owned(),
        };
        assert_eq!(locked.record_sign_off(so), Ok(()));
        assert_eq!(locked.lock("deadbeef".to_owned()), Ok(()));
        for (actor, role) in [
            (m("spec-author"), Some(RoleId::SpecAuthor)),
            (MemberName::coordinator(), Some(RoleId::Coordinator)),
            (m("builder-1"), Some(RoleId::Builder)),
        ] {
            for action in ["revise_spec", "supersede_spec", "withdraw_spec"] {
                assert!(matches!(
                    authorize_unlocked_spec_mutation(&locked, &actor, role, action),
                    Err(CoreError::InvalidConfig(ref msg)) if msg.contains("deadbeef")
                ));
            }
        }
        let mut unlocked = spec();
        assert_eq!(unlocked.assign_builder(m("assigned-dev")), Ok(()));
        for (actor, role) in [
            (m("builder-1"), Some(RoleId::Builder)),
            (m("assigned-dev"), None),
            (m("reviewer"), Some(RoleId::Reviewer)),
            (m("scout-1"), Some(RoleId::Scout)),
            (m("outsider"), None),
        ] {
            assert!(matches!(
                authorize_unlocked_spec_mutation(&unlocked, &actor, role, "withdraw_spec"),
                Err(CoreError::PermissionDenied { .. })
            ));
        }
        for (actor, role) in [
            (m("spec-author"), Some(RoleId::SpecAuthor)),
            (m("spec-author-2"), Some(RoleId::SpecAuthor)),
            (MemberName::coordinator(), Some(RoleId::Coordinator)),
        ] {
            assert_eq!(
                authorize_unlocked_spec_mutation(&unlocked, &actor, role, "revise_spec"),
                Ok(())
            );
        }
    }
}
