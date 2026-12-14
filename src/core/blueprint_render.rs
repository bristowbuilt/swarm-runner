use std::fmt::Write as _;

use super::blueprint_types::{
    BlueprintKind, BlueprintSpec, BlueprintTicketDraft, SynthesizedBlueprintBrief,
};
use crate::core::types::RepoPosture;

/// Renders a deterministic, valid `.swarm.toml` matching `ProjectConfig` schema.
pub fn render_blueprint_toml(spec: &BlueprintSpec) -> String {
    let posture = match (spec.kind, spec.rules.posture) {
        (BlueprintKind::Greenfield, _) | (_, RepoPosture::Greenfield) => "greenfield",
        (BlueprintKind::Feature, RepoPosture::Brownfield) => "brownfield",
    };
    let clean_title: String = spec
        .title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = format!("# Generated from Blueprint: {clean_title}\n[project]\n");
    let _ = writeln!(out, "name = {}", toml_quote(&spec.slug));
    let _ = writeln!(out, "posture = {}", toml_quote(posture));
    let _ = writeln!(
        out,
        "proof_tier = {}",
        toml_quote(spec.rules.proof_tier.as_str())
    );
    let _ = writeln!(out, "domains = {}", toml_str_array(&spec.rules.domains));
    if let Some(arch) = &spec.rules.architecture {
        let _ = writeln!(out, "architecture = {}", toml_quote(arch));
    }
    let _ = writeln!(
        out,
        "jigs = {}\n\n[boundaries]",
        toml_str_array(&spec.rules.jigs)
    );
    if spec.rules.layers.is_empty() {
        out.push_str("layers = []\n");
    } else {
        out.push_str("layers = [\n");
        for l in &spec.rules.layers {
            let _ = writeln!(
                out,
                "  {{ name = {}, paths = {}, pure = {} }},",
                toml_quote(&l.name),
                toml_str_array(&l.paths),
                l.pure
            );
        }
        out.push_str("]\n");
    }
    let _ = writeln!(
        out,
        "allowed_edges = {}",
        toml_edge_array(&spec.rules.allowed_edges)
    );
    let _ = writeln!(
        out,
        "forbidden_edges = {}",
        toml_edge_array(&spec.rules.forbidden_edges)
    );
    let _ = writeln!(
        out,
        "forbidden_core_imports = {}",
        toml_str_array(&spec.rules.forbidden_core_imports)
    );
    if spec.rules.max_file_lines.is_some() || spec.rules.max_files_per_worker.is_some() {
        out.push_str("\n[blast_radius]\n");
        if let Some(lines) = spec.rules.max_file_lines {
            let _ = writeln!(out, "max_file_lines = {lines}");
        }
        if let Some(files) = spec.rules.max_files_per_worker {
            let _ = writeln!(out, "max_files_per_worker = {files}");
        }
    }
    out
}

/// Renders a durable `.swarm/specs/<slug>.md` architecture specification document.
pub fn render_blueprint_markdown(spec: &BlueprintSpec) -> String {
    let mut out = format!(
        "# {}\n\n- **Slug**: `{}` | **Kind**: `{}` | **Proof Tier**: `{}`\n\n",
        spec.title.trim(),
        spec.slug,
        spec.kind.as_str(),
        spec.rules.proof_tier.as_str()
    );
    if !spec.summary.trim().is_empty() {
        let _ = writeln!(out, "## Summary\n{}\n", spec.summary.trim());
    }
    let _ = writeln!(out, "## Problem\n{}\n", spec.problem.trim());
    write_bullets(&mut out, "Goals", &spec.goals);
    write_bullets(&mut out, "Non-Goals", &spec.non_goals);
    let _ = writeln!(
        out,
        "## Architecture Overview\n{}\n",
        spec.architecture_overview.trim()
    );
    if !spec.rules.layers.is_empty() {
        out.push_str("### Layers\n");
        for l in &spec.rules.layers {
            let purity = if l.pure { "pure" } else { "impure" };
            let _ = writeln!(
                out,
                "- **{}** ({purity}, `{}`): {}",
                l.name,
                l.paths.join("`, `"),
                l.responsibility.trim()
            );
        }
        out.push('\n');
    }
    write_bullets(&mut out, "Contracts", &spec.contracts);
    write_bullets(&mut out, "Invariants", &spec.invariants);
    let _ = writeln!(
        out,
        "## Verification Plan\n{}\n\n## Planned Tickets",
        spec.verification_plan.trim()
    );
    for tk in sorted_tickets(&spec.tickets) {
        let deps = if tk.depends_on.is_empty() {
            "none".to_owned()
        } else {
            tk.depends_on.join(", ")
        };
        let _ = writeln!(
            out,
            "- **{}** (Wave {} — {}): {} | paths: `{}` | depends_on: {deps}",
            tk.key,
            tk.wave,
            tk.title.trim(),
            tk.goal.trim(),
            tk.owned_paths.join("`, `")
        );
    }
    out
}

