// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! The factual digest message: plain-text and HTML parts built by the controller.
//!
//! Every link and label is built from trusted identifiers. Untrusted text (forge titles, the first
//! line of a task) is quoted, stripped of control and formatting characters, defanged (schemes
//! and host names broken up) so mail clients do not turn it into links, capped and, in the HTML
//! part, escaped. Headers are never built from untrusted text.

use std::collections::BTreeMap;
use std::fmt::Write;

use artidezi_config::Config;
use artidezi_contract::time::Timestamp;
use artidezi_store::db::UiUser;
use artidezi_store::model::*;

use super::{Selection, time_zone};

/// The longest untrusted title shown, in characters.
pub const TITLE_LIMIT: usize = 120;

/// A rendered digest, ready for any mail transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestEmail {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    /// `List-Id` (RFC 2919) naming this instance, so mail clients can filter or group its digests.
    pub list_id: Option<String>,
}

/// `<instance-label.artidezi.sender-domain>`, from operator configuration only.
pub fn list_id(instance: &str, from_address: &str) -> Option<String> {
    let domain = from_address.rsplit_once('@')?.1.to_ascii_lowercase();
    if domain.is_empty()
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return None;
    }
    let mut label = String::new();
    for c in instance.chars() {
        if c.is_ascii_alphanumeric() {
            label.push(c.to_ascii_lowercase());
        } else if !label.ends_with('-') {
            label.push('-');
        }
    }
    let label: String = label.trim_matches('-').chars().take(60).collect();
    let label = label.trim_end_matches('-');
    let label = if label.is_empty() { "instance" } else { label };
    Some(format!("<{label}.artidezi.{domain}>"))
}

fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Trusted text for one line: control and formatting characters become spaces.
pub fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if invisible(c) { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// What replaces a host name's dot: U+22C5 DOT OPERATOR. Linkifiers do not take it for a dot, and
/// unlike `[.]`, `(.)`, `hxxp`, zero-width characters or the dot look-alikes that spam filters fold
/// back into `.` (such as U+2024 ONE DOT LEADER or U+00B7 MIDDLE DOT), it does not read as a hidden
/// link to them: rspamd scores those as `URL_OBFUSCATED_TEXT`. Nor does Unicode normalization or
/// IDNA turn it into a dot.
const HOST_DOT: char = '\u{22C5}';
/// What replaces the colon after a scheme: U+2236 RATIO, for the same reasons.
const SCHEME_COLON: char = '\u{2236}';

/// What replaces the first slash of a protocol-relative `//host`: U+2215 DIVISION SLASH, for the
/// same reasons.
const RELATIVE_SLASH: char = '\u{2215}';

/// Schemes that linkifiers recognize even without `//`, such as `mailto:` or `http:192.0.2.1`.
const SCHEMES: &[&str] = &[
    "callto",
    "data",
    "feed",
    "file",
    "ftp",
    "ftps",
    "git",
    "gopher",
    "http",
    "https",
    "irc",
    "ircs",
    "javascript",
    "ldap",
    "magnet",
    "mailto",
    "news",
    "nntp",
    "sftp",
    "sip",
    "sips",
    "skype",
    "smb",
    "sms",
    "ssh",
    "tel",
    "telnet",
    "vbscript",
    "webcal",
    "ws",
    "wss",
    "xmpp",
];

/// A dot between host name labels: the ASCII one and those that IDNA treats as one.
fn is_dot(c: char) -> bool {
    matches!(c, '.' | '\u{3002}' | '\u{FF0E}' | '\u{FF61}')
}

/// Breaks up schemes: the colon of any `scheme://` (any `://`, whatever the scheme's characters),
/// and of a known scheme ([`SCHEMES`], in any case) that something other than whitespace follows,
/// becomes [`SCHEME_COLON`]. "Data: none" stays as it is. A protocol-relative `//host` starts with
/// [`RELATIVE_SLASH`] instead.
fn defang_schemes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        let slashes = chars.get(index + 1..index + 3) == Some(&['/', '/']);
        let broken = c == ':' && {
            let start = chars[..index]
                .iter()
                .rposition(|c| !c.is_ascii_alphabetic())
                .map_or(0, |before| before + 1);
            let scheme: String = chars[start..index].iter().collect();
            let bounded = start == 0 || !chars[start - 1].is_ascii_alphanumeric();
            let followed = chars.get(index + 1).is_some_and(|c| !c.is_whitespace());
            slashes
                || (bounded && followed && SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()))
        };
        // `//host` without a scheme and not inside a word or path: a protocol-relative link.
        let relative = c == '/'
            && chars.get(index + 1) == Some(&'/')
            && chars
                .get(index + 2)
                .is_some_and(|c| c.is_alphanumeric() || *c == '[')
            && (index == 0
                || !(chars[index - 1].is_alphanumeric()
                    || matches!(chars[index - 1], ':' | '/' | SCHEME_COLON)));
        out.push(if broken {
            SCHEME_COLON
        } else if relative {
            RELATIVE_SLASH
        } else {
            c
        });
    }
    out
}

