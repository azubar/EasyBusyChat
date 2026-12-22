//! Validation and IPC payloads of the 0.8.0 chat operations: chat metadata, assignments,
//! tags, company users and "mark as read".
//!
//! Every operation runs in the UI process without showing the window (pipe command
//! `chatOperation`, payload `{"op": <operation action>, ...}`), exactly like SetDraft.
//! Chat addresses use the SetDraft rules (`ChatRef`), so the error codes are the same:
//! `invalid_provider`, `invalid_account_id`, `invalid_chat_selection`.
//!
//! Error messages never echo metadata values, tags or user ids, and `ChatOpRequest` has no
//! `Debug` implementation so the payload cannot end up in a log.
use crate::draft::{ChatRef, DraftError};
use crate::web_plugin_settings::is_forbidden_control;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// Keys per SetChatMetadata call.
pub const MAX_METADATA_KEYS_PER_CALL: usize = 50;
// The merged-dictionary limits (100 keys, 16384 bytes) are checked by the UI process after
// the GET, because only it knows the current metadata (code chat_metadata_too_large).
pub const MAX_METADATA_KEY_CHARS: usize = 64;
pub const MAX_METADATA_VALUE_CHARS: usize = 1024;
const MAX_METADATA_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_USER_IDS: usize = 20;
/// Raw userIds input; generous for 20 GUIDs with duplicates and separators.
const MAX_USER_IDS_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_TAG_CHARS: usize = 64;
pub const MAX_QUERY_CHARS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatOpKind {
    GetMetadata,
    SetMetadata,
    Assign,
    Unassign,
    GetAssignment,
    AddTag,
    RemoveTag,
    GetTags,
    GetCompanyUsers,
    MarkRead,
}

impl ChatOpKind {
    /// Operation action name shown in GetOperationStatus; also the `op` of the IPC payload.
    pub fn action(self) -> &'static str {
        match self {
            Self::GetMetadata => "getChatMetadata",
            Self::SetMetadata => "setChatMetadata",
            Self::Assign => "assignChat",
            Self::Unassign => "unassignChat",
            Self::GetAssignment => "getChatAssignment",
            Self::AddTag => "addChatTag",
            Self::RemoveTag => "removeChatTag",
            Self::GetTags => "getTags",
            Self::GetCompanyUsers => "getCompanyUsers",
            Self::MarkRead => "markChatRead",
        }
    }
}

