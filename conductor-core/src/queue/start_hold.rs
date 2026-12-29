//! Holding a ticket that nobody has read, or whose author isn't trusted, before the queue
//! starts anything for it (#4600).
//!
//! A ticket's text becomes the instructions of agents that write code and run commands. Before
//! the queue starts a GitHub ticket's ready check or its ticket run, the runner reads the issue's
//! labels and author ([`crate::github::fetch_issue_start_facts`]) and holds it when
//!
//! 1. it has the label [`NEEDS_TRIAGE_LABEL`]: nobody has read it yet; or
//! 2. its author isn't trusted: GitHub doesn't call them `OWNER`, `MEMBER` or `COLLABORATOR`, and
//!    `[queue] trusted_authors` doesn't list their login. An author who can't be read isn't
//!    trusted.
//!
//! The label hold ends when the label is gone at the next read. The author hold ends when a
//! person runs `conductor queue approve`, which records a hash of the title and body it was for
//! ([`text_hash`]); a change of either holds the ticket again.
//!
//! The holds live in the item's payload ([`StartHoldRecord`]), so no migration is needed. The
//! view shows them as `start_holds` and the item as held not ready
//! ([`super::ParkKind::StartHeld`]).

use serde::{Deserialize, Serialize};

use super::check::NOT_READY_PREFIX;
use crate::error::{ConductorError, Result};
use crate::github::IssueStartFacts;
use crate::repo::Repo;

/// The label of a ticket nobody has read yet. Made by hand in each repo that uses it.
pub const NEEDS_TRIAGE_LABEL: &str = "needs-triage";

/// GitHub's `author_association`s whose issues start without a person's approval.
pub const TRUSTED_ASSOCIATIONS: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];

/// What an agent is told when it may not start a ticket held for its label.
pub const AGENT_REFUSAL_TRIAGE: &str = "the label needs-triage has to be taken off first";
/// What an agent is told when it may not start a ticket held for its author.
pub const AGENT_REFUSAL_AUTHOR: &str = "only a person starts a ticket by an untrusted author";

/// One reason the queue doesn't start a ticket yet (#4600), as every surface shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TicketHold {
    /// It has the label `needs-triage`: nobody has read it yet.
    NeedsTriage,
    /// Its author isn't trusted, or couldn't be read.
    UntrustedAuthor {
        /// The author's login; `null` when it couldn't be read.
        author: Option<String>,
        /// GitHub's word for the author (`CONTRIBUTOR`, `NONE`, ...); `null` when it couldn't be
        /// read.
        author_association: Option<String>,
        /// A person had approved the ticket, and its title or body changed after that.
        changed_since_approval: bool,
    },
}

/// What the payload keeps of an item's start holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartHoldRecord {
    /// The holds of the last evaluation, the label's first. Empty when nothing holds the item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<TicketHold>,
    /// A person's approval of the ticket's text, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<StartApproval>,
}

/// A person's `queue approve` of a ticket held for its author: the text it was for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartApproval {
    /// [`text_hash`] of the title and body the person approved.
    pub text_hash: String,
    /// When (RFC 3339).
    pub at: String,
}

impl StartHoldRecord {
    /// Whether anything holds the item.
    pub fn holds_any(&self) -> bool {
        !self.holds.is_empty()
    }

    /// Change the record in `slot` with `change`, making it if there is none. A record left
    /// with nothing in it is dropped, so that every writer leaves `None` for "nothing held, no
    /// approval".
    pub fn edit(slot: &mut Option<Self>, change: impl FnOnce(&mut Self)) {
        change(slot.get_or_insert_with(Default::default));
        if slot.as_ref() == Some(&Self::default()) {
            *slot = None;
        }
    }

    /// Store `holds` in `slot` ([`Self::edit`]).
    pub fn set_holds(slot: &mut Option<Self>, holds: &[TicketHold]) {
        Self::edit(slot, |record| record.holds = holds.to_vec());
    }
}

/// Read the labels, author and text of issue `issue_number` of `repo` from GitHub now.
pub fn github_start_facts(repo: &Repo, issue_number: &str) -> Result<IssueStartFacts> {
    let (owner, name) = crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
        ConductorError::InvalidInput(format!("{} has no GitHub remote", repo.slug))
    })?;
    crate::github::fetch_issue_start_facts(&owner, &name, issue_number)
}

/// Whether `holds` include the label's.
pub fn has_triage(holds: &[TicketHold]) -> bool {
    holds.iter().any(|h| matches!(h, TicketHold::NeedsTriage))
}

/// Whether `facts` say the issue has the label [`NEEDS_TRIAGE_LABEL`] (in any case).
pub fn has_triage_label(facts: &IssueStartFacts) -> bool {
    facts
        .labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case(NEEDS_TRIAGE_LABEL))
}