/// Marks the dots of IPv4 addresses (`192.0.2.1`): four decimal numbers up to 255, not part of a
/// longer word or number, such as `v1.2.3.4`.
fn ipv4_dots(chars: &[char]) -> Vec<bool> {
    let mut dots = vec![false; chars.len()];
    let mut index = 0;
    while index < chars.len() {
        let starts = chars[index].is_ascii_digit()
            && (index == 0 || !(chars[index - 1].is_alphanumeric() || chars[index - 1] == '.'));
        if !starts {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < chars.len() && (chars[end].is_ascii_digit() || chars[end] == '.') {
            end += 1;
        }
        let next = end;
        while end > index && chars[end - 1] == '.' {
            end -= 1;
        }
        let run: String = chars[index..end].iter().collect();
        let groups: Vec<&str> = run.split('.').collect();
        let address = groups.len() == 4
            && groups.iter().all(|group| {
                (1..=3).contains(&group.len()) && group.parse::<u16>().is_ok_and(|n| n <= 255)
            })
            && chars.get(next).is_none_or(|c| !c.is_alphanumeric());
        if address {
            for (offset, c) in chars[index..end].iter().enumerate() {
                dots[index + offset] = *c == '.';
            }
        }
        index = next;
    }
    dots
}

/// Breaks up host names so that apps do not turn them into links: `evil.example` becomes
/// `evil⋅example`, with or without a scheme in front. A dot is broken when it follows a letter,
/// digit or hyphen and two letters follow it, in any script: every top-level domain starts so,
/// including `xn--` ones. The dots of IPv4 addresses are broken too. Versions (`v1.0.219`) and
/// abbreviations (`e.g.`) stay as they are; file names such as `README.md` and bare four-part
/// versions such as `1.2.3.4` are broken up too, which costs little.
fn defang_hosts(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let ipv4 = ipv4_dots(&chars);
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        let after_label = index
            .checked_sub(1)
            .is_some_and(|before| chars[before].is_alphanumeric() || chars[before] == '-');
        let before_letters = chars
            .get(index + 1..index + 3)
            .is_some_and(|next| next.iter().all(|c| c.is_alphabetic()));
        if (is_dot(c) && after_label && before_letters) || ipv4[index] {
            out.push(HOST_DOT);
        } else {
            out.push(c);
        }
    }
    out
}

