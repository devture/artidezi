// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The factual push message for ntfy: a title and a compact plain-text body built by the
//! controller.
//!
//! Every label, count and link is built from trusted identifiers and configuration. Untrusted text
//! (forge titles, the first line of a task) is quoted, stripped of control and formatting
//! characters, defanged so apps do not turn it into links, and capped shorter than in email.
//! Markdown stays off, so nothing in it is interpreted. The title never carries untrusted text.
//! The body stays under ntfy's message size limit: items that do not fit are summarized like
//! those beyond the item cap, and are not marked delivered.

use std::fmt::Write;

use artidezi_config::Config;
use artidezi_contract::time::Timestamp;
use artidezi_store::model::*;
use serde::Serialize;

use super::Selection;
use super::render::{plain, summary, test_note, untrusted};

/// The longest untrusted title shown in a push message, in characters.
pub const PUSH_TITLE_LIMIT: usize = 80;
/// The longest message body, in bytes. ntfy turns larger messages into attachments or refuses
/// them (its default limit is 4,096 bytes).
pub const PUSH_BODY_LIMIT: usize = 3_800;

/// A link button on the notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NtfyAction {
    /// Always `view`: opens the URL.
    pub action: &'static str,
    pub label: &'static str,
    pub url: String,
}

/// One message for ntfy's JSON publishing API. Its debug output leaves out the topic: the name is
/// enough to read the messages on a server that lets anyone read.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct NtfyMessage {
    pub topic: String,
    pub title: String,
    pub message: String,
    /// 1 (min) to 5 (max); see [`priority`].
    pub priority: u8,
    pub tags: Vec<&'static str>,
    /// Opened when the notification is tapped: the Attention page.
    pub click: String,
    pub actions: Vec<NtfyAction>,
    /// Always false: untrusted text must not be interpreted as Markdown.
    pub markdown: bool,
}

impl std::fmt::Debug for NtfyMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NtfyMessage")
            .field("topic", &"[redacted]")
            .field("title", &self.title)
            .field("message", &self.message)
            .field("priority", &self.priority)
            .field("tags", &self.tags)
            .field("click", &self.click)
            .field("actions", &self.actions)
            .field("markdown", &self.markdown)
            .finish()
    }
}

/// Which priority a message gets, from the items it shows: high when a new one is a system
/// problem or a question waiting for an answer, low for a reminder (nothing new), and the default
/// otherwise.
pub fn priority(selection: &Selection<'_>, shown: usize) -> u8 {
    let urgent = |item: &AttentionItem| {
        item.kind == AttentionKind::System
            || (item.kind == AttentionKind::Decision && item.reason == "question")
    };
    if selection.reminder {
        2
    } else if selection.listed[..shown.min(selection.listed.len())]
        .iter()
        .any(|(item, new)| *new && urgent(item))
    {
        4
    } else {
        3
    }
}

/// Whether the title says how many items are new: some are, and not all, listed or not. A message
/// that lists only new items says so instead.
fn title_counts_new(selection: &Selection<'_>) -> bool {
    !selection.reminder
        && !selection.only_new
        && selection.new < selection.listed.len() + selection.more
}

/// `3 need attention (1 new) · ArtiDezi main`, like the email subject: the count first, and the
/// new count only when some are not new. A reminder says what is still open, and a message that
/// lists only new items counts those: `New: 2 need attention · ArtiDezi main`.
fn title(instance: &str, selection: &Selection<'_>) -> String {
    let total = selection.listed.len() + selection.more;
    let verb = |n: usize| if n == 1 { "needs" } else { "need" };
    if selection.only_new && !selection.reminder && selection.new > 0 {
        let new = selection.new;
        return format!("New: {new} {} attention · ArtiDezi {instance}", verb(new));
    }
    let verb = verb(total);
    if selection.reminder {
        format!("Reminder: {total} still {verb} attention · ArtiDezi {instance}")
    } else if title_counts_new(selection) {
        format!(
            "{total} {verb} attention ({} new) · ArtiDezi {instance}",
            selection.new
        )
    } else {
        format!("{total} {verb} attention · ArtiDezi {instance}")
    }
}

