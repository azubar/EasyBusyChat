//! Web plugin settings shared by SetWebPluginSettings and the notification methods.
//!
//! A patch is validated as a whole before it is merged, so a rejected call never leaves
//! the stored settings half-updated. The keys mirror the props of `renderChatsApp`.
use easy_busy_chat_ipc_protocol::plugin_csp;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const MAX_SETTINGS_JSON: usize = 64 * 1024;
const MAX_URL: usize = 2048;
const MAX_FONT_FAMILY: usize = 200;
const MAX_COLOR_VALUE: usize = 64;
const MAX_CHAT_ACTIONS_LABEL: usize = 100;
const MAX_NO_PROVIDERS_MESSAGE: usize = 500;
pub const MIN_DYNAMIC_CHAT_ACTIONS_TIMEOUT_MS: u64 = 500;
pub const MAX_DYNAMIC_CHAT_ACTIONS_TIMEOUT_MS: u64 = 10_000;
/// `unreadChangedDebounceMs`: 0 disables the page-side debounce override, otherwise 500..60000.
pub const MIN_UNREAD_CHANGED_DEBOUNCE_MS: u64 = 500;
pub const MAX_UNREAD_CHANGED_DEBOUNCE_MS: u64 = 60_000;

pub const VIEWS: [&str; 2] = ["workspace", "conversation"];
pub const CHAT_ACTIONS_LAYOUTS: [&str; 2] = ["dropdown", "inline"];
pub const PRODUCT_TYPES: [&str; 2] = ["Chat", "Crm"];
pub const AUTH_MODES: [&str; 2] = ["memory", "legacy-storage"];

/// Locales accepted by the public contract. The plugin translates only some of them;
/// see docs/API.md for what happens with the rest.
pub const SUPPORTED_LANGUAGES: [&str; 6] = ["uk-UA", "pl-PL", "en-US", "ru-RU", "kk-KZ", "es-ES"];
pub const DEFAULT_LANGUAGE: &str = "uk-UA";

/// The language actually passed to the plugin. It has no kk-KZ translation, so kk-KZ is
/// rendered with ru-RU; every other supported language is passed unchanged.
pub fn effective_plugin_lang(lang: &str) -> &str {
    if lang == "kk-KZ" {
        "ru-RU"
    } else {
        lang
    }
}

/// U+0000..U+001F and U+007F, the control characters rejected by the public contract.
pub(crate) fn is_forbidden_control(character: char) -> bool {
    character <= '\u{1F}' || character == '\u{7F}'
}

/// Theme color keys of the chat plugin (`COLOR_KEY_TO_CSS_VAR` in the plugin bundle).
pub const COLOR_KEYS: [&str; 37] = [
    "navigationBackground",
    "navigationForeground",
    "headerBackground",
    "headerForeground",
    "bodyBackground",
    "bodyForeground",
    "chatBodyBackground",
    "chatBodyForeground",
    "chatHeaderBackground",
    "chatHeaderForeground",
    "chatListBackground",
    "chatListForeground",
    "chatListItemBackground",
    "chatListItemForeground",
    "searchBackground",
    "searchForeground",
    "messageInputBackground",
    "messageInputForeground",
    "background",
    "foreground",
    "card",
    "cardForeground",
    "popover",
    "popoverForeground",
    "primary",
    "primaryForeground",
    "secondary",
    "secondaryForeground",
    "muted",
    "mutedForeground",
    "accent",
    "accentForeground",
    "destructive",
    "destructiveForeground",
    "border",
    "input",
    "ring",
];

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebPluginTheme {
    pub colors: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebPluginSettings {
    pub lang: String,
    pub muted: bool,
    pub theme: WebPluginTheme,
    // Optional plugin props: absent ones are not sent, so the plugin keeps its own defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_actions_layout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_actions_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_providers_message_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_title_on_new_message: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_chat_actions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_chat_actions_timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    /// Page-only setting (not a plugin prop): debounce of `unread_changed` events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread_changed_debounce_ms: Option<u64>,
    /// Page-only setting (not a plugin prop): the plugin's own notification sound switch
    /// (`localStorage['notifications:soundEnabled']`). Absent = the plugin's choice is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notification_sound: Option<bool>,
    /// Page-only setting: the plugin loader script; absent = the URL built into the page.
    /// Its origin is added to the page CSP.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_url: Option<String>,
    /// Extra CSP host sources of the page (`https://*.example.org`, `wss://host`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csp_sources: Option<Vec<String>>,
}

impl Default for WebPluginSettings {
    fn default() -> Self {
        Self {
            lang: DEFAULT_LANGUAGE.to_string(),
            muted: false,
            theme: WebPluginTheme::default(),
            view: None,
            chat_actions_layout: None,
            chat_actions_label: None,
            no_providers_message_text: None,
            product_type: None,
            change_title_on_new_message: None,
            dynamic_chat_actions: None,
            dynamic_chat_actions_timeout_ms: None,
            auth_mode: None,
            unread_changed_debounce_ms: None,
            notification_sound: None,
            plugin_url: None,
            csp_sources: None,
        }
    }
}

/// A validated partial update; `None` keeps the stored value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WebPluginSettingsPatch {
    pub lang: Option<String>,
    pub muted: Option<bool>,
    pub colors: BTreeMap<String, String>,
    pub logo_url: Option<String>,
    pub website_url: Option<String>,
    pub font_family: Option<String>,
    pub view: Option<String>,
    pub chat_actions_layout: Option<String>,
    pub chat_actions_label: Option<String>,
    pub no_providers_message_text: Option<String>,
    pub product_type: Option<String>,
    pub change_title_on_new_message: Option<bool>,
    pub dynamic_chat_actions: Option<bool>,
    pub dynamic_chat_actions_timeout_ms: Option<u64>,
    pub auth_mode: Option<String>,
    pub unread_changed_debounce_ms: Option<u64>,
    pub notification_sound: Option<bool>,
    /// `Some(None)` (an empty string) returns to the built-in loader URL.
    pub plugin_url: Option<Option<String>>,
    /// Replaces the whole list; `Some(None)` (an empty array) removes it.
    pub csp_sources: Option<Option<Vec<String>>>,
}