/// Untrusted text for one line: [`plain`], defanged and capped.
pub fn untrusted(text: &str, limit: usize) -> String {
    let text = defang_hosts(&defang_schemes(&plain(text)));
    if text.chars().count() > limit {
        let mut short: String = text.chars().take(limit).collect();
        short.push('…');
        short
    } else {
        text
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `2 decisions needed, 3 from people, 1 stuck`.
pub fn summary(selection: &Selection<'_>) -> String {
    let mut parts = Vec::new();
    if selection.decisions > 0 {
        parts.push(count(
            selection.decisions,
            "decision needed",
            "decisions needed",
        ));
    }
    if selection.people > 0 {
        parts.push(format!("{} from people", selection.people));
    }
    if selection.stuck > 0 {
        parts.push(format!("{} stuck", selection.stuck));
    }
    if selection.system > 0 {
        parts.push(count(selection.system, "system problem", "system problems"));
    }
    parts.join(", ")
}

fn pill_colors(kind: AttentionKind) -> (&'static str, &'static str) {
    match kind {
        AttentionKind::Decision => ("#fbeade", "#934922"),
        AttentionKind::Stuck => ("#e9f0fb", "#345c91"),
        AttentionKind::People => ("#efe9fb", "#5b3f91"),
        _ => ("#fff0d4", "#83570e"),
    }
}

/// What a test message says about itself, in trusted text; none for a real digest.
pub fn test_note(selection: &Selection<'_>) -> Option<&'static str> {
    if !selection.test {
        None
    } else if selection.listed.is_empty() && selection.more == 0 {
        Some(
            "Test message. Nothing is open in this subscription’s scope now, so no digest would be sent.",
        )
    } else if selection.reminder {
        Some(
            "Test message. Nothing is new, but a reminder is due: the next digest would list what is open. Nothing counts as sent.",
        )
    } else if selection.new == 0 {
        Some(
            "Test message. Nothing is new, so no digest would be sent now; this lists what is open. Nothing counts as sent.",
        )
    } else {
        Some("Test message: what the next digest would list now. Nothing counts as sent.")
    }
}

/// Renders the factual message of one subscription for one user.
pub fn render(
    config: &Config,
    user: &UiUser,
    subscription: &AttentionSubscription,
    to: &str,
    selection: &Selection<'_>,
    now: Timestamp,
) -> DigestEmail {
    let base = config
        .instance
        .web_base_url
        .as_deref()
        .unwrap_or("")
        .trim_end_matches('/');
    let instance: String = plain(&config.instance.name).chars().take(80).collect();
    let summary = summary(selection);
    let summary = if summary.is_empty() {
        "nothing open".to_owned()
    } else {
        summary
    };
    let subject = if selection.reminder {
        format!("Reminder: {summary} · ArtiDezi {instance}")
    } else if selection.only_new && selection.new > 0 {
        format!("New: {summary} · ArtiDezi {instance}")
    } else {
        format!("{summary} · ArtiDezi {instance}")
    };
    let subject = if selection.test {
        format!("[Test] {subject}")
    } else {
        subject
    };
    let name = plain(&subscription.name);
    let zone = time_zone(&user.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let as_of = now
        .as_jiff()
        .to_zoned_datetime(zone)
        .strftime("%b %-d, %H:%M %Z")
        .to_string();
    let nothing_open = selection.listed.is_empty() && selection.more == 0;
    let new_line = if nothing_open {
        format!("{name} · {as_of}")
    } else if selection.reminder || (selection.test && selection.new == 0) {
        format!("Still open, nothing new since your last digest · {name} · {as_of}")
    } else {
        format!(
            "{} since your last digest · {name} · {as_of}",
            count(selection.new, "new", "new")
        )
    };
    let headline = if selection.reminder {
        format!("Reminder: {summary}")
    } else if selection.only_new && selection.new > 0 {
        format!("New: {summary}")
    } else {
        summary.clone()
    };
    let test_note = test_note(selection);
    // Every item of a digest that lists only new ones is new: markers would add nothing.
    let mark = !selection.only_new;
    let attention = format!("{base}/attention");
    let settings = format!("{base}/account#notifications");

    let mut groups: BTreeMap<(bool, &str), Vec<(&AttentionItem, bool)>> = BTreeMap::new();
    for (item, new) in &selection.listed {
        let project = item.project.as_deref();
        groups
            .entry((project.is_none(), project.unwrap_or("")))
            .or_default()
            .push((item, *new));
    }

    let mut text = format!("{subject}\n{new_line}\n");
    if let Some(note) = &test_note {
        write!(text, "\n{note}\n").unwrap();
    }
    let mut html = String::new();
    write!(
        html,
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{}</title></head><body style="margin:0;padding:0;background:#f5f7f8"><div style="max-width:640px;margin:0 auto;padding:24px 16px;font-family:-apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;font-size:15px;line-height:1.5;color:#1c2c3a"><p style="margin:0 0 4px;color:#5c6d7b">ArtiDezi · {}</p><h1 style="margin:0 0 4px;font-size:21px;line-height:1.3">{}</h1><p style="margin:0 0 20px;color:#5c6d7b">{}</p>"#,
        escape(&subject),
        escape(&instance),
        escape(&headline),
        escape(&new_line)
    )
    .unwrap();
    if let Some(note) = &test_note {
        write!(
            html,
            r#"<p style="margin:0 0 20px;padding:10px 14px;border:1px solid #d8b57c;border-radius:8px;background:#fff0d6;color:#80500f">{}</p>"#,
            escape(note)
        )
        .unwrap();
    }
    if !groups.is_empty() {
        html.push_str(
            r#"<div style="background:#ffffff;border:1px solid #dde4e8;border-radius:12px;overflow:hidden">"#,
        );
    }
    for (index, ((_, project), items)) in groups.iter().enumerate() {
        let heading = if project.is_empty() {
            "Instance".to_owned()
        } else {
            plain(project)
        };
        write!(text, "\n{heading}\n").unwrap();
        write!(
            html,
            r#"<h2 style="margin:0;padding:14px 18px 4px;font-size:15px;{}">{}</h2>"#,
            if index > 0 {
                "border-top:1px solid #dde4e8"
            } else {
                ""
            },
            escape(&heading)
        )
        .unwrap();
        for (item, new) in items {
            let link = item.link(base);
            let label = plain(&item.details.label);
            let title = untrusted(&item.details.untrusted_title, TITLE_LIMIT);
            let age = attention_age(item.opened_at, now);
            let marker = if mark && *new { "[New] " } else { "" };
            let quoted = if title.is_empty() {
                String::new()
            } else {
                format!(" “{title}”")
            };
            write!(
                text,
                "- {marker}{}: {label}{quoted} · open {age}\n  {link}\n",
                item.needed()
            )
            .unwrap();
            let (background, color) = pill_colors(item.kind);
            let new_badge = if mark && *new {
                r#"<span style="display:inline-block;margin-right:6px;padding:0 6px;border-radius:5px;background:#246555;color:#ffffff;font-size:12px;font-weight:600">New</span>"#
            } else {
                ""
            };
            let quoted = if title.is_empty() {
                String::new()
            } else {
                format!("<em>“{}”</em> · ", escape(&title))
            };
            write!(
                html,
                r#"<div style="padding:8px 18px 12px"><div>{new_badge}<a href="{}" style="color:#246555;font-weight:600">{}</a> <span style="display:inline-block;padding:0 7px;border-radius:5px;background:{background};color:{color};font-size:13px">{}</span></div><div style="color:#5c6d7b">{quoted}open {}</div></div>"#,
                escape(&link),
                escape(&label),
                item.needed(),
                escape(&age)
            )
            .unwrap();
        }
    }
    if !groups.is_empty() {
        html.push_str("</div>");
    }
    if selection.more > 0 {
        let more = if selection.only_new {
            format!("…and {} more open on the Attention page.", selection.more)
        } else {
            format!("…and {} more on the Attention page.", selection.more)
        };
        write!(text, "\n{more}\n").unwrap();
        write!(
            html,
            r#"<p style="margin:16px 0 0"><a href="{}" style="color:#246555">{}</a></p>"#,
            escape(&attention),
            escape(&more)
        )
        .unwrap();
    }
    write!(
        text,
        "\n--\nAttention page: {attention}\nNotification settings: {settings}\nSnooze an item on the page to leave it out of digests.\n"
    )
    .unwrap();
    write!(
        html,
        r#"<p style="margin:24px 0 0;font-size:13px;color:#5c6d7b"><a href="{}" style="color:#246555">Attention page</a> · <a href="{}" style="color:#246555">Notification settings</a><br>Snooze an item on the page to leave it out of digests.</p></div></body></html>"#,
        escape(&attention),
        escape(&settings)
    )
    .unwrap();
    let list_id = config
        .instance
        .notifications
        .as_ref()
        .and_then(|notifications| notifications.email.as_ref())
        .and_then(|email| list_id(&config.instance.name, &email.from_address));
    DigestEmail {
        to: to.to_owned(),
        subject,
        text,
        html,
        list_id,
    }
}

#[cfg(test)]
mod defang_tests {
    use super::untrusted;

    #[test]
    fn host_names_are_broken_up() {
        for (input, expected) in [
            ("Log in at evil.example now", "Log in at evil⋅example now"),
            ("See https://evil.example/x.", "See https∶//evil⋅example/x."),
            ("Visit www.evil.example.", "Visit www⋅evil⋅example."),
            ("mail me@sub.evil.example", "mail me@sub⋅evil⋅example"),
            ("Fix typo in README.md", "Fix typo in README⋅md"),
            ("EVIL.EXAMPLE", "EVIL⋅EXAMPLE"),
            // Odd dots and hyphens around a host name do not hide it.
            (".evil.com", ".evil⋅com"),
            ("a..evil.com", "a..evil⋅com"),
            ("evil.com-", "evil⋅com-"),
            ("evil.com.1", "evil⋅com.1"),
            ("evil.com.x", "evil⋅com.x"),
            ("my-host.example", "my-host⋅example"),
            ("1.2.3.example", "1.2.3⋅example"),
            // Dots that IDNA treats as dots.
            ("evil。example", "evil⋅example"),
            ("evil．example", "evil⋅example"),
            ("evil｡example", "evil⋅example"),
            // Internationalized top-level domains, encoded or not.
            ("evil.xn--p1ai", "evil⋅xn--p1ai"),
            ("пример.рф", "пример⋅рф"),
            ("例子.测试", "例子⋅测试"),
            // A version's word suffix is broken up, its numbers are not.
            ("Update to 5.6.15.Final", "Update to 5.6.15⋅Final"),
            ("Bump to 2.0.beta", "Bump to 2.0⋅beta"),
            // Not host names: versions, abbreviations, numbers and single letters.
            ("Update serde to v1.0.219", "Update serde to v1.0.219"),
            (
                "Bump 2.3.4 to 2.4.0, e.g. now",
                "Bump 2.3.4 to 2.4.0, e.g. now",
            ),
            ("Made in the U.S.A. today", "Made in the U.S.A. today"),
            ("Ends with a dot.", "Ends with a dot."),
            ("Ends. Then more", "Ends. Then more"),
            ("a.b", "a.b"),
            ("v1.0-rc.1", "v1.0-rc.1"),
            ("Update to 1.2.3.4.5", "Update to 1.2.3.4.5"),
            ("Bump 10.0.0.256", "Bump 10.0.0.256"),
            ("Data: none, note:x", "Data: none, note:x"),
            // Schemes in any case, with or without `//`, and IPv4 addresses.
            ("HTTPS://EVIL.EXAMPLE/X", "HTTPS∶//EVIL⋅EXAMPLE/X"),
            ("Go to http:192.0.2.1/login", "Go to http∶192⋅0⋅2⋅1/login"),
            ("See http://192.0.2.1:8080/", "See http∶//192⋅0⋅2⋅1:8080/"),
            ("Host 192.0.2.1.", "Host 192⋅0⋅2⋅1."),
            ("Bump 1.2.3.4 now", "Bump 1⋅2⋅3⋅4 now"),
            (
                "mail mailto:user%40example%2Ecom",
                "mail mailto∶user%40example%2Ecom",
            ),
            ("MailTo:me@evil.example", "MailTo∶me@evil⋅example"),
            ("(javascript:alert(1))", "(javascript∶alert(1))"),
            ("data:text/html,x", "data∶text/html,x"),
            ("custom+app://x", "custom+app∶//x"),
            ("custom2://host", "custom2∶//host"),
            ("a.b-c.1://host", "a.b-c.1∶//host"),
            ("x ://host", "x ∶//host"),
            // Protocol-relative links.
            ("See //evil.example/x", "See ∕/evil⋅example/x"),
            ("//[2001:db8::1]:8080/x", "∕/[2001:db8::1]:8080/x"),
            ("(//localhost/x)", "(∕/localhost/x)"),
            ("a // comment", "a // comment"),
            ("path a/b//c", "path a/b//c"),
        ] {
            assert_eq!(untrusted(input, 200), expected, "{input}");
        }
    }
}
