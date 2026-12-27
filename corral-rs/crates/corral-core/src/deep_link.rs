//! Corral application deep links (`corral://session/<corral_id>?host=<8-char>`).
//!
//! Shared across CLI, TUI, Recall, and Remote RPC so all surfaces emit and parse
//! byte-consistent hyperlinks without side effects (reading `remote.json` is
//! strictly read-only and never generates keys or directories).

use std::path::{Path, PathBuf};

use crate::corral_id::{derive_corral_id, looks_like_corral_id, normalize_corral_id};
use crate::paths::home_dir;

/// Default host ID prefix length embedded in generated links (matches LAN discovery
/// `Corral-<8 chars>` and keeps URLs short while disambiguating paired hosts).
pub const HOST_PREFIX_LEN: usize = 8;

/// Optional view/layout hints for `corral://session/...` links.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionLinkOptions<'a> {
    /// Explicit host ID or prefix. `None` omits the `host` query parameter.
    pub host: Option<&'a str>,
    /// Optional view hint (`"chat"` or `"terminal"`).
    pub view: Option<&'a str>,
    /// Optional Mac split-pane hint (`mode=split`).
    pub split: bool,
}

/// Parsed representation of a `corral://session/...` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSessionLink {
    pub session_ref: String,
    pub host: Option<String>,
    pub view: Option<String>,
    pub split: bool,
}

/// Canonical directory containing `remote.json` (matches `corral_remote::config::remote_dir`).
pub fn remote_state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CORRAL_STATE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("remote");
        }
    }
    if let Ok(dir) = std::env::var("CORRAL_CACHE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("remote");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("corral").join("remote");
        }
    }
    home_dir()
        .join(".local")
        .join("state")
        .join("corral")
        .join("remote")
}