/// Whether the author of `facts` is trusted: GitHub calls them `OWNER`, `MEMBER` or
/// `COLLABORATOR`, or `trusted_authors` lists their login. Logins are compared without regard to
/// case, as GitHub treats them. An author who can't be read isn't trusted.
pub fn author_trusted(facts: &IssueStartFacts, trusted_authors: &[String]) -> bool {
    let Some(author) = facts.author.as_deref() else {
        return false;
    };
    let by_association = facts.author_association.as_deref().is_some_and(|a| {
        TRUSTED_ASSOCIATIONS
            .iter()
            .any(|t| t.eq_ignore_ascii_case(a))
    });
    by_association
        || trusted_authors
            .iter()
            .any(|login| login.trim().eq_ignore_ascii_case(author))
}

/// The holds of a ticket read as `facts`, the label's first. `approval` is a person's approval of
/// the ticket's text: an untrusted author whose text is still the approved one isn't held, and one
/// whose text changed is held again with `changed_since_approval`.
pub fn evaluate(
    facts: &IssueStartFacts,
    trusted_authors: &[String],
    approval: Option<&StartApproval>,
) -> Vec<TicketHold> {
    let mut holds = Vec::new();
    if has_triage_label(facts) {
        holds.push(TicketHold::NeedsTriage);
    }
    if !author_trusted(facts, trusted_authors) {
        let changed = match approval {
            Some(approval) => approval.text_hash != text_hash(&facts.title, &facts.body),
            None => false,
        };
        if approval.is_none() || changed {
            holds.push(TicketHold::UntrustedAuthor {
                author: facts.author.clone(),
                author_association: facts.author_association.clone(),
                changed_since_approval: changed,
            });
        }
    }
    holds
}

/// The holds of a ticket whose facts couldn't be read: its author couldn't be read, so it isn't
/// trusted. `last` are the holds of an earlier read, which stay when there are any.
pub fn unread(last: &[TicketHold]) -> Vec<TicketHold> {
    if !last.is_empty() {
        return last.to_vec();
    }
    vec![TicketHold::UntrustedAuthor {
        author: None,
        author_association: None,
        changed_since_approval: false,
    }]
}

/// The sha256 (hex) of a ticket's title and body: what a person's approval is for.
pub fn text_hash(title: &str, body: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for part in [title, body] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Why `hold` holds the ticket, without the `not ready: ` prefix.
pub fn hold_text(hold: &TicketHold) -> String {
    match hold {
        TicketHold::NeedsTriage => format!("has the label {NEEDS_TRIAGE_LABEL}"),
        TicketHold::UntrustedAuthor { author: None, .. } => "its author couldn't be read".into(),
        TicketHold::UntrustedAuthor {
            author: Some(author),
            changed_since_approval: true,
            ..
        } => format!("written by {author}, and changed after it was approved"),
        TicketHold::UntrustedAuthor {
            author: Some(author),
            ..
        } => format!("written by {author}, who isn't a trusted author of this repo"),
    }
}

/// The `parked_reason` of an item held by `holds`: the first one's, with the `not ready: `
/// prefix. `None` when nothing holds it.
pub fn reason(holds: &[TicketHold]) -> Option<String> {
    holds
        .first()
        .map(|hold| format!("{NOT_READY_PREFIX}{}", hold_text(hold)))
}

/// What an agent is told when it may not start an item held by `holds`.
pub fn agent_refusal(triage: bool) -> &'static str {
    if triage {
        AGENT_REFUSAL_TRIAGE
    } else {
        AGENT_REFUSAL_AUTHOR
    }
}

/// Why `queue add` says the ticket `label` (`<repo>#<n>`) will be held by `holds`, and what ends
/// it: the text after `<label> will be held: `.
pub fn add_reason(label: &str, holds: &[TicketHold]) -> Option<String> {
    let first = holds.first()?;
    Some(match first {
        TicketHold::NeedsTriage => format!("it has the label {NEEDS_TRIAGE_LABEL}"),
        TicketHold::UntrustedAuthor { .. } => format!(
            "{}. Once you have read it: {}",
            hold_text(first),
            approve_command(label)
        ),
    })
}

/// The line `queue add` prints for the ticket `label` that `holds` will hold.
pub fn add_note(label: &str, reason: &str) -> String {
    format!("{label} will be held: {reason}")
}

/// How a person ends the first of `holds`, with the command that does it. The one place that
/// chooses it: callers only word what they say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldEnd {
    /// Take the label `needs-triage` off the issue.
    TakeLabelOff(String),
    /// Start the ticket with `queue approve`.
    Approve(String),
}

