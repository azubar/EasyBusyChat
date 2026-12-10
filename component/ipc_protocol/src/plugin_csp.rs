//! Web plugin source settings shared by the DLL (validation of SetWebPluginSettings) and the UI
//! process (the CSP header of the page): `pluginUrl` and `cspSources`.
//!
//! The UI's built-in CSP (tauri.conf.json) is extended at every page load with the origin of
//! `pluginUrl` and the `cspSources` entries. Only host sources are accepted: `https://host`,
//! `https://*.host`, `wss://host`, `wss://*.host` — never `*`, a bare scheme, a keyword such as
//! `'unsafe-inline'`, a path or a port.

use serde_json::Value;

pub const MAX_CSP_SOURCES: usize = 50;
pub const MAX_PLUGIN_URL: usize = 2048;
const MAX_HOST: usize = 253;

/// Directives an https source is added to (img-src already allows https:).
pub const HTTPS_DIRECTIVES: [&str; 6] = [
    "connect-src",
    "script-src",
    "style-src",
    "font-src",
    "media-src",
    "frame-src",
];

/// A DNS host name of at least two labels (no IP literal, no trailing dot), lower case.
fn host_name(host: &str) -> Option<String> {
    let host = host.to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let valid = host.len() <= MAX_HOST
        && labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        // The top-level label is never all digits (rules out IPv4 literals).
        && !labels.last().unwrap().chars().all(|c| c.is_ascii_digit());
    valid.then_some(host)
}

/// The `https://host` origin of a valid plugin URL: an absolute https URL without user info,
/// port, spaces, quotes or control characters.
pub fn plugin_url_origin(url: &str) -> Option<String> {
    if url.len() > MAX_PLUGIN_URL
        || url.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | '`')
        })
    {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    host_name(host).map(|host| format!("https://{host}"))
}

/// The normalized (lower-case) CSP source, or `None` when it is not an allowed host source.
pub fn csp_source(source: &str) -> Option<String> {
    let (scheme, host) = source.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "wss" {
        return None;
    }
    let (wildcard, host) = match host.strip_prefix("*.") {
        Some(base) => ("*.", base),
        None => ("", host),
    };
    let host = host_name(host)?;
    Some(format!("{scheme}://{wildcard}{host}"))
}

/// Sources added to the page CSP for these settings (`webPluginSettings` of the config).
/// Invalid entries are skipped: the DLL already rejected them, this is defense in depth.
pub fn extra_sources(settings: Option<&Value>) -> Vec<String> {
    let mut sources = Vec::new();
    let Some(settings) = settings else {
        return sources;
    };
    if let Some(origin) = settings
        .get("pluginUrl")
        .and_then(Value::as_str)
        .and_then(plugin_url_origin)
    {
        sources.push(origin);
    }
    if let Some(list) = settings.get("cspSources").and_then(Value::as_array) {
        for source in list.iter().take(MAX_CSP_SOURCES) {
            if let Some(source) = source.as_str().and_then(csp_source) {
                if !sources.contains(&source) {
                    sources.push(source);
                }
            }
        }
    }
    sources
}

