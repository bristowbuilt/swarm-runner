//! Wraps a `DriverExecutor` so owner-configured `[env]` additions (`passthrough` variables and
//! extra `path` directories) reach every agent turn without modifying `swarm-drivers` or
//! `supervisor.rs`. `swarm-sandbox::build_sandboxed_command` clears the inherited environment
//! and applies the base allowlist + these explicit additions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::config::EnvConfig;
use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_drivers::{BoxFuture, DriverError, DriverExecutor};
use tokio::sync::watch;

pub(crate) type RunEnvMap = Arc<Mutex<HashMap<RunId, EnvConfig>>>;

pub(crate) struct EnvInjectingDriver {
    inner: Arc<dyn DriverExecutor>,
    run_envs: RunEnvMap,
}

impl EnvInjectingDriver {
    pub(crate) fn new(inner: Arc<dyn DriverExecutor>, run_envs: RunEnvMap) -> Self {
        Self { inner, run_envs }
    }

    fn apply_owner_env(&self, req: &TurnRequest) -> Option<TurnRequest> {
        let cfg = self
            .run_envs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&req.run_id)
            .cloned()?;
        if cfg.path.is_empty() && cfg.passthrough.is_empty() {
            return None;
        }
        let mut updated = req.clone();
        if !cfg.path.is_empty() && !updated.env.contains_key("PATH") {
            updated
                .env
                .insert("PATH".to_owned(), swarm_sandbox::declared_path(&cfg.path));
        }
        for name in &cfg.passthrough {
            let key = name.trim();
            if !key.is_empty()
                && !updated.env.contains_key(key)
                && let Ok(val) = std::env::var(key)
            {
                updated.env.insert(key.to_owned(), val);
            }
        }
        Some(updated)
    }
}

impl DriverExecutor for EnvInjectingDriver {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        timeout: Duration,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        let updated = self.apply_owner_env(request);
        Box::pin(async move {
            match updated {
                Some(req) => self.inner.execute_turn(&req, timeout, cancel).await,
                None => self.inner.execute_turn(request, timeout, cancel).await,
            }
        })
    }

    fn touch_activity(&self, run_id: &RunId, member: &MemberName) {
        self.inner.touch_activity(run_id, member);
    }

    fn release_member<'a>(
        &'a self,
        run_id: &'a RunId,
        member: &'a MemberName,
    ) -> BoxFuture<'a, ()> {
        self.inner.release_member(run_id, member)
    }

    fn release_run<'a>(&'a self, run_id: &'a RunId) -> BoxFuture<'a, ()> {
        self.run_envs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(run_id);
        self.inner.release_run(run_id)
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.run_envs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.inner.shutdown()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use swarm_core::ids::{MemberName, RunId};
    use swarm_core::ports::{TurnOutcome, TurnRequest};
    use swarm_drivers::{BoxFuture, DriverError, DriverExecutor};
    use tokio::sync::watch;

    use super::EnvInjectingDriver;

    #[derive(Default)]
    struct RecordingDriver(Mutex<Vec<(String, String)>>);

    impl DriverExecutor for RecordingDriver {
        fn execute_turn<'a>(
            &'a self,
            _request: &'a TurnRequest,
            _timeout: Duration,
            _cancel: watch::Receiver<bool>,
        ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
            Box::pin(async { Err(DriverError::Protocol("unused".to_owned())) })
        }

        fn release_member<'a>(
            &'a self,
            run_id: &'a RunId,
            member: &'a MemberName,
        ) -> BoxFuture<'a, ()> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((run_id.as_str().to_owned(), member.as_str().to_owned()));
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn release_member_forwards_to_inner_driver() -> Result<(), Box<dyn std::error::Error>> {
        let inner = Arc::new(RecordingDriver::default());
        let wrapped = EnvInjectingDriver::new(
            Arc::clone(&inner) as Arc<dyn DriverExecutor>,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let run = RunId::parse("run-1")?;
        let member = MemberName::parse("fix-council-1")?;
        wrapped.release_member(&run, &member).await;
        assert_eq!(
            *inner.0.lock().unwrap_or_else(PoisonError::into_inner),
            vec![("run-1".to_owned(), "fix-council-1".to_owned())]
        );
        Ok(())
    }
}
