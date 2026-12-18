//! Telegram's text, both ways: message entities into the bridge's Markdown, and the bridge's
//! Markdown into Telegram's HTML.

use crate::api::Entity;

/// Escapes text for Telegram's HTML.
#[must_use]
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// What an entity adds around its text, in Markdown. `None`: the text stays as it is (and
/// isn't escaped when `verbatim`).
fn markers(e: &Entity) -> Option<(String, String)> {
    Some(match e.kind.as_str() {
        "bold" => ("**".into(), "**".into()),
        "italic" => ("*".into(), "*".into()),
        "underline" => ("__".into(), "__".into()),
        "strikethrough" => ("~~".into(), "~~".into()),
        "spoiler" => ("||".into(), "||".into()),
        "code" => ("`".into(), "`".into()),
        "pre" => (
            format!("```{}\n", e.language.as_deref().unwrap_or_default()),
            "\n```".into(),
        ),
        "text_link" => (
            "[".into(),
            format!("]({})", e.url.as_deref().unwrap_or_default()),
        ),
        _ => return None,
    })
}

/// Entities whose text is written as is: no Markdown escapes inside.
fn verbatim(kind: &str) -> bool {
    matches!(
        kind,
        "code" | "pre" | "url" | "email" | "mention" | "hashtag" | "cashtag" | "bot_command"
    )
}

/// A Telegram message's text and entities as the bridge's Markdown.
///
/// Entity offsets count UTF-16 code units. Plain text is escaped, so a `*` someone typed
/// stays a `*`.
#[must_use]
pub fn entities_to_markdown(text: &str, entities: &[Entity]) -> String {
    // Opening order: by offset, the longer (outer) first; closing in the reverse order.
    let mut order: Vec<&Entity> = entities.iter().collect();
    order.sort_by(|a, b| a.offset.cmp(&b.offset).then(b.length.cmp(&a.length)));

    let mut out = String::with_capacity(text.len() + 16);
    let mut open: Vec<&Entity> = Vec::new();
    let mut pos = 0usize; // in UTF-16 units
    let mut next = 0usize;
    let mut chars = text.chars().peekable();
    loop {
        // Close what ends here (innermost first).
        while let Some(e) = open.last() {
            if e.offset + e.length > pos {
                break;
            }
            if let Some((_, close)) = markers(e) {
                out.push_str(&close);
            }
            open.pop();
        }
        // Open what starts here.
        while next < order.len() && order[next].offset <= pos {
            let e = order[next];
            next += 1;
            if e.length == 0 {
                continue;
            }
            if e.kind == "blockquote" || e.kind == "expandable_blockquote" {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("> ");
            } else if let Some((opening, _)) = markers(e) {
                out.push_str(&opening);
            }
            open.push(e);
        }
        let Some(c) = chars.next() else { break };
        pos += c.len_utf16();
        let quoted = open
            .iter()
            .any(|e| e.kind == "blockquote" || e.kind == "expandable_blockquote");
        let raw = open.iter().any(|e| verbatim(&e.kind));
        match c {
            '\n' if quoted && chars.peek().is_some() => out.push_str("\n> "),
            '\\' | '*' | '_' | '~' | '|' | '`' | '[' | ']' if !raw => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    // Entities that ran past the end (malformed): close them.
    while let Some(e) = open.pop() {
        if let Some((_, close)) = markers(e) {
            out.push_str(&close);
        }
    }
    out
}

/// The bridge's Markdown as Telegram HTML: `**b**`, `*i*`/`_i_`, `__u__`, `~~s~~`,
/// `||spoiler||`, `` `code` ``, fenced code, `> quote` lines and `[text](https://…)` links.
/// What doesn't close stays as written.
#[must_use]
pub fn markdown_to_html(md: &str) -> String {
    let mut out = String::with_capacity(md.len() + 16);
    let mut rest = md;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let Some(end) = after.find("```") else { break };
        let before = &rest[..start];
        lines(before.strip_suffix('\n').unwrap_or(before), &mut out);
        let body = &after[..end];
        let (lang, code) = match body.split_once('\n') {
            Some((first, code)) if !first.contains(char::is_whitespace) => (first, code),
            _ => ("", body),
        };
        let code = code.strip_suffix('\n').unwrap_or(code);
        if lang.is_empty() {
            out.push_str(&format!("<pre>{}</pre>", escape_html(code)));
        } else {
            out.push_str(&format!(
                "<pre><code class=\"language-{}\">{}</code></pre>",
                escape_html(lang),
                escape_html(code)
            ));
        }
        rest = after[end + 3..]
            .strip_prefix('\n')
            .unwrap_or(&after[end + 3..]);
    }
    lines(rest, &mut out);
    out
}

/// Plain lines and `> ` quote runs.
fn lines(text: &str, out: &mut String) {
    let mut quote: Vec<&str> = Vec::new();
    let mut first = true;
    let flush = |quote: &mut Vec<&str>, out: &mut String| {
        if quote.is_empty() {
            return;
        }
        out.push_str("<blockquote>");
        for (i, l) in quote.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            inline(l, out);
        }
        out.push_str("</blockquote>");
        quote.clear();
    };
    for line in text.split('\n') {
        if let Some(q) = line
            .strip_prefix("> ")
            .or_else(|| (line == ">").then_some(""))
        {
            if quote.is_empty() && !first {
                out.push('\n');
            }
            quote.push(q);
        } else {
            let had_quote = !quote.is_empty();
            flush(&mut quote, out);
            if !first && !had_quote {
                out.push('\n');
            }
            inline(line, out);
        }
        first = false;
    }
    flush(&mut quote, out);
}

