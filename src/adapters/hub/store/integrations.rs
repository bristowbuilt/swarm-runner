//! Per-repository SQLite persistence for GitHub/Linear integration bindings
//! (`repo_integrations`) and linked external issues (`external_issue_links`).

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::adapters::hub::types::HubError;
use crate::core::integrations::{
    ExternalIssueLink, GitHubRepoBinding, IntegrationProvider, LinearRepoBinding,
    RepoIntegrationsConfig, validate_repo_integrations_config,
};

use super::AdvisorStore;

const INTEGRATIONS_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS repo_integrations (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    github_json TEXT,
    linear_json TEXT,
    updated_at_utc TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS external_issue_links (
    id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    external_id TEXT NOT NULL,
    issue_key TEXT NOT NULL,
    title TEXT NOT NULL,
    url TEXT NOT NULL,
    brief_id TEXT,
    run_id TEXT,
    pr_number INTEGER,
    pr_url TEXT,
    created_at_utc TEXT NOT NULL,
    updated_at_utc TEXT NOT NULL,
    UNIQUE(provider, external_id)
);
CREATE INDEX IF NOT EXISTS idx_external_issue_links_brief
    ON external_issue_links(brief_id);
CREATE INDEX IF NOT EXISTS idx_external_issue_links_run
    ON external_issue_links(run_id);";

pub(super) fn init_integrations_schema(conn: &Connection) -> Result<(), HubError> {
    conn.execute_batch(INTEGRATIONS_SCHEMA_SQL)?;
    Ok(())
}

impl AdvisorStore {
    /// Loads the persisted per-repo integration bindings (defaulting to `None`/`None`).
    pub fn get_repo_integrations(&self) -> Result<RepoIntegrationsConfig, HubError> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT github_json, linear_json FROM repo_integrations WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((gh_raw, lin_raw)) = row else {
            return Ok(RepoIntegrationsConfig::default());
        };
        let github: Option<GitHubRepoBinding> =
            gh_raw.as_deref().map(serde_json::from_str).transpose()?;
        let linear: Option<LinearRepoBinding> =
            lin_raw.as_deref().map(serde_json::from_str).transpose()?;
        Ok(RepoIntegrationsConfig { github, linear })
    }

    /// Validates and atomically upserts per-repo integration bindings (explicitly
    /// overwriting `None` fields with SQL `NULL`).
    pub fn save_repo_integrations(&self, cfg: &RepoIntegrationsConfig) -> Result<(), HubError> {
        validate_repo_integrations_config(cfg)?;
        let gh_json = cfg.github.as_ref().map(serde_json::to_string).transpose()?;
        let lin_json = cfg.linear.as_ref().map(serde_json::to_string).transpose()?;
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO repo_integrations (id, github_json, linear_json, updated_at_utc)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                 github_json = excluded.github_json,
                 linear_json = excluded.linear_json,
                 updated_at_utc = excluded.updated_at_utc",
            params![gh_json, lin_json, now],
        )?;
        Ok(())
    }

    /// Inserts or updates a persisted external issue link (updating in place by `id`
    /// and replacing any stale link for the same `(provider, external_id)`).
    pub fn upsert_external_issue_link(&self, link: &ExternalIssueLink) -> Result<(), HubError> {
        let provider = link.provider.as_str();
        let pr_number: Option<i64> = link.pr_number.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM external_issue_links
             WHERE provider = ?1 AND external_id = ?2 AND id != ?3",
            params![provider, link.external_id, link.id],
        )?;
        tx.execute(
            "INSERT INTO external_issue_links
                 (id, provider, external_id, issue_key, title, url, brief_id, run_id, pr_number, pr_url, created_at_utc, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                 provider = excluded.provider,
                 external_id = excluded.external_id,
                 issue_key = excluded.issue_key,
                 title = excluded.title,
                 url = excluded.url,
                 brief_id = excluded.brief_id,
                 run_id = excluded.run_id,
                 pr_number = excluded.pr_number,
                 pr_url = excluded.pr_url,
                 updated_at_utc = excluded.updated_at_utc",
            params![
                link.id,
                provider,
                link.external_id,
                link.key,
                link.title,
                link.url,
                link.brief_id,
                link.run_id,
                pr_number,
                link.pr_url,
                link.created_at_utc,
                link.updated_at_utc,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Lists all external issue links for this repository ordered deterministically.
    pub fn list_external_issue_links(&self) -> Result<Vec<ExternalIssueLink>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, provider, external_id, issue_key, title, url, brief_id, run_id,
                    pr_number, pr_url, created_at_utc, updated_at_utc
             FROM external_issue_links
             ORDER BY created_at_utc ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_issue_link_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Finds an external issue link associated with `brief_id`.
    pub fn find_issue_link_by_brief(
        &self,
        brief_id: &str,
    ) -> Result<Option<ExternalIssueLink>, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, provider, external_id, issue_key, title, url, brief_id, run_id,
                        pr_number, pr_url, created_at_utc, updated_at_utc
                 FROM external_issue_links
                 WHERE brief_id = ?1
                 LIMIT 1",
                params![brief_id],
                map_issue_link_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Finds an external issue link associated with `run_id`, preferring links with a PR URL.
    pub fn find_issue_link_by_run(
        &self,
        run_id: &str,
    ) -> Result<Option<ExternalIssueLink>, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, provider, external_id, issue_key, title, url, brief_id, run_id,
                        pr_number, pr_url, created_at_utc, updated_at_utc
                 FROM external_issue_links
                 WHERE run_id = ?1
                 ORDER BY (pr_url IS NOT NULL AND TRIM(pr_url) != '') DESC, updated_at_utc DESC, id ASC
                 LIMIT 1",
                params![run_id],
                map_issue_link_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Finds an external issue link by `(provider, external_id)`.
    pub fn find_issue_link_by_external(
        &self,
        provider: IntegrationProvider,
        external_id: &str,
    ) -> Result<Option<ExternalIssueLink>, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, provider, external_id, issue_key, title, url, brief_id, run_id,
                        pr_number, pr_url, created_at_utc, updated_at_utc
                 FROM external_issue_links
                 WHERE provider = ?1 AND external_id = ?2
                 LIMIT 1",
                params![provider.as_str(), external_id],
                map_issue_link_row,
            )
            .optional()?;
        Ok(row)
    }
}

