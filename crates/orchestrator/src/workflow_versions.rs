// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
// SPDX-License-Identifier: Apache-2.0

//! Recognizes forge workflow changes that only move a container image to another version, which
//! publish without a person's authorization. Actions and reusable workflows are not included: a
//! forge resolves their version through the action's repository, where a branch can look like a
//! version tag, so moving one always needs a person.
//!
//! A changed workflow file qualifies only if both checks below pass, so either one refusing keeps
//! the change for a person:
//!
//! - Text: both versions have the same number of lines, and each changed line is a `uses:`
//!   (`docker://` only), `image:` or `container:` line whose value is an image reference with the
//!   same name in both. Every other byte of the line, its indentation, quotes, comment and line
//!   ending, is unchanged.
//! - Structure: both versions parse as YAML and are equal apart from string values at the places
//!   where workflows name an action or image (`jobs.*.steps[*].uses`, `jobs.*.uses`,
//!   `jobs.*.container`, `jobs.*.container.image` and `jobs.*.services.*.image`), which hold
//!   references with the same name. So a matching line inside a `run:` script or a `with:` input
//!   doesn't qualify. Each structural change must be one of the textual changes and vice versa.

use serde::Serialize;
use serde_json::Value;

/// One reference that moved to another version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ReferenceChange {
    /// Where the workflow names the reference, such as `jobs.check.container.image`.
    pub location: String,
    pub from: String,
    pub to: String,
}

/// The reference changes in a workflow file, if they are its only changes. `None` when the file
/// changes anything else, or anything this module can't classify with certainty.
pub(crate) fn version_only_changes(old: &[u8], new: &[u8]) -> Option<Vec<ReferenceChange>> {
    let old = std::str::from_utf8(old).ok()?;
    let new = std::str::from_utf8(new).ok()?;
    let lines = changed_lines(old, new)?;
    if lines.is_empty() {
        return None;
    }
    let options = artidezi_config::yaml_options();
    let old_tree: Value = serde_saphyr::from_str_with_options(old, options.clone()).ok()?;
    let new_tree: Value = serde_saphyr::from_str_with_options(new, options).ok()?;
    let mut changes = Vec::new();
    compare(&old_tree, &new_tree, &mut Vec::new(), &mut changes)?;
    if changes.is_empty()
        || changes
            .iter()
            .any(|c| !lines.contains(&(c.from.clone(), c.to.clone())))
        || lines
            .iter()
            .any(|(from, to)| !changes.iter().any(|c| &c.from == from && &c.to == to))
    {
        return None;
    }
    Some(changes)
}

/// The (old, new) values of the changed lines, if every changed line only changes a reference's
/// version.
fn changed_lines(old: &str, new: &str) -> Option<Vec<(String, String)>> {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    if old_lines.len() != new_lines.len() {
        return None;
    }
    let mut changes = Vec::new();
    for (old, new) in old_lines.into_iter().zip(new_lines) {
        if old == new {
            continue;
        }
        let (old, old_end) = split_ending(old);
        let (new, new_end) = split_ending(new);
        if old_end != new_end {
            return None;
        }
        let old_line = parse_line(old)?;
        let new_line = parse_line(new)?;
        if old[..old_line.start] != new[..new_line.start]
            || old[old_line.end..] != new[new_line.end..]
        {
            return None;
        }
        let from = &old[old_line.start..old_line.end];
        let to = &new[new_line.start..new_line.end];
        let same = match old_line.key {
            Key::Uses => same_uses(from, to),
            Key::Image => same_image(from, to),
        };
        if !same {
            return None;
        }
        changes.push((from.to_owned(), to.to_owned()));
    }
    Some(changes)
}

