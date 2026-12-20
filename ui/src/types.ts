// Wire types for the swarm-app Hub HTTP + WebSocket API. Keep 1-for-1 with crates/swarm-app.

export type ModelFamily = "claude" | "open_ai" | "gemini" | "deep_seek" | { other: string };

export function formatModelFamily(family: ModelFamily): string {
  return typeof family === "string" ? family : family.other;
}

export type Rigour = "tweak" | "fast" | "standard" | "formal";
export type RunState =
  | "planning"
  | "running"
  | "final_verification"
  | "blind_council"
  | "paused"
  | "completed"
  | "cancelled";
export type PauseReason = "budget_exceeded" | "gate_override_pending" | "council_escalated" | "owner_requested" | "agent_requested" | "environment_fault" | "plan_review_pending";
export type TicketState =
  | "waiting_deps"
  | "spec_authoring"
  | "spec_review"
  | "building"
  | "diff_review"
  | "merge_queued"
  | "merged"
  | "cancelled";

export interface ApiError {
  error: string;
  code: string;
}

export interface Health {
  ok: boolean;
  service: string;
  version: string;
  hub_home: string;
  active_runs: number;
}

export interface HubRepoEntry {
  id: string;
  name: string;
  path: string;
  default_base_branch: string;
  github_enabled: boolean;
  created_at_utc: string;
}

export interface HubRunEntry {
  id: string;
  repo_id: string;
  title: string;
  goal: string;
  rigour: Rigour;
  state: RunState;
  base_branch: string;
  base_sha: string;
  run_branch: string;
  run_root_path: string;
  max_cost_usd: number | null;
  max_turns_per_worker: number;
  total_input_tokens: number;
  total_output_tokens: number;
  total_cost_usd: number | null;
  created_at_utc: string;
  updated_at_utc: string;
  finished_at_utc: string | null;
  applied_at_utc: string | null;
}

export interface Ticket {
  id: string;
  title: string;
  goal: string;
  state: TicketState;
  owned_paths: string[];
  depends_on: string[];
  acceptance_scenarios: string[];
  base_sha: string | null;
  head_sha: string | null;
  merged_sha: string | null;
  revision_count: number;
}

export interface SpecRecord {
  id: string;
  ticket_id: string;
  version: number;
  author: string;
  commit_sha: string;
  test_paths: string[];
  non_goals: string[];
  state: "draft" | "reviewing" | "locked" | "superseded";
}

export type ProofKind =
  | "full_check"
  | "fast_check"
  | "spec_tests"
  | "red_test"
  | "diff_signoff"
  | { project_check: string };

export interface ProofRecord {
  ticket_id: string | null;
  kind: ProofKind;
  commit_sha: string;
  code_tree_oid: string;
  actor: string;
  passed: boolean;
  // How the check ended; `missing_tool` and `environment_failure` are environment faults.
  status: "passed" | "failed" | "missing_tool" | "environment_failure";
  summary: string;
  // Tail of what the check printed; the snapshot keeps it only for failed checks.
  output?: string | null;
  duration_ms?: number;
  // Environment variable names passed to the check subprocess (names only, never values).
  env_keys?: string[];
  // True when this final failure matches a failure recorded as known on the untouched base commit.
  inherited_from_baseline?: boolean;
  created_at_utc: string;
}

export interface ReviewCoverage {
  files_to_review: string[];
  reviewed_files: string[];
  generated_files: string[];
  ignored_unshown_claims?: string[];
}

export interface FailureSignature {
  kind: ProofKind;
  failed_commands: string[];
  failed_stages?: string[];
  failed_tests: string[];
  output_lines: string[];
  truncated?: boolean;
  unparsed?: boolean;
}

export interface BaselineFailure {
  step: string;
  signature: FailureSignature;
  summary: string;
  output_excerpt?: string | null;
}

export type BaselineState =
  | { status: "pending" }
  | { status: "passed" }
  | { status: "failed"; failure: BaselineFailure }
  | { status: "proceeded"; failures: BaselineFailure[] };

export interface CouncilFinding {
  id: number;
  judge_member: string;
  judge_family: ModelFamily;
  severity: "P0" | "P1" | "P2";
  file_path: string;
  summary: string;
  auditor: string | null;
  audit_verdict: "confirmed" | "false_positive" | "out_of_scope" | null;
  audit_note: string | null;
}

export interface DroppedJudge {
  member: string;
  family: ModelFamily;
  reason?: string | null;
}