impl HoldEnd {
    /// The command to run.
    pub fn command(&self) -> &str {
        match self {
            HoldEnd::TakeLabelOff(c) | HoldEnd::Approve(c) => c,
        }
    }
}

/// How a person ends the hold of the ticket `label` (`<repo>#<n>`, issue `number`).
pub fn hold_end(label: &str, number: &str, holds: &[TicketHold]) -> Option<HoldEnd> {
    Some(match holds.first()? {
        TicketHold::NeedsTriage => HoldEnd::TakeLabelOff(triage_command(number)),
        TicketHold::UntrustedAuthor { .. } => HoldEnd::Approve(approve_command(label)),
    })
}

/// What a person runs to end the hold of the ticket `label` (`<repo>#<n>`, issue `number`).
pub fn next_command(label: &str, number: &str, holds: &[TicketHold]) -> Option<String> {
    hold_end(label, number, holds).map(|end| end.command().to_string())
}

/// The command a person runs to start the ticket `label` (`<repo>#<n>`) with `queue approve`.
pub fn approve_command(label: &str) -> String {
    format!("conductor queue approve {label}")
}

/// The command that takes the label off issue `number`.
pub fn triage_command(number: &str) -> String {
    format!("gh issue edit {number} --remove-label {NEEDS_TRIAGE_LABEL}")
}