/// Synthesizes wave-ordered self-contained briefs from `spec.tickets`, optionally embedding
/// `.swarm/specs/<slug>.md` and `.swarm.toml` into Wave 1's root ticket.
pub fn synthesize_blueprint_briefs(
    spec: &BlueprintSpec,
    embed_config_in_wave1: bool,
) -> Vec<SynthesizedBlueprintBrief> {
    let toml_doc = embed_config_in_wave1.then(|| render_blueprint_toml(spec));
    let md_doc = embed_config_in_wave1.then(|| render_blueprint_markdown(spec));
    sorted_tickets(&spec.tickets)
        .into_iter()
        .enumerate()
        .map(|(idx, tk)| {
            let mut goal = format!(
                "Blueprint `{}` ({}) — Ticket `{}` (Wave {}):\n\n{}\n\n",
                spec.slug,
                spec.title.trim(),
                tk.key,
                tk.wave,
                tk.goal.trim()
            );
            write_bullets(&mut goal, "Owned Paths", &tk.owned_paths);
            if !tk.depends_on.is_empty() {
                let _ = writeln!(goal, "## Depends On\n- {}\n", tk.depends_on.join(", "));
            }
            write_bullets(&mut goal, "Contracts", &spec.contracts);
            write_bullets(&mut goal, "Invariants", &spec.invariants);
            let _ = writeln!(
                goal,
                "## Verification Plan\n{}\n",
                spec.verification_plan.trim()
            );
            if idx == 0
                && let (Some(t), Some(m)) = (&toml_doc, &md_doc)
            {
                let _ = writeln!(
                    goal,
                    "## Bootstrap Files\n\n### `.swarm.toml`\n```toml\n{t}```\n\n### `.swarm/specs/{}.md`\n```markdown\n{m}```",
                    spec.slug
                );
            }
            SynthesizedBlueprintBrief {
                ticket_key: tk.key.clone(),
                wave: tk.wave,
                title: tk.title.clone(),
                goal,
                depends_on_keys: tk.depends_on.clone(),
                locked_decisions: tk.locked_decisions.clone(),
                proof_tier: tk.proof_tier,
                workflow_mode: tk.workflow_mode,
            }
        })
        .collect()
}

fn sorted_tickets(tickets: &[BlueprintTicketDraft]) -> Vec<&BlueprintTicketDraft> {
    let mut indexed: Vec<(usize, &BlueprintTicketDraft)> = tickets.iter().enumerate().collect();
    indexed.sort_by_key(|(idx, tk)| (tk.wave, *idx));
    indexed.into_iter().map(|(_, tk)| tk).collect()
}

fn write_bullets(out: &mut String, heading: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "## {heading}");
    for item in items.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "- {item}");
    }
    out.push('\n');
}

fn toml_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_str_array(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| toml_quote(s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn toml_edge_array(edges: &[[String; 2]]) -> String {
    if edges.is_empty() {
        return "[]".to_owned();
    }
    let mut out = String::from("[\n");
    for [from, to] in edges {
        let _ = writeln!(out, "  [{}, {}],", toml_quote(from), toml_quote(to));
    }
    out.push(']');
    out
}
