//! Tickets of a run: who builds each one and who may review it. A campaign has one ticket per
//! brief; any other run has the single implicit ticket `t1`.

use serde::{Deserialize, Serialize};

use crate::core::completion::is_independent_qa_role;
use crate::core::error::CoreError;
use crate::core::types::{MemberName, RoleId, WorkflowMode};

/// Id of the one ticket a run without a campaign has.
pub const IMPLICIT_TICKET_ID: &str = "t1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub title: String,
    pub mode: WorkflowMode,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub builders: Vec<MemberName>,
    #[serde(default)]
    pub reviewers: Vec<MemberName>,
    /// Set by the merge queue once the ticket's work is on the base branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_sha: Option<String>,
}

impl Ticket {
    pub fn new(id: &str, title: &str, mode: WorkflowMode, depends_on: Vec<String>) -> Self {
        Self {
            id: id.to_owned(),
            title: title.to_owned(),
            mode,
            depends_on,
            builders: Vec::new(),
            reviewers: Vec::new(),
            merged_sha: None,
        }
    }
}

/// The ticket that lists `member` as a builder or reviewer, if any.
pub fn ticket_of<'a>(tickets: &'a [Ticket], member: &MemberName) -> Option<&'a Ticket> {
    tickets
        .iter()
        .find(|t| t.builders.contains(member) || t.reviewers.contains(member))
}

/// Puts `member` on ticket `ticket` (or on the only ticket when `ticket` is `None` and the run
/// has one) as a builder or reviewer by `role`. Other roles, and a `None` ticket on a run with
/// several, leave the member on no ticket: a verifier on no ticket reviews the whole run.
pub fn assign_member(
    tickets: &mut [Ticket],
    ticket: Option<&str>,
    member: &MemberName,
    role: RoleId,
) -> Result<(), CoreError> {
    let target = match ticket {
        Some(id) => {
            let known = tickets_list(tickets);
            Some(tickets.iter_mut().find(|t| t.id == id).ok_or_else(|| {
                CoreError::InvalidConfig(format!(
                    "unknown ticket '{id}'; this run's tickets are: {known}"
                ))
            })?)
        }
        None if tickets.len() == 1 => tickets.first_mut(),
        None => None,
    };
    let Some(target) = target else {
        return Ok(());
    };
    if role == RoleId::Builder {
        target.builders.push(member.clone());
    } else if is_independent_qa_role(role) {
        target.reviewers.push(member.clone());
    }
    Ok(())
}

/// Whether `verifier` may sign off `builder`: a verifier on a ticket signs only that ticket's
/// builders; one on no ticket signs anyone. A run with one ticket has nothing to keep apart, and
/// a run started before tickets has builders its one ticket does not list.
pub fn may_sign(tickets: &[Ticket], verifier: &MemberName, builder: &MemberName) -> bool {
    tickets.len() < 2 || ticket_of(tickets, verifier).is_none_or(|t| t.builders.contains(builder))
}

fn tickets_list(tickets: &[Ticket]) -> String {
    tickets
        .iter()
        .map(|t| t.id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(raw: &str) -> MemberName {
        MemberName::parse_any(raw).unwrap_or_else(|_| unreachable!())
    }

    #[test]
    fn tagged_verifiers_sign_only_their_ticket() {
        let mut tickets = vec![
            Ticket::new("t1", "a", WorkflowMode::Standard, Vec::new()),
            Ticket::new("t2", "b", WorkflowMode::Standard, Vec::new()),
        ];
        let (b1, b2, r1, qa) = (name("b1"), name("b2"), name("r1"), name("qa"));
        assert!(assign_member(&mut tickets, Some("t1"), &b1, RoleId::Builder).is_ok());
        assert!(assign_member(&mut tickets, Some("t2"), &b2, RoleId::Builder).is_ok());
        assert!(assign_member(&mut tickets, Some("t1"), &r1, RoleId::Reviewer).is_ok());
        assert!(assign_member(&mut tickets, None, &qa, RoleId::Qa).is_ok());
        assert!(assign_member(&mut tickets, Some("t9"), &qa, RoleId::Qa).is_err());
        assert!(may_sign(&tickets, &r1, &b1));
        assert!(!may_sign(&tickets, &r1, &b2));
        assert!(may_sign(&tickets, &qa, &b2));
        // With one ticket, an untagged add lands on it.
        let mut one = vec![Ticket::new("t1", "", WorkflowMode::QuickFix, Vec::new())];
        assert!(assign_member(&mut one, None, &r1, RoleId::Reviewer).is_ok());
        assert_eq!(one[0].reviewers, vec![r1.clone()]);
        // b2 was added before tickets existed, so the one ticket does not list it.
        assert!(may_sign(&one, &r1, &b2));
    }
}