export interface ReducedCouncilRecord {
  round_id: string;
  configured_judges: number;
  active_judges: number;
  dropped_judges: DroppedJudge[];
  degraded_single_family: boolean;
}

export type ModelTarget =
  | { kind: "role"; name: "coordinator" | "spec_author" | "builder" | "verifier" }
  | { kind: "lens"; name: "plan_review" | "spec_review" | "diff_review" | "blind_judge" | "trace_audit" }
  | { kind: "member"; name: string };

export interface ModelReassignmentInput {
  target?: ModelTarget | null;
  driver?: string | null;
  provider: string;
  model: string;
  override_family_rule?: boolean;
  reason?: string | null;
}

export interface ModelReassignment {
  target: ModelTarget;
  driver: string;
  provider: string;
  model: string;
  family: ModelFamily;
  family_rule_override?: string | null;
  actor: string;
  reason?: string | null;
  created_at_utc: string;
}

export interface EffectiveModelEntry {
  driver: string;
  provider: string;
  model: string;
  family: ModelFamily;
  reassigned: boolean;
}

export interface WaivedCheckSummary {
  gate_id: string;
  card_id: string | null;
  code_tree_oid: string | null;
  note: string | null;
}

export interface RunControlsView {
  role_models: Record<string, EffectiveModelEntry>;
  lens_models?: Record<string, EffectiveModelEntry>;
  member_models: Record<string, EffectiveModelEntry>;
  model_reassignments: ModelReassignment[];
  waived_checks: WaivedCheckSummary[];
  reduced_councils: ReducedCouncilRecord[];
}

export interface CouncilRound {
  id: string;
  head_sha: string;
  code_tree_oid: string;
  fix_round: number;
  max_fix_rounds: number;
  expected_judges: [string, ModelFamily][];
  submitted_judges: string[];
  degraded_single_family: boolean;
  status: "judging" | "auditing" | "fixing" | "passed" | "escalated";
  findings: CouncilFinding[];
  dropped_judges?: DroppedJudge[];
  judge_coverage?: Record<string, ReviewCoverage>;
}

export type DecisionKind = "gate_override" | "budget_pause" | "council_escalation" | "environment_fault" | "plan_review";
export type DecisionStatus = "pending" | "approved" | "rejected";

export interface DecisionCard {
  id: string;
  run_id: string;
  kind: DecisionKind;
  gate_id: string | null;
  code_tree_oid: string | null;
  title: string;
  body: string;
  options: string[];
  status: DecisionStatus;
  resolution_choice: string | null;
  resolution_note: string | null;
  // Environment-fault and incomplete-coverage council cards: steps approving re-runs.
  reruns?: { step: string; action: unknown; title?: string; detail?: string }[];
}

export interface Usage {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cost_usd: number | null;
  duration_ms: number;
}

export interface SpecRequirement { id: string; summary: string; source: string; }
export interface SpecInvariant { id: string; rule: string; source: string; }
export interface SpecPattern { existing_path: string; pattern: string; }
export interface RunSpecBrief {
  requirements: SpecRequirement[];
  invariants: SpecInvariant[];
  existing_patterns: SpecPattern[];
  non_goals: string[];
}

export interface RunSnapshot {
  repo_id: string;
  run_id: string;
  rigour: Rigour;
  state: RunState;
  pause_reason: PauseReason | null;
  paused_from: RunState | null;
  tickets: Ticket[];
  specs: SpecRecord[];
  proofs: ProofRecord[];
  council: CouncilRound | null;
  decisions: DecisionCard[];
  required_project_checks: string[];
  healthy_families: ModelFamily[];
  budget: {
    max_cost_usd: number | null;
    max_turns_per_worker: number;
    max_concurrent_agent_turns: number;
    max_concurrent_build_jobs: number;
    max_council_fix_rounds: number | null;
    turn_timeout_minutes?: number | null;
    judge_turn_timeout_minutes?: number | null;
    turn_inactivity_minutes?: number | null;
  };
  usage: Usage;
  run_root_head: string | null;
  code_tree_oid: string | null;
  unreviewed_commits: number;
  changed_file_count: number;
  completed_council_fix_rounds: number;
  cli_override_reason: string | null;
  verify_sandbox_override?: "enforced" | "off" | null;
  model_reassignments?: ModelReassignment[];
  reduced_councils?: ReducedCouncilRecord[];
  baseline?: BaselineState;
  initial_max_turns_per_worker?: number | null;
  peak_member_turns?: number;
  unreported_cost_turns?: number;
  spec_brief?: RunSpecBrief | null;
}

