#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameError {
    TooLarge,
    InvalidUtf8,
}

pub struct NdjsonDecoder {
    buffer: Vec<u8>,
    max_frame_bytes: usize,
    /// Set after an oversized frame: its remaining bytes are discarded up to the next '\n'.
    skipping: bool,
}

pub fn command_log_summary(action: &str, payload: &serde_json::Value) -> String {
    if matches!(
        action,
        "setConfig"
            | "executeScript"
            | "ensureContact"
            | "openChatByIdentity"
            | "setAccessToken"
            | "webhook"
            | "setDraft"
            | "chatOperation"
            | "setRefreshToken"
            | "refreshAccessToken"
    ) {
        return format!("action={action} payload=redacted");
    }
    let payload_bytes = serde_json::to_vec(payload).map_or(0, |bytes| bytes.len());
    format!("action={action} payload_bytes={payload_bytes}")
}

/// Events whose payload carries a credential (0.8.0 `token_refreshed`).
pub const SECRET_EVENTS: [&str; 1] = ["token_refreshed"];

/// Log line for an event sent over the pipe: never the payload, and a secret event is marked.
pub fn event_log_summary(event: &str, bytes: usize) -> String {
    if SECRET_EVENTS.contains(&event) {
        return format!("event={event} bytes={bytes} payload=redacted");
    }
    format!("event={event} bytes={bytes}")
}

