//! Which model, driver and provider command a member's next turn runs on, across coordinator
//! `switch_model` calls, quota failover and CLI `--model` / `--driver` overrides.

use crate::adapters::broker::SwarmBroker;
use crate::core::providers::{ModelsConfig, RoleModelTarget};
use crate::core::types::{MemberName, RoleId};

/// Driver and command one turn runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TurnTarget {
    pub(super) driver: String,
    pub(super) command: Vec<String>,
}

pub(super) struct TurnModel {
    driver_override: Option<String>,
    pub(super) current: String,
    last_stored: Option<String>,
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
        let mut this = Self {
            driver_override,
            current: model,
            last_stored: stored,
            target: TurnTarget {
                driver: String::new(),
                command: Vec::new(),
            },
            last_used: None,
        };
        let role_target = cfg.resolve(role);
        let start = configured_target(cfg, &role_target, &this.current).unwrap_or(&role_target);
        this.target = this.target_from(start);
        this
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
                let role_target = cfg.resolve(role);
                if let Some(t) = configured_target(cfg, &role_target, &self.current) {
                    self.target = self.target_from(t);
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
        match &self.driver_override {
            None => TurnTarget {
                driver: t.driver.clone(),
                command: t.command.clone(),
            },
            Some(driver) if *driver == t.driver => TurnTarget {
                driver: driver.clone(),
                command: t.command.clone(),
            },
            Some(driver) if *driver == self.target.driver => self.target.clone(),
            Some(driver) => TurnTarget {
                driver: driver.clone(),
                command: Vec::new(),
            },
        }
    }
}

pub(super) fn member_model(broker: &SwarmBroker, name: &MemberName) -> Option<String> {
    broker
        .list_members()
        .ok()?
        .into_iter()
        .find(|m| &m.name == name)
        .map(|m| m.model)
}

/// The configured target that runs `model`: the role's own target first, then the defaults and
/// other roles, so a failover model such as `opus` runs on the driver configured for it.
fn configured_target<'a>(
    cfg: &'a ModelsConfig,
    role_target: &'a RoleModelTarget,
    model: &str,
) -> Option<&'a RoleModelTarget> {
    std::iter::once(role_target)
        .chain(std::iter::once(&cfg.defaults))
        .chain(cfg.roles.values())
        .find(|t| t.model == model)
}
