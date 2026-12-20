// Repo, PR babysitter, GC, and doctor wire types for the swarm-app Hub API.
import type { FailureSignature } from "./types";

export interface HubRepoEntry {
  id: string;
  name: string;
  path: string;
  default_base_branch: string;
  github_enabled: boolean;
  auto_land_pr: boolean;
  auto_babysit_pr: boolean;
  created_at_utc: string;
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
