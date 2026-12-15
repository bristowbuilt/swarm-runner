//! Pure flat-schema MCP tool definitions for `hub_repos` (with `create`) and `hub_blueprints`.

use serde_json::{Value, json};

pub(super) fn tool_hub_repos() -> Value {
    super::tool_def(
        "hub_repos",
        "List, register, create (greenfield git init + register), remove, inspect state, or view git diff for repositories in the local Swarm Runner Hub.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "register", "create", "remove", "state", "diff"], "description": "Repository operation to execute." },
                "repo_id": { "type": "string", "description": "Registered repository ID (optional if default --repo or repo_path is provided)." },
                "repo_path": { "type": "string", "description": "Local filesystem path of the repository (required for register/create, optional resolver for other actions)." },
                "name": { "type": "string", "description": "Optional project/display name when action is create." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

pub(super) fn tool_hub_blueprints() -> Value {
    super::tool_def(
        "hub_blueprints",
        "Create, inspect, update, adversarially challenge, address findings on, lock, materialize into wave briefs, or dismiss Architecture Blueprints.",
        &json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "get", "update", "challenge", "address_findings", "lock", "materialize", "dismiss"],
                    "description": "Blueprint workshop action to execute."
                },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "blueprint_id": { "type": "string", "description": "Target blueprint ID (required for get, update, challenge, address_findings, lock, materialize, dismiss)." },
                "spec_json": { "type": "string", "description": "JSON-serialized BlueprintSpec string (required for create and update)." },
                "feedback": { "type": "string", "description": "Optional owner guidance note for address_findings." },
                "force": { "type": "boolean", "description": "Allow locking an unchallenged or blocker-failing blueprint." },
                "apply_to_disk": { "type": "boolean", "description": "Write .swarm.toml and .swarm/specs/<slug>.md to disk on clean local repos during materialize." },
                "commit_bootstrap": { "type": "boolean", "description": "Create one bootstrap commit for applied blueprint files during materialize." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}