/// Identifies what the page loads with: the extra CSP sources and the plugin URL. A page
/// loaded with another signature must reload to apply the current settings.
pub fn page_signature(settings: Option<&Value>) -> String {
    let plugin_url = settings
        .and_then(|settings| settings.get("pluginUrl"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("{}\n{}", extra_sources(settings).join(" "), plugin_url)
}

/// `policy` with `sources` appended: https sources to HTTPS_DIRECTIVES, wss sources to
/// connect-src. Missing directives are not created (they fall back to default-src).
pub fn extend_policy(policy: &str, sources: &[String]) -> String {
    if sources.is_empty() {
        return policy.to_string();
    }
    let directives: Vec<String> = policy
        .split(';')
        .map(str::trim)
        .filter(|directive| !directive.is_empty())
        .map(|directive| {
            let mut parts: Vec<&str> = directive.split_whitespace().collect();
            let name = parts[0].to_ascii_lowercase();
            for source in sources {
                let wanted = if source.starts_with("wss://") {
                    name == "connect-src"
                } else {
                    HTTPS_DIRECTIVES.contains(&name.as_str())
                };
                if wanted && !parts.iter().any(|part| part.eq_ignore_ascii_case(source)) {
                    parts.push(source);
                }
            }
            parts.join(" ")
        })
        .collect();
    directives.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plugin_url_origin_accepts_https_hosts_only() {
        assert_eq!(
            plugin_url_origin("https://Chats.Easy-Busy.Cloud/plugin/loader.js?v=1").as_deref(),
            Some("https://chats.easy-busy.cloud")
        );
        assert_eq!(
            plugin_url_origin("https://cdn.example.org/x.js").as_deref(),
            Some("https://cdn.example.org")
        );
        for bad in [
            "http://chats.easy-busy.cloud/loader.js",
            "https://chats.easy-busy.cloud:8443/loader.js",
            "https://user@chats.easy-busy.cloud/loader.js",
            "https://chats.easy-busy.cloud./loader.js",
            "https://localhost/loader.js",
            "https://127.0.0.1/loader.js",
            "https://[::1]/loader.js",
            "https:///loader.js",
            "//chats.easy-busy.cloud/loader.js",
            "javascript:alert(1)",
            "https://a.easy-busy.cloud/x y.js",
            "https://a.easy-busy.cloud/x'.js",
            "https://-a.easy-busy.cloud/x.js",
            "https://a_b.easy-busy.cloud/x.js",
        ] {
            assert_eq!(plugin_url_origin(bad), None, "{bad}");
        }
    }

    #[test]
    fn csp_source_accepts_host_sources_only() {
        for (source, expected) in [
            ("https://*.easy-busy.cloud", "https://*.easy-busy.cloud"),
            ("https://Easy-Busy.Com", "https://easy-busy.com"),
            ("wss://*.example.org", "wss://*.example.org"),
            ("WSS://push.example.org", "wss://push.example.org"),
        ] {
            assert_eq!(csp_source(source).as_deref(), Some(expected), "{source}");
        }
        for bad in [
            "*",
            "https:",
            "https://*",
            "https://*.com",
            "https://*.*.example.org",
            "https://example.org/path",
            "https://example.org:443",
            "http://example.org",
            "ws://example.org",
            "data:",
            "blob:",
            "'unsafe-inline'",
            "'self'",
            "https://example.org; script-src *",
            "https://example.org 'unsafe-eval'",
            "https://localhost",
            "https://10.0.0.1",
            "",
        ] {
            assert_eq!(csp_source(bad), None, "{bad}");
        }
    }

    #[test]
    fn extra_sources_take_plugin_origin_and_valid_list_entries() {
        let settings = json!({
            "pluginUrl": "https://plugin.example.org/loader.js",
            "cspSources": ["https://*.example.net", "*", "wss://rt.example.net", "https://plugin.example.org"]
        });
        assert_eq!(
            extra_sources(Some(&settings)),
            [
                "https://plugin.example.org",
                "https://*.example.net",
                "wss://rt.example.net"
            ]
        );
        assert!(extra_sources(None).is_empty());
        assert!(extra_sources(Some(&json!({"lang": "uk-UA"}))).is_empty());
    }

    #[test]
    fn extend_policy_adds_https_to_resource_directives_and_wss_to_connect_only() {
        let policy = "default-src 'self' data:; connect-src 'self' ipc: https://ipc.localhost; script-src 'self' 'sha256-abc'; style-src 'self' 'unsafe-inline'; img-src 'self' https:; object-src 'none'";
        let sources = vec![
            "https://plugin.example.org".to_string(),
            "wss://rt.example.net".to_string(),
        ];
        let extended = extend_policy(policy, &sources);
        assert_eq!(
            extended,
            "default-src 'self' data:; connect-src 'self' ipc: https://ipc.localhost https://plugin.example.org wss://rt.example.net; script-src 'self' 'sha256-abc' https://plugin.example.org; style-src 'self' 'unsafe-inline' https://plugin.example.org; img-src 'self' https:; object-src 'none'"
        );
        // Idempotent, and an empty list keeps the policy as it is.
        assert_eq!(extend_policy(&extended, &sources), extended);
        assert_eq!(extend_policy(policy, &[]), policy);
    }

    #[test]
    fn page_signature_changes_with_plugin_url_or_sources() {
        let a = json!({"pluginUrl": "https://plugin.example.org/a.js"});
        let b = json!({"pluginUrl": "https://plugin.example.org/b.js"});
        let c = json!({"pluginUrl": "https://plugin.example.org/a.js", "cspSources": ["https://x.example.net"]});
        assert_ne!(page_signature(Some(&a)), page_signature(Some(&b)));
        assert_ne!(page_signature(Some(&a)), page_signature(Some(&c)));
        assert_eq!(
            page_signature(None),
            page_signature(Some(&json!({"lang": "en-US"})))
        );
    }
}
