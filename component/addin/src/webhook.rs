//! Validation and the IPC payload of the GetWebhook / SetWebhook / DeleteWebhook methods.
//!
//! The webhook URL and bearer token are secrets: error messages never echo them, and
//! `WebhookRequest` deliberately has no `Debug` implementation so it cannot end up in a log.
use crate::web_plugin_settings::is_forbidden_control;
use serde_json::Value;

pub const MAX_WEBHOOK_URL: usize = 2048;
pub const MAX_WEBHOOK_TOKEN: usize = 4096;
const MAX_ACCOUNT_ID: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WebhookMethod {
    Get,
    Post,
    Delete,
}

impl WebhookMethod {
    pub fn http_name(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }

    /// Operation action name shown in GetOperationStatus.
    pub fn operation_action(self) -> &'static str {
        match self {
            Self::Get => "getWebhook",
            Self::Post => "setWebhook",
            Self::Delete => "deleteWebhook",
        }
    }
}

/// A validated webhook request. `account_id` is empty for the company scope.
#[derive(Clone)]
pub struct WebhookRequest {
    pub method: WebhookMethod,
    pub account_id: String,
    pub url: Option<String>,
    pub bearer_token: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WebhookError {
    pub code: &'static str,
    pub message: &'static str,
}

impl WebhookRequest {
    pub fn get(account_id: &str) -> Result<Self, WebhookError> {
        Ok(Self {
            method: WebhookMethod::Get,
            account_id: validate_account_id(account_id)?,
            url: None,
            bearer_token: None,
        })
    }

    pub fn set(account_id: &str, url: &str, bearer_token: &str) -> Result<Self, WebhookError> {
        Ok(Self {
            method: WebhookMethod::Post,
            account_id: validate_account_id(account_id)?,
            url: Some(validate_url(url)?),
            bearer_token: validate_token(bearer_token)?,
        })
    }

    pub fn delete(account_id: &str) -> Result<Self, WebhookError> {
        Ok(Self {
            method: WebhookMethod::Delete,
            account_id: validate_account_id(account_id)?,
            url: None,
            bearer_token: None,
        })
    }

    /// The `payload` of `{"action":"webhook",...}` sent to the UI process.
    pub fn payload(&self) -> Value {
        let mut payload = serde_json::Map::new();
        payload.insert(
            "method".to_string(),
            Value::String(self.method.http_name().to_string()),
        );
        payload.insert(
            "accountId".to_string(),
            Value::String(self.account_id.clone()),
        );
        if let Some(url) = &self.url {
            payload.insert("url".to_string(), Value::String(url.clone()));
        }
        if let Some(token) = &self.bearer_token {
            payload.insert("bearerToken".to_string(), Value::String(token.clone()));
        }
        Value::Object(payload)
    }
}

/// "" (after trim) selects the company scope; otherwise the same rule as the identity accountId.
fn validate_account_id(account_id: &str) -> Result<String, WebhookError> {
    let account_id = account_id.trim();
    if account_id.len() > MAX_ACCOUNT_ID
        || !account_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(WebhookError {
            code: "invalid_account_id",
            message:
                "accountId must be empty (company webhook) or contain 1..100 safe ASCII characters",
        });
    }
    Ok(account_id.to_string())
}

fn validate_url(url: &str) -> Result<String, WebhookError> {
    const ERROR: WebhookError = WebhookError {
        code: "invalid_webhook_url",
        message: "url must be an absolute https:// URL up to 2048 characters without spaces, quotes or control characters",
    };
    let url = url.trim();
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(ERROR);
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default();
    if url.chars().count() > MAX_WEBHOOK_URL
        || host.is_empty()
        || url.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '"' | '\'' | '<' | '>' | '\\' | '`')
        })
    {
        return Err(ERROR);
    }
    Ok(url.to_string())
}

