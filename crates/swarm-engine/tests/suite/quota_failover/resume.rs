use super::*;
use crate::support::ReleaseOnDrop;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approved_probe_keeps_recovery_and_delivery_retries() -> Res<()> {
    for choice in [Some("rerun"), Some("Approve & Re-run")] {
        let attempts = AtomicUsize::new(0);
        let (h, run) = launch(&ALL[..3], true, Rigour::Standard, move |req| {
            if blind(req) && req.driver == DriverKind::ClaudeCli {
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => return Ok(quota(req)),
                    1 => return Err(DriverError::Protocol("stream closed".into())),
                    2 => {
                        let mut empty = respond(req, &Script::default())?;
                        empty.final_text.clear();
                        return Ok(empty);
                    }
                    _ => {}
                }
            }
            respond(req, &Script::default())
        })
        .await?;
        let card = wait_env_card(&h, &run).await?;
        approve_card(&h.engine, &run, &card, choice).await?;
        let turns = done(&h, &run).await?;
        let calls: Vec<_> = turns
            .iter()
            .filter(|r| blind(r) && r.driver == DriverKind::ClaudeCli)
            .collect();
        assert_eq!(calls.len(), 4);
        assert!(
            calls[3]
                .prompt
                .contains("previous turn ended without a response")
        );
        h.engine.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parked_quota_failure_rotates_after_resume() -> Res<()> {
    let release = Arc::new(AtomicBool::new(false));
    let _guard = ReleaseOnDrop::set_true(Arc::clone(&release));
    let wait = Arc::clone(&release);
    let (h, run) = launch(ALL, true, Rigour::Standard, move |req| {
        if blind(req) && req.driver == DriverKind::ClaudeCli {
            tokio::task::block_in_place(|| {
                while !wait.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            return Ok(quota(req));
        }
        respond(req, &Script::default())
    })
    .await?;
    h.wait_until(&run, |_| {
        h.mock
            .requests()
            .iter()
            .any(|r| blind(r) && r.driver == DriverKind::ClaudeCli)
    })
    .await?;
    h.engine.pause_run(&run, Actor::Owner).await?;
    release.store(true, Ordering::SeqCst);
    h.wait_until(&run, |s| {
        s.held.iter().any(|a| {
            matches!(
                a,
                swarm_core::scheduler::SchedulerAction::StartBlindCouncil { judges, .. }
                    if judges.iter().any(|(_, family)| *family == ModelFamily::Claude)
            )
        })
    })
    .await?;
    h.engine.resume_run(&run, Actor::Owner).await?;
    let turns = done(&h, &run).await?;
    assert!(
        turns
            .iter()
            .any(|r| blind(r) && r.driver == DriverKind::PiRpc)
    );
    Ok(())
}
