//! `TurnLimiter` caps concurrent turns globally and per provider.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use swarm_drivers::TurnLimiter;

#[derive(Default)]
struct Gauge {
    now: AtomicUsize,
    peak: AtomicUsize,
}

impl Gauge {
    fn enter(&self) {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.now.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_turns_respect_global_and_provider_limits()
-> Result<(), Box<dyn std::error::Error>> {
    let limiter = Arc::new(TurnLimiter::new(3).with_provider_limit("Codex", 1));
    let global = Arc::new(Gauge::default());
    let codex = Arc::new(Gauge::default());
    let mut tasks = Vec::new();
    for i in 0..12 {
        let (limiter, global, codex) = (
            Arc::clone(&limiter),
            Arc::clone(&global),
            Arc::clone(&codex),
        );
        let provider = if i % 2 == 0 { "codex" } else { "claude" };
        tasks.push(tokio::spawn(async move {
            let permit = limiter.acquire(provider).await?;
            global.enter();
            if provider == "codex" {
                codex.enter();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            if provider == "codex" {
                codex.leave();
            }
            global.leave();
            drop(permit);
            Ok::<(), swarm_drivers::DriverError>(())
        }));
    }
    for task in tasks {
        task.await??;
    }
    assert_eq!(
        global.peak.load(Ordering::SeqCst),
        3,
        "global limit reached, never exceeded"
    );
    assert_eq!(
        codex.peak.load(Ordering::SeqCst),
        1,
        "per-provider limit holds"
    );
    assert_eq!(limiter.available(), 3, "permits released on drop");
    Ok(())
}

#[test]
fn zero_limits_are_raised_to_one() {
    let limiter = TurnLimiter::new(0);
    assert_eq!(limiter.max_turns(), 1);
    assert_eq!(TurnLimiter::default().max_turns(), 8);
}