/// Strictly read-only lookup of `host_id` from `<dir>/remote.json`.
/// Never creates files or directories.
pub fn read_host_id_from(dir: &Path) -> Option<String> {
    let path = dir.join("remote.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let hid = val.get("host_id")?.as_str()?.trim();
    if hid.is_empty() {
        None
    } else {
        Some(hid.to_string())
    }
}

/// Strictly read-only lookup of the local host's `host_id` from `remote.json`.
pub fn local_host_id() -> Option<String> {
    read_host_id_from(&remote_state_dir())
}

/// Formats a host ID into its short URL prefix (`HOST_PREFIX_LEN` chars, lowercased).
pub fn host_prefix(host_id: &str) -> Option<String> {
    let trimmed = host_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let short: String = trimmed.chars().take(HOST_PREFIX_LEN).collect();
    if short.is_empty() {
        None
    } else {
        Some(short.to_ascii_lowercase())
    }
}

/// Strictly read-only 8-char prefix of the local host's `host_id`, if paired/initialized.
pub fn local_host_prefix() -> Option<String> {
    local_host_id().and_then(|h| host_prefix(&h))
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let safe = matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':'
        );
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Builds a `corral://session/<ref>[?host=...&view=...&mode=split]` URL.
/// Returns `""` when `session_ref` is empty or is a non-linkable `shell:` ref.
pub fn build_session_link(session_ref: &str, opts: &SessionLinkOptions<'_>) -> String {
    let trimmed = session_ref.trim();
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().starts_with("shell:") {
        return String::new();
    }
    if trimmed.eq_ignore_ascii_case("coco:main") || trimmed.eq_ignore_ascii_case("coco") {
        let mut url = "corral://coco".to_string();
        if let Some(h) = opts.host.and_then(host_prefix) {
            url.push_str("?host=");
            url.push_str(&percent_encode_component(&h));
        }
        return url;
    }

    let mut url = format!("corral://session/{}", percent_encode_component(trimmed));
    let mut params: Vec<(&str, String)> = Vec::new();
    if let Some(h) = opts.host.and_then(host_prefix) {
        params.push(("host", h));
    }
    if let Some(v) = opts.view.map(str::trim) {
        if v.eq_ignore_ascii_case("chat") || v.eq_ignore_ascii_case("terminal") {
            params.push(("view", v.to_ascii_lowercase()));
        }
    }
    if opts.split {
        params.push(("mode", "split".to_string()));
    }
    if !params.is_empty() {
        url.push('?');
        for (idx, (k, v)) in params.iter().enumerate() {
            if idx > 0 {
                url.push('&');
            }
            url.push_str(k);
            url.push('=');
            url.push_str(&percent_encode_component(v));
        }
    }
    url
}

/// Builds a session link using the derived `corral_id` and local `host` prefix (if any).
pub fn session_link_with_host(runtime: &str, session_id: &str, host_id: Option<&str>) -> String {
    let cid = derive_corral_id(runtime, session_id);
    if cid.is_empty() {
        return String::new();
    }
    build_session_link(
        &cid,
        &SessionLinkOptions {
            host: host_id,
            view: None,
            split: false,
        },
    )
}

/// Convenience helper: builds `corral://session/<corral_id>[?host=<8-char>]` for the local host.
pub fn session_link(runtime: &str, session_id: &str) -> String {
    let host = local_host_id();
    session_link_with_host(runtime, session_id, host.as_deref())
}

/// Builds a session link from a `session_ref` (either `<runtime>:<corral_id>` or `<runtime>:<native_id>`).
pub fn session_link_from_ref_with_host(session_ref: &str, host_id: Option<&str>) -> String {
    let trimmed = session_ref.trim();
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().starts_with("shell:") {
        return String::new();
    }
    if trimmed.eq_ignore_ascii_case("coco:main") || trimmed.eq_ignore_ascii_case("coco") {
        return build_session_link(
            "coco:main",
            &SessionLinkOptions {
                host: host_id,
                view: None,
                split: false,
            },
        );
    }
    let normalized = normalize_corral_id(trimmed);
    let target = if normalized.contains(':') && looks_like_corral_id(&normalized) {
        normalized
    } else if let Some((rt, sid)) = trimmed.split_once(':') {
        let derived = derive_corral_id(rt, sid);
        if derived.is_empty() {
            return String::new();
        }
        derived
    } else {
        return String::new();
    };
    build_session_link(
        &target,
        &SessionLinkOptions {
            host: host_id,
            view: None,
            split: false,
        },
    )
}

/// Convenience helper: builds a session link from a `session_ref` for the local host.
pub fn session_link_from_ref(session_ref: &str) -> String {
    let host = local_host_id();
    session_link_from_ref_with_host(session_ref, host.as_deref())
}

/// Parses a `corral://session/<ref>[?host=...&view=...&mode=split]` URL.
pub fn parse_session_link(raw: &str) -> Option<ParsedSessionLink> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("corral://") {
        return None;
    }
    let rest = &trimmed["corral://".len()..];
    let (authority_and_path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let (route, path_rest) = match authority_and_path.split_once('/') {
        Some((r, p)) => (r.to_ascii_lowercase(), p),
        None => (authority_and_path.to_ascii_lowercase(), ""),
    };

    let mut host: Option<String> = None;
    let mut view: Option<String> = None;
    let mut split = false;
    let mut query_key: Option<String> = None;

    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let val = percent_decode(v).trim().to_string();
            match k.to_ascii_lowercase().as_str() {
                "host" | "h" if !val.is_empty() => host = Some(val),
                "view"
                    if val.eq_ignore_ascii_case("chat") || val.eq_ignore_ascii_case("terminal") =>
                {
                    view = Some(val.to_ascii_lowercase());
                }
                "mode" if val.eq_ignore_ascii_case("split") => split = true,
                "split" if matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes") => {
                    split = true;
                }
                "key" | "id" | "ref" if !val.is_empty() => query_key = Some(val),
                _ => {}
            }
        }
    }

    if route == "coco" {
        return Some(ParsedSessionLink {
            session_ref: "coco:main".to_string(),
            host,
            view,
            split,
        });
    }

    if route != "session" && route != "s" {
        return None;
    }

    let path_clean = percent_decode(path_rest.trim_matches('/'));
    let session_ref = if !path_clean.is_empty() {
        path_clean
    } else {
        query_key?
    };
    if session_ref.trim().is_empty() {
        return None;
    }

    Some(ParsedSessionLink {
        session_ref,
        host,
        view,
        split,
    })
}

