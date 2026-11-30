use ahash::RandomState;
use std::hash::{BuildHasher, Hasher};
use url::Url;

/// Two independent fixed-seed AHash states to produce a fast 128-bit fingerprint.
/// Collision probability at 10^9 URLs is ~10^-21, while using 16 bytes and zero heap
/// allocations per entry in DashSet<u128>.
const SEED_A: (u64, u64, u64, u64) = (
    0x243f_6a88_85a3_08d3,
    0x1319_8a2e_0370_7344,
    0xa409_3822_299f_31d0,
    0x082e_fa98_ec4e_6c89,
);
const SEED_B: (u64, u64, u64, u64) = (
    0x4528_21e6_38d0_1377,
    0xbe54_66cf_34e9_0c6c,
    0xc0ac_29b7_c97c_50dd,
    0x3f84_d5b5_b547_0917,
);

#[inline]
pub fn url_fingerprint(url: &str) -> u128 {
    let s1 = RandomState::with_seeds(SEED_A.0, SEED_A.1, SEED_A.2, SEED_A.3);
    let s2 = RandomState::with_seeds(SEED_B.0, SEED_B.1, SEED_B.2, SEED_B.3);
    let mut h1 = s1.build_hasher();
    let mut h2 = s2.build_hasher();
    h1.write(url.as_bytes());
    h2.write(url.as_bytes());
    ((h1.finish() as u128) << 64) | (h2.finish() as u128)
}

/// Zero-allocation check for hrefs that can never resolve to crawlable http(s) URLs.
#[inline]
pub fn is_skippable_href(href: &str) -> bool {
    let b = href.as_bytes();
    if b.is_empty() || b[0] == b'#' {
        return true;
    }
    // Quick check: if it contains ':' before any '/', '?', or '#', it has a scheme.
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'/' | b'?' | b'#' => return false,
            b':' => {
                let scheme = &href[..i];
                return !(scheme.eq_ignore_ascii_case("http")
                    || scheme.eq_ignore_ascii_case("https"));
            }
            _ => {}
        }
    }
    false
}

/// Resolve a relative/absolute href against an already-parsed base URL and normalize it.
/// Returns `None` for non-http(s) or unparseable URLs.
#[inline]
pub fn resolve_and_normalize(base: &Url, href: &str) -> Option<String> {
    let trimmed = href.trim();
    if is_skippable_href(trimmed) {
        return None;
    }

    let abs = base.join(trimmed).ok()?;
    if !matches!(abs.scheme(), "http" | "https") {
        return None;
    }

    let normalized = normalize_url(abs);
    Some(normalized.into())
}

/// Parse and normalize a standalone URL string.
pub fn normalize_url_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let u = Url::parse(trimmed).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    Some(normalize_url(u).into())
}

/// Fast zero-allocation host extraction for normalized http(s) URLs.
/// Falls back cleanly for unusual authority formats (e.g., IPv6 brackets or userinfo).
#[inline]
pub fn extract_host_fast(url: &str) -> Option<&str> {
    let bytes = url.as_bytes();
    let rest = if bytes.len() > 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &url[8..]
    } else if bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &url[7..]
    } else {
        return None;
    };

    if rest.is_empty() {
        return None;
    }

    // Handle authority up to '/', '?', or '#'
    let auth_end = rest
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];

    // Strip optional userinfo@
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };

    if host_port.is_empty() {
        return None;
    }

    // Handle IPv6 literal [::1]:port
    if host_port.starts_with('[') {
        return host_port.find(']').map(|end| &host_port[..=end]);
    }

    let host = match host_port.find(':') {
        Some(colon) => &host_port[..colon],
        None => host_port,
    };

    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Pre-normalize a base URL's host (`www.`) and default port ONCE per page so relative
/// `base.join(...)` calls inherit the normalized host without repeating `set_host()`.
pub fn normalize_base_host(u: &mut Url) {
    if let Some(port) = u.port() {
        if (u.scheme() == "http" && port == 80) || (u.scheme() == "https" && port == 443) {
            let _ = u.set_port(None);
        }
    }
    if let Some(h) = u.host_str() {
        if let Some(stripped) = h.strip_prefix("www.") {
            if !stripped.is_empty() {
                let owned = stripped.to_owned();
                let _ = u.set_host(Some(&owned));
            }
        }
    }
}

/// Normalize a parsed URL in place:
/// - Strip fragment
/// - Strip default port (80/443)
/// - Strip leading `www.`
/// - Canonicalize root path `/` -> ``
/// - Strip tracking query parameters and sort remaining query parameters
///   (with a zero-allocation fast path when no tracking params exist and params are already sorted)
pub fn normalize_url(mut u: Url) -> Url {
    if u.fragment().is_some() {
        u.set_fragment(None);
    }

    if let Some(port) = u.port() {
        if (u.scheme() == "http" && port == 80) || (u.scheme() == "https" && port == 443) {
            let _ = u.set_port(None);
        }
    }

    if let Some(h) = u.host_str() {
        if let Some(stripped) = h.strip_prefix("www.") {
            if !stripped.is_empty() {
                let owned = stripped.to_owned();
                let _ = u.set_host(Some(&owned));
            }
        }
    }

    if u.path() == "/" {
        u.set_path("");
    }

    if let Some(q) = u.query() {
        // Fast check: see if any param is a tracker or out of sorted order
        let mut needs_rewrite = false;
        let mut prev: Option<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)> = None;
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if is_tracker(&k) {
                needs_rewrite = true;
                break;
            }
            if let Some((ref pk, ref pv)) = prev {
                if (pk.as_ref(), pv.as_ref()) > (k.as_ref(), v.as_ref()) {
                    needs_rewrite = true;
                    break;
                }
            }
            prev = Some((k, v));
        }

        if needs_rewrite {
            let mut keep: Vec<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)> =
                url::form_urlencoded::parse(q.as_bytes())
                    .filter(|(k, _)| !is_tracker(k))
                    .collect();

            if keep.is_empty() {
                u.set_query(None);
            } else {
                keep.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                let mut ser = url::form_urlencoded::Serializer::new(String::with_capacity(q.len()));
                for (k, v) in &keep {
                    ser.append_pair(k, v);
                }
                let encoded = ser.finish();
                u.set_query(Some(&encoded));
            }
        }
    }

    u
}

#[inline]
pub fn is_tracker(k: &str) -> bool {
    matches!(
        k,
        "utm_source"
            | "utm_medium"
            | "utm_campaign"
            | "utm_term"
            | "utm_content"
            | "fbclid"
            | "gclid"
            | "ref"
            | "source"
    )
}
