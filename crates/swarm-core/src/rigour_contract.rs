//! Pure trusted approval selection and immutable execution commitments.
use crate::{
    error::CoreError,
    ids::{CommitSha, RepoId},
    paths::normalize_repo_path,
    types::Rigour,
};
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::collections::BTreeMap;

fn invalid(reason: &str) -> CoreError {
    CoreError::InvalidConfig(reason.into())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ApprovalRef(String);

impl ApprovalRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ApprovalRef {
    type Error = CoreError;
    fn try_from(value: String) -> Result<Self, CoreError> {
        if !valid_identifier(&value) {
            return Err(invalid("invalid approval reference"));
        }
        Ok(Self(value))
    }
}

pub fn valid_identifier(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    remote = "Self",
    tag = "kind",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FormalProofSpec {
    TlaPair { tla_path: String, cfg_path: String },
    BaseScript { script_path: String },
}

impl Serialize for FormalProofSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for FormalProofSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let spec = Self::deserialize(deserializer)?;
        spec.validate().map_err(D::Error::custom)?;
        Ok(spec)
    }
}

impl FormalProofSpec {
    pub fn validate(&self) -> Result<(), CoreError> {
        let valid = |path: &str, ext: &str| {
            path.starts_with(".swarm/formal/")
                && normalize_repo_path(path).as_deref() == Some(path)
                && !path.chars().any(char::is_control)
                && path
                    .strip_suffix(ext)
                    .is_some_and(|stem| !stem.ends_with('/'))
        };
        match self {
            Self::TlaPair { tla_path, cfg_path }
                if valid(tla_path, ".tla") && valid(cfg_path, ".cfg") =>
            {
                Ok(())
            }
            Self::BaseScript { script_path } if script_path == ".swarm/formal/check" => Ok(()),
            _ => Err(invalid("invalid formal proof target")),
        }
    }

