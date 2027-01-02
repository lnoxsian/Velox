/// Opens a URL using the system's default handler (xdg-open on Linux).
pub fn open(url: &str) -> std::io::Result<()> {
    #[cfg(all(target_os = "linux", not(test)))]
    {
        let formatted_url = if url.starts_with("www.") {
            format!("https://{}", url)
        } else {
            url.to_string()
        };
        let mut child = std::process::Command::new("xdg-open")
            .arg(&formatted_url)
            .spawn()?;

        // Spawn a background thread to wait for the process to exit.
        // This reaps the child process, preventing it from becoming a zombie,
        // without blocking the main event loop.
        let _ = std::thread::Builder::new()
            .name("velox-url-reaper".to_string())
            .spawn(move || {
                let _ = child.wait();
            });
    }
    #[cfg(any(not(target_os = "linux"), test))]
    {
        let _ = url;
    }
    Ok(())
}

/// Internal helper to scan raw byte ranges of URLs in `text` in a single forward pass.
/// Uses a stack-allocated `SmallVec` to avoid heap allocations for common lines.
fn scan_raw_matches(text: &str) -> smallvec::SmallVec<[(usize, usize); 4]> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut raw_matches: smallvec::SmallVec<[(usize, usize); 4]> = smallvec::SmallVec::new();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        let matched = if b == b':' {
            // Check colon-terminated schemes matching preceding bytes in priority order.
            if i >= 5 && &bytes[i - 5..i] == b"https" && bytes[i + 1..].starts_with(b"//") {
                Some((i - 5, 8))
            } else if i >= 4 && &bytes[i - 4..i] == b"http" && bytes[i + 1..].starts_with(b"//") {
                Some((i - 4, 7))
            } else if i >= 4 && &bytes[i - 4..i] == b"file" && bytes[i + 1..].starts_with(b"//") {
                Some((i - 4, 7))
            } else if i >= 6 && &bytes[i - 6..i] == b"mailto" {
                Some((i - 6, 7))
            } else if i >= 3 && &bytes[i - 3..i] == b"ftp" && bytes[i + 1..].starts_with(b"//") {
                Some((i - 3, 6))
            } else if i >= 3 && &bytes[i - 3..i] == b"git" && bytes[i + 1..].starts_with(b"//") {
                Some((i - 3, 6))
            } else if i >= 3 && &bytes[i - 3..i] == b"ssh" && bytes[i + 1..].starts_with(b"//") {
                Some((i - 3, 6))
            } else {
                None
            }
        } else if b == b'.' && i >= 3 && &bytes[i - 3..i] == b"www" {
            let rest = &bytes[i + 1..];
            let starts_with_colon_scheme = rest.starts_with(b"https://")
                || rest.starts_with(b"http://")
                || rest.starts_with(b"file://")
                || rest.starts_with(b"mailto:")
                || rest.starts_with(b"ftp://")
                || rest.starts_with(b"git://")
                || rest.starts_with(b"ssh://");
            if starts_with_colon_scheme {
                None
            } else {
                Some((i - 3, 4))
            }
        } else {
            None
        };

        let Some((abs_start, scheme_len)) = matched else {
            i += 1;
            continue;
        };
        if raw_matches.last().is_some_and(|&(_, prev_end)| abs_start < prev_end) {
            i += 1;
            continue;
        }

        // Advance to end of URL while counting balanced parens in the same pass.
        let mut end_idx = abs_start + scheme_len;
        let mut open_parens = 0usize;
        let mut close_parens = 0usize;
        while end_idx < len {
            let ch = bytes[end_idx];
            if ch.is_ascii_whitespace()
                || matches!(ch, b'"' | b'\'' | b'<' | b'>' | b'`' | b'{' | b'}')
            {
                break;
            }
            if ch == b'(' {
                open_parens += 1;
            } else if ch == b')' {
                close_parens += 1;
            }
            end_idx += 1;
        }

        // Strip trailing punctuation common at the end of sentences.
        while end_idx > abs_start + scheme_len {
            let last_byte = bytes[end_idx - 1];
            if matches!(
                last_byte,
                b'.' | b',' | b';' | b'?' | b'!' | b':' | b'\'' | b'"'
            ) {
                end_idx -= 1;
            } else if last_byte == b')' && close_parens > open_parens {
                end_idx -= 1;
                close_parens -= 1;
            } else {
                break;
            }
        }

        // Ensure end_idx is on a valid char boundary.
        while end_idx > abs_start && !text.is_char_boundary(end_idx) {
            end_idx -= 1;
        }

        if end_idx > abs_start + scheme_len {
            raw_matches.push((abs_start, end_idx));
            i = end_idx;
        } else {
            i += 1;
        }
    }

    raw_matches
}

/// Detects hyperlinks in a given text line without heap string allocations.
///
/// Returns a vector of tuples containing:
/// `(char_start_col, char_end_col, &str)`
/// where start and end indices are character (column) indices matching terminal cells.
pub fn detect(text: &str) -> Vec<(usize, usize, &str)> {
    let raw_matches = scan_raw_matches(text);
    if raw_matches.is_empty() {
        return Vec::new();
    }

    let is_ascii = text.is_ascii();
    let mut results = Vec::with_capacity(raw_matches.len());
    let mut current_byte = 0;
    let mut current_char = 0;

    for (b_start, b_end) in raw_matches {
        let (char_start, char_end) = if is_ascii {
            (b_start, b_end)
        } else {
            let cs = current_char + text[current_byte..b_start].chars().count();
            let ce = cs + text[b_start..b_end].chars().count();
            current_byte = b_end;
            current_char = ce;
            (cs, ce)
        };
        results.push((char_start, char_end, &text[b_start..b_end]));
    }

    results
}

