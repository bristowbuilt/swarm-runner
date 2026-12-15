//! Which model, driver, provider command and billing a member's next turn runs on, across
//! coordinator `switch_model` calls, quota failover and CLI `--model` / `--driver` overrides.

use crate::adapters::broker::SwarmBroker;
use crate::core::providers::{Billing, ModelsConfig, RoleModelTarget};
use crate::core::reasoning::ReasoningEffort;
use crate::core::types::{MemberName, RoleId};

/// Provider, driver, command, billing and effort one turn runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TurnTarget {
    pub(super) provider: String,
    pub(super) driver: String,
    pub(super) command: Vec<String>,
    pub(super) billing: Option<Billing>,
    pub(super) reasoning_effort: ReasoningEffort,
}

pub(super) struct TurnModel {
    driver_override: Option<String>,
    pub(super) current: String,
    last_stored: Option<String>,
    /// The role's target and the targets it falls back to, in order.
    chain: Vec<RoleModelTarget>,
    /// Where `current` sits in `chain`; `None` when the member runs a model off the list.
    pos: Option<usize>,
    role_effort: ReasoningEffort,
    target: TurnTarget,
    last_used: Option<TurnTarget>,
}

impl TurnModel {
    /// Starts on `model` (the CLI override or the member's assigned model) using the configured
    /// target that names it, else the role's own target.
    pub(super) fn new(
        cfg: &ModelsConfig,
        role: RoleId,
        driver_override: Option<String>,
        model: String,
        stored: Option<String>,
    ) -> Self {
        let role_target = cfg.resolve(role);
        let role_effort = cfg.effective_reasoning_effort(role);
        let mut this = Self {
            driver_override,
            current: model,
            last_stored: stored,
            chain: cfg.fallback_chain(&role_target),
            pos: None,
            role_effort,
            target: TurnTarget {
                provider: String::new(),
                driver: String::new(),
                command: Vec::new(),
                billing: None,
                reasoning_effort: role_effort,
            },
            last_used: None,
        };
        let start = this
            .lookup(cfg, &role_target)
            .unwrap_or_else(|| role_target.clone());
        this.target = this.target_from(&start);
        this
    }

    /// Moves to the entry after the current one in the role's fallback list, recording its
    /// model on the board. Returns that model, or `None` when the list is used up, the member
    /// runs a model off the list, or the board refuses the switch.
    pub(super) fn fail_over(&mut self, broker: &SwarmBroker, name: &MemberName) -> Option<String> {
        // With a CLI `--driver` override, entries for other tools can't run; skip them.
        let next = (self.pos? + 1..self.chain.len()).find(|&i| {
            self.driver_override
                .as_ref()
                .is_none_or(|d| *d == self.chain[i].driver)
        })?;
        let entry = self.chain[next].clone();
        broker.switch_model(name, None, &entry.model).ok()?;
        self.pos = Some(next);
        self.current.clone_from(&entry.model);
        self.last_stored = Some(entry.model.clone());
        self.target = self.target_from(&entry);
        Some(entry.model)
    }

    /// The target for `current`: its place in the role's fallback list, else
    /// [`resolve_member_turn_target`]: another role's target on this role's effort and billing,
    /// or a `[council].judges` entry with its own. Also records that place.
    fn lookup(
        &mut self,
        cfg: &ModelsConfig,
        role_target: &RoleModelTarget,
    ) -> Option<RoleModelTarget> {
        self.pos = self.chain.iter().position(|t| t.model == self.current);
        self.pos
            .map(|i| self.chain[i].clone())
            .or_else(|| resolve_member_turn_target(cfg, role_target, &self.current))
    }

    /// Picks up model switches made by the coordinator or by quota failover. Only a change in
    /// the stored model counts, so a CLI model override still wins at start. A model no
    /// configured target names keeps the driver and command the member already runs on.
    ///
    /// Returns the target for this turn and whether it differs from the previous turn's, in
    /// which case the caller must drop the session id and release the old warm process.
    pub(super) fn next_turn(
        &mut self,
        broker: &SwarmBroker,
        name: &MemberName,
        role: RoleId,
    ) -> (TurnTarget, bool) {
        let stored = member_model(broker, name);
        if stored != self.last_stored {
            if let Some(model) = stored.clone()
                && model != self.current
            {
                self.current = model;
                let cfg = broker.models_config();
                if let Some(t) = self.lookup(cfg, &cfg.resolve(role)) {
                    self.target = self.target_from(&t);
                }
            }
            self.last_stored = stored;
        }
        let changed = self
            .last_used
            .as_ref()
            .is_some_and(|prev| prev != &self.target);
        self.last_used = Some(self.target.clone());
        (self.target.clone(), changed)
    }

    /// Applies `t`, letting a CLI `--driver` override win: a target's command is only used when
    /// its driver is the overridden one, since another driver's command would run a different
    /// harness.
    fn target_from(&self, t: &RoleModelTarget) -> TurnTarget {
        let own = || TurnTarget {
            provider: t.provider.clone(),
            driver: t.driver.clone(),
            command: t.command.clone(),
            billing: t.billing,
            reasoning_effort: t.reasoning_effort.unwrap_or(self.role_effort),
        };
        match &self.driver_override {
            None => own(),
            Some(driver) if *driver == t.driver => own(),
            Some(driver) if *driver == self.target.driver => self.target.clone(),
            Some(driver) => TurnTarget {
                provider: String::new(),
                driver: driver.clone(),
                command: Vec::new(),
                billing: None,
                reasoning_effort: self.role_effort,
            },
        }
    }
}

/// The target a member's turn runs on when `model` is not in its role's fallback list
/// ([`ModelsConfig::configured_target_for_member`]); `None` when nothing configured names it.
///
/// - Another role's or the defaults' target (`cfg.configured_target(role_target, model)` is
///   `Some`): its effort is dropped (`reasoning_effort` `None`, so the member's own role effort
///   applies) and its billing replaced by `role_target.billing`, so a switch never moves a
///   subscription role onto a key.
/// - A `[council].judges` entry (only `configured_target_for_member` names the model): the
///   judge's own `reasoning_effort` and `billing` are kept as configured.
pub fn resolve_member_turn_target(
    cfg: &ModelsConfig,
    role_target: &RoleModelTarget,
    model: &str,
) -> Option<RoleModelTarget> {
    if let Some(t) = cfg.configured_target(role_target, model) {
        return Some(RoleModelTarget {
            reasoning_effort: None,
            billing: role_target.billing,
            ..t.clone()
        });
    }
    cfg.configured_target_for_member(role_target, model)
}

pub(super) fn member_model(broker: &SwarmBroker, name: &MemberName) -> Option<String> {
    broker
        .list_members()
        .ok()?
        .into_iter()
        .find(|m| &m.name == name)
        .map(|m| m.model)
}
