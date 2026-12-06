//! Order within a Batch, set on the Board: a staged brief can start after another one, and the
//! launch sends that as `depends_on`.

use crate::audit_t12_run_view::page;

/// Three briefs of one repository, all staged in a Batch, and `change(id, after)` to pick.
const STAGED: &str = r"run(`repos = [{ id: 'r', name: 'shop' }];
  boardCards = ['b1', 'b2', 'b3'].map((id, i) => ({ id, repo_id: 'r', repo_name: 'shop', column: 'plan',
    kind: 'brief', title: 'Job ' + (i + 1), subtitle: '', badge: '', target_tab: 'advisor' }));
  boardFilterRepo = 'all'; batchStagingMode = true;
  for (const id of ['b1', 'b2', 'b3']) toggleCampaignBrief(id, 'r', 'shop', true);`);
  const grid = doc.getElementById('kanban-grid');
  const pick = id => grid.querySelectorAll('[data-batch-after]').find(p => p.dataset.batchAfter === id);
  const offered = id => pick(id) ? pick(id).querySelectorAll('option').map(o => o.getAttribute('value')) : null;
  const chosen = id => pick(id).querySelectorAll('option').filter(o => o.hasAttribute('selected')).map(o => o.getAttribute('value'));
  const change = (id, after) => { const p = pick(id); p.value = after; for (const fn of grid._l.get('change')) fn({ target: p }); };
  let posted = null;
  ctx.fetch = async (url, opts) => { posted = { url: String(url), body: JSON.parse(opts.body) }; return { ok: false, status: 500, text: async () => 'stop here', json: async () => ({}) }; };";

#[test]
fn a_staged_brief_can_start_after_another_and_the_launch_says_so() {
    let out = page(&format!(
        r"{STAGED}
  out.before = offered('b2');
  change('b2', 'b1');
  change('b3', 'b2');
  out.chosen = [chosen('b2'), chosen('b3')];
  // Nothing may wait on something that already waits on it.
  out.b1 = offered('b1');
  out.b2 = offered('b2');
  // Picking an order is not a click on the card: the brief stays in the Batch.
  await clickEl(pick('b3'));
  out.stillStaged = run('selectedCampaignBriefIds.has(`b3`)');
  await run('launchSelectedCampaign()');
  out.posted = posted;"
    ));
    assert_eq!(out["before"], serde_json::json!(["", "b1", "b3"]));
    assert_eq!(out["chosen"], serde_json::json!([["b1"], ["b2"]]));
    assert_eq!(out["b1"], serde_json::Value::Null, "b2 and b3 wait on b1");
    assert_eq!(out["b2"], serde_json::json!(["", "b1"]), "b3 waits on b2");
    assert_eq!(out["stillStaged"], true);
    assert_eq!(out["posted"]["url"], "/api/repos/r/briefs/launch-group");
    assert_eq!(
        out["posted"]["body"],
        serde_json::json!({
            "brief_ids": ["b1", "b2", "b3"],
            "depends_on": { "b2": ["b1"], "b3": ["b2"] }
        })
    );
}

#[test]
fn a_brief_put_back_in_the_batch_does_not_bring_back_a_loop() {
    let out = page(&format!(
        r"{STAGED}
  change('b1', 'b3');
  change('b2', 'b1');
  // b1 leaves: its own order and the one pointing at it are forgotten.
  run('toggleCampaignBrief(`b1`, `r`, `shop`, false)');
  change('b3', 'b2');
  run('toggleCampaignBrief(`b1`, `r`, `shop`, true)');
  out.b1 = chosen('b1');
  out.pickers = ['b1', 'b2', 'b3'].map(id => Boolean(pick(id)));
  await run('launchSelectedCampaign()');
  out.order = posted.body.depends_on;"
    ));
    assert_eq!(out["b1"], serde_json::json!([]));
    // No brief is left without a choice it could still make.
    assert_eq!(out["pickers"], serde_json::json!([true, true, true]));
    assert_eq!(out["order"], serde_json::json!({ "b3": ["b2"] }));
}

#[test]
fn an_order_is_dropped_with_the_brief_it_points_at_and_can_be_cleared() {
    let out = page(&format!(
        r"{STAGED}
  change('b2', 'b1');
  change('b3', 'b2');
  // b3 is told to start right away again; b1 leaves the Batch, so b2 waits on nothing.
  change('b3', '');
  run('toggleCampaignBrief(`b1`, `r`, `shop`, false)');
  out.b2 = chosen('b2');
  await run('launchSelectedCampaign()');
  out.posted = posted.body;
  // A cleared Batch forgets its order.
  run('clearCampaignSelection()');
  out.left = run('batchStartsAfter.size');"
    ));
    assert_eq!(out["b2"], serde_json::json!([]));
    assert_eq!(
        out["posted"],
        serde_json::json!({ "brief_ids": ["b2", "b3"], "depends_on": {} })
    );
    assert_eq!(out["left"], 0);
}