impl WebPluginSettingsPatch {
    pub fn muted(muted: bool) -> Self {
        Self {
            muted: Some(muted),
            ..Self::default()
        }
    }
}

impl WebPluginSettings {
    /// Returns the merged settings without changing `self`; theme colors merge by key.
    pub fn merged(&self, patch: &WebPluginSettingsPatch) -> Self {
        let mut next = self.clone();
        if let Some(lang) = &patch.lang {
            next.lang = lang.clone();
        }
        if let Some(muted) = patch.muted {
            next.muted = muted;
        }
        for (key, value) in &patch.colors {
            next.theme.colors.insert(key.clone(), value.clone());
        }
        if let Some(url) = &patch.logo_url {
            next.theme.logo_url = Some(url.clone());
        }
        if let Some(url) = &patch.website_url {
            next.theme.website_url = Some(url.clone());
        }
        if let Some(font) = &patch.font_family {
            next.theme.font_family = Some(font.clone());
        }
        fn keep_or_set<T: Clone>(target: &mut Option<T>, value: &Option<T>) {
            if let Some(value) = value {
                *target = Some(value.clone());
            }
        }
        keep_or_set(&mut next.view, &patch.view);
        keep_or_set(&mut next.chat_actions_layout, &patch.chat_actions_layout);
        keep_or_set(&mut next.chat_actions_label, &patch.chat_actions_label);
        keep_or_set(
            &mut next.no_providers_message_text,
            &patch.no_providers_message_text,
        );
        keep_or_set(&mut next.product_type, &patch.product_type);
        keep_or_set(
            &mut next.change_title_on_new_message,
            &patch.change_title_on_new_message,
        );
        keep_or_set(&mut next.dynamic_chat_actions, &patch.dynamic_chat_actions);
        keep_or_set(
            &mut next.dynamic_chat_actions_timeout_ms,
            &patch.dynamic_chat_actions_timeout_ms,
        );
        keep_or_set(&mut next.auth_mode, &patch.auth_mode);
        keep_or_set(
            &mut next.unread_changed_debounce_ms,
            &patch.unread_changed_debounce_ms,
        );
        keep_or_set(&mut next.notification_sound, &patch.notification_sound);
        if let Some(url) = &patch.plugin_url {
            next.plugin_url = url.clone();
        }
        if let Some(sources) = &patch.csp_sources {
            next.csp_sources = sources.clone();
        }
        next
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

pub fn parse_patch(json: &str) -> Result<WebPluginSettingsPatch, String> {
    if json.len() > MAX_SETTINGS_JSON {
        return Err("Settings JSON exceeds 64 KiB".to_string());
    }
    let value: Value =
        serde_json::from_str(json).map_err(|error| format!("Invalid settings JSON: {error}"))?;
    let root = object(&value, "settings")?;
    let mut patch = WebPluginSettingsPatch::default();

    for (key, value) in root {
        match key.as_str() {
            "lang" => {
                let lang = string(value, "lang")?;
                if !SUPPORTED_LANGUAGES.contains(&lang) {
                    return Err(format!(
                        "lang must be one of {}",
                        SUPPORTED_LANGUAGES.join(", ")
                    ));
                }
                patch.lang = Some(lang.to_string());
            }
            "muted" => {
                patch.muted = Some(
                    value
                        .as_bool()
                        .ok_or_else(|| "muted must be a boolean".to_string())?,
                );
            }
            "theme" => parse_theme(value, &mut patch)?,
            "view" => patch.view = Some(one_of(value, "view", &VIEWS)?),
            "chatActionsLayout" => {
                patch.chat_actions_layout =
                    Some(one_of(value, "chatActionsLayout", &CHAT_ACTIONS_LAYOUTS)?)
            }
            "chatActionsLabel" => {
                patch.chat_actions_label = Some(plain_text(
                    value,
                    "chatActionsLabel",
                    MAX_CHAT_ACTIONS_LABEL,
                )?)
            }
            "noProvidersMessageText" => {
                patch.no_providers_message_text = Some(plain_text(
                    value,
                    "noProvidersMessageText",
                    MAX_NO_PROVIDERS_MESSAGE,
                )?)
            }
            "productType" => {
                patch.product_type = Some(one_of(value, "productType", &PRODUCT_TYPES)?)
            }
            "changeTitleOnNewMessage" => {
                patch.change_title_on_new_message = Some(boolean(value, "changeTitleOnNewMessage")?)
            }
            "dynamicChatActions" => {
                patch.dynamic_chat_actions = Some(boolean(value, "dynamicChatActions")?)
            }
            "dynamicChatActionsTimeoutMs" => {
                patch.dynamic_chat_actions_timeout_ms = Some(timeout_ms(value)?)
            }
            "authMode" => patch.auth_mode = Some(one_of(value, "authMode", &AUTH_MODES)?),
            "unreadChangedDebounceMs" => {
                patch.unread_changed_debounce_ms = Some(debounce_ms(value)?)
            }
            "notificationSound" => {
                patch.notification_sound = Some(boolean(value, "notificationSound")?)
            }
            "pluginUrl" => patch.plugin_url = Some(plugin_url(value)?),
            "cspSources" => patch.csp_sources = Some(csp_sources(value)?),
            other => return Err(format!("Unknown settings field: {other}")),
        }
    }
    Ok(patch)
}

fn parse_theme(value: &Value, patch: &mut WebPluginSettingsPatch) -> Result<(), String> {
    for (key, value) in object(value, "theme")? {
        match key.as_str() {
            "colors" => {
                for (color, value) in object(value, "theme.colors")? {
                    if !COLOR_KEYS.contains(&color.as_str()) {
                        return Err(format!("Unknown theme color: {color}"));
                    }
                    let path = format!("theme.colors.{color}");
                    let text = string(value, &path)?.trim();
                    if !is_color(text) {
                        return Err(format!(
                            "{path} must be #RGB, #RGBA, #RRGGBB, #RRGGBBAA or an HSL triplet \"H S% L%\""
                        ));
                    }
                    patch.colors.insert(color.clone(), text.to_string());
                }
            }
            "logoUrl" => patch.logo_url = Some(https_url(value, "theme.logoUrl")?),
            "websiteUrl" => patch.website_url = Some(https_url(value, "theme.websiteUrl")?),
            "fontFamily" => patch.font_family = Some(font_family(value)?),
            other => return Err(format!("Unknown theme field: {other}")),
        }
    }
    Ok(())
}

fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, String> {
    match value {
        Value::Object(map) => Ok(map),
        Value::Null => Err(format!("{path} must not be null")),
        _ => Err(format!("{path} must be a JSON object")),
    }
}

fn string<'a>(value: &'a Value, path: &str) -> Result<&'a str, String> {
    match value {
        Value::String(text) => Ok(text),
        Value::Null => Err(format!("{path} must not be null")),
        _ => Err(format!("{path} must be a string")),
    }
}

