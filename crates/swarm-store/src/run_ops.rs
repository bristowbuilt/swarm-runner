//! `RunStore` operational tables: members, turn usage, board messages, events.

use rusqlite::{Row, params};
use swarm_core::council::ReviewCoverage;
use swarm_core::ids::MemberName;
use swarm_core::ports::DomainEvent;
use swarm_core::types::{MemberRecord, UsageMetrics};

use crate::codec::{Cols, enc, enc_opt, int, json, query_all, query_opt, real};
use crate::error::StoreError;
use crate::hub::expect_one;
use crate::models::{BoardMessage, MemberSessionRow, StoredEvent, TurnUsageRow};
use crate::run::RunStore;

const MEMBER_COLS: &str = "name, role, verifier_lens, blinded, ticket_id, provider, model, \
    worktree_path, state, session_id, session_cost_usd, turns_used, auth_token";
const USAGE_COLS: &str = "member_name, ticket_id, provider, model, input_tokens, \
    output_tokens, cache_read_tokens, cost_usd, duration_ms, outcome, created_at, role, \
    final_text, error_message, review_coverage_json";

impl RunStore {
    pub async fn upsert_member(&self, row: &MemberSessionRow) -> Result<(), StoreError> {
        let MemberSessionRow {
            record: m,
            auth_token,
            session_cost_usd: raw_cost,
        } = row.clone();
        let _ = real(Some(raw_cost), "session_cost_usd")?;
        if raw_cost < 0.0 {
            return Err(StoreError::ConstraintViolation(format!(
                "session_cost_usd={raw_cost} is negative"
            )));
        }
        let session_cost_usd = if m.session_id.is_some() {
            raw_cost
        } else {
            0.0
        };
        self.db
            .write(move |conn| {
                conn.execute(
                    &format!(
                        "INSERT INTO members ({MEMBER_COLS}) VALUES \
                         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
                         ON CONFLICT(name) DO UPDATE SET role = excluded.role, \
                         verifier_lens = excluded.verifier_lens, blinded = excluded.blinded, \
                         ticket_id = excluded.ticket_id, provider = excluded.provider, \
                         model = excluded.model, worktree_path = excluded.worktree_path, \
                         state = excluded.state, session_id = excluded.session_id, \
                         session_cost_usd = CASE \
                           WHEN excluded.session_id IS NULL THEN 0.0 \
                           ELSE excluded.session_cost_usd \
                         END, \
                         turns_used = excluded.turns_used, auth_token = excluded.auth_token"
                    ),
                    params![
                        m.name.as_str(),
                        enc(&m.role)?,
                        enc_opt(m.lens.as_ref())?,
                        m.blinded,
                        m.ticket_id.as_ref().map(swarm_core::ids::TicketId::as_str),
                        m.provider,
                        m.model,
                        m.worktree_path,
                        enc(&m.state)?,
                        m.session_id,
                        session_cost_usd,
                        m.turns_used,
                        auth_token,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn get_member(
        &self,
        name: &MemberName,
    ) -> Result<Option<MemberSessionRow>, StoreError> {
        let name = name.as_str().to_owned();
        self.db
            .read(move |conn| {
                let sql = format!("SELECT {MEMBER_COLS} FROM members WHERE name = ?1");
                query_opt(conn, &sql, [name], member_from_row)
            })
            .await
    }

    /// Resolves an MCP bearer token to its member.
    pub async fn get_member_by_token(
        &self,
        auth_token: &str,
    ) -> Result<Option<MemberSessionRow>, StoreError> {
        let token = auth_token.to_owned();
        self.db
            .read(move |conn| {
                let sql = format!("SELECT {MEMBER_COLS} FROM members WHERE auth_token = ?1");
                query_opt(conn, &sql, [token], member_from_row)
            })
            .await
    }

    /// All members in first-registration order.
    pub async fn list_members(&self) -> Result<Vec<MemberSessionRow>, StoreError> {
        self.db
            .read(|conn| {
                let sql = format!("SELECT {MEMBER_COLS} FROM members ORDER BY rowid");
                query_all(conn, &sql, [], member_from_row)
            })
            .await
    }

    pub async fn update_member_session(
        &self,
        name: &MemberName,
        session_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let (name, session) = (name.as_str().to_owned(), session_id.map(str::to_owned));
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE members SET session_id = ?2, \
                     session_cost_usd = CASE \
                       WHEN session_id IS NOT NULL AND session_id = ?2 THEN session_cost_usd \
                       ELSE 0.0 \
                     END \
                     WHERE name = ?1",
                    params![name, session],
                )?;
                expect_one(changed, "member", name)
            })
            .await
    }

    /// Appends one turn's usage; returns its row id.
    pub async fn record_turn_usage(&self, row: &TurnUsageRow) -> Result<i64, StoreError> {
        let row = row.clone();
        let u = &row.usage;
        let values = (
            int(u.input_tokens, "input_tokens")?,
            int(u.output_tokens, "output_tokens")?,
            int(u.cache_read_tokens, "cache_read_tokens")?,
            real(u.cost_usd, "cost_usd")?,
            int(u.duration_ms, "duration_ms")?,
            enc(&row.outcome)?,
            enc_opt(row.role.as_ref())?,
        );
        let coverage_json = row.review_coverage.as_ref().map(json).transpose()?;
        self.db
            .write(move |conn| {
                conn.execute(
                    &format!(
                        "INSERT INTO turn_usage ({USAGE_COLS}) VALUES \
                         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
                    ),
                    params![
                        row.member.as_str(),
                        row.ticket_id
                            .as_ref()
                            .map(swarm_core::ids::TicketId::as_str),
                        row.provider,
                        row.model,
                        values.0,
                        values.1,
                        values.2,
                        values.3,
                        values.4,
                        values.5,
                        row.created_at_utc,
                        values.6,
                        row.final_text,
                        row.error_message,
                        coverage_json,
                    ],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await
    }

    /// Attaches review coverage to an already-recorded `turn_usage` step row.
    pub async fn set_turn_review_coverage(
        &self,
        id: i64,
        coverage: &ReviewCoverage,
    ) -> Result<(), StoreError> {
        let coverage_json = json(coverage)?;
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE turn_usage SET review_coverage_json = ?2 WHERE id = ?1",
                    params![id, coverage_json],
                )?;
                expect_one(changed, "turn_usage", id.to_string())
            })
            .await
    }

    /// Every turn's usage row in order. Without `with_text` each `final_text` is left
    /// empty and never read, so a listing does not load up to 32 KB per turn.
    pub async fn list_turn_usage(&self, with_text: bool) -> Result<Vec<TurnUsageRow>, StoreError> {
        self.db
            .read(move |conn| {
                let cols = if with_text {
                    USAGE_COLS.to_owned()
                } else {
                    USAGE_COLS.replace("final_text", "'' AS final_text")
                };
                let sql = format!("SELECT id, {cols} FROM turn_usage ORDER BY id");
                query_all(conn, &sql, [], usage_from_row)
            })
            .await
    }

    /// One turn's full row (`turn-<id>`), final text included.
    pub async fn get_turn_usage(&self, id: i64) -> Result<Option<TurnUsageRow>, StoreError> {
        self.db
            .read(move |conn| {
                let sql = format!("SELECT id, {USAGE_COLS} FROM turn_usage WHERE id = ?1");
                query_opt(conn, &sql, [id], usage_from_row)
            })
            .await
    }

    /// Appends a board message; returns its `seq`.
    pub async fn post_message(
        &self,
        channel: &str,
        sender: &str,
        body: &str,
        created_at_utc: &str,
    ) -> Result<i64, StoreError> {
        let args = [channel, sender, body, created_at_utc].map(str::to_owned);
        self.db
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO messages (channel, sender, body, created_at) \
                     VALUES (?1, ?2, ?3, ?4)",
                    args,
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await
    }

    /// Messages in `seq` order, optionally filtered by channel and/or `seq > after_seq`.
    pub async fn list_messages(
        &self,
        channel: Option<&str>,
        after_seq: Option<i64>,
    ) -> Result<Vec<BoardMessage>, StoreError> {
        let channel = channel.map(str::to_owned);
        self.db
            .read(move |conn| {
                query_all(
                    conn,
                    "SELECT seq, channel, sender, body, created_at FROM messages \
                     WHERE (?1 IS NULL OR channel = ?1) AND seq > COALESCE(?2, 0) ORDER BY seq",
                    params![channel, after_seq],
                    |row| {
                        let c = Cols::new(row, "messages");
                        Ok(BoardMessage {
                            seq: c.get("seq")?,
                            channel: c.text("channel")?,
                            sender: c.text("sender")?,
                            body: c.text("body")?,
                            created_at_utc: c.text("created_at")?,
                        })
                    },
                )
            })
            .await
    }

    /// Appends a typed domain event; returns its `seq`.
    pub async fn append_event(
        &self,
        event: &DomainEvent,
        created_at_utc: &str,
    ) -> Result<i64, StoreError> {
        let kind = event_kind(event)?;
        let (payload, created) = (json(event)?, created_at_utc.to_owned());
        self.db
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO events (kind, payload_json, created_at) VALUES (?1, ?2, ?3)",
                    [kind, payload, created],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await
    }

    /// Events in `seq` order, optionally only those with `seq > after_seq`.
    pub async fn list_events(
        &self,
        after_seq: Option<i64>,
    ) -> Result<Vec<StoredEvent>, StoreError> {
        self.db
            .read(move |conn| {
                query_all(
                    conn,
                    "SELECT seq, kind, payload_json, created_at FROM events \
                     WHERE seq > COALESCE(?1, 0) ORDER BY seq",
                    [after_seq],
                    event_from_row,
                )
            })
            .await
    }
}

/// The serde `event` tag, e.g. `run_state_changed`.
fn event_kind(event: &DomainEvent) -> Result<String, StoreError> {
    serde_json::to_value(event)
        .ok()
        .and_then(|v| v.get("event").and_then(|k| k.as_str()).map(str::to_owned))
        .ok_or_else(|| StoreError::ConstraintViolation("domain event has no tag".to_owned()))
}

fn event_from_row(row: &Row<'_>) -> Result<StoredEvent, StoreError> {
    let c = Cols::new(row, "events");
    let event: DomainEvent = c.json("payload_json")?;
    let kind = c.text("kind")?;
    if event_kind(&event)? != kind {
        return Err(c.corrupt("kind", format!("'{kind}' does not match payload")));
    }
    Ok(StoredEvent {
        seq: c.get("seq")?,
        event,
        created_at_utc: c.text("created_at")?,
    })
}

fn member_from_row(row: &Row<'_>) -> Result<MemberSessionRow, StoreError> {
    let c = Cols::new(row, "members");
    let session_id = c.opt_text("session_id")?;
    let raw_cost = c.non_neg_real("session_cost_usd")?;
    Ok(MemberSessionRow {
        record: MemberRecord {
            name: c.id("name")?,
            role: c.en("role")?,
            lens: c.opt_en("verifier_lens")?,
            blinded: c.bool("blinded")?,
            ticket_id: c.opt_id("ticket_id")?,
            provider: c.text("provider")?,
            model: c.text("model")?,
            worktree_path: c.opt_text("worktree_path")?,
            state: c.en("state")?,
            session_id: session_id.clone(),
            turns_used: c.uint("turns_used")?,
            current_turn_started_at: None,
            last_activity_at: None,
        },
        auth_token: c.text("auth_token")?,
        session_cost_usd: if session_id.is_some() { raw_cost } else { 0.0 },
    })
}

fn usage_from_row(row: &Row<'_>) -> Result<TurnUsageRow, StoreError> {
    let c = Cols::new(row, "turn_usage");
    Ok(TurnUsageRow {
        id: c.get("id")?,
        member: c.id("member_name")?,
        ticket_id: c.opt_id("ticket_id")?,
        provider: c.text("provider")?,
        model: c.text("model")?,
        usage: UsageMetrics {
            input_tokens: c.uint("input_tokens")?,
            output_tokens: c.uint("output_tokens")?,
            cache_read_tokens: c.uint("cache_read_tokens")?,
            cost_usd: c.opt_real("cost_usd")?,
            duration_ms: c.uint("duration_ms")?,
        },
        outcome: c.en("outcome")?,
        created_at_utc: c.text("created_at")?,
        role: c.opt_en("role")?,
        final_text: c.text("final_text")?,
        error_message: c.opt_text("error_message")?,
        review_coverage: c.opt_json("review_coverage_json")?,
    })
}
mod progress;
