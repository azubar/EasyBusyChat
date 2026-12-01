//! `POST /plugin/{integrationClient}/auth/refreshtoken` (0.8.0 RefreshAccessToken and the
//! automatic refresh after `api_unauthorized`).
//!
//! The response schema is not documented. It is read like PluginAuthResult: the new Easy Busy
//! access token is `token` (fallback `accessToken`); a new refresh token, if any, is
//! `refreshToken` (fallback `providerRefreshToken`). The request is sent without an
//! Authorization header, because the access token is the expired credential being replaced.
use super::{
    ensure_success, percent_encode, redact_secret, require_json_body, sanitize_error,
    validation_failure, ApiFailure, ApiTransport, EasyBusyApiClient, MIN_REDACTED_SECRET_CHARS,
};
use serde_json::{json, Value};

const MAX_ACCESS_TOKEN_BYTES: usize = 1024 * 1024;
const MAX_REFRESH_TOKEN_CHARS: usize = 4096;

/// New credentials from the refresh endpoint. No Debug on purpose.
#[derive(Clone)]
pub(crate) struct RefreshedTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

/// Refresh credentials handed over by the DLL (SetRefreshToken). No Debug on purpose.
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RefreshCredentials {
    pub integration_client: String,
    pub refresh_token: String,
}

impl RefreshCredentials {
    /// Defense in depth: the DLL validates the same rules.
    pub(crate) fn is_valid(&self) -> bool {
        !self.integration_client.is_empty()
            && self.integration_client.len() <= 64
            && self
                .integration_client
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            && !self.refresh_token.is_empty()
            && self.refresh_token.chars().count() <= MAX_REFRESH_TOKEN_CHARS
            && !self
                .refresh_token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
    }
}

fn token_field(body: &Value, keys: &[&str], max_bytes: usize) -> Option<String> {
    keys.iter()
        .filter_map(|key| body.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|token| {
            !token.is_empty()
                && token.len() <= max_bytes
                && !token.chars().any(|c| c.is_control() || c.is_whitespace())
        })
        .map(str::to_string)
}

/// Reads the refresh response; never returns the body itself.
pub(crate) fn parse_refresh_response(body: &Value) -> Result<RefreshedTokens, ApiFailure> {
    let access_token = token_field(body, &["token", "accessToken"], MAX_ACCESS_TOKEN_BYTES)
        .ok_or_else(|| {
            validation_failure(
                "api_invalid_response",
                "Refresh response does not contain a new access token",
            )
        })?;
    let refresh_token = token_field(
        body,
        &["refreshToken", "providerRefreshToken"],
        MAX_REFRESH_TOKEN_CHARS,
    );
    Ok(RefreshedTokens {
        access_token,
        refresh_token,
    })
}