fn boolean(value: &Value, path: &str) -> Result<bool, String> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Null => Err(format!("{path} must not be null")),
        _ => Err(format!("{path} must be a boolean")),
    }
}

fn one_of(value: &Value, path: &str, allowed: &[&str]) -> Result<String, String> {
    let text = string(value, path)?;
    if !allowed.contains(&text) {
        return Err(format!("{path} must be one of {}", allowed.join(", ")));
    }
    Ok(text.to_string())
}

/// A non-empty string of at most `max` characters without control characters; kept as is.
fn plain_text(value: &Value, path: &str, max: usize) -> Result<String, String> {
    let text = string(value, path)?;
    let length = text.chars().count();
    if length == 0 || length > max || text.chars().any(is_forbidden_control) {
        return Err(format!(
            "{path} must contain 1..{max} characters without control characters"
        ));
    }
    Ok(text.to_string())
}

/// An integer in milliseconds; 3000.0 or "3000" are rejected like any other wrong type.
fn timeout_ms(value: &Value) -> Result<u64, String> {
    value
        .as_u64()
        .filter(|timeout| {
            (MIN_DYNAMIC_CHAT_ACTIONS_TIMEOUT_MS..=MAX_DYNAMIC_CHAT_ACTIONS_TIMEOUT_MS)
                .contains(timeout)
        })
        .ok_or_else(|| {
            format!(
                "dynamicChatActionsTimeoutMs must be an integer {MIN_DYNAMIC_CHAT_ACTIONS_TIMEOUT_MS}..{MAX_DYNAMIC_CHAT_ACTIONS_TIMEOUT_MS}"
            )
        })
}