/// A validated chat operation ready for the UI process.
#[derive(Clone)]
pub struct ChatOpRequest {
    pub kind: ChatOpKind,
    payload: Map<String, Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ChatOpError {
    pub code: &'static str,
    pub message: &'static str,
}

impl From<DraftError> for ChatOpError {
    fn from(error: DraftError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

impl ChatOpRequest {
    fn for_chat(kind: ChatOpKind, chat: ChatRef) -> Self {
        let mut payload = Map::new();
        payload.insert("provider".into(), Value::String(chat.provider));
        payload.insert("accountId".into(), Value::String(chat.account_id));
        payload.insert("chatId".into(), Value::String(chat.chat_id));
        Self { kind, payload }
    }

    fn with(mut self, key: &str, value: Value) -> Self {
        self.payload.insert(key.to_string(), value);
        self
    }

    pub fn get_metadata(
        provider: &str,
        account_id: &str,
        chat_id: &str,
    ) -> Result<Self, ChatOpError> {
        Ok(Self::for_chat(
            ChatOpKind::GetMetadata,
            ChatRef::new(provider, account_id, chat_id)?,
        ))
    }

    /// `metadata_json`: a JSON object of key -> string (set) | null (delete the key).
    /// Keys that are not mentioned are kept by the merge in the UI process.
    pub fn set_metadata(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        metadata_json: &str,
    ) -> Result<Self, ChatOpError> {
        let chat = ChatRef::new(provider, account_id, chat_id)?;
        let patch = parse_metadata_patch(metadata_json)?;
        Ok(Self::for_chat(ChatOpKind::SetMetadata, chat).with("metadata", Value::Object(patch)))
    }

    pub fn assign(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        user_ids: &str,
    ) -> Result<Self, ChatOpError> {
        Self::assignment(ChatOpKind::Assign, provider, account_id, chat_id, user_ids)
    }

    pub fn unassign(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        user_ids: &str,
    ) -> Result<Self, ChatOpError> {
        Self::assignment(
            ChatOpKind::Unassign,
            provider,
            account_id,
            chat_id,
            user_ids,
        )
    }

    fn assignment(
        kind: ChatOpKind,
        provider: &str,
        account_id: &str,
        chat_id: &str,
        user_ids: &str,
    ) -> Result<Self, ChatOpError> {
        let chat = ChatRef::new(provider, account_id, chat_id)?;
        let ids = parse_user_ids(user_ids)?;
        Ok(Self::for_chat(kind, chat).with(
            "userIds",
            Value::Array(ids.into_iter().map(Value::String).collect()),
        ))
    }

    pub fn get_assignment(
        provider: &str,
        account_id: &str,
        chat_id: &str,
    ) -> Result<Self, ChatOpError> {
        Ok(Self::for_chat(
            ChatOpKind::GetAssignment,
            ChatRef::new(provider, account_id, chat_id)?,
        ))
    }

    pub fn add_tag(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        tag: &str,
        color: &str,
    ) -> Result<Self, ChatOpError> {
        let chat = ChatRef::new(provider, account_id, chat_id)?;
        let tag = validate_tag(tag)?;
        let color = validate_color(color)?;
        let mut request = Self::for_chat(ChatOpKind::AddTag, chat).with("tag", Value::String(tag));
        if let Some(color) = color {
            request = request.with("color", Value::String(color));
        }
        Ok(request)
    }

    pub fn remove_tag(
        provider: &str,
        account_id: &str,
        chat_id: &str,
        tag: &str,
    ) -> Result<Self, ChatOpError> {
        let chat = ChatRef::new(provider, account_id, chat_id)?;
        let tag = validate_tag(tag)?;
        Ok(Self::for_chat(ChatOpKind::RemoveTag, chat).with("tag", Value::String(tag)))
    }

    pub fn get_tags(query: &str) -> Result<Self, ChatOpError> {
        Self::search(ChatOpKind::GetTags, query)
    }

    pub fn get_company_users(query: &str) -> Result<Self, ChatOpError> {
        Self::search(ChatOpKind::GetCompanyUsers, query)
    }

    fn search(kind: ChatOpKind, query: &str) -> Result<Self, ChatOpError> {
        let query = query.trim();
        if query.chars().count() > MAX_QUERY_CHARS || query.chars().any(char::is_control) {
            return Err(ChatOpError {
                code: "invalid_query",
                message: "query must not exceed 100 characters or contain control characters",
            });
        }
        let mut payload = Map::new();
        payload.insert("query".into(), Value::String(query.to_string()));
        Ok(Self { kind, payload })
    }

    pub fn mark_read(provider: &str, account_id: &str, chat_id: &str) -> Result<Self, ChatOpError> {
        Ok(Self::for_chat(
            ChatOpKind::MarkRead,
            ChatRef::new(provider, account_id, chat_id)?,
        ))
    }

    /// The `payload` of `{"action":"chatOperation",...}` sent to the UI process.
    pub fn payload(&self) -> Value {
        let mut payload = self.payload.clone();
        payload.insert("op".into(), Value::String(self.kind.action().to_string()));
        Value::Object(payload)
    }
}

const INVALID_METADATA: ChatOpError = ChatOpError {
    code: "invalid_chat_metadata",
    message: "metadata must be a JSON object of 1..50 keys (1..64 characters A-Z a-z 0-9 _ . : -) with string values up to 1024 characters (no control characters except line feed and tab) or null to delete a key",
};

/// Allowed metadata key characters (the same set as chat menu action ids).
pub fn valid_metadata_key(key: &str) -> bool {
    let length = key.chars().count();
    (1..=MAX_METADATA_KEY_CHARS).contains(&length)
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | ':' | '-')
        })
}