impl NdjsonDecoder {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_frame_bytes: max_frame_bytes.max(1),
            skipping: false,
        }
    }

    /// Returns the complete frames, or the first frame error. The decoder stays usable after
    /// an error (see `push_lossy`), but frames decoded in the same call are then lost.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, FrameError> {
        self.push_lossy(bytes).into_iter().collect()
    }

    /// Decodes every complete frame in arrival order without giving up on the stream: an
    /// oversized frame is reported once and discarded up to its terminating '\n', a frame with
    /// invalid UTF-8 is reported and dropped. The following frames are decoded as usual.
    pub fn push_lossy(&mut self, bytes: &[u8]) -> Vec<Result<String, FrameError>> {
        self.buffer.extend_from_slice(bytes);
        let mut results = Vec::new();
        let mut consumed = 0;

        while consumed < self.buffer.len() {
            let rest = &self.buffer[consumed..];
            let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
                if self.skipping {
                    consumed = self.buffer.len();
                } else if rest.len() > self.max_frame_bytes {
                    results.push(Err(FrameError::TooLarge));
                    self.skipping = true;
                    consumed = self.buffer.len();
                }
                break;
            };
            let mut frame = &rest[..newline];
            consumed += newline + 1;
            if std::mem::take(&mut self.skipping) {
                // The tail of a frame that was already reported as too large.
                continue;
            }
            if newline > self.max_frame_bytes {
                results.push(Err(FrameError::TooLarge));
                continue;
            }
            if frame.last() == Some(&b'\r') {
                frame = &frame[..frame.len() - 1];
            }
            if frame.is_empty() {
                continue;
            }
            results.push(
                std::str::from_utf8(frame)
                    .map(str::to_owned)
                    .map_err(|_| FrameError::InvalidUtf8),
            );
        }

        self.buffer.drain(..consumed);
        results
    }

    pub fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FRONTEND: &str = include_str!("../../ui/frontend/index.html");

    #[test]
    fn decoder_preserves_utf8_split_between_reads() {
        let mut decoder = NdjsonDecoder::new(64);

        assert!(decoder.push(&[0xD0]).unwrap().is_empty());
        let frames = decoder.push(&[0x96, b'\n']).unwrap();

        assert_eq!(frames, vec!["Ж"]);
    }

    #[test]
    fn decoder_returns_every_complete_frame_and_keeps_tail() {
        let mut decoder = NdjsonDecoder::new(64);

        assert_eq!(decoder.push(b"one\ntwo\npar").unwrap(), ["one", "two"]);
        assert_eq!(decoder.push(b"tial\n").unwrap(), ["partial"]);
    }

    #[test]
    fn decoder_rejects_oversized_unterminated_frame() {
        let mut decoder = NdjsonDecoder::new(4);

        assert_eq!(decoder.push(b"12345").unwrap_err(), FrameError::TooLarge);
    }

    #[test]
    fn decoder_rejects_invalid_utf8_only_after_complete_frame() {
        let mut decoder = NdjsonDecoder::new(64);

        assert!(decoder.push(&[0xFF]).unwrap().is_empty());
        assert_eq!(decoder.push(b"\n").unwrap_err(), FrameError::InvalidUtf8);
    }

    #[test]
    fn lossy_decoder_skips_an_oversized_frame_and_keeps_the_stream() {
        let mut decoder = NdjsonDecoder::new(4);

        assert_eq!(
            decoder.push_lossy(b"ok\n123456"),
            [Ok("ok".to_string()), Err(FrameError::TooLarge)]
        );
        // The rest of the oversized frame is discarded without a second error.
        assert!(decoder.push_lossy(b"789").is_empty());
        assert_eq!(decoder.pending_bytes(), 0);
        assert_eq!(decoder.push_lossy(b"0\nnext\n"), [Ok("next".to_string())]);
    }

    #[test]
    fn lossy_decoder_reports_a_terminated_oversized_frame_once() {
        let mut decoder = NdjsonDecoder::new(4);

        assert_eq!(
            decoder.push_lossy(b"123456\nab\n"),
            [Err(FrameError::TooLarge), Ok("ab".to_string())]
        );
    }

    #[test]
    fn lossy_decoder_drops_only_the_frame_with_invalid_utf8() {
        let mut decoder = NdjsonDecoder::new(64);

        assert_eq!(
            decoder.push_lossy(b"a\n\xFF\nb\r\n"),
            [
                Ok("a".to_string()),
                Err(FrameError::InvalidUtf8),
                Ok("b".to_string())
            ]
        );
    }

    #[test]
    fn strict_push_reports_an_error_and_stays_usable() {
        let mut decoder = NdjsonDecoder::new(4);

        assert_eq!(decoder.push(b"12345").unwrap_err(), FrameError::TooLarge);
        assert_eq!(decoder.push(b"6\nok\n").unwrap(), ["ok"]);
    }

    #[test]
    fn command_summary_never_contains_set_config_secrets() {
        let payload = serde_json::json!({
            "companyId": "company",
            "accessToken": "top-secret-token",
        });

        let summary = command_log_summary("setConfig", &payload);

        assert!(summary.contains("setConfig"));
        assert!(summary.contains("redacted"));
        assert!(!summary.contains("top-secret-token"));
    }

    #[test]
    fn identity_command_summary_never_contains_phone_or_token() {
        let payload = serde_json::json!({
            "provider": "telegram",
            "identity": { "type": "phone", "value": "+380501234567" },
            "accessToken": "top-secret-token",
        });
        let summary = command_log_summary("openChatByIdentity", &payload);
        assert!(summary.contains("redacted"));
        assert!(!summary.contains("+380501234567"));
        assert!(!summary.contains("top-secret-token"));
    }

    #[test]
    fn set_access_token_summary_never_contains_token() {
        let payload = serde_json::json!({ "accessToken": "rotated-secret-token" });
        let summary = command_log_summary("setAccessToken", &payload);
        assert!(summary.contains("setAccessToken"));
        assert!(summary.contains("redacted"));
        assert!(!summary.contains("rotated-secret-token"));
    }

    #[test]
    fn webhook_summary_never_contains_url_or_bearer_token() {
        let payload = serde_json::json!({
            "method": "POST",
            "accountId": "account-1",
            "url": "https://hooks.example.test/private-path",
            "bearerToken": "webhook-bearer-secret",
        });
        let summary = command_log_summary("webhook", &payload);
        assert!(summary.contains("webhook"));
        assert!(summary.contains("redacted"));
        assert!(!summary.contains("hooks.example.test"));
        assert!(!summary.contains("private-path"));
        assert!(!summary.contains("webhook-bearer-secret"));
        assert!(!summary.contains("account-1"));
    }

    #[test]
    fn set_draft_summary_never_contains_the_draft_text() {
        let payload = serde_json::json!({
            "provider": "Telegram", "accountId": "a", "chatId": "1",
            "text": "private draft text",
        });
        let summary = command_log_summary("setDraft", &payload);
        assert!(summary.contains("setDraft"));
        assert!(summary.contains("redacted"));
        assert!(!summary.contains("private draft text"));
    }

    #[test]
    fn refresh_and_chat_operation_summaries_never_contain_secrets() {
        for (action, payload) in [
            (
                "setRefreshToken",
                serde_json::json!({"integrationClient":"c","refreshToken":"refresh-secret"}),
            ),
            (
                "refreshAccessToken",
                serde_json::json!({"integrationClient":"c","refreshToken":"refresh-secret"}),
            ),
            (
                "chatOperation",
                serde_json::json!({"op":"setChatMetadata","metadata":{"k":"refresh-secret"}}),
            ),
        ] {
            let summary = command_log_summary(action, &payload);
            assert!(summary.contains("redacted"), "{action}");
            assert!(!summary.contains("refresh-secret"));
        }
        assert_eq!(
            event_log_summary("token_refreshed", 10),
            "event=token_refreshed bytes=10 payload=redacted"
        );
        assert_eq!(
            event_log_summary("chatOpened", 3),
            "event=chatOpened bytes=3"
        );
    }

    #[test]
    fn frontend_readiness_contract_is_ordered_and_correlated() {
        let on_config_start = FRONTEND.find("window.onConfigReady").unwrap();
        let on_config_end = FRONTEND[on_config_start..]
            .find("window.hostNavigating")
            .unwrap()
            + on_config_start;
        let on_config = &FRONTEND[on_config_start..on_config_end];
        assert!(on_config.contains("postHostEvent('webviewReady'"));
        assert!(!on_config.contains("postHostEvent('browserReady'"));
        assert!(!on_config.contains("postHostEvent('reactReady'"));

        let render = FRONTEND
            .find("window.renderChatsApp('chat_container'")
            .unwrap();
        let react_ready = FRONTEND.find("postHostEvent('reactReady'").unwrap();
        assert!(react_ready > render);
        assert!(FRONTEND.contains("disableBrowserNotifications: chatSettings.muted"));

        let open_chat_start = FRONTEND.find("onOpenChat: async function").unwrap();
        let open_chat_end = FRONTEND[open_chat_start..]
            .find("function showMessage")
            .unwrap()
            + open_chat_start;
        let open_chat = &FRONTEND[open_chat_start..open_chat_end];
        assert!(open_chat.contains("postHostEvent('chatOpened'"));
        assert!(open_chat.contains("provider:"));
        assert!(open_chat.contains("accountId:"));
        assert!(open_chat.contains("chatId:"));
    }
}
pub mod auth_profile;
pub mod plugin_csp;
