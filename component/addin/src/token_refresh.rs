//! SetRefreshToken / RefreshAccessToken (0.8.0).
//!
//! The refresh token lives only in memory (instance state, cleared by Init) and is handed to
//! the UI process, which calls `POST /plugin/{integrationClient}/auth/refreshtoken`. It is
//! never logged, persisted or put into an operation result. `RefreshCredentials` deliberately
//! has no `Debug` implementation.
use serde_json::Value;

pub const SET_REFRESH_TOKEN_ACTION: &str = "setRefreshToken";
pub const REFRESH_ACCESS_TOKEN_ACTION: &str = "refreshAccessToken";
const MAX_INTEGRATION_CLIENT: usize = 64;
const MAX_REFRESH_TOKEN: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
pub struct RefreshCredentials {
    pub integration_client: String,
    pub refresh_token: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RefreshTokenError {
    pub code: &'static str,
    pub message: &'static str,
}

impl RefreshCredentials {
    /// `Ok(None)` clears the stored refresh token (empty `refreshToken`).
    pub fn parse(
        integration_client: &str,
        refresh_token: &str,
    ) -> Result<Option<Self>, RefreshTokenError> {
        if refresh_token.is_empty() {
            return Ok(None);
        }
        let integration_client = integration_client.trim();
        if integration_client.is_empty()
            || integration_client.len() > MAX_INTEGRATION_CLIENT
            || !integration_client.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
            })
        {
            return Err(RefreshTokenError {
                code: "invalid_refresh_token",
                message: "integrationClient must contain 1..64 characters A-Z a-z 0-9 _ . -",
            });
        }
        if refresh_token.chars().count() > MAX_REFRESH_TOKEN
            || refresh_token
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(RefreshTokenError {
                code: "invalid_refresh_token",
                message: "refreshToken must contain 1..4096 characters without whitespace or control characters",
            });
        }
        Ok(Some(Self {
            integration_client: integration_client.to_string(),
            refresh_token: refresh_token.to_string(),
        }))
    }

    /// IPC form (`setConfig.refresh`, `setRefreshToken`, `refreshAccessToken`).
    pub fn payload(&self) -> Value {
        serde_json::json!({
            "integrationClient": self.integration_client,
            "refreshToken": self.refresh_token,
        })
    }
}

/// The IPC payload for an optional credential: `null` clears it in the UI process.
pub fn credentials_payload(credentials: Option<&RefreshCredentials>) -> Value {
    credentials.map_or(Value::Null, RefreshCredentials::payload)
}

/// `auth_error` event of a refresh that could not run or failed (`source: "refresh"`).
pub fn refresh_auth_error_event(code: &str) -> String {
    serde_json::json!({
        "event": "auth_error",
        "payload": {
            "source": "refresh",
            "code": code,
            "action": REFRESH_ACCESS_TOKEN_ACTION,
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(result: Result<Option<RefreshCredentials>, RefreshTokenError>) -> &'static str {
        match result {
            Ok(Some(_)) => "set",
            Ok(None) => "cleared",
            Err(error) => error.code,
        }
    }

    #[test]
    fn empty_refresh_token_clears_and_any_integration_client_is_ignored() {
        assert_eq!(code(RefreshCredentials::parse("", "")), "cleared");
        assert_eq!(code(RefreshCredentials::parse("bad client", "")), "cleared");
    }

    #[test]
    fn credentials_are_validated_and_never_echoed() {
        let credentials = RefreshCredentials::parse(" onec.erp-1_x ", "r3fr.esh-TOKEN_=")
            .unwrap()
            .unwrap();
        assert_eq!(credentials.integration_client, "onec.erp-1_x");
        assert_eq!(
            credentials.payload(),
            serde_json::json!({"integrationClient":"onec.erp-1_x","refreshToken":"r3fr.esh-TOKEN_="})
        );
        assert_eq!(
            code(RefreshCredentials::parse(
                &"c".repeat(64),
                &"t".repeat(4096)
            )),
            "set"
        );
        for (client, token) in [
            ("", "secret-token"),
            ("a b", "secret-token"),
            ("a/b", "secret-token"),
            ("клієнт", "secret-token"),
            (&"c".repeat(65) as &str, "secret-token"),
            ("client", " secret-token"),
            ("client", "secret token"),
            ("client", "secret-token\n"),
            ("client", "secret\u{0}"),
            ("client", &"t".repeat(4097) as &str),
        ] {
            let error = RefreshCredentials::parse(client, token).err().unwrap();
            assert_eq!(error.code, "invalid_refresh_token", "{client:?}");
            assert!(!error.message.contains("secret"));
        }
        assert_eq!(credentials_payload(None), Value::Null);
    }

    #[test]
    fn refresh_auth_error_has_the_failure_code_and_no_secret() {
        let event: Value =
            serde_json::from_str(&refresh_auth_error_event("refresh_token_not_set")).unwrap();
        assert_eq!(
            event,
            serde_json::json!({"event":"auth_error","payload":{"source":"refresh","code":"refresh_token_not_set","action":"refreshAccessToken"}})
        );
    }
}
