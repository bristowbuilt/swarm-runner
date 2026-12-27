use super::{ALL, COACH, ENG, Env, Res, ST, json, pol, tla};

pub(super) async fn optional_ref_does_not_erase_a_design_floor() -> Res<()> {
    for actor in [ENG, COACH] {
        let e = Env::open(ST, &["RigourFloor"], ALL, true).await?;
        let policy = pol(ST, false, 1);
        let mut record = e.apr("strict", "v2", "formal", Some(&tla("RigourFloor")));
        record["workspace_id"] = json!(actor[0]);
        record["require_approval_ref"] = json!(false);
        let mut other = e.apr("weak", "v1", "standard", None);
        other["workspace_id"] = json!(actor[0]);
        other["require_approval_ref"] = json!(false);
        e.cfg(actor, &policy, &json!({"strict":record,"weak":other}), 1)?;
        assert!(e.mcp("lower", "standard").await.is_err());
        for (mode, selection) in [(ST, None), (None, None), (ST, Some(("weak", "v1")))] {
            e.deny(actor, e.req(actor, "lower", mode, selection))
                .await?;
        }
        e.assert_clean().await?;
        e.svc.shutdown().await;
    }
    Ok(())
}

/// The server processes the real MCP request, then can never deliver its
/// answer. The caller can learn the result only via durable claim readback.
pub(super) async fn drop_mcp_reply(env: &Env, args: &serde_json::Value) -> Res<()> {
    use axum::http::{HeaderMap, header::AUTHORIZATION};
    use swarm_app::{AppError, serve_hub_session};
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        format!("SwarmDispatcher {}", ENG[2]).parse()?,
    );
    let message = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"admit_run_v1","arguments":args}});
    let (reader, writer) = tokio::io::duplex(1);
    drop(reader);
    let error = serve_hub_session(
        &env.local(),
        format!("{message}\n").as_bytes(),
        writer,
        Some(headers),
    )
    .await
    .err()
    .ok_or("reply unexpectedly delivered")?;
    assert!(
        matches!(error, AppError::Io(ref e) if e.kind()==std::io::ErrorKind::BrokenPipe),
        "{error:?}"
    );
    Ok(())
}
