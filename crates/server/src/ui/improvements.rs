// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! Improvement issues and their fixes: event labels for a task's activity.

use super::*;

/// The issue an event names, as `#N`, when it names one.
fn issue_ref(event: &Event) -> String {
    event.payload["issue"]
        .as_u64()
        .or_else(|| event.payload["number"].as_u64())
        .map_or_else(String::new, |number| format!(" #{number}"))
}

/// The activity label and tone of an improvement or fix event; `None` for other events.
pub(in super::super) fn event_label(event: &Event) -> Option<(String, &'static str)> {
    let issue = issue_ref(event);
    let (label, tone) = match event.kind.as_str() {
        "improvement.not_offered" => ("Improvement findings not offered".to_owned(), "neutral"),
        "improvement.findings_received" => ("Improvement findings received".into(), "neutral"),
        "improvement.findings_missing" => {
            ("Improvement findings did not arrive".into(), "attention")
        }
        "improvement.findings_processed" => {
            let count = event.payload["findings"].as_u64().unwrap_or(0);
            (
                format!(
                    "{count} improvement finding{} recorded",
                    if count == 1 { "" } else { "s" }
                ),
                "success",
            )
        }
        "improvement.findings_rejected" => ("Improvement findings rejected".into(), "attention"),
        "improvement.findings_ignored" => (
            "Improvement findings ignored for this outcome".into(),
            "neutral",
        ),
        "improvement.issue_planned" => ("Improvement issue prepared".into(), "neutral"),
        "improvement.issue_opened" => (format!("Improvement issue{issue} opened"), "success"),
        "improvement.covered" => (format!("Finding already covered by{issue}"), "neutral"),
        "improvement.comment_planned" => ("Evidence comment prepared".into(), "neutral"),
        "improvement.comment_posted" => (format!("New evidence added to{issue}"), "success"),
        "improvement.duplicate_title" => (
            format!("Finding skipped: open issue{issue} has the same title"),
            "neutral",
        ),
        "improvement.superseded" if event.payload["delivery"] == "unconfirmed" => (
            "Findings dropped: the verdict's delivery could not be confirmed".into(),
            "neutral",
        ),
        "improvement.superseded" => (
            "Findings dropped: the assessment was retired before its verdict".into(),
            "neutral",
        ),
        "improvement.write_refused" => ("Improvement write refused".into(), "attention"),
        "improvement.issue_failed" => ("Opening an improvement issue failed".into(), "attention"),
        "improvement.issue_conflict" | "improvement.comment_conflict" => (
            "A finding's marker is on an unexpected forge item".into(),
            "attention",
        ),
        "improvement.retry_scheduled" => (
            "Improvement issue retry scheduled after a temporary failure".into(),
            "progress",
        ),
        "improvement.delivery_observed" => {
            ("Verdict delivery confirmed on the forge".into(), "neutral")
        }
        "improvement.delivery_settled" if event.payload["gate"] == "not_landed" => (
            "Change closed without landing; fixes queued".into(),
            "neutral",
        ),
        "improvement.delivery_settled" => ("Change landed; fixes queued".into(), "success"),
        "improvement.issue_closed" => (format!("Improvement issue{issue} closed"), "neutral"),
        "improvement.issue_unlabelled" => (
            format!("Improvement issue{issue} lost its label"),
            "neutral",
        ),
        "improvement.issue_gone" => (format!("Improvement issue{issue} was deleted"), "neutral"),
        "improvement.fix_left_open" => (
            format!("Fix PR{issue} left open: someone else changed it"),
            "attention",
        ),
        "fix.admitted" => ("Fix task started".into(), "progress"),
        "fix.retry_requested" => ("Fix requested again".into(), "progress"),
        "fix.merged" => ("Fix PR merged".into(), "success"),
        "fix.declined" => (format!("Fix PR{issue} closed without merging"), "attention"),
        "fix.no_longer_applies" => ("Fix no longer applies".into(), "neutral"),
        "fix.issue_comment_planned" => ("Issue comment prepared".into(), "neutral"),
        "fix.issue_commented" => (format!("Commented on issue{issue}"), "neutral"),
        "fix.issue_close_planned" => ("Issue close prepared".into(), "neutral"),
        "fix.issue_close_failed" => ("Closing the issue failed".into(), "attention"),
        "fix.issue_close_refused" => ("Closing the issue was refused".into(), "attention"),
        "fix.close_planned" => ("Fix PR close prepared".into(), "neutral"),
        "fix.close_conflict" => (
            format!("Fix PR{issue} left open: someone else changed it"),
            "attention",
        ),
        "fix.conflict_revision" => (
            "Fix revised after a conflict with its target".into(),
            "progress",
        ),
        "fix.needs_attention" => (format!("Fix PR{issue} waits for a person"), "attention"),
        "fix.publication_recovered" => ("Fix PR publication checked".into(), "neutral"),
        "fix.retired" => ("Fix retired: its issue ended".into(), "neutral"),
        _ => return None,
    };
    Some((label, tone))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, payload: serde_json::Value) -> Event {
        Event {
            id: 1,
            at: Timestamp::now(),
            task_id: None,
            attempt_id: None,
            actor: "orchestrator".into(),
            kind: kind.into(),
            payload,
        }
    }

    #[test]
    fn improvement_and_fix_events_have_labels() {
        let label = |kind: &str, payload| event_label(&event(kind, payload)).unwrap();
        assert_eq!(
            label(
                "improvement.issue_opened",
                serde_json::json!({"number": 12})
            ),
            ("Improvement issue #12 opened".into(), "success")
        );
        assert_eq!(
            label(
                "improvement.findings_processed",
                serde_json::json!({"findings": 1})
            )
            .0,
            "1 improvement finding recorded"
        );
        assert_eq!(
            label("fix.declined", serde_json::json!({"number": 45})),
            ("Fix PR #45 closed without merging".into(), "attention")
        );
        assert_eq!(
            label(
                "improvement.delivery_settled",
                serde_json::json!({"gate": "not_landed"})
            )
            .0,
            "Change closed without landing; fixes queued"
        );
        assert!(event_label(&event("task.created", serde_json::json!({}))).is_none());
    }
}