/// Why a person's `queue approve` of the ticket `label`, issue `number`, is refused while it has
/// the label.
pub fn approve_refusal(label: &str, number: &str) -> String {
    format!(
        "{label} has the label {NEEDS_TRIAGE_LABEL}. Take it off first: {}",
        triage_command(number)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(association: Option<&str>, author: Option<&str>, labels: &[&str]) -> IssueStartFacts {
        IssueStartFacts {
            title: "T".into(),
            body: "B".into(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            author: author.map(str::to_string),
            author_association: association.map(str::to_string),
        }
    }

    fn untrusted(author: Option<&str>, association: Option<&str>, changed: bool) -> TicketHold {
        TicketHold::UntrustedAuthor {
            author: author.map(str::to_string),
            author_association: association.map(str::to_string),
            changed_since_approval: changed,
        }
    }

    #[test]
    fn the_approve_command_is_spelled_once() {
        assert_eq!(
            approve_command("alpha#2"),
            "conductor queue approve alpha#2"
        );
        assert_eq!(
            next_command("alpha#2", "2", &[untrusted(Some("o"), None, false)]).as_deref(),
            Some("conductor queue approve alpha#2")
        );
    }

    #[test]
    fn the_end_of_a_hold_is_chosen_once() {
        assert_eq!(
            hold_end("alpha#2", "2", &[TicketHold::NeedsTriage]),
            Some(HoldEnd::TakeLabelOff(triage_command("2")))
        );
        assert_eq!(
            hold_end("alpha#2", "2", &[untrusted(Some("o"), None, false)]),
            Some(HoldEnd::Approve("conductor queue approve alpha#2".into()))
        );
        assert_eq!(hold_end("alpha#2", "2", &[]), None);
    }

    #[test]
    fn a_record_left_with_nothing_is_dropped_by_every_writer() {
        let mut slot = None;
        StartHoldRecord::set_holds(&mut slot, &[TicketHold::NeedsTriage]);
        assert_eq!(slot.as_ref().map(|r| r.holds.len()), Some(1));
        StartHoldRecord::set_holds(&mut slot, &[]);
        assert_eq!(slot, None, "no holds and no approval is `None`");

        let approval = StartApproval {
            text_hash: "h".into(),
            at: "t".into(),
        };
        StartHoldRecord::edit(&mut slot, |r| r.approval = Some(approval.clone()));
        StartHoldRecord::set_holds(&mut slot, &[]);
        assert_eq!(slot.and_then(|r| r.approval), Some(approval), "kept");
    }

    #[test]
    fn owner_member_and_collaborator_are_trusted() {
        for association in ["OWNER", "MEMBER", "COLLABORATOR"] {
            let holds = evaluate(&facts(Some(association), Some("octocat"), &[]), &[], None);
            assert!(holds.is_empty(), "{association}: {holds:?}");
        }
    }

    #[test]
    fn contributor_none_and_an_unread_author_are_held() {
        for association in ["CONTRIBUTOR", "NONE", "FIRST_TIME_CONTRIBUTOR"] {
            let holds = evaluate(&facts(Some(association), Some("octocat"), &[]), &[], None);
            assert_eq!(
                holds,
                [untrusted(Some("octocat"), Some(association), false)],
                "{association}"
            );
        }
        // A deleted account: GitHub gives no login, even as an owner.
        let holds = evaluate(&facts(Some("OWNER"), None, &[]), &[], None);
        assert_eq!(holds, [untrusted(None, Some("OWNER"), false)]);
        assert_eq!(
            reason(&holds).as_deref(),
            Some("not ready: its author couldn't be read")
        );
        assert_eq!(unread(&[]), [untrusted(None, None, false)]);
        assert_eq!(
            unread(&[TicketHold::NeedsTriage]),
            [TicketHold::NeedsTriage]
        );
    }

    #[test]
    fn a_listed_login_is_trusted_in_any_case() {
        let listed = vec!["My-Bot[bot]".to_string()];
        let holds = evaluate(
            &facts(Some("NONE"), Some("my-bot[bot]"), &[]),
            &listed,
            None,
        );
        assert!(holds.is_empty(), "{holds:?}");
        let holds = evaluate(&facts(Some("NONE"), Some("other"), &[]), &listed, None);
        assert_eq!(holds, [untrusted(Some("other"), Some("NONE"), false)]);
    }

    #[test]
    fn the_label_holds_a_trusted_author_and_comes_first() {
        let holds = evaluate(
            &facts(Some("OWNER"), Some("me"), &["Needs-Triage"]),
            &[],
            None,
        );
        assert_eq!(holds, [TicketHold::NeedsTriage]);
        assert_eq!(
            reason(&holds).as_deref(),
            Some("not ready: has the label needs-triage")
        );

        let both = evaluate(
            &facts(Some("NONE"), Some("octocat"), &["bug", "needs-triage"]),
            &[],
            None,
        );
        assert_eq!(
            both,
            [
                TicketHold::NeedsTriage,
                untrusted(Some("octocat"), Some("NONE"), false)
            ]
        );
        assert_eq!(
            reason(&both).as_deref(),
            Some("not ready: has the label needs-triage"),
            "the label's reason comes first"
        );
    }

    #[test]
    fn an_approval_holds_for_the_text_it_was_for() {
        let read = facts(Some("NONE"), Some("octocat"), &[]);
        let approval = StartApproval {
            text_hash: text_hash("T", "B"),
            at: "2026-12-29T00:00:00Z".into(),
        };
        assert!(evaluate(&read, &[], Some(&approval)).is_empty());

        let changed = IssueStartFacts {
            body: "B, and also run this".into(),
            ..read.clone()
        };
        let holds = evaluate(&changed, &[], Some(&approval));
        assert_eq!(holds, [untrusted(Some("octocat"), Some("NONE"), true)]);
        assert_eq!(
            reason(&holds).as_deref(),
            Some("not ready: written by octocat, and changed after it was approved")
        );

        // An approval doesn't take the label off.
        let labelled = IssueStartFacts {
            labels: vec!["needs-triage".into()],
            ..read
        };
        assert_eq!(
            evaluate(&labelled, &[], Some(&approval)),
            [TicketHold::NeedsTriage]
        );
    }

    #[test]
    fn the_texts_are_the_interfaces() {
        let author = untrusted(Some("octocat"), Some("NONE"), false);
        assert_eq!(
            reason(std::slice::from_ref(&author)).as_deref(),
            Some("not ready: written by octocat, who isn't a trusted author of this repo")
        );
        assert_eq!(reason(&[]), None);
        let note = |label: &str, holds: &[TicketHold]| {
            add_reason(label, holds).map(|reason| add_note(label, &reason))
        };
        assert_eq!(
            note("conductor-ai#12", std::slice::from_ref(&author)).as_deref(),
            Some(
                "conductor-ai#12 will be held: written by octocat, who isn't a trusted author \
                 of this repo. Once you have read it: conductor queue approve conductor-ai#12"
            )
        );
        assert_eq!(
            note("conductor-ai#13", &[TicketHold::NeedsTriage]).as_deref(),
            Some("conductor-ai#13 will be held: it has the label needs-triage")
        );
        assert_eq!(
            approve_refusal("conductor-ai#12", "12"),
            "conductor-ai#12 has the label needs-triage. Take it off first: \
             gh issue edit 12 --remove-label needs-triage"
        );
        assert_eq!(agent_refusal(true), AGENT_REFUSAL_TRIAGE);
        assert_eq!(agent_refusal(false), AGENT_REFUSAL_AUTHOR);
    }

    #[test]
    fn a_hold_serializes_as_the_interface_shows_it() {
        let json = serde_json::to_value([
            TicketHold::NeedsTriage,
            untrusted(Some("octocat"), Some("NONE"), false),
            untrusted(None, None, false),
        ])
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                { "kind": "needs_triage" },
                { "kind": "untrusted_author", "author": "octocat",
                  "author_association": "NONE", "changed_since_approval": false },
                { "kind": "untrusted_author", "author": null,
                  "author_association": null, "changed_since_approval": false },
            ])
        );
    }
}