pub fn valid_metadata_value(value: &str) -> bool {
    value.chars().count() <= MAX_METADATA_VALUE_CHARS
        && !value
            .chars()
            .any(|character| is_forbidden_control(character) && !matches!(character, '\n' | '\t'))
}

/// Parses the SetChatMetadata patch: key -> string (set) | null (delete).
pub fn parse_metadata_patch(json: &str) -> Result<Map<String, Value>, ChatOpError> {
    if json.len() > MAX_METADATA_JSON_BYTES {
        return Err(INVALID_METADATA);
    }
    let Ok(Value::Object(patch)) = serde_json::from_str::<Value>(json) else {
        return Err(INVALID_METADATA);
    };
    if patch.is_empty() || patch.len() > MAX_METADATA_KEYS_PER_CALL {
        return Err(INVALID_METADATA);
    }
    for (key, value) in &patch {
        if !valid_metadata_key(key) {
            return Err(INVALID_METADATA);
        }
        match value {
            Value::Null => {}
            Value::String(text) if valid_metadata_value(text) => {}
            _ => return Err(INVALID_METADATA),
        }
    }
    Ok(patch)
}

/// Merge used by SetChatMetadata (also implemented in the UI process, which owns the GET+PUT):
/// strings set a key, null deletes it, keys that are not mentioned are kept.
#[cfg(test)]
pub fn merge_metadata(
    current: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged: Map<String, Value> = current
        .iter()
        .filter(|(_, value)| value.is_string())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (key, value) in patch {
        match value {
            Value::String(_) => {
                merged.insert(key.clone(), value.clone());
            }
            _ => {
                merged.remove(key);
            }
        }
    }
    merged
}

/// `true` when a GUID in the 8-4-4-4-12 hex form.
pub fn is_guid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| {
            group.len() == length && group.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// `userIds`: a JSON array of GUID strings, a single GUID or a comma/semicolon-separated list.
/// Returns 1..20 distinct lower-case GUIDs in the given order.
pub fn parse_user_ids(input: &str) -> Result<Vec<String>, ChatOpError> {
    const ERROR: ChatOpError = ChatOpError {
        code: "invalid_user_ids",
        message: "userIds must be 1..20 user GUIDs: a JSON array, a single GUID or a comma/semicolon-separated list",
    };
    let input = input.trim();
    if input.len() > MAX_USER_IDS_INPUT_BYTES {
        return Err(ERROR);
    }
    let raw: Vec<String> = if input.starts_with('[') {
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(input) else {
            return Err(ERROR);
        };
        let mut ids = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Value::String(text) => ids.push(text.trim().to_string()),
                _ => return Err(ERROR),
            }
        }
        ids
    } else {
        input
            .split([',', ';'])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect()
    };
    let mut ids: Vec<String> = Vec::with_capacity(raw.len().min(MAX_USER_IDS + 1));
    let mut seen = HashSet::with_capacity(ids.capacity());
    for id in raw {
        if !is_guid(&id) {
            return Err(ERROR);
        }
        let id = id.to_ascii_lowercase();
        if seen.insert(id.clone()) {
            ids.push(id);
            if ids.len() > MAX_USER_IDS {
                return Err(ERROR);
            }
        }
    }
    if ids.is_empty() || ids.len() > MAX_USER_IDS {
        return Err(ERROR);
    }
    Ok(ids)
}

const INVALID_TAG: ChatOpError = ChatOpError {
    code: "invalid_chat_tag",
    message: "tag must contain 1..64 characters without control characters and must not start with system_; color must be empty, #RRGGBB or #RGB",
};