fn map_issue_link_row(row: &Row<'_>) -> rusqlite::Result<ExternalIssueLink> {
    let raw_provider: String = row.get(1)?;
    let provider = IntegrationProvider::parse(&raw_provider).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            format!("unknown integration provider '{raw_provider}'").into(),
        )
    })?;
    let pr_num_i64: Option<i64> = row.get(8)?;
    let pr_number = pr_num_i64.and_then(|n| u64::try_from(n).ok());
    Ok(ExternalIssueLink {
        id: row.get(0)?,
        provider,
        external_id: row.get(2)?,
        key: row.get(3)?,
        title: row.get(4)?,
        url: row.get(5)?,
        brief_id: row.get(6)?,
        run_id: row.get(7)?,
        pr_number,
        pr_url: row.get(9)?,
        created_at_utc: row.get(10)?,
        updated_at_utc: row.get(11)?,
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert SQLite integration persistence directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn github_issue_link_roundtrips_through_sqlite_and_reopen() {
        let tmp = TempDir::new().expect("tempdir");
        let store = AdvisorStore::open(tmp.path()).expect("open store");
        let link = ExternalIssueLink {
            id: "lnk_gh_1".to_owned(),
            provider: IntegrationProvider::GitHub,
            external_id: "gh_issue_99".to_owned(),
            key: "#99".to_owned(),
            title: "Ship GitHub issue link roundtrip".to_owned(),
            url: "https://github.com/acme/demo/issues/99".to_owned(),
            brief_id: Some("brief_gh_1".to_owned()),
            run_id: Some("run_gh_1".to_owned()),
            pr_number: Some(101),
            pr_url: Some("https://github.com/acme/demo/pull/101".to_owned()),
            created_at_utc: "2026-12-04T00:00:00Z".to_owned(),
            updated_at_utc: "2026-12-04T00:01:00Z".to_owned(),
        };
        store.upsert_external_issue_link(&link).expect("upsert");
        drop(store);

        let reopened = AdvisorStore::open(tmp.path()).expect("reopen store");
        assert_eq!(
            reopened.list_external_issue_links().expect("list"),
            vec![link.clone()]
        );
        assert_eq!(
            reopened
                .find_issue_link_by_external(IntegrationProvider::GitHub, "gh_issue_99")
                .expect("find by external"),
            Some(link.clone())
        );
        assert_eq!(
            reopened
                .find_issue_link_by_external(IntegrationProvider::Linear, "gh_issue_99")
                .expect("cross-provider miss"),
            None
        );
        assert_eq!(
            reopened
                .find_issue_link_by_brief("brief_gh_1")
                .expect("find by brief"),
            Some(link.clone())
        );
        assert_eq!(
            reopened
                .find_issue_link_by_run("run_gh_1")
                .expect("find by run"),
            Some(link)
        );
    }

    #[test]
    fn find_issue_link_by_run_prefers_non_null_pr_url_without_excluding_null_only_runs() {
        let tmp = TempDir::new().expect("tempdir");
        let store = AdvisorStore::open(tmp.path()).expect("open store");
        let no_pr = ExternalIssueLink {
            id: "lnk_a_no_pr".to_owned(),
            provider: IntegrationProvider::Linear,
            external_id: "lin_1".to_owned(),
            key: "ENG-1".to_owned(),
            title: "Linear issue".to_owned(),
            url: "https://linear.app/acme/issue/ENG-1".to_owned(),
            brief_id: Some("brief_1".to_owned()),
            run_id: Some("run_shared".to_owned()),
            pr_number: None,
            pr_url: None,
            created_at_utc: "2026-12-04T00:00:00Z".to_owned(),
            updated_at_utc: "2026-12-04T00:05:00Z".to_owned(),
        };
        store.upsert_external_issue_link(&no_pr).expect("upsert");
        assert_eq!(
            store.find_issue_link_by_run("run_shared").expect("find"),
            Some(no_pr)
        );

        let with_pr = ExternalIssueLink {
            id: "lnk_z_with_pr".to_owned(),
            provider: IntegrationProvider::GitHub,
            external_id: "77".to_owned(),
            key: "#77".to_owned(),
            title: "GitHub issue".to_owned(),
            url: "https://github.com/acme/demo/issues/77".to_owned(),
            brief_id: Some("brief_2".to_owned()),
            run_id: Some("run_shared".to_owned()),
            pr_number: Some(88),
            pr_url: Some("https://github.com/acme/demo/pull/88".to_owned()),
            created_at_utc: "2026-12-04T00:01:00Z".to_owned(),
            updated_at_utc: "2026-12-04T00:02:00Z".to_owned(),
        };
        store.upsert_external_issue_link(&with_pr).expect("upsert");
        assert_eq!(
            store.find_issue_link_by_run("run_shared").expect("find"),
            Some(with_pr)
        );
    }
}