/// 0 (disabled) or an integer 500..60000 ms; 1000.0 or "1000" are rejected.
fn debounce_ms(value: &Value) -> Result<u64, String> {
    value
        .as_u64()
        .filter(|debounce| {
            *debounce == 0
                || (MIN_UNREAD_CHANGED_DEBOUNCE_MS..=MAX_UNREAD_CHANGED_DEBOUNCE_MS)
                    .contains(debounce)
        })
        .ok_or_else(|| {
            format!(
                "unreadChangedDebounceMs must be 0 or an integer {MIN_UNREAD_CHANGED_DEBOUNCE_MS}..{MAX_UNREAD_CHANGED_DEBOUNCE_MS}"
            )
        })
}

fn https_url(value: &Value, path: &str) -> Result<String, String> {
    let url = string(value, path)?.trim();
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("{path} must be an absolute https:// URL"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if url.len() > MAX_URL
        || host.is_empty()
        || url.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | '`')
        })
    {
        return Err(format!(
            "{path} must be an absolute https:// URL up to {MAX_URL} characters without spaces or quotes"
        ));
    }
    Ok(url.to_string())
}

/// `None` for an empty string (the built-in URL). Otherwise an absolute https URL with a
/// host name, no user info and no port: its origin is added to the page CSP.
fn plugin_url(value: &Value) -> Result<Option<String>, String> {
    let url = string(value, "pluginUrl")?.trim();
    if url.is_empty() {
        return Ok(None);
    }
    if plugin_csp::plugin_url_origin(url).is_none() {
        return Err(format!(
            "pluginUrl must be an absolute https:// URL up to {} characters with a host name, without user info, port, spaces or quotes",
            plugin_csp::MAX_PLUGIN_URL
        ));
    }
    Ok(Some(url.to_string()))
}

/// Host sources only (`https://host`, `https://*.host`, `wss://host`, `wss://*.host`), stored
/// normalized and without duplicates; an empty array removes the list.
fn csp_sources(value: &Value) -> Result<Option<Vec<String>>, String> {
    let list = value
        .as_array()
        .ok_or_else(|| "cspSources must be an array of strings".to_string())?;
    if list.len() > plugin_csp::MAX_CSP_SOURCES {
        return Err(format!(
            "cspSources must contain at most {} entries",
            plugin_csp::MAX_CSP_SOURCES
        ));
    }
    let mut sources = Vec::new();
    for item in list {
        let text = item
            .as_str()
            .ok_or_else(|| "cspSources must be an array of strings".to_string())?;
        let source = plugin_csp::csp_source(text.trim()).ok_or_else(|| {
            format!(
                "cspSources entry {text:?} must be https://host, https://*.host, wss://host or wss://*.host"
            )
        })?;
        if !sources.contains(&source) {
            sources.push(source);
        }
    }
    Ok((!sources.is_empty()).then_some(sources))
}

fn font_family(value: &Value) -> Result<String, String> {
    let font = string(value, "theme.fontFamily")?.trim();
    // A CSS font-family list only; nothing that could close the declaration.
    if font.is_empty()
        || font.chars().count() > MAX_FONT_FAMILY
        || !font
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | ',' | '-' | '_' | '"' | '\'' | '.'))
    {
        return Err(format!(
            "theme.fontFamily must contain 1..{MAX_FONT_FAMILY} letters, digits, spaces, commas, quotes, dots, hyphens or underscores"
        ));
    }
    Ok(font.to_string())
}