export interface MemberRecord {
  name: string;
  role: "coordinator" | "spec_author" | "builder" | "verifier";
  lens: "plan_review" | "spec_review" | "diff_review" | "blind_judge" | "trace_audit" | null;
  blinded: boolean;
  ticket_id: string | null;
  provider: string;
  model: string;
  worktree_path: string | null;
  state: "waiting" | "working" | "paused" | "retired";
  session_id: string | null;
  turns_used: number;
}

export interface BoardMessage {
  seq: number;
  channel: string;
  sender: string;
  body: string;
  created_at_utc: string;
}

export type TurnStatus = "completed" | "timed_out" | "stalled" | "cancelled" | "quota_exhausted" | { failed: string };

export interface TurnUsageRow {
  id?: number;
  member: string;
  role?: string | null;
  ticket_id: string | null;
  provider: string;
  model: string;
  usage: Usage;
  outcome: TurnStatus;
  final_text?: string;
  error_message?: string | null;
  review_coverage?: ReviewCoverage | null;
  created_at_utc: string;
}

export interface LaunchRunResponse {
  run_id: string;
  max_cost_usd?: number | null;
  cost_ceiling_note?: string | null;
}

export interface RunSnapshotResponse {
  run: HubRunEntry;
  snapshot: RunSnapshot;
  members: MemberRecord[];
  messages: BoardMessage[];
  turn_usage: TurnUsageRow[];
  council_rounds: CouncilRound[];
  controls?: RunControlsView;
  budget_notice?: string | null;
}

export type StepRecord =
  | { kind: "proof"; id: string; proof: ProofRecord }
  | { kind: "turn"; id: string; turn: TurnUsageRow };

export interface StepsResponse {
  steps: StepRecord[];
  controls?: RunControlsView;
}

export interface ApplyResult {
  kind: "fast_forwarded" | "merged";
  target_branch: string;
  head_sha: string;
}

export interface PullRequestInfo {
  number: number;
  url: string;
  title: string;
  state: string;
  head_ref: string;
  base_ref: string;
  head_sha: string;
  mergeable: "MERGEABLE" | "CONFLICTING" | "UNKNOWN";
  is_draft: boolean;
}

export interface HubDecisionEntry {
  card: DecisionCard;
  created_at_utc: string;
  resolved_at_utc: string | null;
}

export interface ResolveDecisionBody {
  approved: boolean;
  choice?: string | null;
  note?: string | null;
  new_max_cost_usd?: number | null;
  new_max_turns_per_worker?: number | null;
  reassign?: ModelReassignmentInput | null;
  drop_judge?: string | null;
}

export interface PrBabysitterRecord {
  id: string;
  repo_id: string;
  run_id: string | null;
  pr_number: number;
  head_sha: string;
  base_branch: string;
  state: "watching" | "fixing" | "ready" | "merged" | "closed" | "failed";
  fix_rounds_used: number;
  max_fix_rounds: number;
  last_error: string | null;
  updated_at_utc: string;
}

export interface GcReport {
  scanned_runs: number;
  removed_dirs: string[];
  pruned_worktrees: string[];
  deleted_branches: string[];
  kept_branches: string[];
}

export interface ProviderHealth {
  driver: string;
  binary: string;
  path: string | null;
  version: string | null;
  available: boolean;
  detail: string;
}

export interface DoctorBaselineReport {
  commit_sha: string;
  code_tree_oid: string;
  status: "passed" | "failed" | "missing_tool" | "environment_failure";
  verdict: string;
  summary: string;
  output?: string | null;
  duration_ms: number;
  env_keys?: string[];
  failure_signature?: FailureSignature | null;
}

export interface DoctorResponse {
  git_version: string | null;
  git_ok: boolean;
  providers: ProviderHealth[];
  hub_home: string;
  live_runs: number;
  sandbox_backend: string;
  declared_path?: string;
  repo_jigs: string[] | null;
  baseline?: DoctorBaselineReport | null;
}

export type DomainEventName =
  | "run_state_changed"
  | "member_updated"
  | "ticket_state_changed"
  | "decision_opened"
  | "decision_resolved"
  | "usage_recorded"
  | "run_completed"
  | "run_error"
  | "step_rerun_requested"
  | "model_reassigned"
  | "council_reduced"
  | "lagged";

export interface DomainEvent {
  event: DomainEventName;
  run_id: string;
  [key: string]: unknown;
}