const SPANS: [(&str, &str, &str); 6] = [
    ("**", "<b>", "</b>"),
    ("__", "<u>", "</u>"),
    ("~~", "<s>", "</s>"),
    ("||", "<tg-spoiler>", "</tg-spoiler>"),
    ("*", "<i>", "</i>"),
    ("_", "<i>", "</i>"),
];

fn inline(s: &str, out: &mut String) {
    let mut i = 0;
    'outer: while i < s.len() {
        let r = &s[i..];
        let prev_word = s[..i]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if let Some(after) = r.strip_prefix('\\')
            && let Some(c) = after.chars().next()
            && c.is_ascii_punctuation()
        {
            out.push_str(&escape_html(&c.to_string()));
            i += 1 + c.len_utf8();
            continue;
        }
        if let Some(after) = r.strip_prefix('`')
            && let Some(end) = after.find('`')
            && end > 0
        {
            out.push_str(&format!("<code>{}</code>", escape_html(&after[..end])));
            i += end + 2;
            continue;
        }
        if let Some((len, html)) = link(r) {
            out.push_str(&html);
            i += len;
            continue;
        }
        for (mark, open, close) in SPANS {
            // `snake_case` stays as written.
            if mark == "_" && prev_word {
                continue;
            }
            if let Some(after) = r.strip_prefix(mark)
                && let Some(end) = find_close(after, mark)
                && end > 0
                && !after[..end].starts_with(char::is_whitespace)
            {
                out.push_str(open);
                inline(&after[..end], out);
                out.push_str(close);
                i += mark.len() * 2 + end;
                continue 'outer;
            }
        }
        let c = r.chars().next().unwrap_or_default();
        out.push_str(&escape_html(&c.to_string()));
        i += c.len_utf8();
    }
}

/// Where `mark` closes in `after`. In a longer run of its character (`***`) it closes at the
/// run's end, so `**bold *both***` nests.
fn find_close(after: &str, mark: &str) -> Option<usize> {
    let at = after.find(mark)?;
    let ch = mark.chars().next()?;
    let run = after[at..].chars().take_while(|&c| c == ch).count();
    Some(at + run - mark.len())
}

