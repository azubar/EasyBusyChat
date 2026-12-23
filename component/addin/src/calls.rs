//! Arguments of BeginStartCall (prototype). The call itself is made by the web plugin: the
//! component only opens the plugin's confirmation window, and the user presses Start.

use crate::draft::{ChatRef, DraftError};

pub const START_CALL_ACTION: &str = "startCall";

const MAX_NAME: usize = 200;

pub struct CallRequest {
    provider: String,
    account_id: String,
    chat_id: String,
    name: String,
}

impl CallRequest {
    pub fn new(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        name: &str,
    ) -> Result<Self, DraftError> {
        let ChatRef {
            provider,
            account_id,
            chat_id,
        } = ChatRef::new(provider, account_id, chat_id)?;
        if !matches!(
            provider.as_str(),
            "Telegram" | "ViberPersonal" | "WhatsAppPersonal"
        ) {
            return Err(DraftError {
                code: "calls_not_supported",
                message: "calls are available for Telegram, ViberPersonal and WhatsAppPersonal",
            });
        }
        let name = name.trim();
        if name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
            return Err(DraftError {
                code: "invalid_contact_name",
                message: "name must not exceed 200 characters or contain control characters",
            });
        }
        Ok(Self {
            provider,
            account_id,
            chat_id,
            name: name.to_string(),
        })
    }

    pub fn payload(&self) -> serde_json::Value {
        serde_json::json!({
            "provider": self.provider,
            "accountId": self.account_id,
            "chatId": self.chat_id,
            "name": self.name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(provider: &str, chat: &str, name: &str) -> &'static str {
        match CallRequest::new(provider, "acc-1", chat, name) {
            Ok(_) => "ok",
            Err(error) => error.code,
        }
    }

    #[test]
    fn only_call_providers_and_integer_chat_ids_are_accepted() {
        assert_eq!(code("telegram", "42", ""), "ok");
        assert_eq!(code("ViberPersonal", "42", "Name"), "ok");
        assert_eq!(code("ViberBot", "42", ""), "calls_not_supported");
        assert_eq!(code("Telegram", "abc", ""), "invalid_chat_selection");
        assert_eq!(code("Telegram", "42", "a\nb"), "invalid_contact_name");
        assert_eq!(
            CallRequest::new("3", "a", "7", " x ").unwrap().payload(),
            serde_json::json!({"provider":"Telegram","accountId":"a","chatId":"7","name":"x"})
        );
    }
}