/// Renders the push message of one subscription for one user. Returns the message and how many
/// of the selection's listed items it shows: those after them did not fit and are counted as more.
pub fn render(
    config: &Config,
    subscription: &AttentionSubscription,
    topic: &str,
    selection: &Selection<'_>,
    now: Timestamp,
) -> (NtfyMessage, usize) {
    let base = config
        .instance
        .web_base_url
        .as_deref()
        .unwrap_or("")
        .trim_end_matches('/');
    let instance: String = plain(&config.instance.name).chars().take(40).collect();
    let name: String = plain(&subscription.name).chars().take(40).collect();
    let summary = summary(selection);
    let summary = if summary.is_empty() {
        "Nothing open".to_owned()
    } else {
        summary
    };
    let nothing_open = selection.listed.is_empty() && selection.more == 0;
    let mut message =
        if selection.reminder || (selection.test && selection.new == 0 && !nothing_open) {
            format!("Still open, nothing new · {summary} · {name}\n")
        } else {
            format!("{summary} · {name}\n")
        };
    if let Some(note) = test_note(selection) {
        message = format!("{note}\n{message}");
    }

    // Items are shown by project, but cut in selection order, so the ones a cut leaves out are
    // the last selected: never-delivered items stay ahead of the rest.
    struct Line<'a> {
        /// Instance items last, then by project.
        group: (bool, &'a str),
        index: usize,
        new: bool,
        /// Without the `[New] ` marker.
        text: String,
    }
    let mut lines: Vec<Line<'_>> = Vec::new();
    for (index, (item, new)) in selection.listed.iter().enumerate() {
        let project = item.project.as_deref();
        let title = untrusted(&item.details.untrusted_title, PUSH_TITLE_LIMIT);
        let quoted = if title.is_empty() {
            String::new()
        } else {
            format!(" “{title}”")
        };
        lines.push(Line {
            group: (project.is_none(), project.unwrap_or("")),
            index,
            new: *new,
            text: format!(
                "• {}: {}{quoted} · open {}\n",
                item.needed(),
                plain(&item.details.label),
                attention_age(item.opened_at, now)
            ),
        });
    }
    lines.sort_by(|a, b| a.group.cmp(&b.group).then(a.index.cmp(&b.index)));
    let more_line = |more: usize| {
        if selection.only_new {
            format!("\n…and {more} more open on the Attention page.")
        } else {
            format!("\n…and {more} more on the Attention page.")
        }
    };
    // Markers go with the title's `(M new)`: they help only when some items are not new, even when
    // those are cut.
    let mark = title_counts_new(selection);
    // Shows the longest prefix of the selection order that fits with its headings and the
    // overflow line it would need.
    let mut shown = selection.listed.len();
    let body = loop {
        let mut body = message.clone();
        let mut group = None;
        for line in lines.iter().filter(|line| line.index < shown) {
            if group != Some(line.group) {
                let heading: String = match line.group {
                    (true, _) => "Instance".into(),
                    (false, project) => plain(project).chars().take(60).collect(),
                };
                write!(body, "\n{heading}:\n").unwrap();
                group = Some(line.group);
            }
            if mark && line.new {
                body.push_str("• [New] ");
                body.push_str(&line.text["• ".len()..]);
            } else {
                body.push_str(&line.text);
            }
        }
        let more = selection.more + selection.listed.len() - shown;
        if more > 0 {
            body.push_str(&more_line(more));
        }
        if body.len() <= PUSH_BODY_LIMIT || shown == 0 {
            break body;
        }
        shown -= 1;
    };
    message = body.trim_end().to_owned();
    let title = title(&instance, selection);
    let ntfy = NtfyMessage {
        topic: topic.to_owned(),
        title: if selection.test {
            format!("[Test] {title}")
        } else {
            title
        },
        message,
        priority: priority(selection, shown),
        tags: vec![if selection.reminder { "repeat" } else { "bell" }],
        // Tapping the notification opens the Attention page, so it needs no button of its own.
        click: format!("{base}/attention"),
        actions: vec![NtfyAction {
            action: "view",
            label: "Settings",
            url: format!("{base}/account#notifications"),
        }],
        markdown: false,
    };
    (ntfy, shown)
}
