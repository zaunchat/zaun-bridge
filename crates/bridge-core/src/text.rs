//! Text helpers every platform uses: mention tokens, escaping, excerpts, size lines.

use crate::model::FileData;

/// A `<…>` token in Zaun's (and Discord's) Markdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token<'a> {
    /// `<@id>` or `<@!id>`: a member.
    User(&'a str),
    /// `<@&id>`: a role.
    Role(&'a str),
    /// `<#id>`: a channel.
    Channel(&'a str),
    /// `<:name:id>` or `<a:name:id>`: a custom emoji.
    Emoji {
        /// Its name.
        name: &'a str,
        /// Its id.
        id: &'a str,
        /// Whether it moves.
        animated: bool,
    },
}

fn is_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_emoji_name(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parse_token(inner: &str) -> Option<Token<'_>> {
    if let Some(id) = inner.strip_prefix("@&") {
        return is_id(id).then_some(Token::Role(id));
    }
    if let Some(rest) = inner.strip_prefix('@') {
        let id = rest.strip_prefix('!').unwrap_or(rest);
        return is_id(id).then_some(Token::User(id));
    }
    if let Some(id) = inner.strip_prefix('#') {
        return is_id(id).then_some(Token::Channel(id));
    }
    let (animated, rest) = match inner.strip_prefix("a:") {
        Some(rest) => (true, rest),
        None => (false, inner.strip_prefix(':')?),
    };
    let (name, id) = rest.split_once(':')?;
    (is_emoji_name(name) && is_id(id)).then_some(Token::Emoji { name, id, animated })
}

/// Replaces each `<…>` token for which `f` answers `Some` with that text; other text, and
/// tokens `f` leaves (`None`), stay as written.
pub fn rewrite_tokens(text: &str, mut f: impl FnMut(Token<'_>) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let replaced = after.find('>').and_then(|end| {
            let token = parse_token(&after[..end])?;
            Some((f(token)?, end))
        });
        match replaced {
            Some((text, end)) => {
                out.push_str(&text);
                rest = &after[end + 1..];
            }
            None => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The plain-text stand-in for a token the platform couldn't name.
#[must_use]
pub fn token_fallback(token: Token<'_>) -> String {
    match token {
        Token::User(_) => "@unknown".to_owned(),
        Token::Role(_) => "@unknown-role".to_owned(),
        Token::Channel(_) => "#unknown".to_owned(),
        Token::Emoji { name, .. } => format!(":{name}:"),
    }
}

/// Escapes the characters Zaun's Markdown would read as formatting.
#[must_use]
pub fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '_' | '~' | '|' | '`' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Makes text from another platform safe to post: `@everyone` and `@here` can't ping, and no
/// leftover `<@…>`, `<#…>` or `<:…>` token can name someone or something in this room.
#[must_use]
pub fn neutralise(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(i) = rest.find(['@', '<']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let escaped = out.ends_with('\\');
        if tail.starts_with('@') {
            if !escaped && (tail.starts_with("@everyone") || tail.starts_with("@here")) {
                out.push('\\');
            }
            out.push('@');
        } else {
            out.push('<');
            if ["<@", "<#", "<:", "<a:"]
                .iter()
                .any(|p| tail.starts_with(p))
            {
                // A zero-width space: the token reads as text, and looks the same.
                out.push('\u{200B}');
            }
        }
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// At most `max` characters of `text`, ending in "…" when it was cut.
#[must_use]
pub fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max.saturating_sub(1)) {
        Some((i, _)) if text[i..].chars().nth(1).is_some() => format!("{}…", &text[..i]),
        _ => text.to_owned(),
    }
}

/// A short line naming a message, for a quoted reply: its first line of text, else its first
/// file.
#[must_use]
pub fn excerpt(text: &str, files: &[FileData]) -> String {
    let line = text
        .lines()
        .map(|l| l.trim_start_matches('>').trim())
        .find(|l| !l.is_empty() && !l.starts_with("```"));
    match (line, files.first()) {
        (Some(line), _) => truncate_chars(line, 80),
        (None, Some(f)) => format!("📎 {}", truncate_chars(&f.name, 60)),
        (None, None) => String::new(),
    }
}

/// A size as people read it ("1.5 MB").
#[must_use]
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// Splits `files` into those a platform takes (fetched, and `fits`) and a line for each of
/// the others, saying it wasn't bridged.
pub fn split_files(
    files: &[FileData],
    mut fits: impl FnMut(&FileData) -> bool,
) -> (Vec<&FileData>, Vec<String>) {
    let mut send = Vec::new();
    let mut lines = Vec::new();
    for f in files {
        if f.bytes.is_some() && fits(f) {
            send.push(f);
        } else {
            lines.push(not_bridged(f));
        }
    }
    (send, lines)
}

/// The line that stands in for a file a platform couldn't take.
#[must_use]
pub fn not_bridged(f: &FileData) -> String {
    format!("📎 {} ({}): not bridged", f.name, human_size(f.size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn rewrites_tokens() {
        let text = "hi <@u1> and <@!u2>, see <#c-1> with <@&r_1> <:party:e1> <a:spin:e2> <b> <@>";
        let out = rewrite_tokens(text, |t| match t {
            Token::User("u1") => Some("@ann".into()),
            Token::User(_) => None,
            Token::Channel(_) => Some("#general".into()),
            other => Some(token_fallback(other)),
        });
        assert_eq!(
            out,
            "hi @ann and <@!u2>, see #general with @unknown-role :party: :spin: <b> <@>"
        );
        assert_eq!(
            rewrite_tokens("a < b > c", |_| Some("x".into())),
            "a < b > c"
        );
    }

    #[test]
    fn neutralises_pings_and_tokens() {
        assert_eq!(
            neutralise("hey @everyone and @here"),
            "hey \\@everyone and \\@here"
        );
        assert_eq!(neutralise("already \\@everyone"), "already \\@everyone");
        assert_eq!(
            neutralise("<@1> <#2> <:a:3> <b>"),
            "<\u{200B}@1> <\u{200B}#2> <\u{200B}:a:3> <b>"
        );
        assert_eq!(neutralise("mail a@b.c"), "mail a@b.c");
    }

    #[test]
    fn escapes_markdown() {
        assert_eq!(
            escape_markdown("a_b *c* ||d||"),
            "a\\_b \\*c\\* \\|\\|d\\|\\|"
        );
    }

    #[test]
    fn truncates_by_characters() {
        assert_eq!(truncate_chars("héllo", 10), "héllo");
        assert_eq!(truncate_chars("héllo", 5), "héllo");
        assert_eq!(truncate_chars("héllo world", 5), "héll…");
    }

    #[test]
    fn excerpts() {
        let file = FileData {
            name: "cat.png".into(),
            mime: "image/png".into(),
            size: 2_500_000,
            bytes: None,
        };
        assert_eq!(excerpt("\n> quoted\nrest", &[]), "quoted");
        assert_eq!(excerpt("", std::slice::from_ref(&file)), "📎 cat.png");
        assert_eq!(human_size(2_500_000), "2.5 MB");
        assert_eq!(human_size(12), "12 B");
        let fetched = FileData {
            bytes: Some(Arc::from(&b"x"[..])),
            ..file.clone()
        };
        let files = [file, fetched];
        let (send, lines) = split_files(&files, |_| true);
        assert_eq!(send.len(), 1);
        assert_eq!(lines, ["📎 cat.png (2.5 MB): not bridged"]);
    }
}