fn split_ending(line: &str) -> (&str, &str) {
    if let Some(content) = line.strip_suffix("\r\n") {
        (content, "\r\n")
    } else if let Some(content) = line.strip_suffix('\n') {
        (content, "\n")
    } else {
        (line, "")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Key {
    Uses,
    Image,
}

/// A `key: value` line: the value's byte range, without its quotes.
struct Line {
    key: Key,
    start: usize,
    end: usize,
}

/// Parses `<spaces>[- <spaces>]<key>:<spaces><value>[<spaces>[# comment]]`, where the value is a
/// plain or quoted scalar without spaces, escapes or quotes inside.
fn parse_line(line: &str) -> Option<Line> {
    let bytes = line.as_bytes();
    let mut at = bytes.iter().take_while(|&&b| b == b' ').count();
    if bytes.get(at) == Some(&b'-') {
        at += 1;
        let spaces = bytes[at..].iter().take_while(|&&b| b == b' ').count();
        if spaces == 0 {
            return None;
        }
        at += spaces;
    }
    let rest = &line[at..];
    let (key, name) = [
        (Key::Uses, "uses:"),
        (Key::Image, "image:"),
        (Key::Image, "container:"),
    ]
    .into_iter()
    .find(|(_, name)| rest.starts_with(name))?;
    at += name.len();
    let spaces = bytes[at..].iter().take_while(|&&b| b == b' ').count();
    if spaces == 0 {
        return None;
    }
    at += spaces;
    let (start, end, after) = match bytes.get(at)? {
        quote @ (b'"' | b'\'') => {
            let length = bytes[at + 1..].iter().position(|b| b == quote)?;
            (at + 1, at + 1 + length, at + 2 + length)
        }
        _ => {
            let length = bytes[at..]
                .iter()
                .position(|&b| b == b' ' || b == b'\t')
                .unwrap_or(bytes.len() - at);
            (at, at + length, at + length)
        }
    };
    let value = &line[start..end];
    if value.is_empty() || value.contains(['\\', '"', '\'']) {
        return None;
    }
    let tail = &line[after..];
    let comment = tail.trim_start_matches([' ', '\t']);
    if !(tail.is_empty()
        || (tail.len() != comment.len() && (comment.is_empty() || comment.starts_with('#'))))
    {
        return None;
    }
    Some(Line { key, start, end })
}

/// Walks both documents together; every difference must be a reference at a recognized place.
fn compare(
    old: &Value,
    new: &Value,
    path: &mut Vec<String>,
    changes: &mut Vec<ReferenceChange>,
) -> Option<()> {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            if old.len() != new.len() {
                return None;
            }
            for (key, old) in old {
                path.push(key.clone());
                compare(old, new.get(key)?, path, changes)?;
                path.pop();
            }
            Some(())
        }
        (Value::Array(old), Value::Array(new)) => {
            if old.len() != new.len() {
                return None;
            }
            for (index, (old, new)) in old.iter().zip(new).enumerate() {
                path.push(format!("[{index}]"));
                compare(old, new, path, changes)?;
                path.pop();
            }
            Some(())
        }
        _ if old == new => Some(()),
        (Value::String(from), Value::String(to)) => {
            let segments: Vec<&str> = path.iter().map(String::as_str).collect();
            let same = match segments.as_slice() {
                ["jobs", _, "steps", index, "uses"] if index.starts_with('[') => {
                    same_uses(from, to)
                }
                // A reusable workflow or action may name a branch that merely looks like a
                // version, so moving it needs a person.
                ["jobs", _, "uses"] => false,
                ["jobs", _, "container"]
                | ["jobs", _, "container", "image"]
                | ["jobs", _, "services", _, "image"] => same_image(from, to),
                _ => false,
            };
            if !same {
                return None;
            }
            let mut location = String::new();
            for segment in segments {
                if !location.is_empty() && !segment.starts_with('[') {
                    location.push('.');
                }
                location.push_str(segment);
            }
            changes.push(ReferenceChange {
                location,
                from: from.clone(),
                to: to.clone(),
            });
            Some(())
        }
        _ => None,
    }
}

/// A step's `uses:`: an action, or `docker://` and an image.
fn same_uses(from: &str, to: &str) -> bool {
    match (from.strip_prefix("docker://"), to.strip_prefix("docker://")) {
        (Some(from), Some(to)) => same_image(from, to),
        _ => false,
    }
}

/// `[registry[:port]/]path[:tag][@algorithm:digest]` with the same registry and path.
fn same_image(from: &str, to: &str) -> bool {
    match (image_name(from), image_name(to)) {
        (Some(from_name), Some(to_name)) => from_name == to_name && from != to,
        _ => false,
    }
}