/// `[text](https://…)` at the start of `r`: its length and its HTML.
fn link(r: &str) -> Option<(usize, String)> {
    let after = r.strip_prefix('[')?;
    let close = after.find("](")?;
    let label = &after[..close];
    let target = &after[close + 2..];
    let end = target.find(')')?;
    let url = &target[..end];
    if label.is_empty()
        || url.contains(char::is_whitespace)
        || !(url.starts_with("https://") || url.starts_with("http://"))
    {
        return None;
    }
    let mut html = format!("<a href=\"{}\">", escape_html(url));
    inline(label, &mut html);
    html.push_str("</a>");
    Some((1 + close + 2 + end + 1, html))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(kind: &str, offset: usize, length: usize) -> Entity {
        Entity {
            kind: kind.into(),
            offset,
            length,
            url: None,
            language: None,
        }
    }

    #[test]
    fn entities_become_markdown() {
        assert_eq!(
            entities_to_markdown("hello bold world", &[e("bold", 6, 4)]),
            "hello **bold** world"
        );
        // Nested, and a UTF-16 surrogate pair before them.
        let text = "😀 ab cd";
        assert_eq!(
            entities_to_markdown(text, &[e("italic", 3, 5), e("bold", 3, 2)]),
            "😀 ***ab** cd*"
        );
        let mut link = e("text_link", 0, 4);
        link.url = Some("https://x.y".into());
        assert_eq!(entities_to_markdown("here", &[link]), "[here](https://x.y)");
        let mut pre = e("pre", 0, 7);
        pre.language = Some("rust".into());
        assert_eq!(
            entities_to_markdown("let *a;", &[pre]),
            "```rust\nlet *a;\n```"
        );
        assert_eq!(
            entities_to_markdown("x\nquoted\nmore", &[e("blockquote", 2, 11)]),
            "x\n> quoted\n> more"
        );
    }

    #[test]
    fn plain_text_is_escaped_but_links_are_not() {
        assert_eq!(entities_to_markdown("2*3 = 6_", &[]), "2\\*3 = 6\\_");
        assert_eq!(
            entities_to_markdown("see https://a.b/x_y", &[e("url", 4, 15)]),
            "see https://a.b/x_y"
        );
    }

    #[test]
    fn markdown_becomes_html() {
        assert_eq!(
            markdown_to_html("**b** *i* __u__ ~~s~~ ||sp|| `<c>` a_b_c"),
            "<b>b</b> <i>i</i> <u>u</u> <s>s</s> <tg-spoiler>sp</tg-spoiler> <code>&lt;c&gt;</code> a_b_c"
        );
        assert_eq!(
            markdown_to_html("**bold *both***"),
            "<b>bold <i>both</i></b>"
        );
        assert_eq!(
            markdown_to_html("[site](https://a.b/?q=1&r=2) [no](javascript:x)"),
            "<a href=\"https://a.b/?q=1&amp;r=2\">site</a> [no](javascript:x)"
        );
        assert_eq!(markdown_to_html("\\*not\\* <b>"), "*not* &lt;b&gt;");
        assert_eq!(markdown_to_html("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(markdown_to_html("unclosed **bold"), "unclosed **bold");
    }

    #[test]
    fn blocks_become_html() {
        assert_eq!(
            markdown_to_html("before\n```rs\nfn x() {}\n```\nafter"),
            "before<pre><code class=\"language-rs\">fn x() {}</code></pre>after"
        );
        assert_eq!(
            markdown_to_html("a\n> q1\n> q2\nb"),
            "a\n<blockquote>q1\nq2</blockquote>b"
        );
    }

    #[test]
    fn round_trips_common_formatting() {
        let md = entities_to_markdown("bold and code", &[e("bold", 0, 4), e("code", 9, 4)]);
        assert_eq!(markdown_to_html(&md), "<b>bold</b> and <code>code</code>");
    }
}
