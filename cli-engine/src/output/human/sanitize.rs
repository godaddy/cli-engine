//! Neutralizes characters a terminal would act on rather than display.
//!
//! Human output echoes text the backend returned, and some of it is written by
//! third parties (request paths and user agents in application logs, record
//! values, display names). Printed raw, an escape sequence in that text can
//! rewrite earlier lines, retitle the window, or forge output that looks like
//! the CLI's own. Every such character is replaced by a visible escape instead.

use std::{borrow::Cow, fmt::Write as _};

/// Characters that change what a terminal does or how text is ordered: C0
/// controls, DEL, C1 controls (U+009B is a one-character CSI on some
/// terminals), and the bidirectional overrides, embeddings and isolates that
/// reorder neighboring text.
fn is_unsafe(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Neutralizes every unsafe character, line breaks and tabs included, for text
/// that must stay on one line, such as a table cell or a `header: value` pair.
/// A newline left in would let a value forge rows or fields.
pub(super) fn neutralize_inline(text: &str) -> Cow<'_, str> {
    neutralize(text, is_unsafe)
}

/// Neutralizes unsafe characters but keeps `\n` and `\t`, for multi-line text
/// whose line structure is part of the content.
pub(super) fn neutralize_block(text: &str) -> Cow<'_, str> {
    neutralize(text, |ch| is_unsafe(ch) && !matches!(ch, '\n' | '\t'))
}

/// [`neutralize_block`] for a finished render, reusing the allocation when
/// nothing needed changing.
pub(super) fn neutralize_block_owned(text: String) -> String {
    let replaced = match neutralize_block(&text) {
        Cow::Owned(owned) => Some(owned),
        Cow::Borrowed(_) => None,
    };
    replaced.unwrap_or(text)
}

fn neutralize(text: &str, replace: impl Fn(char) -> bool) -> Cow<'_, str> {
    if !text.chars().any(&replace) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if !replace(ch) {
            out.push(ch);
            continue;
        }
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(ch));
            }
        }
    }
    Cow::Owned(out)
}
