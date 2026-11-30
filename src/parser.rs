use crate::url_utils::{normalize_base_host, resolve_and_normalize, url_fingerprint};
use ahash::AHashSet;
use memchr::{memchr, memchr2};
use std::borrow::Cow;
use url::Url;

/// Zero-DOM, SIMD-accelerated (`memchr`) HTML link extractor.
///
/// Key advantages over DOM parsers (`tl` / `scraper`):
/// - Jumps directly from `<` to `<` via SIMD `memchr`, allocating zero DOM nodes.
/// - Works on raw bytes (`&[u8]`): handles Latin-1 / Windows-1252 pages gracefully
///   without rejecting the whole page on a single invalid UTF-8 byte.
/// - Skips HTML comments (`<!-- ... -->`), `<script>...</script>`, and `<style>...</style>`.
/// - Honors `<base href="...">` if present before links.
/// - Decodes common HTML entities in `href` attributes (`&amp;`, `&#38;`, `&#x26;`).
/// - Parses and normalizes `base_url` ONCE per page, skips duplicate raw `href`s before
///   URL resolution, and deduplicates normalized links per page via 128-bit fingerprints.
pub fn extract_links_fast(body: &[u8], base_url: &str) -> Vec<String> {
    let Ok(mut base) = Url::parse(base_url) else {
        return Vec::new();
    };
    normalize_base_host(&mut base);

    let mut out = Vec::with_capacity(64);
    let mut seen_raw: AHashSet<&[u8]> = AHashSet::with_capacity(64);
    let mut seen_local: AHashSet<u128> = AHashSet::with_capacity(64);
    let mut base_overridden = false;

    let len = body.len();
    let mut pos = 0;

    while pos < len {
        // SIMD jump to next '<'
        let Some(rel_lt) = memchr(b'<', &body[pos..]) else {
            break;
        };
        pos += rel_lt + 1;
        if pos >= len {
            break;
        }

        let first = body[pos];

        // 1. Comment or declaration: <!-- ... --> or <!DOCTYPE ...>
        if first == b'!' {
            if pos + 2 < len && body[pos + 1] == b'-' && body[pos + 2] == b'-' {
                pos += 3;
                pos = skip_comment(body, pos);
            } else {
                pos = skip_to_gt(body, pos + 1);
            }
            continue;
        }

        // 2. Closing tag or processing instruction: </...> or <?...>
        if first == b'/' || first == b'?' {
            pos = skip_to_gt(body, pos + 1);
            continue;
        }

        // 3. Read tag name
        let tag_start = pos;
        while pos < len && is_tag_name_byte(body[pos]) {
            pos += 1;
        }
        let tag_name = &body[tag_start..pos];

        if tag_name.is_empty() {
            continue;
        }

        // Fast dispatch on tag name length + ASCII case-insensitive match
        match tag_name.len() {
            1 if (tag_name[0] | 0x20) == b'a' => {
                // Anchor tag: scan attributes for href
                let (next_pos, href_bytes) = scan_tag_for_href(body, pos);
                pos = next_pos;

                if let Some(raw_href) = href_bytes {
                    if !seen_raw.insert(raw_href) {
                        continue;
                    }
                    if let Ok(href_str) = std::str::from_utf8(raw_href) {
                        let decoded = decode_href_entities(href_str);
                        if let Some(abs) = resolve_and_normalize(&base, &decoded) {
                            let fp = url_fingerprint(&abs);
                            if seen_local.insert(fp) {
                                out.push(abs);
                            }
                        }
                    }
                }
            }
            4 if !base_overridden && tag_name.eq_ignore_ascii_case(b"base") => {
                let (next_pos, href_bytes) = scan_tag_for_href(body, pos);
                pos = next_pos;
                if let Some(raw_href) = href_bytes {
                    if let Ok(href_str) = std::str::from_utf8(raw_href) {
                        let decoded = decode_href_entities(href_str);
                        if let Ok(mut new_base) = base.join(decoded.trim()) {
                            if matches!(new_base.scheme(), "http" | "https") {
                                normalize_base_host(&mut new_base);
                                base = new_base;
                                base_overridden = true;
                                seen_raw.clear();
                            }
                        }
                    }
                }
            }
            6 if tag_name.eq_ignore_ascii_case(b"script") => {
                pos = skip_tag_end_respecting_quotes(body, pos);
                pos = skip_raw_element(body, pos, b"script");
            }
            5 if tag_name.eq_ignore_ascii_case(b"style") => {
                pos = skip_tag_end_respecting_quotes(body, pos);
                pos = skip_raw_element(body, pos, b"style");
            }
            _ => {
                pos = skip_to_gt(body, pos);
            }
        }
    }

    out
}

#[inline]
fn is_tag_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b':' || b == b'_'
}

#[inline]
fn is_html_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0C)
}

