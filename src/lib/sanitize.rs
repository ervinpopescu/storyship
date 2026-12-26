//! Terminal escape sequence and control character sanitization for untrusted feed content.

/// Strips terminal escape sequences, control characters, and Unicode BiDi controls.
///
/// When `allow_newlines` is `false`, newlines and tabs are converted to spaces
/// (suitable for single-line titles and feed names). When `true`, `\n` is preserved.
pub fn sanitize_text(input: &str, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            // 7-bit ESC sequences
            '\x1b' => skip_esc_sequence(&mut chars),
            // 8-bit C1 CSI
            '\u{9b}' => skip_csi(&mut chars),
            // 8-bit C1 OSC / DCS / SOS / PM / APC
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_st_terminated(&mut chars),
            // Remaining C1 control characters
            '\u{80}'..='\u{9f}' => {}
            // BiDi overrides, embeddings, isolates, and marks
            '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{061c}' => {}
            '\n' => {
                if allow_newlines {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
            }
            '\t' => out.push(' '),
            '\r' => {
                if !allow_newlines {
                    out.push(' ');
                }
            }
            // All other C0 controls and DEL
            '\x00'..='\x1f' | '\x7f' => {}
            _ => out.push(c),
        }
    }

    out
}

/// Sanitizes a URL from a feed and returns `Some(cleaned)` only for valid `http://` or `https://` URLs with a non-empty host.
pub fn sanitize_url(input: &str) -> Option<String> {
    let cleaned = sanitize_text(input, false);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    // WHATWG URL parsing collapses `https:///path` into `https://path/`; reject empty authority.
    let lower = trimmed.to_ascii_lowercase();
    let scheme_len = if lower.starts_with("https://") {
        8
    } else if lower.starts_with("http://") {
        7
    } else {
        return None;
    };
    let after_scheme = &trimmed[scheme_len..];
    if after_scheme.is_empty() || after_scheme.starts_with('/') {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty() || host.trim().is_empty() {
        return None;
    }
    Some(parsed.into())
}

fn skip_esc_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(&next) = chars.peek() else {
        return;
    };
    match next {
        '[' => {
            chars.next();
            skip_csi(chars);
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            chars.next();
            skip_st_terminated(chars);
        }
        // Character set designation and similar 3-byte sequences (ESC ( B, etc.)
        ' ' | '#' | '%' | '(' | ')' | '*' | '+' | '-' | '.' | '/' => {
            chars.next();
            chars.next();
        }
        // Standard 2-byte ESC sequence
        _ => {
            chars.next();
        }
    }
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        if ('@'..='~').contains(&c) {
            break;
        }
    }
}

fn skip_st_terminated(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        if c == '\x07' || c == '\u{9c}' {
            break;
        }
        if c == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_c1_dcs_and_bidi() {
        let evil = "evil\x1b]0;pwned\x07 feed\u{9b}2J\x1b[31mred \u{202e}gnp.exe \u{90}q\u{9c} ok";
        let clean = sanitize_text(evil, false);
        assert_eq!(clean, "evil feedred gnp.exe  ok");
        assert!(!clean.chars().any(|c| c.is_control()));
        assert!(!clean.contains('\u{202e}'));
    }

    #[test]
    fn strips_osc8_and_osc52_with_st_or_bel() {
        let s = "a\x1b]8;;http://evil\x07click\x1b]8;;\x1b\\b\x1b]52;c;cHduZWQ=\x07c";
        assert_eq!(sanitize_text(s, true), "aclickbc");
    }

    #[test]
    fn single_line_flattens_newlines_and_tabs() {
        assert_eq!(
            sanitize_text("line one\nline two\ttab\r", false),
            "line one line two tab "
        );
        assert_eq!(
            sanitize_text("line one\nline two\ttab\r", true),
            "line one\nline two tab"
        );
    }

    #[test]
    fn sanitize_url_blocks_non_http_schemes_malformed_and_escapes() {
        assert_eq!(sanitize_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_url("file:///etc/passwd"), None);
        assert_eq!(sanitize_url("data:text/html,hi"), None);
        assert_eq!(sanitize_url("https://"), None);
        assert_eq!(sanitize_url("http://"), None);
        assert_eq!(sanitize_url("https:///etc/passwd"), None);
        assert_eq!(sanitize_url("http://:8080/path"), None);
        assert_eq!(sanitize_url("https://user@"), None);
        assert_eq!(sanitize_url("http:foo"), None);
        assert_eq!(sanitize_url(""), None);
        assert_eq!(
            sanitize_url("http://ok.example/\x1b[31m"),
            Some("http://ok.example/".to_string())
        );
        assert_eq!(
            sanitize_url("https://example.com/path"),
            Some("https://example.com/path".to_string())
        );
    }
}