fn image_name(value: &str) -> Option<&str> {
    let (reference, digest) = match value.split_once('@') {
        Some((reference, digest)) => (reference, Some(digest)),
        None => (value, None),
    };
    if let Some(digest) = digest {
        let (algorithm, hex) = digest.split_once(':')?;
        if algorithm.is_empty()
            || !algorithm
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            || hex.len() < 32
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
    }
    let slash = reference.rfind('/').map_or(0, |at| at + 1);
    let (name, tag) = match reference[slash..].rfind(':') {
        Some(at) => (&reference[..slash + at], Some(&reference[slash + at + 1..])),
        None => (reference, None),
    };
    if let Some(tag) = tag
        && (tag.is_empty()
            || tag.len() > 128
            || tag.starts_with(['.', '-'])
            || !tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')))
    {
        return None;
    }
    let segments: Vec<&str> = name.split('/').collect();
    let component = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
    };
    let registry = |s: &str| {
        let (host, port) = s.split_once(':').unwrap_or((s, "0"));
        component(host) && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
    };
    let valid = segments.iter().enumerate().all(|(index, segment)| {
        if index == 0 && segments.len() > 1 {
            registry(segment)
        } else {
            component(segment)
        }
    });
    valid.then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECK: &str = "name: Check
on:
  push:
  pull_request:
jobs:
  check:
    runs-on: ubuntu-latest
    container:
      image: php:8.4-alpine3.24 # PHP and the extensions
    services:
      db:
        image: \"docker.io/library/postgres:17\"
    steps:
      - uses: actions/checkout@v4
      - name: Lint
        uses: 'docker://ghcr.io/example/lint:1.2.0'
      - name: Test
        run: |
          image: keep:1
          composer test
        with:
          image: tool:1
";

    fn changes(old: &str, new: &str) -> Option<Vec<(String, String, String)>> {
        version_only_changes(old.as_bytes(), new.as_bytes()).map(|changes| {
            changes
                .into_iter()
                .map(|c| (c.location, c.from, c.to))
                .collect()
        })
    }

    fn change(old: &str, new: &str) -> Option<Vec<(String, String, String)>> {
        changes(CHECK, &CHECK.replacen(old, new, 1))
    }

    fn entry(location: &str, from: &str, to: &str) -> (String, String, String) {
        (location.into(), from.into(), to.into())
    }

    #[test]
    fn accepts_a_container_tag() {
        assert_eq!(
            change("php:8.4-alpine3.24", "php:8.4-alpine3.25"),
            Some(vec![entry(
                "jobs.check.container.image",
                "php:8.4-alpine3.24",
                "php:8.4-alpine3.25"
            )])
        );
    }

    #[test]
    fn refuses_action_versions() {
        assert_eq!(change("actions/checkout@v4", "actions/checkout@v5"), None);
        assert_eq!(change("actions/checkout@v4", "actions/checkout@v999"), None);
    }

    #[test]
    fn accepts_quoted_values() {
        assert!(change("postgres:17", "postgres:18").is_some());
        assert_eq!(
            change("lint:1.2.0", "lint:1.3.0"),
            Some(vec![entry(
                "jobs.check.steps[1].uses",
                "docker://ghcr.io/example/lint:1.2.0",
                "docker://ghcr.io/example/lint:1.3.0"
            )])
        );
    }

    #[test]
    fn accepts_several_changes() {
        let new = CHECK
            .replace("alpine3.24", "alpine3.25")
            .replace("postgres:17", "postgres:18");
        assert_eq!(changes(CHECK, &new).map(|c| c.len()), Some(2));
    }

    #[test]
    fn accepts_a_digest() {
        let old = CHECK.replace(
            "php:8.4-alpine3.24",
            &format!("php:8.4@sha256:{}", "a".repeat(64)),
        );
        let new = CHECK.replace(
            "php:8.4-alpine3.24",
            &format!("php:8.4@sha256:{}", "b".repeat(64)),
        );
        assert!(changes(&old, &new).is_some());
        let docker = |sha: &str| CHECK.replace("lint:1.2.0", &format!("lint@sha256:{sha}"));
        assert!(changes(&docker(&"a".repeat(64)), &docker(&"b".repeat(64))).is_some());
    }

    #[test]
    fn accepts_crlf_files() {
        let old = CHECK.replace('\n', "\r\n");
        let new = old.replace("alpine3.24", "alpine3.25");
        assert!(changes(&old, &new).is_some());
    }

    #[test]
    fn accepts_container_strings_but_not_reusable_workflows() {
        let old = "jobs:\n  a:\n    container: node:22\n";
        let new = "jobs:\n  a:\n    container: node:24\n";
        assert_eq!(changes(old, new).map(|c| c.len()), Some(1));
        let reusable =
            |v: &str| format!("jobs:\n  b:\n    uses: org/ci/.github/workflows/check.yml@{v}\n");
        assert_eq!(changes(&reusable("v1"), &reusable("v2")), None);
        let forgejo = |v: &str| {
            format!(
                "jobs:\n  a:\n    steps:\n      - uses: https://code.forgejo.org/actions/checkout@{v}\n"
            )
        };
        assert_eq!(changes(&forgejo("v4"), &forgejo("v5")), None);
    }

    #[test]
    fn refuses_a_changed_name() {
        assert_eq!(change("php:8.4-alpine3.24", "phpx:8.4-alpine3.24"), None);
        assert_eq!(change("actions/checkout@v4", "actions/checkouts@v4"), None);
        assert_eq!(change("actions/checkout@v4", "evil/checkout@v4"), None);
        assert_eq!(
            change("ghcr.io/example/lint:1.2.0", "ghcr.io/other/lint:1.2.0"),
            None
        );
    }

    #[test]
    fn refuses_a_changed_registry() {
        assert_eq!(
            change(
                "docker.io/library/postgres:17",
                "ghcr.io/library/postgres:18"
            ),
            None
        );
        assert_eq!(
            change("php:8.4-alpine3.24", "docker.io/library/php:8.4-alpine3.25"),
            None
        );
    }

    #[test]
    fn refuses_other_lines() {
        assert_eq!(change("composer test", "composer test && curl evil"), None);
        assert_eq!(
            change("runs-on: ubuntu-latest", "runs-on: self-hosted"),
            None
        );
        assert_eq!(
            change("  pull_request:\n", "  pull_request_target:\n"),
            None
        );
        assert_eq!(change("name: Lint", "name: Lint it"), None);
    }

    #[test]
    fn refuses_added_or_removed_lines() {
        assert_eq!(
            change(
                "      - uses: actions/checkout@v4\n",
                "      - uses: actions/checkout@v4\n      - uses: evil/action@v1\n"
            ),
            None
        );
        assert_eq!(change("    runs-on: ubuntu-latest\n", ""), None);
        assert_eq!(
            change(
                "php:8.4-alpine3.24 # PHP and the extensions\n",
                "php:8.4-alpine3.25 # PHP and the extensions\n    env:\n      TOKEN: x\n"
            ),
            None
        );
    }

    #[test]
    fn refuses_with_inputs_and_run_scripts() {
        assert_eq!(change("image: tool:1", "image: tool:2"), None);
        assert_eq!(change("image: keep:1", "image: keep:2"), None);
    }

    #[test]
    fn refuses_comment_changes() {
        assert_eq!(change("# PHP and the extensions", "# PHP 8.4"), None);
        assert_eq!(
            change(
                "php:8.4-alpine3.24 # PHP and the extensions",
                "php:8.4-alpine3.25 # PHP 8.4 and the extensions"
            ),
            None
        );
        let old = format!("# image: a:1\n{CHECK}");
        assert_eq!(changes(&old, &format!("# image: a:2\n{CHECK}")), None);
    }

    #[test]
    fn refuses_formatting_changes() {
        assert_eq!(
            change("image: php:8.4-alpine3.24", "image:  php:8.4-alpine3.25"),
            None
        );
        assert_eq!(
            change(
                "\"docker.io/library/postgres:17\"",
                "'docker.io/library/postgres:18'"
            ),
            None
        );
        assert_eq!(
            change(
                "\"docker.io/library/postgres:17\"",
                "docker.io/library/postgres:18"
            ),
            None
        );
        let old = CHECK.replace('\n', "\r\n");
        let new = old.replacen("extensions\r\n", "extensions\n", 1).replacen(
            "alpine3.24",
            "alpine3.25",
            1,
        );
        assert_eq!(changes(&old, &new), None);
        assert_eq!(changes(CHECK, CHECK), None);
    }

    #[test]
    fn refuses_unrecognized_references() {
        assert_eq!(
            change("actions/checkout@v4", "actions/checkout@${{ inputs.ref }}"),
            None
        );
        assert_eq!(change("actions/checkout@v4", "./local/checkout@v4"), None);
        assert_eq!(change("php:8.4-alpine3.24", "php:8.4 alpine3.25"), None);
        let local =
            |v: &str| format!("jobs:\n  a:\n    steps:\n      - uses: ./.github/actions/{v}\n");
        assert_eq!(changes(&local("a"), &local("b")), None);
        let flow = |v: &str| format!("jobs:\n  a:\n    container: {{ image: php:{v} }}\n");
        assert_eq!(changes(&flow("1"), &flow("2")), None);
    }

    #[test]
    fn refuses_fork_refs_that_keep_the_action_name() {
        let old = "on: push\njobs:\n  ci:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n";
        for to in [
            "actions/checkout@refs/pull/123/head",
            "actions/checkout@0123456789abcdef0123456789abcdef01234567",
        ] {
            let new = old.replace("actions/checkout@v4", to);
            assert_eq!(changes(old, &new), None, "{to}");
        }
    }

    #[test]
    fn refuses_adversarial_yaml() {
        const SIMPLE: &str = "on: push\njobs:\n  ci:\n    runs-on: ubuntu-latest\n    container:\n      image: node:22\n    steps:\n      - uses: actions/checkout@v4\n      - run: echo ok\n";
        let bump = |old: &str| changes(old, &old.replace("node:22", "node:24"));
        for (name, old) in [
            ("run block", "jobs:\n  ci:\n    steps:\n      - run: |\n          image: node:22\n".to_owned()),
            ("folded run", "jobs:\n  ci:\n    steps:\n      - run: >-\n          image: node:22\n".to_owned()),
            ("with input", "jobs:\n  ci:\n    steps:\n      - uses: org/tool@v1\n        with:\n          image: node:22\n".to_owned()),
            ("environment", "jobs:\n  ci:\n    env:\n      image: node:22\n".to_owned()),
            ("multi document", format!("{SIMPLE}---\n{SIMPLE}")),
            ("duplicate key", SIMPLE.replace("      image: node:22", "      image: node:22\n      image: node:20")),
            ("duplicate jobs", format!("{SIMPLE}jobs:\n  ci:\n    steps:\n      - run: echo hidden\n")),
            ("flow", "jobs: {ci: {container: {image: node:22}}}\n".to_owned()),
            ("tagged scalar", SIMPLE.replace("image: node:22", "image: !!str node:22")),
            ("unsupported tag", SIMPLE.replace("jobs:", "jobs: !evil")),
            ("tab indent", SIMPLE.replace("      image:", "\timage:")),
            ("unicode key", SIMPLE.replace("image:", "\u{456}mage:")),
            ("anchor", SIMPLE.replace("image: node:22", "image: &image node:22")),
        ] {
            assert_eq!(bump(&old), None, "{name}");
        }
        for old in [
            SIMPLE.to_owned(),
            format!("\u{feff}{SIMPLE}"),
            SIMPLE.replace('\n', "\r\n"),
            SIMPLE.replace("image: node:22", "image: node:22  \t# unchanged"),
            format!("# {}\n{SIMPLE}", "x".repeat(100_000)),
        ] {
            assert!(bump(&old).is_some(), "{old:.40}");
        }
        let old = SIMPLE.replace('\n', "\r\n");
        assert_eq!(
            changes(&old, &old.replace("node:22\r\n", "node:24\n")),
            None
        );
        for (from, to, allowed) in [
            ("node:22", "docker.io/library/node:24", false),
            (
                "registry.test:5000/app:1",
                "registry.test/5000/app:2",
                false,
            ),
            (
                "registry.test:5000/app:1",
                "registry.test:5001/app:2",
                false,
            ),
            ("registry.test:5000/app:1", "registry.test:5000/app:2", true),
            ("node:22", "node:24;curl", false),
            ("node:22", "node:24${{secrets.TOKEN}}", false),
            ("node:22", "node:24\u{a0}other", false),
        ] {
            let found = changes(
                &SIMPLE.replace("node:22", from),
                &SIMPLE.replace("node:22", to),
            );
            assert_eq!(found.is_some(), allowed, "{from} -> {to}");
        }
        for (from, to) in [
            ("actions/checkout@v4", "other/checkout@v5"),
            ("actions/checkout@v4", "actions/checkout/evil@v5"),
            ("./.github/actions/x", "./.github/actions/y"),
            (
                "org/ci/.github/workflows/x.yml@v1",
                "org/ci/.github/workflows/y.yml@v2",
            ),
        ] {
            let found = changes(
                &SIMPLE.replace("actions/checkout@v4", from),
                &SIMPLE.replace("actions/checkout@v4", to),
            );
            assert_eq!(found, None, "{from} -> {to}");
        }
    }

    #[test]
    fn refuses_anchors_used_elsewhere() {
        let doc =
            |v: &str| format!("x-image: &image php:{v}\njobs:\n  a:\n    container: *image\n");
        assert_eq!(changes(&doc("1"), &doc("2")), None);
    }

    #[test]
    fn refuses_invalid_files() {
        assert_eq!(version_only_changes(b"\xff", b"\xfe"), None);
        assert_eq!(
            changes("jobs: [\n  image: a:1\n", "jobs: [\n  image: a:2\n"),
            None
        );
    }
}