    pub fn matches_summary(&self, summary: &str) -> bool {
        self.validate().is_ok()
            && match self {
                Self::TlaPair { tla_path, cfg_path } => {
                    summary == format!("formal: {tla_path} ({cfg_path}): passed")
                }
                Self::BaseScript { script_path } => {
                    summary == format!("formal: {script_path}: passed")
                }
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedApprovalRecord {
    pub approval_ref: ApprovalRef,
    pub repo_id: RepoId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub policy_version: String,
    pub base_sha: CommitSha,
    pub design_revision: String,
    pub design_floor: Rigour,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_proof: Option<FormalProofSpec>,
    pub active: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_approval_ref: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_scope: Option<Box<crate::delivery::DeliveryScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_approval_ref: Option<ApprovalRef>,
}

#[derive(Debug, Clone)]
pub struct ApprovalQuery<'a> {
    pub repo_id: &'a RepoId,
    pub workspace_id: Option<&'a str>,
    pub policy_version: &'a str,
    pub base_sha: &'a CommitSha,
    pub design_revision: Option<&'a str>,
    pub approval_ref: Option<&'a ApprovalRef>,
    pub default_approval_ref: Option<&'a ApprovalRef>,
    pub require_approval_ref: bool,
}

/// Returns the selected immutable record and the effective design floor.
/// Ordinary launches inherit every active repo floor, including restricted
/// records, but can only claim a repo-wide trusted default.
pub fn select_trusted_approval<'a>(
    approvals: &'a BTreeMap<ApprovalRef, TrustedApprovalRecord>,
    query: &ApprovalQuery<'_>,
) -> Result<(Option<&'a TrustedApprovalRecord>, Option<Rigour>), CoreError> {
    let ordinary = query.workspace_id.is_none();
    let mut required = query.require_approval_ref;
    let mut floor = None;
    for (key, record) in approvals {
        if !record.active || &record.repo_id != query.repo_id {
            continue;
        }
        if key != &record.approval_ref {
            return Err(invalid("approval key mismatch"));
        }
        // A reference selects evidence. Omitting it (or choosing a weaker
        // record) cannot lower the floor for this repository and workspace.
        if ordinary
            || record.workspace_id.is_none()
            || record.workspace_id.as_deref() == query.workspace_id
        {
            floor = floor.max(Some(record.design_floor));
            required |= record.require_approval_ref;
        }
    }
    if ordinary && query.approval_ref.is_some() {
        return Err(invalid("ordinary launch requires a trusted default"));
    }
    let Some(key) = query.approval_ref.or(query.default_approval_ref) else {
        if required || query.design_revision.is_some() {
            return Err(invalid("missing approval"));
        }
        return Ok((None, floor));
    };
    let record = approvals
        .get(key)
        .ok_or_else(|| invalid("unknown approval"))?;
    if !record.active
        || &record.repo_id != query.repo_id
        || record.workspace_id.as_deref() != query.workspace_id
        || record.policy_version != query.policy_version
        || &record.base_sha != query.base_sha
        || !valid_identifier(&record.design_revision)
        || (!ordinary || query.design_revision.is_some())
            && query.design_revision != Some(record.design_revision.as_str())
    {
        return Err(invalid("approval scope mismatch"));
    }
    if let Some(spec) = &record.formal_proof {
        spec.validate()?;
    }
    Ok((Some(record), floor.max(Some(record.design_floor))))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundRigourMetadata {
    pub minimum_rigour: Rigour,
    pub actual_rigour: Rigour,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_ref: Option<ApprovalRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_proof: Option<FormalProofSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_scope: Option<Box<crate::delivery::DeliveryScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_approval_ref: Option<ApprovalRef>,
}

impl BoundRigourMetadata {
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.delivery_scope.as_ref().is_some_and(|s| {
            !s.valid(self.actual_rigour)
                || self.approval_ref.is_none()
                || self.design_revision.as_ref() != Some(&s.design_revision)
        }) {
            return Err(invalid("invalid approved delivery scope"));
        }
        if self.actual_rigour < self.minimum_rigour
            || self
                .design_revision
                .as_deref()
                .is_some_and(|v| !valid_identifier(v))
            || self.supersedes_approval_ref.is_some()
                && (self.approval_ref.is_none()
                    || self.supersedes_approval_ref == self.approval_ref)
        {
            return Err(invalid("inconsistent rigour binding"));
        }
        if let Some(spec) = &self.formal_proof {
            spec.validate()?;
            if self.actual_rigour != Rigour::Formal {
                return Err(invalid("formal target without formal rigour"));
            }
        }
        Ok(())
    }

    pub fn check_successor(
        &self,
        predecessor: &Self,
        predecessor_hub_rigour: Rigour,
        predecessor_snapshot_rigour: Rigour,
    ) -> Result<(), CoreError> {
        if predecessor.actual_rigour != predecessor_hub_rigour
            || predecessor.actual_rigour != predecessor_snapshot_rigour
        {
            return Err(invalid("predecessor rigour mismatch or downgrade"));
        }
        self.check_approval_successor(predecessor)
    }

    /// Check authority even if a reservation was refused before a run existed.
    /// Replacing an actual run also requires its persisted rigour checks above.
    pub fn check_approval_successor(&self, predecessor: &Self) -> Result<(), CoreError> {
        predecessor.validate()?;
        self.validate()?;
        if self.minimum_rigour < predecessor.minimum_rigour
            || self.actual_rigour < predecessor.actual_rigour
            || predecessor.delivery_scope.is_some() && self.delivery_scope.is_none()
        {
            return Err(invalid("predecessor rigour mismatch or downgrade"));
        }
        let changed = self.approval_ref != predecessor.approval_ref
            || self.design_revision != predecessor.design_revision
            || self.formal_proof != predecessor.formal_proof
            || self.delivery_scope != predecessor.delivery_scope;
        if changed
            && (predecessor.approval_ref.is_none()
                || self.supersedes_approval_ref != predecessor.approval_ref
                || predecessor.design_revision.is_some() && self.design_revision.is_none()
                || self.actual_rigour == Rigour::Formal && self.formal_proof.is_none())
        {
            return Err(invalid("incompatible successor approval"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Rigour::{Formal, Standard};
    use serde_json::json;

    #[test]
    fn scoped_and_ordinary_approval_selection() -> Result<(), Box<dyn std::error::Error>> {
        let raw = json!({
            "approval_ref":"apr-1","workspace_id":"ws","repo_id":"alpha",
            "policy_version":"v1","base_sha":"a".repeat(40),"design_revision":"r1",
            "design_floor":"formal","active":true,
            "formal_proof":{"kind":"base_script","script_path":".swarm/formal/check"}
        });
        let record: TrustedApprovalRecord = serde_json::from_value(raw.clone())?;
        assert_eq!(serde_json::to_value(&record)?, raw);
        let key = &record.approval_ref;
        let mut approvals = BTreeMap::from([(key.clone(), record.clone())]);
        let mut q = ApprovalQuery {
            repo_id: &record.repo_id,
            workspace_id: Some("ws"),
            policy_version: "v1",
            base_sha: &record.base_sha,
            design_revision: Some("r1"),
            approval_ref: Some(key),
            default_approval_ref: None,
            require_approval_ref: true,
        };
        assert_eq!(
            select_trusted_approval(&approvals, &q)?,
            (Some(&record), Some(Formal))
        );
        q.approval_ref = None;
        assert!(select_trusted_approval(&approvals, &q).is_err());
        q.default_approval_ref = Some(key);
        assert_eq!(select_trusted_approval(&approvals, &q)?.0, Some(&record));
        for bad in [
            ApprovalQuery {
                repo_id: &RepoId::parse("beta")?,
                ..q
            },
            ApprovalQuery {
                workspace_id: Some("other"),
                ..q
            },
            ApprovalQuery {
                base_sha: &CommitSha::parse(&"b".repeat(40))?,
                ..q
            },
            ApprovalQuery {
                policy_version: "v2",
                ..q
            },
            ApprovalQuery {
                design_revision: Some("r2"),
                ..q
            },
            ApprovalQuery {
                approval_ref: Some(&ApprovalRef::try_from("missing".to_owned())?),
                ..q
            },
        ] {
            assert!(select_trusted_approval(&approvals, &bad).is_err());
        }
        q.workspace_id = None;
        q.design_revision = None;
        assert!(select_trusted_approval(&approvals, &q).is_err());
        q.default_approval_ref = None;
        assert!(select_trusted_approval(&approvals, &q).is_err());
        q.require_approval_ref = false;
        let (selected, floor) = select_trusted_approval(&approvals, &q)?;
        assert!(selected.is_none());
        assert_eq!(
            Rigour::effective_floor(Rigour::Fast, Some(Standard), floor),
            Formal
        );
        let optional = ApprovalQuery {
            workspace_id: Some("ws"),
            ..q
        };
        assert_eq!(
            select_trusted_approval(&approvals, &optional)?,
            (None, Some(Formal))
        );
        let other = ApprovalQuery {
            workspace_id: Some("other"),
            ..optional
        };
        assert_eq!(select_trusted_approval(&approvals, &other)?, (None, None));
        let mut global = record.clone();
        global.workspace_id = None;
        approvals.insert(key.clone(), global.clone());
        assert_eq!(
            select_trusted_approval(&approvals, &other)?,
            (None, Some(Formal))
        );
        global.require_approval_ref = true;
        approvals.insert(key.clone(), global.clone());
        assert!(select_trusted_approval(&approvals, &q).is_err());
        q.default_approval_ref = Some(key);
        assert_eq!(select_trusted_approval(&approvals, &q)?.0, Some(&global));
        Ok(())
    }

    #[test]
    fn successor_preserves_floor_and_approved_target() -> Result<(), Box<dyn std::error::Error>> {
        let raw = json!({
            "minimum_rigour":"formal", "actual_rigour":"formal",
            "approval_ref":"apr-1", "design_revision":"r1",
            "formal_proof":{"kind":"base_script","script_path":".swarm/formal/check"}
        });
        let old: BoundRigourMetadata = serde_json::from_value(raw.clone())?;
        assert_eq!(serde_json::to_value(&old)?, raw);
        old.check_successor(&old, Formal, Formal)?;
        assert!(old.check_successor(&old, Standard, Formal).is_err());
        assert!(old.check_successor(&old, Formal, Standard).is_err());
        for (field, value) in [
            ("minimum_rigour", json!("standard")),
            ("actual_rigour", json!("standard")),
            ("approval_ref", json!(null)),
            ("design_revision", json!(null)),
            ("formal_proof", json!(null)),
            ("approval_ref", json!("apr-2")),
            ("design_revision", json!("r2")),
        ] {
            let mut bad = raw.clone();
            bad[field] = value;
            let next: BoundRigourMetadata = serde_json::from_value(bad)?;
            assert!(next.check_successor(&old, Formal, Formal).is_err());
        }
        let mut next = old.clone();
        next.approval_ref = Some(ApprovalRef::try_from("apr-2".to_owned())?);
        next.supersedes_approval_ref = old.approval_ref.clone();
        next.design_revision = Some("r2".into());
        next.check_successor(&old, Formal, Formal)?;
        next.formal_proof = None;
        assert!(next.check_successor(&old, Formal, Formal).is_err());
        let legacy: BoundRigourMetadata = serde_json::from_value(json!({
            "minimum_rigour":"standard","actual_rigour":"standard"
        }))?;
        legacy.check_successor(&legacy, Standard, Standard)?;
        Ok(())
    }
}
