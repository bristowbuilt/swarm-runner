//! The approved design bound into an immutable execution claim.
use super::{Binding, conflict};
use crate::StoreError;
use serde_json::json;
use std::collections::BTreeMap;
use swarm_core::approved_design::ApprovedDesign;

const KEY: &str = "approved_design";
const REQUIREMENTS_DIFFER: &str = "claim requirements differ from the approved design";

impl Binding {
    /// Binds `design` and the issue requirements it derives, after [`Self::set_rigour_binding`].
    /// A mapping the caller supplied must name exactly the approved IDs, in any order.
    pub fn set_approved_design(&mut self, design: &ApprovedDesign) -> Result<(), StoreError> {
        let approved = json!(design.issue_requirements());
        if let Some(given) = self.policy.get("issue_requirements") {
            let mut given: BTreeMap<String, Vec<String>> = serde_json::from_value(given.clone())
                .map_err(|_err| conflict("malformed issue requirements"))?;
            for ids in given.values_mut() {
                ids.sort();
            }
            if json!(given) != approved {
                return Err(conflict(REQUIREMENTS_DIFFER));
            }
        }
        self.policy["issue_requirements"] = approved;
        self.policy[KEY] =
            serde_json::to_value(design).map_err(|_err| conflict("invalid approved design"))?;
        self.approved_design()?;
        Ok(())
    }

    /// The bound design, or `None` for an unbound claim. The claim's own context, approval and
    /// requirement mapping must still agree with it.
    pub fn approved_design(&self) -> Result<Option<ApprovedDesign>, StoreError> {
        let Some(raw) = self.policy.get(KEY) else {
            return Ok(None);
        };
        let bound: ApprovedDesign = serde_json::from_value(raw.clone())
            .map_err(|_err| conflict("malformed approved design"))?;
        bound.validate().map_err(|e| conflict(&e.to_string()))?;
        let rigour = self
            .rigour_binding()?
            .ok_or_else(|| conflict("approved design without an approval"))?;
        let source = bound.source();
        for (reason, agrees) in [
            (
                "approved design belongs to another approval",
                rigour.approval_ref.as_ref() == Some(&bound.approval_ref)
                    && rigour.design_revision.as_ref() == Some(&bound.design_revision),
            ),
            (
                "claim rigour is below the approved design's mode",
                rigour.minimum_rigour >= bound.design.mode,
            ),
            (
                "claim repository differs from the approved design",
                self.identity["repo_id"] == source.repo.as_str(),
            ),
            (
                "claim base differs from the approved design",
                self.identity["base_sha"] == source.base.as_str(),
            ),
            (
                "claim policy version differs from the approved design",
                self.identity["policy_version"] == source.policy_revision.as_str(),
            ),
            (
                "claim brief revision differs from the approved design",
                self.identity["brief_revision"] == bound.design_revision.as_str(),
            ),
            (
                "claim issue is not in the approved design",
                self.identity["issue_uuid"]
                    .as_str()
                    .is_some_and(|issue| source.issues.contains_key(issue)),
            ),
            (
                REQUIREMENTS_DIFFER,
                self.policy["issue_requirements"] == json!(bound.issue_requirements()),
            ),
        ] {
            if !agrees {
                return Err(conflict(reason));
            }
        }
        if !rigour
            .delivery_scope
            .as_deref()
            .is_some_and(|s| bound.matches_delivery(s))
        {
            return Err(conflict("delivery scope differs from the approved design"));
        }
        Ok(Some(bound))
    }

    /// A replacement cannot drop its predecessor's design, or alter it under the same approval.
    /// A new approval that supersedes the old one may bring a new design.
    pub fn check_design_successor(&self, predecessor: &Self) -> Result<(), StoreError> {
        let Some(old) = predecessor.approved_design()? else {
            return Ok(());
        };
        match self.approved_design()? {
            None => Err(conflict("successor drops the approved design")),
            Some(new) if new.approval_ref == old.approval_ref && new != old => {
                Err(conflict("successor changes the approved design"))
            }
            Some(_) => Ok(()),
        }
    }
}