impl<T: ApiTransport> EasyBusyApiClient<T> {
    /// Calls the refresh endpoint. Every failure is reported as `token_refresh_failed` with the
    /// underlying API code in `result.apiCode`; neither token is ever part of the error.
    pub(crate) fn refresh_access_token(
        &self,
        credentials: &RefreshCredentials,
    ) -> Result<RefreshedTokens, ApiFailure> {
        if !credentials.is_valid() {
            return Err(validation_failure(
                "invalid_refresh_token",
                "Invalid refresh credentials",
            ));
        }
        let path = format!(
            "/chats/v1/plugin/{}/auth/refreshtoken",
            percent_encode(&credentials.integration_client)
        );
        let body = json!({ "refreshToken": credentials.refresh_token });
        let attempt = (|| {
            self.transport.checkpoint()?;
            let response = self
                .transport
                .request_anonymous("POST", &path, Some(&body))?;
            // An empty 200 is how this API answers rejected credentials.
            require_json_body(&response)?;
            ensure_success(&response)?;
            parse_refresh_response(&response.body)
        })();
        attempt.map_err(|error| {
            let redact = |text: &str| {
                let text =
                    redact_secret(text, &credentials.refresh_token, MIN_REDACTED_SECRET_CHARS);
                redact_secret(&text, &self.config.access_token, MIN_REDACTED_SECRET_CHARS)
            };
            let http_status = error
                .partial_result
                .as_ref()
                .and_then(|partial| partial.get("apiError"))
                .and_then(|api| api.get("httpStatus"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut result = json!({ "apiCode": error.code, "httpStatus": http_status });
            if let Some(details) = error
                .partial_result
                .as_ref()
                .and_then(|partial| partial.get("apiError"))
            {
                let details = sanitize_error(details, &credentials.refresh_token, 0);
                result["apiError"] = sanitize_error(&details, &self.config.access_token, 0);
            }
            ApiFailure {
                code: "token_refresh_failed",
                message: redact(&format!("Access token refresh failed: {}", error.message)),
                partial_result: Some(result),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::ApiResponse;
    use super::*;
    use crate::ChatConfig;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// (method, path, body, authorized)
    type Request = (String, String, Option<Value>, bool);

    struct Fake {
        responses: Mutex<VecDeque<ApiResponse>>,
        requests: Mutex<Vec<Request>>,
    }

    impl ApiTransport for Fake {
        fn request(
            &self,
            method: &str,
            path: &str,
            body: Option<&Value>,
        ) -> Result<ApiResponse, ApiFailure> {
            self.requests
                .lock()
                .unwrap()
                .push((method.into(), path.into(), body.cloned(), true));
            Ok(self.responses.lock().unwrap().pop_front().unwrap())
        }
        fn request_anonymous(
            &self,
            method: &str,
            path: &str,
            body: Option<&Value>,
        ) -> Result<ApiResponse, ApiFailure> {
            self.requests
                .lock()
                .unwrap()
                .push((method.into(), path.into(), body.cloned(), false));
            Ok(self.responses.lock().unwrap().pop_front().unwrap())
        }
    }

    fn client(responses: Vec<ApiResponse>) -> EasyBusyApiClient<Fake> {
        EasyBusyApiClient {
            config: ChatConfig {
                company_id: "company-1".into(),
                access_token: "old-access".into(),
                api_base_url: "https://api.easy-busy.cloud".into(),
                generation: 1,
                chat_menu_actions: None,
                web_plugin_settings: None,
            },
            transport: Fake {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
            },
        }
    }

    fn credentials() -> RefreshCredentials {
        RefreshCredentials {
            integration_client: "onec".into(),
            refresh_token: "refresh-secret".into(),
        }
    }

    fn ok(body: Value) -> ApiResponse {
        ApiResponse { status: 200, body }
    }

    #[test]
    fn refresh_posts_the_refresh_token_without_authorization() {
        let c = client(vec![ok(json!({
            "email":"a@b.test","companyId":"company-1","companyName":"C",
            "token":"new-access","providerAccessToken":"provider","providerRefreshToken":"new-refresh"
        }))]);
        let tokens = c.refresh_access_token(&credentials()).unwrap();
        assert_eq!(tokens.access_token, "new-access");
        assert_eq!(tokens.refresh_token.as_deref(), Some("new-refresh"));
        let requests = c.transport.requests.lock().unwrap().clone();
        assert_eq!(
            requests,
            vec![(
                "POST".to_string(),
                "/chats/v1/plugin/onec/auth/refreshtoken".to_string(),
                Some(json!({"refreshToken":"refresh-secret"})),
                false
            )]
        );
    }

    #[test]
    fn response_field_fallbacks() {
        let tokens = parse_refresh_response(
            &json!({"accessToken":"a","refreshToken":"r","providerRefreshToken":"p"}),
        )
        .unwrap();
        assert_eq!(tokens.access_token, "a");
        assert_eq!(tokens.refresh_token.as_deref(), Some("r"));
        let tokens = parse_refresh_response(&json!({"token":"t","accessToken":"a"})).unwrap();
        assert_eq!(tokens.access_token, "t");
        assert!(tokens.refresh_token.is_none());
        let tokens = parse_refresh_response(
            &json!({"token":"","accessToken":"a","refreshToken":"bad token"}),
        )
        .unwrap();
        assert_eq!(tokens.access_token, "a");
        assert!(tokens.refresh_token.is_none());
        for body in [
            json!({}),
            json!({"token":null}),
            json!({"token":"a\nb"}),
            json!([]),
        ] {
            assert_eq!(
                parse_refresh_response(&body).err().unwrap().code,
                "api_invalid_response"
            );
        }
    }

    #[test]
    fn failures_are_token_refresh_failed_and_never_echo_tokens() {
        for response in [
            ApiResponse {
                status: 401,
                body: json!({"message":"invalid refresh-secret for old-access"}),
            },
            ok(Value::Null),
            ok(json!({"email":"x"})),
            ApiResponse {
                status: 500,
                body: json!({"title":"boom refresh-secret"}),
            },
        ] {
            let c = client(vec![response]);
            let error = c.refresh_access_token(&credentials()).err().unwrap();
            assert_eq!(error.code, "token_refresh_failed");
            let text = format!(
                "{} {}",
                error.message,
                error.partial_result.clone().unwrap()
            );
            assert!(!text.contains("refresh-secret"), "{text}");
            assert!(!text.contains("old-access"), "{text}");
            assert!(error.partial_result.unwrap()["apiCode"].is_string());
        }
        let c = client(vec![ApiResponse {
            status: 401,
            body: json!({}),
        }]);
        let error = c.refresh_access_token(&credentials()).err().unwrap();
        assert_eq!(error.partial_result.unwrap()["apiCode"], "api_unauthorized");
        let c = client(vec![]);
        let mut bad = credentials();
        bad.integration_client = "a b".into();
        assert_eq!(
            c.refresh_access_token(&bad).err().unwrap().code,
            "invalid_refresh_token"
        );
    }
}
