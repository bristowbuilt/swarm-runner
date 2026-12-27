use super::{Fixture, ResultTest, RunState, parked};
use crate::runtime::fence;

// All reads begin on the single-threaded runtime before the loop can
// finish rotating its fence. A decision read must never overwrite the new
// generation with an older cleanup-only owner.
#[tokio::test]
async fn immediate_decision_reads_share_one_startup_lease() -> ResultTest {
    let mut f = Fixture::open(false).await?;
    let id = parked(&f).await?;
    for _ in 0..3 {
        let before = f.hub().scoped_owner(id.clone()).await?.ok_or("no lease")?;
        f.restart().await?;
        let ctx = f.engine.live(&id).await?;
        let (first, second, third) = tokio::join!(
            fence::resume(&ctx),
            fence::resume(&ctx),
            fence::resume(&ctx)
        );
        first?;
        second?;
        third?;
        let after = f
            .hub()
            .scoped_owner(id.clone())
            .await?
            .ok_or("lost lease")?;
        assert_eq!(after.fence, before.fence + 1);
        assert_eq!(fence::lease(&ctx)?, after);
        assert_eq!(ctx.snap().state, RunState::Paused);
    }
    f.stop().await
}