/// Tags are trimmed. `system_` tags belong to the service (adding one removes the other
/// system tags), so they are never set or removed from 1C.
pub fn validate_tag(tag: &str) -> Result<String, ChatOpError> {
    let tag = tag.trim();
    let length = tag.chars().count();
    if !(1..=MAX_TAG_CHARS).contains(&length)
        || tag.chars().any(char::is_control)
        || tag
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("system_"))
    {
        return Err(INVALID_TAG);
    }
    Ok(tag.to_string())
}

/// "" means no color; otherwise #RRGGBB or #RGB.
pub fn validate_color(color: &str) -> Result<Option<String>, ChatOpError> {
    let color = color.trim();
    if color.is_empty() {
        return Ok(None);
    }
    let valid = color.strip_prefix('#').is_some_and(|hex| {
        matches!(hex.len(), 3 | 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
    });
    if !valid {
        return Err(INVALID_TAG);
    }
    Ok(Some(color.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn code<T>(result: Result<T, ChatOpError>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(error) => error.code,
        }
    }

    const GUID: &str = "3F2504E0-4F89-11D3-9A0C-0305E82C3301";
    const GUID2: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

    #[test]
    fn chat_operations_reuse_the_set_draft_address_rules() {
        let get = ChatOpRequest::get_metadata(" tiktok ", " acc-1 ", " -42 ").unwrap();
        assert_eq!(get.kind.action(), "getChatMetadata");
        assert_eq!(
            get.payload(),
            json!({"op":"getChatMetadata","provider":"TikTok","accountId":"acc-1","chatId":"-42"})
        );
        assert_eq!(
            ChatOpRequest::mark_read("12", "a", "1").unwrap().payload()["provider"],
            "TikTok"
        );
        type Builder = fn(&str, &str, &str) -> Result<ChatOpRequest, ChatOpError>;
        let builders: [Builder; 3] = [
            ChatOpRequest::get_metadata,
            ChatOpRequest::get_assignment,
            ChatOpRequest::mark_read,
        ];
        for build in builders {
            assert_eq!(code(build("viber", "a", "1")), "invalid_provider");
            assert_eq!(code(build("13", "a", "1")), "ok");
            assert_eq!(code(build("Signal", "a", "1")), "ok");
            assert_eq!(code(build("14", "a", "1")), "invalid_provider");
            assert_eq!(code(build("Telegram", "a/b", "1")), "invalid_account_id");
            assert_eq!(code(build("Telegram", "a", "x")), "invalid_chat_selection");
            assert_eq!(code(build("Telegram", "", "1")), "invalid_chat_selection");
            assert_eq!(
                code(build("Telegram", "a", "99999999999999999999")),
                "invalid_chat_selection"
            );
        }
        assert_eq!(
            code(ChatOpRequest::set_metadata("viber", "a", "1", "{}")),
            "invalid_provider",
            "the address is checked before the metadata"
        );
    }

    #[test]
    fn metadata_patch_accepts_strings_and_null_deletes() {
        let request = ChatOpRequest::set_metadata(
            "Telegram",
            "a",
            "1",
            r#"{"1c.order":"0001","1c.note":"line1\nline2\tx","old:key":null}"#,
        )
        .unwrap();
        assert_eq!(request.kind.action(), "setChatMetadata");
        assert_eq!(
            request.payload()["metadata"],
            json!({"1c.order":"0001","1c.note":"line1\nline2\tx","old:key":null})
        );
        let max_keys: Map<String, Value> = (0..50)
            .map(|index| (format!("k{index}"), json!("v")))
            .collect();
        assert!(parse_metadata_patch(&Value::Object(max_keys).to_string()).is_ok());
        let boundary = json!({ "k".repeat(64): "Я".repeat(1024) });
        assert!(parse_metadata_patch(&boundary.to_string()).is_ok());
    }

    #[test]
    fn metadata_patch_rejects_invalid_shapes_keys_and_values() {
        let too_many: Map<String, Value> = (0..51)
            .map(|index| (format!("k{index}"), json!("v")))
            .collect();
        for json in [
            "".to_string(),
            "not json".to_string(),
            "[]".to_string(),
            "null".to_string(),
            "\"x\"".to_string(),
            "{}".to_string(),
            Value::Object(too_many).to_string(),
            r#"{"":"x"}"#.to_string(),
            r#"{"a b":"x"}"#.to_string(),
            r#"{"a/b":"x"}"#.to_string(),
            r#"{"ключ":"x"}"#.to_string(),
            json!({ "k".repeat(65): "x" }).to_string(),
            r#"{"a":1}"#.to_string(),
            r#"{"a":true}"#.to_string(),
            r#"{"a":{"b":"c"}}"#.to_string(),
            r#"{"a":["x"]}"#.to_string(),
            json!({ "a": "Я".repeat(1025) }).to_string(),
            r#"{"a":"x\u0000"}"#.to_string(),
            r#"{"a":"x\r"}"#.to_string(),
            r#"{"a":"x\u007f"}"#.to_string(),
        ] {
            let error = parse_metadata_patch(&json).expect_err(&json);
            assert_eq!(error.code, "invalid_chat_metadata", "{json}");
            assert!(!error.message.contains("x\u{0}"));
        }
        assert_eq!(
            code(ChatOpRequest::set_metadata(
                "Telegram",
                "a",
                "1",
                r#"{"secret":7}"#
            )),
            "invalid_chat_metadata"
        );
    }

    #[test]
    fn metadata_merge_keeps_foreign_keys_and_null_deletes() {
        let current = json!({"crm.id":"77","other":"x","1c.old":"y","bad":5})
            .as_object()
            .unwrap()
            .clone();
        let patch = json!({"1c.old":null,"1c.new":"z","other":"changed","missing":null})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            Value::Object(merge_metadata(&current, &patch)),
            json!({"crm.id":"77","other":"changed","1c.new":"z"})
        );
    }

    #[test]
    fn user_ids_accept_json_array_single_and_separated_lists() {
        assert_eq!(
            parse_user_ids(GUID).unwrap(),
            vec![GUID.to_ascii_lowercase()]
        );
        assert_eq!(
            parse_user_ids(&format!(" {GUID} ; {GUID2},")).unwrap(),
            vec![GUID.to_ascii_lowercase(), GUID2.to_string()]
        );
        assert_eq!(
            parse_user_ids(&format!(
                r#"["{GUID2}", "{GUID}", "{}"]"#,
                GUID.to_ascii_lowercase()
            ))
            .unwrap(),
            vec![GUID2.to_string(), GUID.to_ascii_lowercase()],
            "duplicates are removed"
        );
        let request = ChatOpRequest::assign("Telegram", "a", "1", GUID2).unwrap();
        assert_eq!(request.kind.action(), "assignChat");
        assert_eq!(request.payload()["userIds"], json!([GUID2]));
        assert_eq!(
            ChatOpRequest::unassign("Telegram", "a", "1", GUID2)
                .unwrap()
                .payload()["op"],
            "unassignChat"
        );
        let twenty: Vec<String> = (0..20)
            .map(|index| format!("00000000-0000-0000-0000-{index:012}"))
            .collect();
        assert_eq!(parse_user_ids(&twenty.join(",")).unwrap().len(), 20);
    }

    #[test]
    fn user_ids_reject_non_guids_and_bad_counts() {
        let twenty_one: Vec<String> = (0..21)
            .map(|index| format!("00000000-0000-0000-0000-{index:012}"))
            .collect();
        for input in [
            String::new(),
            " , ; ".to_string(),
            "[]".to_string(),
            "[1]".to_string(),
            format!("[\"{GUID}\""),
            "user-1".to_string(),
            "{3F2504E0-4F89-11D3-9A0C-0305E82C3301}".to_string(),
            "3F2504E04F8911D39A0C0305E82C3301".to_string(),
            "3F2504E0-4F89-11D3-9A0C-0305E82C330G".to_string(),
            format!("{GUID} {GUID2}"),
            twenty_one.join(";"),
        ] {
            assert_eq!(code(parse_user_ids(&input)), "invalid_user_ids", "{input}");
        }
        assert_eq!(
            code(ChatOpRequest::assign("Telegram", "a", "1", "")),
            "invalid_user_ids"
        );
    }

    #[test]
    fn user_ids_dedup_keeps_order_and_input_is_bounded() {
        let repeated = vec![GUID; 1000].join(",");
        assert!(repeated.len() < MAX_USER_IDS_INPUT_BYTES);
        assert_eq!(
            parse_user_ids(&format!("{GUID2},{repeated},{GUID2}")).unwrap(),
            vec![GUID2.to_string(), GUID.to_ascii_lowercase()]
        );
        let oversize = format!("{GUID},{},{GUID2}", " ".repeat(MAX_USER_IDS_INPUT_BYTES));
        assert_eq!(code(parse_user_ids(&oversize)), "invalid_user_ids");
        let too_long = vec![GUID; 2000].join(",");
        assert!(too_long.len() > MAX_USER_IDS_INPUT_BYTES);
        assert_eq!(code(parse_user_ids(&too_long)), "invalid_user_ids");
    }

    #[test]
    fn tags_and_colors_are_validated() {
        let request =
            ChatOpRequest::add_tag("Telegram", "a", "1", " VIP клієнт ", "#A1b2C3").unwrap();
        assert_eq!(
            request.payload(),
            json!({"op":"addChatTag","provider":"Telegram","accountId":"a","chatId":"1","tag":"VIP клієнт","color":"#A1b2C3"})
        );
        let without_color = ChatOpRequest::add_tag("Telegram", "a", "1", "vip", "").unwrap();
        assert!(without_color.payload().get("color").is_none());
        assert_eq!(
            code(ChatOpRequest::add_tag("Telegram", "a", "1", "vip", "#abc")),
            "ok"
        );
        assert_eq!(code(validate_tag(&"Я".repeat(64))), "ok");
        assert_eq!(
            ChatOpRequest::remove_tag("Telegram", "a", "1", "a/b c")
                .unwrap()
                .payload()["tag"],
            "a/b c"
        );
        for tag in [
            "",
            "   ",
            "system_vip",
            "SYSTEM_x",
            "System_",
            "a\nb",
            "a\u{0}",
        ] {
            assert_eq!(code(validate_tag(tag)), "invalid_chat_tag", "{tag:?}");
            assert_eq!(
                code(ChatOpRequest::remove_tag("Telegram", "a", "1", tag)),
                "invalid_chat_tag"
            );
        }
        assert_eq!(code(validate_tag(&"Я".repeat(65))), "invalid_chat_tag");
        assert_eq!(code(validate_tag("systemx")), "ok");
        for color in ["red", "#12345", "#1234567", "123456", "#ggg", "# 12345"] {
            assert_eq!(
                code(ChatOpRequest::add_tag("Telegram", "a", "1", "vip", color)),
                "invalid_chat_tag",
                "{color}"
            );
        }
    }

    #[test]
    fn search_queries_are_bounded() {
        assert_eq!(
            ChatOpRequest::get_tags("").unwrap().payload(),
            json!({"op":"getTags","query":""})
        );
        assert_eq!(
            ChatOpRequest::get_company_users(" ivan ")
                .unwrap()
                .payload(),
            json!({"op":"getCompanyUsers","query":"ivan"})
        );
        assert_eq!(code(ChatOpRequest::get_tags(&"я".repeat(100))), "ok");
        assert_eq!(
            code(ChatOpRequest::get_tags(&"я".repeat(101))),
            "invalid_query"
        );
        assert_eq!(
            code(ChatOpRequest::get_company_users("a\u{7}")),
            "invalid_query"
        );
    }
}
