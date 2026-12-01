//! Validation and the IPC payload of the SetDraft method (0.7.1).
//!
//! The draft text is operator content: error messages never echo it and `DraftRequest`
//! deliberately has no `Debug` implementation so it cannot end up in a log. SetDraft only
//! saves or clears a draft; it never sends a message.
use crate::component::canonical_provider;
use crate::web_plugin_settings::is_forbidden_control;
use serde_json::Value;

pub const MAX_DRAFT_TEXT: usize = 4096;
const MAX_ACCOUNT_ID: usize = 100;

/// Operation action names shown in GetOperationStatus.
pub const SET_DRAFT_ACTION: &str = "setDraft";
pub const GET_UNREAD_COUNTS_ACTION: &str = "getUnreadCounts";

/// A validated draft request. An empty `text` clears the draft (HTTP DELETE).
#[derive(Clone)]
pub struct DraftRequest {
    pub provider: String,
    pub account_id: String,
    pub chat_id: String,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DraftError {
    pub code: &'static str,
    pub message: &'static str,
}

/// A validated chat address (provider, accountId, chatId) shared by SetDraft and the 0.8.0
/// chat operations, so every method reports the same stable error codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatRef {
    pub provider: String,
    pub account_id: String,
    pub chat_id: String,
}

impl ChatRef {
    /// Same identity rules as OpenChat/OpenChatByIdentity: provider by name (any case) or
    /// enum number, accountId 1..100 safe ASCII characters. chatId is the API's int64 chat id.
    pub fn new(provider: &str, account_id: &str, chat_id: &str) -> Result<Self, DraftError> {
        let (account_id, chat_id) = (account_id.trim(), chat_id.trim());
        if provider.trim().is_empty() || account_id.is_empty() || chat_id.is_empty() {
            return Err(DraftError {
                code: "invalid_chat_selection",
                message: "provider, accountId and chatId must not be empty",
            });
        }
        let Some(provider) = canonical_provider(provider) else {
            return Err(DraftError {
                code: "invalid_provider",
                message: "provider must be a known chat provider name or number",
            });
        };
        if account_id.len() > MAX_ACCOUNT_ID
            || !account_id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
        {
            return Err(DraftError {
                code: "invalid_account_id",
                message: "accountId must contain 1..100 safe ASCII characters",
            });
        }
        let digits = chat_id.strip_prefix('-').unwrap_or(chat_id);
        if digits.is_empty()
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
            || chat_id.parse::<i64>().is_err()
        {
            return Err(DraftError {
                code: "invalid_chat_selection",
                message: "chatId must be an integer chat id (int64)",
            });
        }
        Ok(Self {
            provider: provider.to_string(),
            account_id: account_id.to_string(),
            chat_id: chat_id.to_string(),
        })
    }
}

impl DraftRequest {
    /// Same identity rules as OpenChat/OpenChatByIdentity: provider by name (any case) or
    /// enum number, accountId 1..100 safe ASCII characters. chatId is the API's int64 chat id.
    pub fn new(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        text: &str,
    ) -> Result<Self, DraftError> {
        let ChatRef {
            provider,
            account_id,
            chat_id,
        } = ChatRef::new(provider, account_id, chat_id)?;
        // Line breaks and tabs are normal in a draft; every other control character is rejected.
        if text.chars().count() > MAX_DRAFT_TEXT
            || text.chars().any(|character| {
                is_forbidden_control(character) && !matches!(character, '\n' | '\r' | '\t')
            })
        {
            return Err(DraftError {
                code: "invalid_draft_text",
                message: "text must not exceed 4096 characters or contain control characters other than line breaks and tabs",
            });
        }
        Ok(Self {
            provider,
            account_id,
            chat_id,
            text: text.to_string(),
        })
    }

    #[cfg(test)]
    pub fn clears(&self) -> bool {
        self.text.is_empty()
    }

    /// The `payload` of `{"action":"setDraft",...}` sent to the UI process.
    pub fn payload(&self) -> Value {
        serde_json::json!({
            "provider": self.provider,
            "accountId": self.account_id,
            "chatId": self.chat_id,
            "text": self.text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(result: Result<DraftRequest, DraftError>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(error) => error.code,
        }
    }

    #[test]
    fn payload_matches_the_ipc_contract_and_provider_is_canonical() {
        let request =
            DraftRequest::new(" telegram ", " acc-1 ", " -1001234 ", "Hi\nthere").unwrap();
        assert_eq!(
            request.payload(),
            serde_json::json!({"provider":"Telegram","accountId":"acc-1","chatId":"-1001234","text":"Hi\nthere"})
        );
        assert!(!request.clears());
        let numeric = DraftRequest::new("11", "acc", "42", "").unwrap();
        assert_eq!(numeric.provider, "ViberPersonal");
        assert!(numeric.clears());
        // Text is passed unchanged (not trimmed).
        assert_eq!(
            DraftRequest::new("3", "a", "1", "  x ").unwrap().text,
            "  x "
        );
    }

    #[test]
    fn ids_are_validated_with_the_open_chat_rules() {
        assert_eq!(
            code(DraftRequest::new("", "a", "1", "")),
            "invalid_chat_selection"
        );
        assert_eq!(
            code(DraftRequest::new("Telegram", " ", "1", "")),
            "invalid_chat_selection"
        );
        assert_eq!(
            code(DraftRequest::new("Telegram", "a", "", "")),
            "invalid_chat_selection"
        );
        for provider in ["viber", "0", "99", "Tele gram"] {
            assert_eq!(
                code(DraftRequest::new(provider, "a", "1", "")),
                "invalid_provider"
            );
        }
        for account in ["a/b", "a b", "акаунт", "a.b", &"a".repeat(101)] {
            assert_eq!(
                code(DraftRequest::new("Telegram", account, "1", "")),
                "invalid_account_id"
            );
        }
        assert_eq!(
            code(DraftRequest::new("Telegram", &"a".repeat(100), "1", "")),
            "ok"
        );
        for chat in [
            "abc",
            "1/2",
            "1 2",
            "-",
            "+5",
            "1.5",
            "99999999999999999999",
            "../x",
        ] {
            assert_eq!(
                code(DraftRequest::new("Telegram", "a", chat, "")),
                "invalid_chat_selection",
                "{chat}"
            );
        }
        assert_eq!(
            code(DraftRequest::new(
                "Telegram",
                "a",
                "9223372036854775807",
                ""
            )),
            "ok"
        );
    }

    #[test]
    fn text_is_bounded_and_free_of_control_characters_except_line_breaks() {
        let new = |text: &str| DraftRequest::new("Telegram", "a", "1", text);
        assert_eq!(code(new(&"Я".repeat(4096))), "ok");
        assert_eq!(code(new(&"Я".repeat(4097))), "invalid_draft_text");
        assert_eq!(code(new("a\r\n\tb")), "ok");
        for text in ["a\u{0}b", "a\u{7}b", "a\u{1b}b", "a\u{7f}b"] {
            assert_eq!(code(new(text)), "invalid_draft_text", "{text:?}");
        }
    }

    #[test]
    fn errors_never_contain_the_draft_text() {
        let error = DraftRequest::new("Telegram", "a", "1", "secret-draft\u{0}")
            .err()
            .unwrap();
        assert!(!error.message.contains("secret-draft"));
    }
}