/// Wraps `label` in an OSC 8 terminal hyperlink when `enabled` is true and `url` is non-empty.
/// Strips ASCII control characters from `url` to prevent escape-sequence injection.
pub fn osc8_hyperlink(label: &str, url: &str, enabled: bool) -> String {
    if !enabled || url.is_empty() {
        return label.to_string();
    }
    let safe_url: String = url.chars().filter(|c| !c.is_control()).collect();
    if safe_url.is_empty() {
        return label.to_string();
    }
    format!("\x1b]8;;{safe_url}\x1b\\{label}\x1b]8;;\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_standard_session_link() {
        let link = session_link_with_host("codex", "s1", Some("ABCDEF1234567890"));
        assert_eq!(link, "corral://session/codex:nk5wt3ph?host=abcdef12");

        let parsed = parse_session_link(&link).expect("should parse");
        assert_eq!(
            parsed,
            ParsedSessionLink {
                session_ref: "codex:nk5wt3ph".to_string(),
                host: Some("abcdef12".to_string()),
                view: None,
                split: false,
            }
        );
    }

    #[test]
    fn builds_link_without_host_and_with_options() {
        let link = build_session_link(
            "claude:5kg6jhqf",
            &SessionLinkOptions {
                host: None,
                view: Some("terminal"),
                split: true,
            },
        );
        assert_eq!(
            link,
            "corral://session/claude:5kg6jhqf?view=terminal&mode=split"
        );

        let parsed = parse_session_link(&link).expect("should parse");
        assert_eq!(parsed.session_ref, "claude:5kg6jhqf");
        assert_eq!(parsed.host, None);
        assert_eq!(parsed.view.as_deref(), Some("terminal"));
        assert!(parsed.split);
    }

    #[test]
    fn shell_sessions_produce_empty_link() {
        assert_eq!(
            session_link_with_host("shell", "main", Some("12345678")),
            ""
        );
        assert_eq!(
            session_link_from_ref_with_host("shell:main", Some("12345678")),
            ""
        );
    }

    #[test]
    fn session_link_from_ref_preserves_existing_corral_id_and_derives_native() {
        assert_eq!(
            session_link_from_ref_with_host("codex:nk5wt3ph", Some("a1b2c3d499")),
            "corral://session/codex:nk5wt3ph?host=a1b2c3d4"
        );
        assert_eq!(
            session_link_from_ref_with_host("codex:s1", Some("a1b2c3d499")),
            "corral://session/codex:nk5wt3ph?host=a1b2c3d4"
        );
        assert_eq!(
            session_link_from_ref_with_host("coco:main", Some("a1b2c3d499")),
            "corral://coco?host=a1b2c3d4"
        );
    }

    #[test]
    fn parses_query_key_and_percent_encoded_native_id() {
        let parsed = parse_session_link("corral://session/claude:abc%2Fdef?host=11223344").unwrap();
        assert_eq!(parsed.session_ref, "claude:abc/def");
        assert_eq!(parsed.host.as_deref(), Some("11223344"));

        let parsed_q = parse_session_link("corral://session?key=codex:nk5wt3ph").unwrap();
        assert_eq!(parsed_q.session_ref, "codex:nk5wt3ph");

        assert!(parse_session_link("corral://pair?v=2&n=Mac").is_none());
    }

    #[test]
    fn reads_host_id_readonly_without_side_effects() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-deeplink-test-{nanos}"));
        assert!(read_host_id_from(&dir).is_none());
        assert!(!dir.exists(), "must not create missing dir");

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("remote.json"), r#"{"host_id":"9a8b7c6d5e4f"}"#).unwrap();
        assert_eq!(read_host_id_from(&dir).as_deref(), Some("9a8b7c6d5e4f"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn osc8_wraps_only_when_enabled() {
        let raw = osc8_hyperlink("codex:nk5wt3ph", "corral://session/codex:nk5wt3ph", false);
        assert_eq!(raw, "codex:nk5wt3ph");

        let linked = osc8_hyperlink("codex:nk5wt3ph", "corral://session/codex:nk5wt3ph", true);
        assert_eq!(
            linked,
            "\x1b]8;;corral://session/codex:nk5wt3ph\x1b\\codex:nk5wt3ph\x1b]8;;\x1b\\"
        );
    }
}