/// "" means no bearer token; the token itself is passed unchanged (not trimmed).
fn validate_token(token: &str) -> Result<Option<String>, WebhookError> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.chars().count() > MAX_WEBHOOK_TOKEN || token.chars().any(is_forbidden_control) {
        return Err(WebhookError {
            code: "invalid_webhook_token",
            message: "bearerToken must not exceed 4096 characters or contain control characters",
        });
    }
    Ok(Some(token.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code<T>(result: Result<T, WebhookError>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(error) => error.code,
        }
    }

    #[test]
    fn payloads_match_the_ipc_contract_for_each_method() {
        let get = WebhookRequest::get("").unwrap();
        assert_eq!(
            get.payload(),
            serde_json::json!({"method":"GET","accountId":""})
        );
        assert_eq!(get.method.operation_action(), "getWebhook");

        let set = WebhookRequest::set(
            " account-1 ",
            " https://hooks.example.com/1c?x=1 ",
            "bearer-secret",
        )
        .unwrap();
        assert_eq!(
            set.payload(),
            serde_json::json!({
                "method":"POST",
                "accountId":"account-1",
                "url":"https://hooks.example.com/1c?x=1",
                "bearerToken":"bearer-secret",
            })
        );
        assert_eq!(set.method.operation_action(), "setWebhook");

        let without_token = WebhookRequest::set("", "https://hooks.example.com/1c", "").unwrap();
        assert_eq!(
            without_token.payload(),
            serde_json::json!({"method":"POST","accountId":"","url":"https://hooks.example.com/1c"})
        );
        assert!(without_token.payload().get("bearerToken").is_none());

        let delete = WebhookRequest::delete("acc_2").unwrap();
        assert_eq!(
            delete.payload(),
            serde_json::json!({"method":"DELETE","accountId":"acc_2"})
        );
        assert_eq!(delete.method.operation_action(), "deleteWebhook");
    }

    #[test]
    fn account_id_is_trimmed_and_validated_like_identity_account() {
        assert_eq!(WebhookRequest::get("   ").unwrap().account_id, "");
        assert_eq!(code(WebhookRequest::get(&"a".repeat(100))), "ok");
        for account in ["a/b", "a b", "акаунт", "a.b", "a\u{0}"] {
            assert_eq!(
                code(WebhookRequest::get(account)),
                "invalid_account_id",
                "{account:?}"
            );
            assert_eq!(code(WebhookRequest::delete(account)), "invalid_account_id");
            assert_eq!(
                code(WebhookRequest::set(account, "https://example.com", "")),
                "invalid_account_id"
            );
        }
        assert_eq!(
            code(WebhookRequest::get(&"a".repeat(101))),
            "invalid_account_id"
        );
    }

    #[test]
    fn url_must_be_absolute_https_without_unsafe_characters() {
        for url in [
            "https://example.com",
            "https://example.com:8443/hook",
            "https://user@example.com/hook#x",
            "https://пример.укр/hook",
        ] {
            assert_eq!(code(WebhookRequest::set("", url, "")), "ok", "{url}");
        }
        let long_ok = format!("https://example.com/{}", "a".repeat(2048 - 20));
        assert_eq!(long_ok.len(), 2048);
        assert_eq!(code(WebhookRequest::set("", &long_ok, "")), "ok");
        let too_long = format!("{long_ok}a");
        for url in [
            "",
            "http://example.com/hook",
            "HTTPS://example.com/hook",
            "//example.com/hook",
            "example.com/hook",
            "javascript:alert(1)",
            "https://",
            "https:///path",
            "https://:443/path",
            "https://user@/path",
            "https://example.com/a b",
            "https://example.com/a\"b",
            "https://example.com/a'b",
            "https://example.com/a<b",
            "https://example.com/a\\b",
            "https://example.com/a`b",
            "https://example.com/a\u{7}b",
            "https://example.com/a\u{85}b",
            too_long.as_str(),
        ] {
            assert_eq!(
                code(WebhookRequest::set("", url, "")),
                "invalid_webhook_url",
                "{url:?}"
            );
        }
    }

    #[test]
    fn bearer_token_is_optional_bounded_and_free_of_control_characters() {
        let set = |token: &str| WebhookRequest::set("", "https://example.com", token);
        assert!(set("").unwrap().bearer_token.is_none());
        assert_eq!(
            set(" spaced ").unwrap().bearer_token.as_deref(),
            Some(" spaced ")
        );
        assert_eq!(code(set(&"t".repeat(4096))), "ok");
        assert_eq!(code(set(&"t".repeat(4097))), "invalid_webhook_token");
        for token in ["a\nb", "a\rb", "a\tb", "a\u{0}b", "a\u{7f}b"] {
            assert_eq!(code(set(token)), "invalid_webhook_token", "{token:?}");
        }
    }

    #[test]
    fn errors_never_contain_the_secret_values() {
        let secret_url = "http://secret-host.example/secret-path";
        let error = WebhookRequest::set("", secret_url, "").err().unwrap();
        assert!(!error.message.contains("secret"));
        let error = WebhookRequest::set("", "https://example.com", "secret\n")
            .err()
            .unwrap();
        assert!(!error.message.contains("secret"));
    }
}