/// Zero-allocation scanner for URL ranges in a line of text.
///
/// Yields `(char_start_col, char_end_col)` matching terminal cell columns.
#[inline]
pub fn for_each_url(text: &str, mut f: impl FnMut(usize, usize)) {
    let raw_matches = scan_raw_matches(text);
    if raw_matches.is_empty() {
        return;
    }

    let is_ascii = text.is_ascii();
    let mut current_byte = 0;
    let mut current_char = 0;

    for (b_start, b_end) in raw_matches {
        let (char_start, char_end) = if is_ascii {
            (b_start, b_end)
        } else {
            let cs = current_char + text[current_byte..b_start].chars().count();
            let ce = cs + text[b_start..b_end].chars().count();
            current_byte = b_end;
            current_char = ce;
            (cs, ce)
        };
        f(char_start, char_end);
    }
}

/// Checks if a given character column falls within any detected URL.
/// Returns immediately without allocating any heap memory.
#[inline]
pub fn is_url_at(text: &str, char_col: usize) -> bool {
    let raw_matches = scan_raw_matches(text);
    if raw_matches.is_empty() {
        return false;
    }

    let is_ascii = text.is_ascii();
    let mut current_byte = 0;
    let mut current_char = 0;

    for (b_start, b_end) in raw_matches {
        let (char_start, char_end) = if is_ascii {
            (b_start, b_end)
        } else {
            let cs = current_char + text[current_byte..b_start].chars().count();
            if char_col < cs {
                return false;
            }
            let ce = cs + text[b_start..b_end].chars().count();
            current_byte = b_end;
            current_char = ce;
            (cs, ce)
        };
        if char_col < char_start {
            return false;
        }
        if char_col < char_end {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_highlight_urls() {
        let text = "Check out https://github.com/rust-lang/rust for more info, or email mailto:test@example.com.";
        let urls = detect(text);

        assert_eq!(urls.len(), 2);

        assert_eq!(urls[0].0, 10);
        assert_eq!(urls[0].1, 43);
        assert_eq!(urls[0].2, "https://github.com/rust-lang/rust");

        assert_eq!(urls[1].2, "mailto:test@example.com");
    }

    #[test]
    fn test_highlight_invalid_trailing() {
        let text = "Click here: https://example.com/page?ref=xyz. The page is cool.";
        let urls = detect(text);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].2, "https://example.com/page?ref=xyz");
    }

    #[test]
    fn test_unicode_prompt_url_character_indices() {
        let text = "Velox on  main [!] is 📦 v0.2.5 via 🦀 v1.99.0 ❯ echo https://github.com/rust-lang/rust here";
        let urls = detect(text);
        assert_eq!(urls.len(), 1);
        let (start, end, url) = urls[0];
        assert_eq!(url, "https://github.com/rust-lang/rust");

        // Verify that start and end match character indices
        let extracted: String = text.chars().skip(start).take(end - start).collect();
        assert_eq!(extracted, "https://github.com/rust-lang/rust");
    }

    #[test]
    fn test_www_and_parens_detection() {
        let text = "Visit www.rust-lang.org or (https://en.wikipedia.org/wiki/Rust_(programming_language)).";
        let urls = detect(text);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0].2, "www.rust-lang.org");
        assert_eq!(
            urls[1].2,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );

        let extracted_wiki: String = text
            .chars()
            .skip(urls[1].0)
            .take(urls[1].1 - urls[1].0)
            .collect();
        assert_eq!(
            extracted_wiki,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn test_is_url_at_and_for_each_url() {
        let text = "Prefix https://example.com/test suffix";
        // "Prefix " is 7 chars (0..6). URL is 7..31. " suffix" starts at 31.
        assert!(!is_url_at(text, 6));
        assert!(is_url_at(text, 7));
        assert!(is_url_at(text, 20));
        assert!(is_url_at(text, 30));
        assert!(!is_url_at(text, 31));

        // Test fast-exit with text containing no scheme triggers
        assert!(!is_url_at("plain text without any triggers", 5));

        // Test for_each_url zero-allocation callback
        let mut ranges = Vec::new();
        for_each_url(text, |s, e| ranges.push((s, e)));
        assert_eq!(ranges, vec![(7, 31)]);
    }

    #[test]
    fn test_multibyte_non_ascii_url_boundary_safety() {
        // Multi-byte chars before, inside, and immediately after URL
        let text = "🦀 网址: https://example.com/🚀/🎉 结尾。";
        let urls = detect(text);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].2, "https://example.com/🚀/🎉");

        // Verify is_url_at and for_each_url don't panic on character boundaries
        for col in 0..text.chars().count() {
            let _ = is_url_at(text, col);
        }
        for_each_url(text, |_, _| {});
    }

    #[test]
    fn test_many_urls_on_single_line_completes_quickly() {
        let line = "https://a ".repeat(4000);
        let urls = detect(&line);
        assert_eq!(urls.len(), 4000);
    }

    #[test]
    fn test_dot_only_prose_without_colons_matches_www_accurately() {
        let prose = "Version 1.2.3 released. Visit www.velox.dev for notes.";
        let urls = detect(prose);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].2, "www.velox.dev");
        assert!(detect("Just numbers 1.2.3 and filenames foo.rs here.").is_empty());
    }

    #[test]
    fn test_www_prefix_does_not_swallow_higher_priority_scheme() {
        let urls = detect("www.https://example.com/path");
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].2, "https://example.com/path");
    }
}