#[inline]
fn skip_to_gt(body: &[u8], pos: usize) -> usize {
    match memchr(b'>', &body[pos..]) {
        Some(rel) => pos + rel + 1,
        None => body.len(),
    }
}

fn skip_tag_end_respecting_quotes(body: &[u8], mut pos: usize) -> usize {
    let len = body.len();
    while pos < len {
        match body[pos] {
            b'>' => return pos + 1,
            b'"' => {
                pos += 1;
                pos = match memchr(b'"', &body[pos..]) {
                    Some(r) => pos + r + 1,
                    None => len,
                };
            }
            b'\'' => {
                pos += 1;
                pos = match memchr(b'\'', &body[pos..]) {
                    Some(r) => pos + r + 1,
                    None => len,
                };
            }
            _ => pos += 1,
        }
    }
    len
}

fn skip_comment(body: &[u8], mut pos: usize) -> usize {
    let len = body.len();
    while pos < len {
        let Some(rel) = memchr(b'>', &body[pos..]) else {
            return len;
        };
        let gt = pos + rel;
        if gt >= 2 && body[gt - 1] == b'-' && body[gt - 2] == b'-' {
            return gt + 1;
        }
        pos = gt + 1;
    }
    len
}

fn skip_raw_element(body: &[u8], mut pos: usize, closing_name: &[u8]) -> usize {
    let len = body.len();
    let clen = closing_name.len();
    while pos < len {
        let Some(rel) = memchr(b'<', &body[pos..]) else {
            return len;
        };
        let lt = pos + rel;
        if lt + 2 + clen < len
            && body[lt + 1] == b'/'
            && body[lt + 2..lt + 2 + clen].eq_ignore_ascii_case(closing_name)
        {
            let after = body[lt + 2 + clen];
            if after == b'>' || is_html_space(after) {
                return skip_to_gt(body, lt + 2 + clen);
            }
        }
        pos = lt + 1;
    }
    len
}

/// Scans attributes inside an opening tag (starting right after `<a` or `<base`),
/// returning `(next_pos_after_gt, Option<href_value_slice>)`.
fn scan_tag_for_href(body: &[u8], mut pos: usize) -> (usize, Option<&[u8]>) {
    let len = body.len();
    let mut found_href: Option<&[u8]> = None;

    while pos < len {
        // Skip whitespace and stray '/'
        while pos < len && (is_html_space(body[pos]) || body[pos] == b'/') {
            pos += 1;
        }
        if pos >= len {
            return (len, found_href);
        }
        if body[pos] == b'>' {
            return (pos + 1, found_href);
        }

        // Attribute name
        let name_start = pos;
        while pos < len
            && !is_html_space(body[pos])
            && !matches!(body[pos], b'=' | b'>' | b'/' | b'"' | b'\'')
        {
            pos += 1;
        }
        let attr_name = &body[name_start..pos];

        // Skip whitespace before '='
        while pos < len && is_html_space(body[pos]) {
            pos += 1;
        }

        if pos >= len || body[pos] != b'=' {
            // Boolean attribute without value
            continue;
        }
        pos += 1; // skip '='

        // Skip whitespace after '='
        while pos < len && is_html_space(body[pos]) {
            pos += 1;
        }
        if pos >= len {
            return (len, found_href);
        }

        let is_href = found_href.is_none()
            && attr_name.len() == 4
            && attr_name.eq_ignore_ascii_case(b"href");

        // Attribute value
        let quote = body[pos];
        if quote == b'"' || quote == b'\'' {
            pos += 1;
            let val_start = pos;
            let val_end = match memchr(quote, &body[pos..]) {
                Some(rel) => {
                    pos += rel + 1;
                    val_start + rel
                }
                None => {
                    pos = len;
                    len
                }
            };
            if is_href {
                found_href = Some(&body[val_start..val_end]);
            }
        } else {
            // Unquoted attribute value: ends at whitespace or '>'
            let val_start = pos;
            while pos < len && !is_html_space(body[pos]) && body[pos] != b'>' {
                pos += 1;
            }
            if is_href {
                found_href = Some(&body[val_start..pos]);
            }
        }
    }

    (len, found_href)
}

/// Fast-path entity decoder for href strings: zero allocations when no `&` is present.
#[inline]
fn decode_href_entities(s: &str) -> Cow<'_, str> {
    if memchr2(b'&', b'\n', s.as_bytes()).is_none() {
        return Cow::Borrowed(s);
    }

    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &s[i..];
            if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("&amp;") {
                out.push('&');
                i += 5;
                continue;
            } else if rest.len() >= 5 && rest[..5] == *"&#38;" {
                out.push('&');
                i += 5;
                continue;
            } else if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case("&#x26;") {
                out.push('&');
                i += 6;
                continue;
            }
        }
        // Copy next UTF-8 char
        let ch = s[i..].chars().next().unwrap();
        if ch != '\n' && ch != '\r' && ch != '\t' {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}
