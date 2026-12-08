//! A run's progress, one record per ticket, worked out only from what the run's store and git
//! already hold. Reading it changes nothing.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::broker_merge::{OUTSIDE_OWNED_PATHS, REBASE_ADVICE, StopReason, ticket_merged};
use super::broker_watchdog::DEFAULT_ACTIVITY_HEARTBEAT_WINDOW;
use crate::adapters::broker::{BrokerError, MergeReport, SwarmBroker};
use crate::adapters::git;
use crate::core::board::{BoardPost, MemberRecord, StallDiagnosis, StallReport};
use crate::core::completion::{
    BuilderTip, CompletionSummary, QaSignOff, VerificationLedger, approved_commits,
    is_independent_qa_role, latest_word,
};
use crate::core::escalation::{EscalationStatus, SwarmEscalation};
use crate::core::ticket::{Ticket, ticket_of};
use crate::core::types::{MemberName, MemberState, RoleId, Seq};

/// A ticket the watchdog sees as stuck counts as stalled once nobody has posted on it this long.
const STALL_AFTER_SECS: i64 = 10 * 60;
const MERGE_QUEUE_SENDER: &str = "merge-queue";

/// The merge queue's post about a commit it could not add, in the owner's words. It goes by the
/// queue's own advice, so each sentence says who has really been asked to act.
fn why_not_added(queue_post: Option<&str>) -> &'static str {
    match queue_post {
        None => "Approved, but it could not be added to your project",
        Some(p) if p.contains(REBASE_ADVICE) => {
            "Approved, but it clashes with work added before it; the builder has been asked to fix that"
        }
        Some(p) if p.contains(OUTSIDE_OWNED_PATHS) => {
            "Approved, but it changes files outside the ones its builder was given; the team lead has been asked to sort that out"
        }
        Some(_) => {
            "Approved, but something in your project folder is in the way of adding it; the team lead has been told and may ask you to move a file"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    ReadingCode,
    WritingChecks,
    Building,
    InReview,
    Merging,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    NeedsYou,
    Stalled,
    NotMerged,
    Working,
    Waiting,
    Stopped,
    Done,
}

impl TicketStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs_you",
            Self::Stalled => "stalled",
            Self::NotMerged => "not_merged",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Stopped => "stopped",
            Self::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TicketProgress {
    pub id: String,
    pub title: String,
    pub stage: Stage,
    /// Everyone on the ticket, killed or not, so the post history can be filtered by ticket.
    pub members: Vec<MemberName>,
    /// Who is on it now: whoever on the ticket is working, else whoever its stage waits on.
    pub who: Vec<MemberName>,
    pub stage_secs: i64,
    /// Time on the ticket so far; for a done ticket, how long it took.
    pub ticket_secs: i64,
    pub status: TicketStatus,
    /// How long since anyone last posted on the ticket.
    pub quiet_secs: i64,
    /// One line on why the status is not "working".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The last three posts on a stalled ticket.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub last_posts: Vec<BoardPost>,
}

/// An open decision for the owner and the ticket it came from, when that can be known.
#[derive(Debug, Clone, Serialize)]
pub struct DecisionLink {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    pub waiting_secs: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunProgress {
    /// Tickets that need the owner, stalled or did not merge first, then working, then done.
    pub tickets: Vec<TicketProgress>,
    /// How many tickets have each status, plus `total`.
    pub counts: BTreeMap<&'static str, usize>,
    pub decisions: Vec<DecisionLink>,
    /// The project is a git repository, so a builder in its own worktree works to the side.
    pub is_git: bool,
    /// A live builder works directly in the project folder: its unfinished changes are there.
    pub builders_in_project: bool,
    /// True when the run closed via an explicit completion-gate override rather than a clean pass.
    pub gate_overridden: bool,
    /// The completion-gate override reason recorded on the ledger, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_override_reason: Option<String>,
    /// Transparent completion-gate summary derived from the verification ledger.
    pub completion_summary: CompletionSummary,
}

/// How the run stands, from its run record.
#[derive(Debug, Clone)]
pub struct RunState {
    /// The run is running in this Hub now.
    pub live: bool,
    /// The run record's status: `running`, `completed`, `stopped`, `interrupted`, `failed`, or
    /// `unknown` without a record.
    pub status: String,
    /// When the run ended, from its record.
    pub finished_at: Option<DateTime<Utc>>,
}

impl RunState {
    /// A run that is running now.
    pub fn live() -> Self {
        Self {
            live: true,
            status: "running".to_owned(),
            finished_at: None,
        }
    }

    /// A run that ended with `status`, at `finished_at` when known.
    pub fn ended(status: &str, finished_at: Option<DateTime<Utc>>) -> Self {
        Self {
            live: false,
            status: status.to_owned(),
            finished_at,
        }
    }
}

/// Everything the progress is worked out from, read once.
struct Facts {
    run: RunState,
    is_git: bool,
    tickets: Vec<Ticket>,
    members: Vec<MemberRecord>,
    /// A live run's builders at their tips. An ended run's worktrees may be gone, so its tips are
    /// not read: every `tip` is `None`.
    tips: Vec<BuilderTip>,
    ledger: VerificationLedger,
    /// A live run's merge queue; empty for an ended run.
    merge: MergeReport,
    posts: Vec<BoardPost>,
    stall: StallReport,
    title: Option<String>,
    /// A live run: a standing whole-run approval of the root's current HEAD.
    whole_run_landed: bool,
    /// An ended run: the approved commits that are in the root's history.
    landed: Vec<String>,
}

/// What the stage rules read about one ticket.
struct StageFacts {
    merged: bool,
    builders: Vec<BuilderFacts>,
    tester_working: bool,
    reviewer_working: bool,
}

/// A live builder on the ticket.
struct BuilderFacts {
    working: bool,
    /// It has a commit of its own: its tip is not in the root, or a reviewer has spoken on it.
    has_work: bool,
    /// The latest independent word on its current tip: `Some(approved)`, `None` with none yet.
    word: Option<bool>,
    merged: bool,
}

/// The ticket's stage. Rules are tried from the earliest stage to the latest and the first that
/// fits wins, so when the facts fit two stages the earlier one is picked. Done comes first: it is
/// a fact about the root, and once it holds nothing earlier applies.
fn stage_of(f: &StageFacts) -> Stage {
    // Done: the merge queue landed the ticket, or all its approved work is in the root.
    if f.merged {
        return Stage::Done;
    }
    let any = |p: &dyn Fn(&BuilderFacts) -> bool| f.builders.iter().any(p);
    // Reading the code / writing checks: no builder has a commit of its own yet (or there is
    // no builder yet); writing checks when a test writer on the ticket is working.
    if !any(&|b| b.has_work) {
        return if f.tester_working {
            Stage::WritingChecks
        } else {
            Stage::ReadingCode
        };
    }
    // Building: a builder with a commit is still working, or the latest review of its current
    // commit asked for changes.
    if any(&|b| b.has_work && (b.working || b.word == Some(false))) {
        return Stage::Building;
    }
    // In review: a reviewer on the ticket is working, or a builder's current commit has no review.
    if f.reviewer_working || any(&|b| b.has_work && b.word.is_none()) {
        return Stage::InReview;
    }
    // Merging: a builder's current commit is approved and not yet in the root, and every live
    // builder on the ticket has a commit (one without holds the ticket at building, below).
    if !any(&|b| !b.has_work) && any(&|b| b.word == Some(true) && !b.merged) {
        return Stage::Merging;
    }
    // Every builder with a commit is approved, but another live builder on the ticket has no
    // commit yet: it is still building.
    Stage::Building
}

impl SwarmBroker {
    /// The run's progress at `now`. `decisions` are the run's decision cards; the open ones mark
    /// their ticket. A live run is read from its worktrees too; an ended one only from what is
    /// stored, with its times stopped at its end. Changes nothing, and holds the store lock only
    /// between git commands.
    pub fn run_progress(
        &self,
        decisions: &[SwarmEscalation],
        run: &RunState,
        now: DateTime<Utc>,
    ) -> Result<RunProgress, BrokerError> {
        let root = self.repo_root();
        let is_git = git::is_git_repo(root);
        let members = self.list_members()?;
        let ledger = self.get_verification_ledger()?;
        let tickets = self.get_tickets()?;
        let tips = if run.live {
            self.builder_tips_from(&members, is_git)
        } else {
            members
                .iter()
                .filter(|m| m.role == RoleId::Builder)
                .map(|m| BuilderTip {
                    name: m.name.clone(),
                    live: m.state != MemberState::Killed,
                    tip: None,
                    merged: false,
                })
                .collect()
        };
        let merge = if run.live && is_git {
            self.merge_status_from(&tips, &ledger, &tickets, members.clone())?
        } else {
            MergeReport::default()
        };
        let whole_run_landed =
            run.live && ledger.qa_sign_offs.iter().any(|s| s.builder.is_none()) && {
                let head = is_git.then(|| git::head_sha(root).ok()).flatten();
                (!is_git || head.is_some())
                    && latest_word(&ledger, &tips, None, head.as_deref())
                        .is_some_and(|w| w.approved)
            };
        let landed = if !run.live && is_git {
            approved_commits(&ledger, &tips)
                .into_iter()
                .filter(|c| git::is_ancestor(root, c, "HEAD"))
                .collect()
        } else {
            Vec::new()
        };
        let facts = Facts {
            run: run.clone(),
            is_git,
            tickets,
            members,
            tips,
            ledger,
            merge,
            posts: self.all_posts()?,
            stall: self.stall_report_with_window(DEFAULT_ACTIVITY_HEARTBEAT_WINDOW)?,
            title: self.get_title()?,
            whole_run_landed,
            landed,
        };
        let builders_in_project = facts.members.iter().any(|m| {
            m.role == RoleId::Builder
                && m.state != MemberState::Killed
                && Path::new(&m.workspace_path) == root
        });
        // An ended run's clock stopped when it ended.
        let now = if run.live {
            now
        } else {
            run.finished_at
                .or_else(|| {
                    facts
                        .posts
                        .last()
                        .and_then(|p| parse_time(&p.timestamp_utc))
                })
                .unwrap_or(now)
        };
        let mut progress = facts.progress(decisions, now);
        progress.builders_in_project = builders_in_project;
        Ok(progress)
    }

    /// The newest `n` posts (at most 500), oldest first, without marking anything read.
    pub fn latest_posts(&self, n: usize) -> Result<Vec<BoardPost>, BrokerError> {
        let guard = self.lock_store()?;
        let head = guard.head_seq()?.as_u64();
        let since = Seq(head.saturating_sub(u64::try_from(n).unwrap_or(u64::MAX)));
        Ok(guard.read_posts(since, Some("*"), n)?)
    }

    /// Post `seq`, without marking anything read.
    pub fn post_at(&self, seq: Seq) -> Result<Option<BoardPost>, BrokerError> {
        let Some(before) = seq.as_u64().checked_sub(1) else {
            return Ok(None);
        };
        let page = self.lock_store()?.read_posts(Seq(before), Some("*"), 1)?;
        Ok(page.into_iter().find(|p| p.seq == seq))
    }

    /// Every post on the board, oldest first, without marking anything read.
    fn all_posts(&self) -> Result<Vec<BoardPost>, BrokerError> {
        let mut out: Vec<BoardPost> = Vec::new();
        loop {
            let since = out.last().map_or(Seq::ZERO, |p| p.seq);
            let page = self.lock_store()?.read_posts(since, Some("*"), 500)?;
            if page.is_empty() {
                return Ok(out);
            }
            out.extend(page);
        }
    }
}

impl Facts {
    fn progress(&self, decisions: &[SwarmEscalation], now: DateTime<Utc>) -> RunProgress {
        let open: Vec<&SwarmEscalation> = decisions
            .iter()
            .filter(|d| d.status == EscalationStatus::AwaitingUser)
            .collect();
        let decisions: Vec<DecisionLink> = open
            .iter()
            .map(|d| DecisionLink {
                id: d.id.clone(),
                ticket: self.decision_ticket(d),
                waiting_secs: since(parse_time(&d.updated_at_utc), now),
            })
            .collect();
        let on: Vec<Vec<&MemberRecord>> = self.tickets.iter().map(|t| self.members_on(t)).collect();
        let stages: Vec<Stage> = self
            .tickets
            .iter()
            .zip(&on)
            .map(|(t, on)| stage_of(&self.stage_facts(t, on)))
            .collect();
        let done = |id: &str| {
            self.tickets
                .iter()
                .zip(&stages)
                .any(|(t, s)| t.id == id && *s == Stage::Done)
        };
        let mut tickets: Vec<TicketProgress> = self
            .tickets
            .iter()
            .zip(&stages)
            .zip(&on)
            .map(|((t, &stage), on)| {
                let needs_you = decisions.iter().any(|d| d.ticket.as_ref() == Some(&t.id));
                let waiting_on: Vec<&String> = t.depends_on.iter().filter(|d| !done(d)).collect();
                self.ticket_progress(t, on, stage, needs_you, &waiting_on, now)
            })
            .collect();
        tickets.sort_by_key(|t| match t.status {
            TicketStatus::NeedsYou => 0,
            TicketStatus::Stalled => 1,
            TicketStatus::NotMerged => 2,
            TicketStatus::Working | TicketStatus::Waiting => 3,
            TicketStatus::Stopped => 4,
            TicketStatus::Done => 5,
        });
        let mut counts = BTreeMap::from([("total", tickets.len())]);
        for t in &tickets {
            *counts.entry(t.status.as_str()).or_insert(0) += 1;
        }
        RunProgress {
            tickets,
            counts,
            decisions,
            is_git: self.is_git,
            builders_in_project: false,
            gate_overridden: false,
            gate_override_reason: None,
            completion_summary: CompletionSummary {
                gate_overridden: false,
                gate_override_reason: None,
                summary_line: String::new(),
            },
        }
    }

    fn ticket_progress(
        &self,
        t: &Ticket,
        on: &[&MemberRecord],
        stage: Stage,
        needs_you: bool,
        waiting_on: &[&String],
        now: DateTime<Utc>,
    ) -> TicketProgress {
        let prefix = format!("{}-", t.id);
        let single = self.tickets.len() == 1;
        let posts: Vec<&BoardPost> = self
            .posts
            .iter()
            .filter(|p| single || on_ticket(&prefix, on, p))
            .collect();
        let started = posts.first().and_then(|p| parse_time(&p.timestamp_utc));
        let end = if stage == Stage::Done {
            self.done_at(on)
                .or_else(|| posts.last().and_then(|p| parse_time(&p.timestamp_utc)))
        } else {
            Some(now)
        };
        let quiet = since(
            posts
                .last()
                .copied()
                .or(self.posts.last())
                .and_then(|p| parse_time(&p.timestamp_utc)),
            now,
        );
        let (status, reason) = if stage == Stage::Done {
            (TicketStatus::Done, None)
        } else if !self.run.live {
            let why = if self.run.status == "interrupted" {
                "The run was interrupted before this ticket was finished; you can resume it"
            } else {
                "The run ended before this ticket was finished"
            };
            (TicketStatus::Stopped, Some(why.to_owned()))
        } else if needs_you {
            let why = "Paused until you answer the question above";
            (TicketStatus::NeedsYou, Some(why.to_owned()))
        } else if let Some(why) = self.not_merged(on) {
            (TicketStatus::NotMerged, Some(why))
        } else if self.stuck(on) && quiet >= STALL_AFTER_SECS {
            let why = format!("Nobody has posted for {} min", quiet / 60);
            (TicketStatus::Stalled, Some(why))
        } else if !waiting_on.is_empty() {
            let list: Vec<String> = waiting_on.iter().map(|d| ticket_label(d)).collect();
            let why = format!("Waiting on {} to finish first", list.join(" and "));
            (TicketStatus::Waiting, Some(why))
        } else {
            (TicketStatus::Working, None)
        };
        let last_posts = if status == TicketStatus::Stalled {
            posts
                .iter()
                .rev()
                .take(3)
                .rev()
                .map(|p| (*p).clone())
                .collect()
        } else {
            Vec::new()
        };
        TicketProgress {
            id: t.id.clone(),
            title: self.title_of(t),
            stage,
            members: on.iter().map(|m| m.name.clone()).collect(),
            who: self.who(on, stage),
            stage_secs: since(self.stage_since(on, stage, &posts).or(started), now),
            ticket_secs: match (started, end) {
                (Some(s), Some(e)) => (e - s).num_seconds().max(0),
                _ => 0,
            },
            status,
            quiet_secs: quiet,
            reason,
            last_posts,
        }
    }

    fn stage_facts(&self, t: &Ticket, on: &[&MemberRecord]) -> StageFacts {
        let live = self.run.live;
        let working = |pred: &dyn Fn(RoleId) -> bool| {
            live && on
                .iter()
                .any(|m| pred(m.role) && m.state == MemberState::Working)
        };
        let builders = on
            .iter()
            .filter(|m| m.role == RoleId::Builder && m.state != MemberState::Killed)
            .filter_map(|m| {
                self.tips
                    .iter()
                    .find(|tip| tip.name == m.name)
                    .map(|tip| (m, tip))
            })
            .map(|(m, tip)| {
                let word = if live {
                    latest_word(&self.ledger, &self.tips, Some(&m.name), tip.tip.as_deref())
                } else {
                    self.latest_word_on(Some(&m.name))
                }
                .map(|w| w.approved);
                BuilderFacts {
                    working: live && m.state == MemberState::Working,
                    // A tip that cannot be read is no evidence of work.
                    has_work: (tip.tip.is_some() && !tip.merged) || word.is_some(),
                    word,
                    merged: tip.merged,
                }
            })
            .collect();
        StageFacts {
            merged: self.landed(t, on),
            builders,
            tester_working: working(&|r| r == RoleId::Tester),
            reviewer_working: working(&|r| r != RoleId::Tester && is_independent_qa_role(r)),
        }
    }

    /// Whether the ticket's work is in the root. The merge queue's record counts always. A
    /// completed run passed the finish gate, so all its tickets are done. Any other ended run
    /// goes by [`Self::approved_in_root`]. A live run reads its builders' tips, or a standing whole-run approval
    /// of the root's HEAD.
    fn landed(&self, t: &Ticket, on: &[&MemberRecord]) -> bool {
        if t.merged_sha.is_some() {
            return true;
        }
        if !self.run.live {
            return self.run.status == "completed" || self.approved_in_root(on);
        }
        self.whole_run_landed
            || ticket_merged(t, &self.tips, &self.ledger)
            || (self.tickets.len() == 1 && self.single_ticket_merged())
    }

    /// An ended run, by the live rule from what is stored: at least one of the ticket's builders,
    /// and every one not killed, has a latest word that approves a commit in the root's history;
    /// or the latest whole-run word approves one. Outside git an approval names no commit.
    fn approved_in_root(&self, on: &[&MemberRecord]) -> bool {
        let in_root = |s: &QaSignOff| {
            s.approved
                && match &s.commit_sha {
                    Some(c) => self.landed.contains(c),
                    None => !self.is_git,
                }
        };
        if self.latest_word_on(None).is_some_and(in_root) {
            return true;
        }
        let landed = |m: &&&MemberRecord| self.latest_word_on(Some(&m.name)).is_some_and(in_root);
        let builders = || on.iter().filter(|m| m.role == RoleId::Builder);
        builders().any(|m| landed(&m))
            && builders().all(|m| m.state == MemberState::Killed || landed(&m))
    }

    /// The latest independent word on `builder` (`None`: on the whole run), on any commit.
    fn latest_word_on(&self, builder: Option<&MemberName>) -> Option<&QaSignOff> {
        self.ledger.qa_sign_offs.iter().rev().find(|s| {
            s.builder.as_ref() == builder
                && is_independent_qa_role(s.role)
                && !self.tips.iter().any(|b| b.name == s.verifier)
        })
    }

    /// A run with one ticket may not list its builders on it (it started before tickets); its
    /// ticket is merged by the same rule over every builder.
    fn single_ticket_merged(&self) -> bool {
        let mut t = Ticket::new(
            "",
            "",
            crate::core::types::WorkflowMode::Standard,
            Vec::new(),
        );
        t.builders = self.tips.iter().map(|b| b.name.clone()).collect();
        !t.builders.is_empty() && ticket_merged(&t, &self.tips, &self.ledger)
    }

    /// The members on the ticket. A run with one ticket has everyone but the team lead on it.
    fn members_on(&self, t: &Ticket) -> Vec<&MemberRecord> {
        self.members
            .iter()
            .filter(|m| {
                if self.tickets.len() == 1 {
                    !m.name.is_coordinator()
                } else {
                    t.builders.contains(&m.name) || t.reviewers.contains(&m.name)
                }
            })
            .collect()
    }

    fn decision_ticket(&self, d: &SwarmEscalation) -> Option<String> {
        if let [only] = self.tickets.as_slice() {
            return Some(only.id.clone());
        }
        let asker = d
            .design_check
            .as_ref()
            .and_then(|c| MemberName::parse_any(&c.target_member).ok());
        if let Some(t) = asker.and_then(|m| ticket_of(&self.tickets, &m)) {
            return Some(t.id.clone());
        }
        let channel = d.channel.trim_start_matches('#');
        self.tickets
            .iter()
            .find(|t| is_ticket_channel(&format!("{}-", t.id), &self.members_on(t), channel))
            .map(|t| t.id.clone())
    }

    /// Why a builder's approved work on the ticket was not added to the project, in plain words.
    fn not_merged(&self, on: &[&MemberRecord]) -> Option<String> {
        let failed = self
            .merge
            .builders
            .iter()
            .find(|s| s.status == "failed" && on.iter().any(|m| m.name == s.builder))?;
        if let Some(why) = &self.merge.stop_reason {
            return Some(stopped_queue(why));
        }
        let told = self.posts.iter().rev().find(|p| {
            p.sender.as_str() == MERGE_QUEUE_SENDER
                && p.signals
                    .member_mentions
                    .iter()
                    .any(|m| m == failed.builder.as_str())
        });
        Some(why_not_added(told.map(|p| p.text.as_str())).to_owned())
    }

    /// Whether the watchdog sees the ticket as stuck: one of its members has an unanswered
    /// mention and is not working, or the whole run is idle.
    fn stuck(&self, on: &[&MemberRecord]) -> bool {
        matches!(
            self.stall.swarm,
            StallDiagnosis::GlobalIdle { .. } | StallDiagnosis::CoordinatorUnread { .. }
        ) || self
            .stall
            .stuck
            .iter()
            .any(|s| on.iter().any(|m| m.name == s.target))
    }

    fn who(&self, on: &[&MemberRecord], stage: Stage) -> Vec<MemberName> {
        let on: Vec<&&MemberRecord> = on
            .iter()
            .filter(|m| m.state != MemberState::Killed)
            .collect();
        let pick = |pred: &dyn Fn(&MemberRecord) -> bool| -> Vec<MemberName> {
            on.iter()
                .filter(|m| pred(m))
                .map(|m| m.name.clone())
                .collect()
        };
        // Nobody works on an ended run, whatever its store last said.
        let working = if self.run.live {
            pick(&|m| m.state == MemberState::Working)
        } else {
            Vec::new()
        };
        if !working.is_empty() || stage == Stage::Done {
            return working;
        }
        match stage {
            Stage::WritingChecks => pick(&|m| m.role == RoleId::Tester),
            Stage::InReview => {
                pick(&|m| m.role != RoleId::Tester && is_independent_qa_role(m.role))
            }
            Stage::Merging => vec![MemberName::coordinator()],
            _ => pick(&|m| m.role == RoleId::Builder),
        }
    }

    /// When the ticket entered its stage, from the facts that moved it there. `None`: since the
    /// ticket's first post.
    fn stage_since(
        &self,
        on: &[&MemberRecord],
        stage: Stage,
        posts: &[&BoardPost],
    ) -> Option<DateTime<Utc>> {
        let by = |p: &&&BoardPost, role: RoleId| {
            self.members
                .iter()
                .any(|m| m.name == p.sender && m.role == role)
        };
        let first_by = |role: RoleId| {
            posts
                .iter()
                .find(|p| by(p, role))
                .and_then(|p| parse_time(&p.timestamp_utc))
        };
        let last_by = |role: RoleId| {
            posts
                .iter()
                .rev()
                .find(|p| by(p, role))
                .and_then(|p| parse_time(&p.timestamp_utc))
        };
        match stage {
            Stage::ReadingCode => None,
            // Since the test writer's first post.
            Stage::WritingChecks => first_by(RoleId::Tester),
            // Since the latest request for changes, else the builder's first post.
            Stage::Building => self
                .latest_word_at(on, false)
                .or_else(|| first_by(RoleId::Builder)),
            // Since the builder last posted (its hand-off).
            Stage::InReview => last_by(RoleId::Builder),
            // Since the approval.
            Stage::Merging => self.latest_word_at(on, true),
            Stage::Done => self.done_at(on),
        }
    }

    /// When the ticket was done: the latest of its builders' approvals, when every one of them
    /// has one standing. Otherwise the whole run's approval finished it. A final review of a
    /// batch comes after its tickets were done, and must not make each look as long as the run.
    fn done_at(&self, on: &[&MemberRecord]) -> Option<DateTime<Utc>> {
        let time = |w: &QaSignOff| parse_time(&w.recorded_at_utc);
        // The last word on each of the ticket's builders still on the team.
        let own: Vec<_> = self
            .tips
            .iter()
            .filter(|tip| tip.live && on.iter().any(|m| m.name == tip.name))
            .map(|tip| self.last_word(tip).filter(|w| w.approved))
            .collect();
        if !own.is_empty() && own.iter().all(Option::is_some) {
            return own.into_iter().flatten().filter_map(time).max();
        }
        self.latest_word_on(None)
            .filter(|w| w.approved)
            .and_then(time)
    }

    /// The last approval or request for changes that stands on a builder: on its current commit
    /// while the run is live, the last one stored once it has ended.
    fn last_word(&self, tip: &BuilderTip) -> Option<&QaSignOff> {
        if self.run.live {
            latest_word(
                &self.ledger,
                &self.tips,
                Some(&tip.name),
                tip.tip.as_deref(),
            )
        } else {
            self.latest_word_on(Some(&tip.name))
        }
    }

    /// When the latest approval (or request for changes) on a builder of the ticket was recorded:
    /// on its current tip in a live run, on any commit in an ended one.
    fn latest_word_at(&self, on: &[&MemberRecord], approved: bool) -> Option<DateTime<Utc>> {
        self.tips
            .iter()
            .filter(|tip| on.iter().any(|m| m.name == tip.name))
            .filter_map(|tip| self.last_word(tip))
            .filter(|w| w.approved == approved)
            .filter_map(|w| parse_time(&w.recorded_at_utc))
            .max()
    }

    fn title_of(&self, t: &Ticket) -> String {
        if !t.title.trim().is_empty() {
            return t.title.clone();
        }
        self.title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "This run".to_owned())
    }
}

/// A ticket's channel is named `<id>-…` (a batch makes them so), or is one of its members'
/// own channels other than `main`.
fn is_ticket_channel(prefix: &str, on: &[&MemberRecord], channel: &str) -> bool {
    channel.starts_with(prefix)
        || on.iter().any(|m| {
            m.channels
                .iter()
                .any(|c| !c.is_main() && c.as_str() == channel)
        })
}

/// A post is on the ticket when it is on one of the ticket's channels, or is by or to one of
/// its members.
fn on_ticket(prefix: &str, on: &[&MemberRecord], p: &BoardPost) -> bool {
    is_ticket_channel(prefix, on, p.channel.as_str())
        || on
            .iter()
            .any(|m| m.name == p.sender || m.is_addressed_by(p))
}

/// Why nothing can be added while the merge queue is stopped, in the owner's words.
fn stopped_queue(why: &StopReason) -> String {
    const SWITCH: &str = "the app you use for git, such as GitHub Desktop or your code editor, can do that. Then ask the team lead to add the work";
    match why {
        StopReason::Detached { base: Some(base) } => format!(
            "Approved, but nothing can be added to your project while its folder is not on a branch. Switch the project folder back to branch '{base}', the one this run started on; {SWITCH}"
        ),
        StopReason::Detached { base: None } => format!(
            "Approved, but nothing can be added to your project while its folder is not on a branch. Switch the project folder to the branch this run's work belongs on; {SWITCH}"
        ),
        StopReason::StartNotHere { current } => format!(
            "Approved, but nothing can be added to your project while its folder is on branch '{current}', which does not hold the point this run started from. Switch the project folder to the branch this run's work belongs on; {SWITCH}"
        ),
        StopReason::OtherBranch { current, base } => format!(
            "Approved, but nothing can be added to your project while its folder is on branch '{current}' instead of branch '{base}', where this run started. Switch the project folder back to branch '{base}'; {SWITCH}"
        ),
        StopReason::HistoryChanged => "Approved, but nothing can be added to your project: the saved history of its folder was changed after this run started (for example, saved changes were undone or rewritten), so it no longer holds the point this run started from. Put that history back as it was (or ask whoever changed it to) and then ask the team lead to add the work; otherwise stop this run and start a new one".to_owned(),
    }
}

/// `t3` reads "ticket 3"; any other id is shown as it is.
fn ticket_label(id: &str) -> String {
    match id.strip_prefix('t') {
        Some(n) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => format!("ticket {n}"),
        _ => format!("ticket {id}"),
    }
}

fn parse_time(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Whole seconds from `from` to `now`; 0 when unknown.
fn since(from: Option<DateTime<Utc>>, now: DateTime<Utc>) -> i64 {
    from.map_or(0, |f| (now - f).num_seconds().max(0))
}

#[cfg(test)]
mod tests {
    use super::{OUTSIDE_OWNED_PATHS, REBASE_ADVICE, why_not_added};

    #[test]
    fn the_reason_for_work_not_added_names_who_was_really_asked() {
        let post = |tail: &str| format!("@b1 Merge queue: commit abc did not merge: {tail}");
        let clash = post(&format!("CONFLICT (content) in a.txt. {REBASE_ADVICE}"));
        assert!(why_not_added(Some(&clash)).contains("the builder has been asked"));
        let outside = post(&format!("{OUTSIDE_OWNED_PATHS} @b1's owned paths: x.txt."));
        assert!(why_not_added(Some(&outside)).contains("outside the ones its builder was given"));
        // A file of the owner's named like git's word for a clash is still a file in the way.
        let in_the_way = post("error: untracked files would be overwritten: CONFLICT.md.");
        assert!(why_not_added(Some(&in_the_way)).contains("in your project folder is in the way"));
        assert!(!why_not_added(None).contains("asked"));
    }
}