/// Formats the plugin converts (hex) or passes through as a CSS HSL triplet.
fn is_color(text: &str) -> bool {
    if text.len() > MAX_COLOR_VALUE {
        return false;
    }
    if let Some(hex) = text.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    let parts: Vec<&str> = text.split_whitespace().collect();
    let [hue, saturation, lightness] = parts.as_slice() else {
        return false;
    };
    let in_range = |text: &str, max: f64| {
        !text.is_empty()
            && text.chars().all(|c| c.is_ascii_digit() || c == '.')
            && text
                .parse::<f64>()
                .is_ok_and(|value| (0.0..=max).contains(&value))
    };
    let percent = |text: &str| {
        text.strip_suffix('%')
            .is_some_and(|value| in_range(value, 100.0))
    };
    in_range(hue, 360.0) && percent(saturation) && percent(lightness)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_call_changes_only_language() {
        let stored = WebPluginSettings::default().merged(&WebPluginSettingsPatch::muted(true));
        let next = stored.merged(&parse_patch(r#"{"lang":"ru-RU"}"#).unwrap());
        assert_eq!(next.lang, "ru-RU");
        assert!(next.muted, "omitted muted keeps the previous value");
        assert_eq!(next.theme, WebPluginTheme::default());
    }

    #[test]
    fn empty_object_is_a_valid_no_op() {
        let stored = WebPluginSettings::default();
        assert_eq!(stored.merged(&parse_patch("{}").unwrap()), stored);
    }

    #[test]
    fn theme_colors_merge_by_key_and_other_theme_fields_survive() {
        let first = parse_patch(
            r##"{"lang":"kk-KZ","muted":false,"theme":{"colors":{"primary":"#2563EB","background":"#FFFFFF"},
                "logoUrl":"https://example.com/logo.png","websiteUrl":"https://example.com","fontFamily":"Arial"}}"##,
        )
        .unwrap();
        let stored = WebPluginSettings::default().merged(&first);
        let next = stored
            .merged(&parse_patch(r#"{"theme":{"colors":{"primary":"221 83% 53%"}}}"#).unwrap());

        assert_eq!(next.lang, "kk-KZ");
        assert_eq!(next.theme.colors["primary"], "221 83% 53%");
        assert_eq!(next.theme.colors["background"], "#FFFFFF");
        assert_eq!(
            next.theme.logo_url.as_deref(),
            Some("https://example.com/logo.png")
        );
        assert_eq!(next.theme.font_family.as_deref(), Some("Arial"));
        let value = next.to_value();
        assert_eq!(value["theme"]["websiteUrl"], "https://example.com");
        assert_eq!(value["theme"]["colors"]["background"], "#FFFFFF");
    }

    #[test]
    fn every_contract_language_is_accepted() {
        for lang in SUPPORTED_LANGUAGES {
            assert_eq!(
                parse_patch(&format!(r#"{{"lang":"{lang}"}}"#))
                    .unwrap()
                    .lang
                    .as_deref(),
                Some(lang)
            );
        }
    }

    #[test]
    fn rejects_null_unknown_fields_wrong_types_and_bad_values() {
        let rejected = [
            "null",
            "[]",
            "\"ru-RU\"",
            "not json",
            r#"{"lang":null}"#,
            r#"{"lang":"de-DE"}"#,
            r#"{"lang":"ru-ru"}"#,
            r#"{"lang":7}"#,
            r#"{"muted":"true"}"#,
            r#"{"muted":null}"#,
            r#"{"theme":null}"#,
            r#"{"theme":[]}"#,
            r#"{"theme":{"colors":null}}"#,
            r#"{"theme":{"colors":{"primary":null}}}"#,
            r#"{"theme":{"colors":{"primary":255}}}"#,
            r##"{"theme":{"colors":{"unknownColor":"#FFFFFF"}}}"##,
            r#"{"theme":{"colors":{"primary":"red"}}}"#,
            r##"{"theme":{"colors":{"primary":"#12345"}}}"##,
            r#"{"theme":{"colors":{"primary":"400 50% 50%"}}}"#,
            r#"{"theme":{"colors":{"primary":"200 50% 50%; color: red"}}}"#,
            r#"{"theme":{"logoUrl":"http://example.com/logo.png"}}"#,
            r#"{"theme":{"logoUrl":"javascript:alert(1)"}}"#,
            r#"{"theme":{"websiteUrl":"https://"}}"#,
            r#"{"theme":{"websiteUrl":"https://example.com/a b"}}"#,
            r#"{"theme":{"fontFamily":""}}"#,
            r#"{"theme":{"fontFamily":"Arial; } body { display:none"}}"#,
            r#"{"theme":{"title":"x"}}"#,
            r#"{"accessToken":"secret"}"#,
            r#"{"token":"secret"}"#,
            r#"{"companyId":"company"}"#,
            r#"{"pluginUrl":"http://chats.easy-busy.cloud/plugin/loader.js"}"#,
            r#"{"pluginUrl":"https://chats.easy-busy.cloud:8443/loader.js"}"#,
            r#"{"pluginUrl":"https://user@chats.easy-busy.cloud/loader.js"}"#,
            r#"{"pluginUrl":"https://chats.easy-busy.cloud./loader.js"}"#,
            r#"{"pluginUrl":"//chats.easy-busy.cloud/loader.js"}"#,
            r#"{"pluginUrl":"javascript:alert(1)"}"#,
            r#"{"pluginUrl":null}"#,
            r#"{"pluginUrl":1}"#,
            r#"{"pluginUrl":"https://localhost/loader.js"}"#,
            r#"{"cspSources":"https://*.example.org"}"#,
            r#"{"cspSources":["*"]}"#,
            r#"{"cspSources":["https:"]}"#,
            r#"{"cspSources":["'unsafe-inline'"]}"#,
            r#"{"cspSources":["https://*.com"]}"#,
            r#"{"cspSources":["http://example.org"]}"#,
            r#"{"cspSources":["https://example.org/path"]}"#,
            r#"{"cspSources":["https://example.org; script-src *"]}"#,
            r#"{"cspSources":[1]}"#,
            r#"{"cspSources":null}"#,
            r#"{"callbacks":{}}"#,
            r#"{"script":"alert(1)"}"#,
            r#"{"lang":"ru-RU","unknown":1}"#,
        ];
        for json in rejected {
            assert!(parse_patch(json).is_err(), "must reject {json}");
        }
        assert!(parse_patch(&format!(
            r#"{{"lang":"{}"}}"#,
            "x".repeat(MAX_SETTINGS_JSON)
        ))
        .is_err());
    }

    #[test]
    fn invalid_field_after_valid_ones_rejects_the_whole_patch() {
        // Field order in the object must not let earlier fields slip through.
        assert!(parse_patch(
            r#"{"lang":"en-US","muted":true,"theme":{"colors":{"primary":"bad"}}}"#
        )
        .is_err());
    }

    #[test]
    fn new_plugin_fields_are_accepted_with_their_exact_values() {
        let patch = parse_patch(
            r#"{"view":"conversation","chatActionsLayout":"inline","chatActionsLabel":"Дії",
                "noProvidersMessageText":"Немає підключених каналів","productType":"Crm",
                "changeTitleOnNewMessage":true,"dynamicChatActions":true,
                "dynamicChatActionsTimeoutMs":500,"authMode":"legacy-storage"}"#,
        )
        .unwrap();
        assert_eq!(patch.view.as_deref(), Some("conversation"));
        assert_eq!(patch.chat_actions_layout.as_deref(), Some("inline"));
        assert_eq!(patch.chat_actions_label.as_deref(), Some("Дії"));
        assert_eq!(
            patch.no_providers_message_text.as_deref(),
            Some("Немає підключених каналів")
        );
        assert_eq!(patch.product_type.as_deref(), Some("Crm"));
        assert_eq!(patch.change_title_on_new_message, Some(true));
        assert_eq!(patch.dynamic_chat_actions, Some(true));
        assert_eq!(patch.dynamic_chat_actions_timeout_ms, Some(500));
        assert_eq!(patch.auth_mode.as_deref(), Some("legacy-storage"));

        for json in [
            r#"{"view":"workspace"}"#,
            r#"{"chatActionsLayout":"dropdown"}"#,
            r#"{"productType":"Chat"}"#,
            r#"{"authMode":"memory"}"#,
            r#"{"changeTitleOnNewMessage":false}"#,
            r#"{"dynamicChatActions":false}"#,
            r#"{"dynamicChatActionsTimeoutMs":10000}"#,
            r#"{"dynamicChatActionsTimeoutMs":3000}"#,
        ] {
            assert!(parse_patch(json).is_ok(), "must accept {json}");
        }
        let label = format!(r#"{{"chatActionsLabel":"{}"}}"#, "Я".repeat(100));
        assert!(parse_patch(&label).is_ok());
        let text = format!(r#"{{"noProvidersMessageText":"{}"}}"#, "Я".repeat(500));
        assert!(parse_patch(&text).is_ok());
    }

    #[test]
    fn new_plugin_fields_reject_null_wrong_types_and_out_of_range_values() {
        let rejected = [
            r#"{"view":null}"#,
            r#"{"view":"Workspace"}"#,
            r#"{"view":"list"}"#,
            r#"{"view":1}"#,
            r#"{"chatActionsLayout":null}"#,
            r#"{"chatActionsLayout":"menu"}"#,
            r#"{"chatActionsLabel":null}"#,
            r#"{"chatActionsLabel":""}"#,
            r#"{"chatActionsLabel":"a
b"}"#,
            r#"{"chatActionsLabel":"ab"}"#,
            r#"{"chatActionsLabel":5}"#,
            r#"{"noProvidersMessageText":null}"#,
            r#"{"noProvidersMessageText":""}"#,
            r#"{"noProvidersMessageText":"a	b"}"#,
            r#"{"productType":null}"#,
            r#"{"productType":"chat"}"#,
            r#"{"productType":"Helpdesk"}"#,
            r#"{"changeTitleOnNewMessage":null}"#,
            r#"{"changeTitleOnNewMessage":"true"}"#,
            r#"{"changeTitleOnNewMessage":1}"#,
            r#"{"dynamicChatActions":null}"#,
            r#"{"dynamicChatActions":0}"#,
            r#"{"dynamicChatActionsTimeoutMs":null}"#,
            r#"{"dynamicChatActionsTimeoutMs":499}"#,
            r#"{"dynamicChatActionsTimeoutMs":10001}"#,
            r#"{"dynamicChatActionsTimeoutMs":-1}"#,
            r#"{"dynamicChatActionsTimeoutMs":3000.5}"#,
            r#"{"dynamicChatActionsTimeoutMs":3000.0}"#,
            r#"{"dynamicChatActionsTimeoutMs":"3000"}"#,
            r#"{"authMode":null}"#,
            r#"{"authMode":"localStorage"}"#,
            r#"{"authMode":"Memory"}"#,
            r#"{"authMode":true}"#,
            r#"{"view":"workspace","productType":"bad"}"#,
        ];
        for json in rejected {
            assert!(parse_patch(json).is_err(), "must reject {json}");
        }
        let label = format!(r#"{{"chatActionsLabel":"{}"}}"#, "Я".repeat(101));
        assert!(parse_patch(&label).is_err());
        let text = format!(r#"{{"noProvidersMessageText":"{}"}}"#, "Я".repeat(501));
        assert!(parse_patch(&text).is_err());
    }

    #[test]
    fn new_fields_merge_partially_and_absent_fields_are_not_serialized() {
        let defaults = WebPluginSettings::default().to_value();
        let keys: Vec<&String> = defaults.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["lang", "muted", "theme"],
            "no optional prop by default"
        );

        let stored = WebPluginSettings::default().merged(
            &parse_patch(
                r#"{"view":"conversation","dynamicChatActions":true,"authMode":"memory"}"#,
            )
            .unwrap(),
        );
        let next = stored.merged(
            &parse_patch(r#"{"lang":"en-US","dynamicChatActionsTimeoutMs":1500}"#).unwrap(),
        );
        assert_eq!(next.view.as_deref(), Some("conversation"));
        assert_eq!(next.dynamic_chat_actions, Some(true));
        assert_eq!(next.dynamic_chat_actions_timeout_ms, Some(1500));
        assert_eq!(next.auth_mode.as_deref(), Some("memory"));

        let value = next.to_value();
        assert_eq!(value["lang"], "en-US");
        assert_eq!(value["view"], "conversation");
        assert_eq!(value["dynamicChatActions"], true);
        assert_eq!(value["dynamicChatActionsTimeoutMs"], 1500);
        assert_eq!(value["authMode"], "memory");
        for absent in [
            "chatActionsLayout",
            "chatActionsLabel",
            "noProvidersMessageText",
            "productType",
            "changeTitleOnNewMessage",
        ] {
            assert!(value.get(absent).is_none(), "{absent} must be skipped");
        }
        // A later patch replaces a stored value, an empty patch keeps all of them.
        let changed = next.merged(&parse_patch(r#"{"view":"workspace"}"#).unwrap());
        assert_eq!(changed.view.as_deref(), Some("workspace"));
        assert_eq!(changed.merged(&parse_patch("{}").unwrap()), changed);
    }

    #[test]
    fn unread_changed_debounce_is_zero_or_bounded_integer_and_reaches_the_page() {
        for (json, expected) in [
            (r#"{"unreadChangedDebounceMs":0}"#, 0),
            (r#"{"unreadChangedDebounceMs":500}"#, 500),
            (r#"{"unreadChangedDebounceMs":2500}"#, 2500),
            (r#"{"unreadChangedDebounceMs":60000}"#, 60000),
        ] {
            let patch = parse_patch(json).unwrap();
            assert_eq!(patch.unread_changed_debounce_ms, Some(expected), "{json}");
        }
        for json in [
            r#"{"unreadChangedDebounceMs":null}"#,
            r#"{"unreadChangedDebounceMs":1}"#,
            r#"{"unreadChangedDebounceMs":499}"#,
            r#"{"unreadChangedDebounceMs":60001}"#,
            r#"{"unreadChangedDebounceMs":-1}"#,
            r#"{"unreadChangedDebounceMs":1000.5}"#,
            r#"{"unreadChangedDebounceMs":1000.0}"#,
            r#"{"unreadChangedDebounceMs":"1000"}"#,
            r#"{"unreadChangedDebounceMs":true}"#,
        ] {
            assert!(parse_patch(json).is_err(), "must reject {json}");
        }
        // Absent by default (the page keeps its own behaviour), serialized once set,
        // kept by later unrelated patches and replaceable by 0.
        assert!(WebPluginSettings::default()
            .to_value()
            .get("unreadChangedDebounceMs")
            .is_none());
        let stored = WebPluginSettings::default()
            .merged(&parse_patch(r#"{"unreadChangedDebounceMs":1500}"#).unwrap());
        assert_eq!(stored.to_value()["unreadChangedDebounceMs"], 1500);
        let kept = stored.merged(&parse_patch(r#"{"lang":"en-US"}"#).unwrap());
        assert_eq!(kept.unread_changed_debounce_ms, Some(1500));
        let disabled = kept.merged(&parse_patch(r#"{"unreadChangedDebounceMs":0}"#).unwrap());
        assert_eq!(disabled.to_value()["unreadChangedDebounceMs"], 0);
    }

    #[test]
    fn notification_sound_is_a_strict_boolean_separate_from_muted() {
        for (json, expected) in [
            (r#"{"notificationSound":true}"#, true),
            (r#"{"notificationSound":false}"#, false),
        ] {
            let patch = parse_patch(json).unwrap();
            assert_eq!(patch.notification_sound, Some(expected), "{json}");
            assert_eq!(patch.muted, None, "{json} must not touch muted");
        }
        for json in [
            r#"{"notificationSound":null}"#,
            r#"{"notificationSound":"true"}"#,
            r#"{"notificationSound":"false"}"#,
            r#"{"notificationSound":1}"#,
            r#"{"notificationSound":0}"#,
            r#"{"notificationSound":[]}"#,
            r#"{"notificationSound":{}}"#,
            r#"{"NotificationSound":true}"#,
            r#"{"notificationSound":true,"lang":"de-DE"}"#,
        ] {
            assert!(parse_patch(json).is_err(), "must reject {json}");
        }
        let error = parse_patch(r#"{"notificationSound":"yes"}"#).unwrap_err();
        assert!(error.contains("notificationSound"), "{error}");
    }

    #[test]
    fn notification_sound_is_absent_by_default_kept_by_later_patches_and_reaches_the_page() {
        let defaults = WebPluginSettings::default();
        assert_eq!(defaults.notification_sound, None);
        assert!(defaults.to_value().get("notificationSound").is_none());

        let stored = defaults.merged(&parse_patch(r#"{"notificationSound":false}"#).unwrap());
        assert_eq!(stored.to_value()["notificationSound"], false);
        assert!(!stored.muted, "the sound switch is not the mute flag");

        // Unrelated patches (including MuteNotifications) keep it; a new value replaces it.
        let kept = stored
            .merged(&parse_patch(r#"{"lang":"en-US","unreadChangedDebounceMs":0}"#).unwrap())
            .merged(&WebPluginSettingsPatch::muted(true));
        assert_eq!(kept.notification_sound, Some(false));
        assert!(kept.muted);
        let enabled = kept.merged(&parse_patch(r#"{"notificationSound":true}"#).unwrap());
        assert_eq!(enabled.to_value()["notificationSound"], true);
        assert_eq!(enabled.merged(&parse_patch("{}").unwrap()), enabled);
    }

    #[test]
    fn effective_language_maps_only_kazakh_to_russian() {
        assert_eq!(effective_plugin_lang("kk-KZ"), "ru-RU");
        for lang in SUPPORTED_LANGUAGES.iter().filter(|lang| **lang != "kk-KZ") {
            assert_eq!(effective_plugin_lang(lang), *lang);
        }
    }

    #[test]
    fn accepts_plugin_color_formats() {
        for color in [
            "#FFF",
            "#ffff",
            "#2563EB",
            "#2563EBCC",
            "0 0% 100%",
            "221.2 83.2% 53.3%",
        ] {
            assert!(is_color(color), "{color}");
        }
    }

    #[test]
    fn plugin_url_accepts_own_domains_and_resets_with_empty_string() {
        for url in [
            "https://chats.easy-busy.cloud/plugin/loader.js?v=2",
            "https://easy-busy.com/plugin/loader.js",
            "https://beta.plugin.easy-busy.chat/loader.js",
            "https://CHATS.Easy-Busy.Cloud/loader.js",
            "https://plugin.example.org/loader.js",
        ] {
            let patch = parse_patch(&format!(r#"{{"pluginUrl":"{url}"}}"#)).unwrap();
            assert_eq!(patch.plugin_url, Some(Some(url.to_string())), "{url}");
        }
        let defaults = WebPluginSettings::default();
        assert!(defaults.to_value().get("pluginUrl").is_none());
        let custom = defaults.merged(
            &parse_patch(r#"{"pluginUrl":"https://test.easy-busy.com/loader.js"}"#).unwrap(),
        );
        assert_eq!(
            custom.to_value()["pluginUrl"],
            "https://test.easy-busy.com/loader.js"
        );
        // Other updates keep it; an empty string returns to the built-in URL.
        let kept = custom.merged(&parse_patch(r#"{"lang":"en-US"}"#).unwrap());
        assert_eq!(kept.plugin_url, custom.plugin_url);
        let reset = kept.merged(&parse_patch(r#"{"pluginUrl":""}"#).unwrap());
        assert_eq!(reset.plugin_url, None);
        assert!(reset.to_value().get("pluginUrl").is_none());
    }

    #[test]
    fn csp_sources_are_normalized_replaced_as_a_whole_and_cleared_by_empty_array() {
        let patch = parse_patch(
            r#"{"cspSources":["https://*.Easy-Busy.Cloud","wss://rt.example.org","https://*.easy-busy.cloud"]}"#,
        )
        .unwrap();
        assert_eq!(
            patch.csp_sources,
            Some(Some(vec![
                "https://*.easy-busy.cloud".to_string(),
                "wss://rt.example.org".to_string()
            ]))
        );
        let stored = WebPluginSettings::default().merged(&patch);
        assert_eq!(stored.to_value()["cspSources"][1], "wss://rt.example.org");
        let replaced =
            stored.merged(&parse_patch(r#"{"cspSources":["https://a.example.org"]}"#).unwrap());
        assert_eq!(
            replaced.csp_sources,
            Some(vec!["https://a.example.org".to_string()])
        );
        let kept = replaced.merged(&parse_patch(r#"{"muted":true}"#).unwrap());
        assert_eq!(kept.csp_sources, replaced.csp_sources);
        let cleared = kept.merged(&parse_patch(r#"{"cspSources":[]}"#).unwrap());
        assert!(cleared.to_value().get("cspSources").is_none());
        let too_many: Vec<String> = (0..51)
            .map(|i| format!("\"https://h{i}.example.org\""))
            .collect();
        assert!(parse_patch(&format!(r#"{{"cspSources":[{}]}}"#, too_many.join(","))).is_err());
    }
}
