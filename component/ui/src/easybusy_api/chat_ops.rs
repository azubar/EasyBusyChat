//! 0.8.0 chat operations (`chatOperation` pipe command): chat metadata, assignments, tags,
//! company users and "mark as read". The DLL validates every argument first; the same rules
//! are checked here again before any request (defense in depth). Results contain only
//! whitelisted fields.
use super::{
    clean_text, ensure_success, percent_encode, require_json_body, validation_failure, ApiFailure,
    ApiResponse, ApiTransport, EasyBusyApiClient,
};
use serde_json::{json, Map, Value};

pub(crate) const MAX_METADATA_KEYS_PER_CALL: usize = 50;
pub(crate) const MAX_METADATA_KEYS: usize = 100;
pub(crate) const MAX_METADATA_BYTES: usize = 16384;
const MAX_METADATA_KEY_CHARS: usize = 64;
const MAX_METADATA_VALUE_CHARS: usize = 1024;
const MAX_USER_IDS: usize = 20;
const MAX_TAG_CHARS: usize = 64;
const MAX_QUERY_CHARS: usize = 100;
const MAX_TEXT_CHARS: usize = 500;
const MAX_ID_CHARS: usize = 100;
const MAX_LIST_ITEMS: usize = 1000;

/// `chatOperation` IPC payload. Debug is hand-written so metadata values never reach a log.
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatOpPayload {
    pub op: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default)]
    pub user_ids: Vec<String>,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub query: String,
}

impl std::fmt::Debug for ChatOpPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatOpPayload")
            .field("op", &self.op)
            .field("provider", &self.provider)
            .field("account_id", &self.account_id)
            .field("chat_id", &self.chat_id)
            .field("metadata_keys", &self.metadata.as_ref().map(Map::len))
            .field("user_ids", &self.user_ids.len())
            .finish()
    }
}

/// The Native API operation names, also the `op` values of the payload.
pub(crate) const CHAT_OPS: [&str; 10] = [
    "getChatMetadata",
    "setChatMetadata",
    "assignChat",
    "unassignChat",
    "getChatAssignment",
    "addChatTag",
    "removeChatTag",
    "getTags",
    "getCompanyUsers",
    "markChatRead",
];

/// Successful chat operation: commandResult code, message and result object.
#[derive(Clone, Debug)]
pub(crate) struct ChatOpOutcome {
    pub code: &'static str,
    pub message: &'static str,
    pub result: Value,
}

fn outcome(code: &'static str, message: &'static str, result: Value) -> ChatOpOutcome {
    ChatOpOutcome {
        code,
        message,
        result,
    }
}

/// Validated chat address (same rules as SetDraft).
struct ChatAddress<'a> {
    provider: &'a str,
    account_id: &'a str,
    chat_id: &'a str,
}

impl ChatAddress<'_> {
    fn identity(&self) -> Value {
        json!({
            "provider": self.provider,
            "accountId": self.account_id,
            "chatId": self.chat_id,
        })
    }
}

fn chat_address(payload: &ChatOpPayload) -> Result<ChatAddress<'_>, ApiFailure> {
    let safe = |value: &str, max: usize| {
        !value.is_empty()
            && value.len() <= max
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    };
    if !safe(&payload.provider, 64) || payload.provider.contains('-') {
        return Err(validation_failure("invalid_provider", "Invalid provider"));
    }
    if !safe(&payload.account_id, 100) {
        return Err(validation_failure(
            "invalid_account_id",
            "Invalid accountId",
        ));
    }
    let digits = payload
        .chat_id
        .strip_prefix('-')
        .unwrap_or(&payload.chat_id);
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || payload.chat_id.parse::<i64>().is_err()
    {
        return Err(validation_failure(
            "invalid_chat_selection",
            "chatId must be an integer chat id (int64)",
        ));
    }
    Ok(ChatAddress {
        provider: &payload.provider,
        account_id: &payload.account_id,
        chat_id: &payload.chat_id,
    })
}

fn valid_metadata_key(key: &str) -> bool {
    let length = key.chars().count();
    (1..=MAX_METADATA_KEY_CHARS).contains(&length)
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

fn valid_metadata_value(value: &str) -> bool {
    value.chars().count() <= MAX_METADATA_VALUE_CHARS
        && !value
            .chars()
            .any(|c| (c <= '\u{1F}' || c == '\u{7F}') && !matches!(c, '\n' | '\t'))
}

fn validate_metadata_patch(
    patch: Option<&Map<String, Value>>,
) -> Result<&Map<String, Value>, ApiFailure> {
    let invalid = || {
        validation_failure(
            "invalid_chat_metadata",
            "metadata must be an object of 1..50 valid keys with string or null values",
        )
    };
    let patch = patch.ok_or_else(invalid)?;
    if patch.is_empty() || patch.len() > MAX_METADATA_KEYS_PER_CALL {
        return Err(invalid());
    }
    for (key, value) in patch {
        let value_ok = match value {
            Value::Null => true,
            Value::String(text) => valid_metadata_value(text),
            _ => false,
        };
        if !valid_metadata_key(key) || !value_ok {
            return Err(invalid());
        }
    }
    Ok(patch)
}

/// The string entries of an API metadata dictionary (anything else is dropped).
pub(crate) fn string_metadata(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter(|(_, value)| value.is_string())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// SetChatMetadata merge: strings set a key, null deletes it, keys that are not mentioned
/// (for example other integrations' keys) are kept.
pub(crate) fn merge_metadata(
    current: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged = current.clone();
    for (key, value) in patch {
        if value.is_string() {
            merged.insert(key.clone(), value.clone());
        } else {
            merged.remove(key);
        }
    }
    merged
}

/// The whole dictionary after the merge: at most 100 keys and 16384 bytes serialized.
pub(crate) fn check_metadata_size(merged: &Map<String, Value>) -> Result<(), ApiFailure> {
    let bytes = serde_json::to_vec(merged).map_or(usize::MAX, |bytes| bytes.len());
    if merged.len() > MAX_METADATA_KEYS || bytes > MAX_METADATA_BYTES {
        return Err(ApiFailure {
            code: "chat_metadata_too_large",
            message: format!(
                "Chat metadata would have {} keys and {bytes} bytes; the limit is {MAX_METADATA_KEYS} keys and {MAX_METADATA_BYTES} bytes",
                merged.len()
            ),
            partial_result: Some(json!({"keys": merged.len(), "bytes": bytes})),
        });
    }
    Ok(())
}

fn is_guid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| {
            group.len() == length && group.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

fn validate_user_ids(user_ids: &[String]) -> Result<(), ApiFailure> {
    if user_ids.is_empty()
        || user_ids.len() > MAX_USER_IDS
        || !user_ids.iter().all(|id| is_guid(id))
    {
        return Err(validation_failure(
            "invalid_user_ids",
            "userIds must be 1..20 user GUIDs",
        ));
    }
    Ok(())
}

fn validate_tag(tag: &str, color: Option<&str>) -> Result<(), ApiFailure> {
    let length = tag.chars().count();
    let tag_ok = (1..=MAX_TAG_CHARS).contains(&length)
        && tag.trim() == tag
        && !tag.chars().any(char::is_control)
        && !tag
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("system_"));
    let color_ok = color.is_none_or(|color| {
        color.strip_prefix('#').is_some_and(|hex| {
            matches!(hex.len(), 3 | 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
        })
    });
    if !tag_ok || !color_ok {
        return Err(validation_failure(
            "invalid_chat_tag",
            "Invalid tag or color",
        ));
    }
    Ok(())
}

fn validate_query(query: &str) -> Result<(), ApiFailure> {
    if query.chars().count() > MAX_QUERY_CHARS || query.chars().any(char::is_control) {
        return Err(validation_failure("invalid_query", "Invalid query"));
    }
    Ok(())
}

/// A scalar from the API as JSON: cleaned text, numbers and booleans kept, anything else null.
fn scalar(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(_)) => {
            clean_text(value, MAX_TEXT_CHARS).map_or(Value::Null, Value::String)
        }
        Some(Value::Number(number)) => Value::Number(number.clone()),
        Some(Value::Bool(flag)) => Value::Bool(*flag),
        _ => Value::Null,
    }
}

/// An array of strings from the API (ids, tags), cleaned.
fn string_list(value: Option<&Value>, max_chars: usize) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| item.is_string())
            .take(MAX_LIST_ITEMS)
            .filter_map(|item| clean_text(Some(item), max_chars))
            .map(Value::String)
            .collect(),
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

impl<T: ApiTransport> EasyBusyApiClient<T> {
    fn chat_path(&self, chat: &ChatAddress<'_>) -> String {
        format!(
            "/chats/v1/{}/{}/account/{}/chat/{}",
            percent_encode(chat.provider),
            percent_encode(&self.config.company_id),
            percent_encode(chat.account_id),
            percent_encode(chat.chat_id),
        )
    }

    /// Runs one `chatOperation`. All validation happens before any request.
    pub(crate) fn chat_operation(
        &self,
        payload: &ChatOpPayload,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        self.chat_operation_at(payload, now_ms())
    }

    pub(crate) fn chat_operation_at(
        &self,
        payload: &ChatOpPayload,
        now_ms: i64,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        match payload.op.as_str() {
            "getTags" => return self.get_tags(&payload.query),
            "getCompanyUsers" => return self.get_company_users(&payload.query),
            op if !CHAT_OPS.contains(&op) => {
                return Err(validation_failure(
                    "api_validation_failed",
                    "Unsupported chat operation",
                ))
            }
            _ => {}
        }
        let chat = chat_address(payload)?;
        match payload.op.as_str() {
            "getChatMetadata" => self.get_chat_metadata(&chat),
            "setChatMetadata" => {
                let patch = validate_metadata_patch(payload.metadata.as_ref())?;
                self.set_chat_metadata(&chat, patch)
            }
            "assignChat" => {
                validate_user_ids(&payload.user_ids)?;
                self.assign_chat(&chat, &payload.user_ids, true)
            }
            "unassignChat" => {
                validate_user_ids(&payload.user_ids)?;
                self.assign_chat(&chat, &payload.user_ids, false)
            }
            "getChatAssignment" => self.get_chat_assignment(&chat),
            "addChatTag" => {
                let color = payload.color.as_deref().filter(|color| !color.is_empty());
                validate_tag(&payload.tag, color)?;
                self.add_chat_tag(&chat, &payload.tag, color)
            }
            "removeChatTag" => {
                validate_tag(&payload.tag, None)?;
                self.remove_chat_tag(&chat, &payload.tag)
            }
            _ => self.mark_chat_read(&chat, now_ms),
        }
    }

    /// GET the chat (ChatModel) as a JSON document.
    fn get_chat(&self, chat: &ChatAddress<'_>) -> Result<Value, ApiFailure> {
        let response = self.request_json("GET", &self.chat_path(chat), None)?;
        ensure_success(&response)?;
        if !response.body.is_object() {
            return Err(validation_failure(
                "api_invalid_response",
                "Expected a chat object",
            ));
        }
        Ok(response.body)
    }

    fn get_chat_metadata(&self, chat: &ChatAddress<'_>) -> Result<ChatOpOutcome, ApiFailure> {
        let body = self.get_chat(chat)?;
        let mut result = chat.identity();
        result["metadata"] = Value::Object(string_metadata(body.get("metadata")));
        result["tags"] = string_list(body.get("tags"), MAX_TAG_CHARS * 4);
        Ok(outcome(
            "chat_metadata_loaded",
            "Chat metadata loaded",
            result,
        ))
    }

    /// GET current metadata, merge, PUT the whole dictionary.
    ///
    /// NOT ATOMIC: the API only offers "replace the whole dictionary", so two writers that
    /// run GET+PUT at the same time can lose each other's keys (last writer wins). Writers
    /// should own a key prefix such as `1c.` so a lost update can only affect their own keys
    /// and is fixed by the next write; the prefix is recommended, not enforced.
    fn set_chat_metadata(
        &self,
        chat: &ChatAddress<'_>,
        patch: &Map<String, Value>,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        let body = self.get_chat(chat)?;
        let merged = merge_metadata(&string_metadata(body.get("metadata")), patch);
        check_metadata_size(&merged)?;
        let path = format!("{}/metadata", self.chat_path(chat));
        let response = self.request_json(
            "PUT",
            &path,
            Some(&json!({ "metadata": Value::Object(merged.clone()) })),
        )?;
        ensure_success(&response)?;
        let mut result = chat.identity();
        result["metadata"] = Value::Object(merged);
        Ok(outcome(
            "chat_metadata_saved",
            "Chat metadata saved",
            result,
        ))
    }

    /// POST (assign) or DELETE (unassign) `/assignment` with `{"userIds": [...]}`.
    fn assign_chat(
        &self,
        chat: &ChatAddress<'_>,
        user_ids: &[String],
        assign: bool,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        let path = format!("{}/assignment", self.chat_path(chat));
        let body = json!({ "userIds": user_ids });
        // POST answers AssignManuallyResult (an empty 200 means an invalid token); DELETE
        // may legitimately answer without a body.
        let response = if assign {
            self.request_json("POST", &path, Some(&body))?
        } else {
            self.request("DELETE", &path, Some(&body))?
        };
        ensure_success(&response)?;
        let mut result = chat.identity();
        let is_success = response
            .body
            .get("isSuccess")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let message = clean_text(response.body.get("message"), MAX_TEXT_CHARS).unwrap_or_default();
        if assign {
            result["assignedUserIds"] =
                string_list(response.body.get("assignedUserIds"), MAX_ID_CHARS);
        } else {
            result["userIds"] = json!(user_ids);
        }
        result["isSuccess"] = json!(is_success);
        result["message"] = json!(message);
        if !is_success {
            return Err(ApiFailure {
                code: "chat_assignment_rejected",
                message: if message.is_empty() {
                    "Easy Busy API rejected the assignment".to_string()
                } else {
                    message
                },
                partial_result: Some(result),
            });
        }
        Ok(if assign {
            outcome("chat_assigned", "Chat assigned", result)
        } else {
            outcome("chat_unassigned", "Chat unassigned", result)
        })
    }

    fn get_chat_assignment(&self, chat: &ChatAddress<'_>) -> Result<ChatOpOutcome, ApiFailure> {
        let path = format!("{}/assignments", self.chat_path(chat));
        let response = self.request("GET", &path, None)?;
        let mut result = chat.identity();
        if matches!(response.status, 204 | 404) {
            result["assigned"] = json!(false);
            return Ok(outcome("chat_not_assigned", "Chat is not assigned", result));
        }
        require_json_body(&response)?;
        ensure_success(&response)?;
        let body = &response.body;
        let assigned_to = string_list(body.get("assignedTo"), MAX_ID_CHARS);
        let group = scalar(body.get("assignedGroupId"));
        let empty = assigned_to.as_array().is_none_or(Vec::is_empty) && group.is_null();
        if empty {
            result["assigned"] = json!(false);
            return Ok(outcome("chat_not_assigned", "Chat is not assigned", result));
        }
        result["assigned"] = json!(true);
        result["assignedTo"] = assigned_to;
        result["assignedGroupId"] = group;
        result["assignedBy"] = scalar(body.get("assignedBy"));
        result["ruleName"] = scalar(body.get("ruleName"));
        result["assignedTimestamp"] = scalar(body.get("assignedTimestamp"));
        Ok(outcome(
            "chat_assignment_loaded",
            "Chat assignment loaded",
            result,
        ))
    }

    fn add_chat_tag(
        &self,
        chat: &ChatAddress<'_>,
        tag: &str,
        color: Option<&str>,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        let mut body = json!({ "tag": tag });
        if let Some(color) = color {
            body["color"] = json!(color);
        }
        let path = format!("{}/tag", self.chat_path(chat));
        let response = self.request("POST", &path, Some(&body))?;
        ensure_success(&response)?;
        let mut result = chat.identity();
        result["tag"] = json!(tag);
        if let Some(color) = color {
            result["color"] = json!(color);
        }
        add_current_tags(&mut result, &response);
        Ok(outcome("chat_tag_added", "Chat tag added", result))
    }

    fn remove_chat_tag(
        &self,
        chat: &ChatAddress<'_>,
        tag: &str,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        let path = format!("{}/tags/{}", self.chat_path(chat), percent_encode(tag));
        let response = self.request("DELETE", &path, None)?;
        ensure_success(&response)?;
        let mut result = chat.identity();
        result["tag"] = json!(tag);
        add_current_tags(&mut result, &response);
        Ok(outcome("chat_tag_removed", "Chat tag removed", result))
    }

    fn mark_chat_read(
        &self,
        chat: &ChatAddress<'_>,
        now_ms: i64,
    ) -> Result<ChatOpOutcome, ApiFailure> {
        let path = format!("{}/read", self.chat_path(chat));
        let response = self.request_json(
            "POST",
            &path,
            Some(&json!({ "timestamp": now_ms, "readToEnd": true })),
        )?;
        ensure_success(&response)?;
        let mut result = chat.identity();
        result["timestamp"] = json!(now_ms);
        Ok(outcome("chat_marked_read", "Chat marked as read", result))
    }

    fn search_path(&self, collection: &str, query: &str) -> String {
        let mut path = format!(
            "/chats/v1/{}/{collection}",
            percent_encode(&self.config.company_id)
        );
        if !query.is_empty() {
            path.push_str("?query=");
            path.push_str(&percent_encode(query));
        }
        path
    }

    fn get_tags(&self, query: &str) -> Result<ChatOpOutcome, ApiFailure> {
        validate_query(query)?;
        let response = self.request_json("GET", &self.search_path("tags", query), None)?;
        ensure_success(&response)?;
        let tags = list_items(&response.body)?
            .iter()
            .filter(|item| item.is_object())
            .take(MAX_LIST_ITEMS)
            .map(|item| {
                json!({
                    "name": clean_text(item.get("name"), MAX_TAG_CHARS * 4).unwrap_or_default(),
                    "isSystem": item.get("isSystem").and_then(Value::as_bool).unwrap_or(false),
                    "color": scalar(item.get("color")),
                })
            })
            .collect::<Vec<_>>();
        Ok(outcome(
            "tags_loaded",
            "Tags loaded",
            json!({ "tags": tags }),
        ))
    }

    fn get_company_users(&self, query: &str) -> Result<ChatOpOutcome, ApiFailure> {
        validate_query(query)?;
        let response = self.request_json("GET", &self.search_path("users", query), None)?;
        ensure_success(&response)?;
        let users = list_items(&response.body)?
            .iter()
            .filter(|item| item.is_object())
            .take(MAX_LIST_ITEMS)
            .map(|item| {
                json!({
                    "id": clean_text(item.get("id"), MAX_ID_CHARS).unwrap_or_default(),
                    "name": scalar(item.get("name")),
                    "email": scalar(item.get("email")),
                })
            })
            .collect::<Vec<_>>();
        Ok(outcome(
            "company_users_loaded",
            "Company users loaded",
            json!({ "users": users }),
        ))
    }
}

/// Tag add/remove may answer the updated ChatModel; its tag list is passed on when present.
fn add_current_tags(result: &mut Value, response: &ApiResponse) {
    if let Some(tags) = response.body.get("tags").filter(|tags| tags.is_array()) {
        result["tags"] = string_list(Some(tags), MAX_TAG_CHARS * 4);
    }
}

fn list_items(body: &Value) -> Result<&Vec<Value>, ApiFailure> {
    body.as_array()
        .or_else(|| body.get("items").and_then(Value::as_array))
        .ok_or_else(|| validation_failure("api_invalid_response", "Expected a JSON array"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChatConfig;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    type Request = (String, String, Option<Value>);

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
                .push((method.into(), path.into(), body.cloned()));
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request"))
        }
    }

    fn client(responses: Vec<ApiResponse>) -> EasyBusyApiClient<Fake> {
        EasyBusyApiClient {
            config: ChatConfig {
                company_id: "company-1".into(),
                access_token: "secret-access".into(),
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

    fn requests(c: &EasyBusyApiClient<Fake>) -> Vec<Request> {
        c.transport.requests.lock().unwrap().clone()
    }

    fn status(status: u32, body: Value) -> ApiResponse {
        ApiResponse { status, body }
    }

    fn ok(body: Value) -> ApiResponse {
        status(200, body)
    }

    fn op(op: &str) -> ChatOpPayload {
        serde_json::from_value(json!({
            "op": op, "provider": "TikTok", "accountId": "acc-1", "chatId": "-42"
        }))
        .unwrap()
    }

    const CHAT: &str = "/chats/v1/TikTok/company-1/account/acc-1/chat/-42";
    const GUID: &str = "3f2504e0-4f89-11d3-9a0c-0305e82c3301";

    #[test]
    fn get_metadata_keeps_only_string_values_and_tags() {
        let c = client(vec![ok(json!({
            "id": -42, "metadata": {"crm.id":"7","n":5,"empty":null,"1c.note":"x"},
            "tags": ["vip", 3, "new"], "accessToken": "leak", "assignments": [{"x":1}]
        }))]);
        let done = c.chat_operation(&op("getChatMetadata")).unwrap();
        assert_eq!(done.code, "chat_metadata_loaded");
        assert_eq!(
            done.result,
            json!({"provider":"TikTok","accountId":"acc-1","chatId":"-42",
                   "metadata":{"crm.id":"7","1c.note":"x"},"tags":["vip","new"]})
        );
        assert_eq!(requests(&c), vec![("GET".into(), CHAT.into(), None)]);
    }

    #[test]
    fn set_metadata_merges_keeps_foreign_keys_and_puts_the_whole_dictionary() {
        let c = client(vec![
            ok(json!({"metadata": {"crm.id":"7","1c.old":"a","1c.keep":"k","num":1}})),
            ok(json!({"id": -42, "metadata": {}})),
        ]);
        let mut payload = op("setChatMetadata");
        payload.metadata = Some(
            json!({"1c.old": null, "1c.new": "b\nc", "missing": null})
                .as_object()
                .unwrap()
                .clone(),
        );
        let done = c.chat_operation(&payload).unwrap();
        assert_eq!(done.code, "chat_metadata_saved");
        let merged = json!({"crm.id":"7","1c.keep":"k","1c.new":"b\nc"});
        assert_eq!(done.result["metadata"], merged);
        assert!(done.result.get("tags").is_none());
        let sent = requests(&c);
        assert_eq!(sent.len(), 2);
        assert_eq!((sent[0].0.as_str(), sent[0].1.as_str()), ("GET", CHAT));
        assert_eq!(sent[1].0, "PUT");
        assert_eq!(sent[1].1, format!("{CHAT}/metadata"));
        assert_eq!(sent[1].2, Some(json!({ "metadata": merged })));
    }

    #[test]
    fn set_metadata_rejects_a_merged_dictionary_over_the_limits_without_put() {
        let current: Map<String, Value> =
            (0..95).map(|i| (format!("other{i}"), json!("v"))).collect();
        let c = client(vec![ok(json!({ "metadata": current }))]);
        let mut payload = op("setChatMetadata");
        payload.metadata = Some((0..6).map(|i| (format!("1c.k{i}"), json!("v"))).collect());
        let error = c.chat_operation(&payload).unwrap_err();
        assert_eq!(error.code, "chat_metadata_too_large");
        assert_eq!(requests(&c).len(), 1, "no PUT");

        let big = "x".repeat(1000);
        let current: Map<String, Value> = (0..16).map(|i| (format!("o{i}"), json!(big))).collect();
        let c = client(vec![ok(json!({ "metadata": current }))]);
        let mut payload = op("setChatMetadata");
        payload.metadata = Some(json!({"1c.a": big}).as_object().unwrap().clone());
        assert_eq!(
            c.chat_operation(&payload).unwrap_err().code,
            "chat_metadata_too_large"
        );

        // Deleting keys can bring an oversized dictionary back under the limit.
        let current: Map<String, Value> = (0..101).map(|i| (format!("k{i}"), json!("v"))).collect();
        let c = client(vec![ok(json!({ "metadata": current })), ok(json!({}))]);
        let mut payload = op("setChatMetadata");
        payload.metadata = Some(json!({"k0": null, "k1": null}).as_object().unwrap().clone());
        assert_eq!(
            c.chat_operation(&payload).unwrap().code,
            "chat_metadata_saved"
        );
    }

    #[test]
    fn invalid_metadata_patch_sends_nothing() {
        for patch in [
            json!({}),
            json!({"a b": "x"}),
            json!({"a": 1}),
            json!({"a": "x\r"}),
            json!({ "a": "x".repeat(1025) }),
        ] {
            let c = client(vec![]);
            let mut payload = op("setChatMetadata");
            payload.metadata = Some(patch.as_object().unwrap().clone());
            assert_eq!(
                c.chat_operation(&payload).unwrap_err().code,
                "invalid_chat_metadata"
            );
            assert!(requests(&c).is_empty());
        }
        let c = client(vec![]);
        assert_eq!(
            c.chat_operation(&op("setChatMetadata")).unwrap_err().code,
            "invalid_chat_metadata"
        );
    }

    #[test]
    fn empty_200_on_get_or_put_is_unauthorized() {
        let c = client(vec![ok(Value::Null)]);
        assert_eq!(
            c.chat_operation(&op("getChatMetadata")).unwrap_err().code,
            "api_unauthorized"
        );
        let c = client(vec![ok(json!({"metadata":{}})), ok(Value::Null)]);
        let mut payload = op("setChatMetadata");
        payload.metadata = Some(json!({"k":"v"}).as_object().unwrap().clone());
        assert_eq!(
            c.chat_operation(&payload).unwrap_err().code,
            "api_unauthorized"
        );
        let c = client(vec![status(401, json!({"message":"Unauthorized"}))]);
        assert_eq!(
            c.chat_operation(&op("markChatRead")).unwrap_err().code,
            "api_unauthorized"
        );
    }

    #[test]
    fn assign_and_unassign_send_user_ids_and_shape_the_result() {
        let c = client(vec![ok(json!({
            "isSuccess": true, "message": "ok", "chat": {"id": 1, "metadata": {"x":"y"}},
            "assignedUserIds": [GUID]
        }))]);
        let mut payload = op("assignChat");
        payload.user_ids = vec![GUID.into()];
        let done = c.chat_operation(&payload).unwrap();
        assert_eq!(done.code, "chat_assigned");
        assert_eq!(
            done.result,
            json!({"provider":"TikTok","accountId":"acc-1","chatId":"-42",
                   "assignedUserIds":[GUID],"isSuccess":true,"message":"ok"})
        );
        assert_eq!(
            requests(&c),
            vec![(
                "POST".into(),
                format!("{CHAT}/assignment"),
                Some(json!({"userIds":[GUID]}))
            )]
        );

        let c = client(vec![status(204, Value::Null)]);
        let mut payload = op("unassignChat");
        payload.user_ids = vec![GUID.into()];
        let done = c.chat_operation(&payload).unwrap();
        assert_eq!(done.code, "chat_unassigned");
        assert_eq!(done.result["userIds"], json!([GUID]));
        assert_eq!(requests(&c)[0].0, "DELETE");
        assert_eq!(requests(&c)[0].2, Some(json!({"userIds":[GUID]})));
    }

    #[test]
    fn rejected_assignment_fails_with_the_api_message() {
        let c = client(vec![ok(
            json!({"isSuccess": false, "message": "User is not an operator", "assignedUserIds": []}),
        )]);
        let mut payload = op("assignChat");
        payload.user_ids = vec![GUID.into()];
        let error = c.chat_operation(&payload).unwrap_err();
        assert_eq!(error.code, "chat_assignment_rejected");
        assert_eq!(error.message, "User is not an operator");
        assert_eq!(error.partial_result.unwrap()["isSuccess"], false);

        let c = client(vec![]);
        let mut payload = op("assignChat");
        payload.user_ids = vec!["not-a-guid".into()];
        assert_eq!(
            c.chat_operation(&payload).unwrap_err().code,
            "invalid_user_ids"
        );
        assert!(requests(&c).is_empty());
    }

    #[test]
    fn get_assignment_whitelists_fields_and_maps_404_204_to_not_assigned() {
        let c = client(vec![ok(json!({
            "id": "x", "accountId": "acc-1", "chatId": -42, "provider": "TikTok",
            "assignedTo": [GUID], "assignedGroupId": null, "assignedBy": GUID,
            "triggeredByUserId": GUID, "ruleName": "Round robin",
            "assignedTimestamp": 1700000000000i64, "unassignedTimestamp": null
        }))]);
        let done = c.chat_operation(&op("getChatAssignment")).unwrap();
        assert_eq!(done.code, "chat_assignment_loaded");
        assert_eq!(
            done.result,
            json!({"provider":"TikTok","accountId":"acc-1","chatId":"-42","assigned":true,
                   "assignedTo":[GUID],"assignedGroupId":null,"assignedBy":GUID,
                   "ruleName":"Round robin","assignedTimestamp":1700000000000i64})
        );
        assert_eq!(requests(&c)[0].1, format!("{CHAT}/assignments"));
        for response in [
            status(404, json!({"code":"ItemNotFound"})),
            status(204, Value::Null),
        ] {
            let c = client(vec![response]);
            let done = c.chat_operation(&op("getChatAssignment")).unwrap();
            assert_eq!(done.code, "chat_not_assigned");
            assert_eq!(done.result["assigned"], false);
        }
        let c = client(vec![ok(Value::Null)]);
        assert_eq!(
            c.chat_operation(&op("getChatAssignment")).unwrap_err().code,
            "api_unauthorized"
        );
    }

    #[test]
    fn tags_are_added_and_removed_with_an_encoded_segment() {
        let c = client(vec![ok(json!({"id": -42, "tags": ["vip", "new"]}))]);
        let mut payload = op("addChatTag");
        payload.tag = "VIP клієнт".into();
        payload.color = Some("#ff0000".into());
        let done = c.chat_operation(&payload).unwrap();
        assert_eq!(done.code, "chat_tag_added");
        assert_eq!(done.result["tags"], json!(["vip", "new"]));
        assert_eq!(done.result["color"], "#ff0000");
        assert_eq!(
            requests(&c),
            vec![(
                "POST".into(),
                format!("{CHAT}/tag"),
                Some(json!({"tag":"VIP клієнт","color":"#ff0000"}))
            )]
        );

        let c = client(vec![status(204, Value::Null)]);
        let mut payload = op("removeChatTag");
        payload.tag = "a/b c".into();
        let done = c.chat_operation(&payload).unwrap();
        assert_eq!(done.code, "chat_tag_removed");
        assert_eq!(
            requests(&c)[0],
            ("DELETE".into(), format!("{CHAT}/tags/a%2Fb%20c"), None)
        );

        for (tag, color) in [("system_x", None), ("", None), ("ok", Some("red"))] {
            let c = client(vec![]);
            let mut payload = op("addChatTag");
            payload.tag = tag.into();
            payload.color = color.map(str::to_string);
            assert_eq!(
                c.chat_operation(&payload).unwrap_err().code,
                "invalid_chat_tag"
            );
            assert!(requests(&c).is_empty());
        }
    }

    #[test]
    fn mark_read_posts_now_and_read_to_end() {
        let c = client(vec![ok(json!({"timestamp": 1, "readToEnd": true}))]);
        let done = c
            .chat_operation_at(&op("markChatRead"), 1_700_000_000_123)
            .unwrap();
        assert_eq!(done.code, "chat_marked_read");
        assert_eq!(done.result["timestamp"], 1_700_000_000_123i64);
        assert_eq!(
            requests(&c),
            vec![(
                "POST".into(),
                format!("{CHAT}/read"),
                Some(json!({"timestamp":1_700_000_000_123i64,"readToEnd":true}))
            )]
        );
        assert!(now_ms() > 1_600_000_000_000);
    }

    #[test]
    fn tags_and_users_are_whitelisted_and_query_is_encoded() {
        let c = client(vec![ok(json!([
            {"name":"vip","isSystem":false,"color":"#fff","id":"x"},
            {"name":"system_new","isSystem":true,"color":null}
        ]))]);
        let mut payload = op("getTags");
        payload.query = "v i".into();
        let done = c.chat_operation(&payload).unwrap();
        assert_eq!(done.code, "tags_loaded");
        assert_eq!(
            done.result,
            json!({"tags":[{"name":"vip","isSystem":false,"color":"#fff"},
                           {"name":"system_new","isSystem":true,"color":null}]})
        );
        assert_eq!(requests(&c)[0].1, "/chats/v1/company-1/tags?query=v%20i");

        let c = client(vec![ok(json!([
            {"id": GUID, "name":"Ivan", "email":"ivan@example.test", "accounts":[{"token":"x"}], "passwordHash":"h"}
        ]))]);
        let done = c.chat_operation(&op("getCompanyUsers")).unwrap();
        assert_eq!(done.code, "company_users_loaded");
        assert_eq!(
            done.result,
            json!({"users":[{"id":GUID,"name":"Ivan","email":"ivan@example.test"}]})
        );
        assert_eq!(requests(&c)[0].1, "/chats/v1/company-1/users");

        let c = client(vec![]);
        let mut payload = op("getTags");
        payload.query = "x".repeat(101);
        assert_eq!(
            c.chat_operation(&payload).unwrap_err().code,
            "invalid_query"
        );
        let c = client(vec![ok(Value::Null)]);
        assert_eq!(
            c.chat_operation(&op("getCompanyUsers")).unwrap_err().code,
            "api_unauthorized"
        );
    }

    #[test]
    fn invalid_addresses_and_ops_send_nothing() {
        for (field, value, code) in [
            ("provider", "Tik-Tok", "invalid_provider"),
            ("accountId", "a/b", "invalid_account_id"),
            ("chatId", "1.5", "invalid_chat_selection"),
            ("op", "deleteChat", "api_validation_failed"),
        ] {
            let mut raw =
                json!({"op":"getChatMetadata","provider":"TikTok","accountId":"a","chatId":"1"});
            raw[field] = json!(value);
            let payload: ChatOpPayload = serde_json::from_value(raw).unwrap();
            let c = client(vec![]);
            assert_eq!(c.chat_operation(&payload).unwrap_err().code, code);
            assert!(requests(&c).is_empty());
        }
    }

    #[test]
    fn payload_debug_never_prints_metadata_values() {
        let mut payload = op("setChatMetadata");
        payload.metadata = Some(json!({"k":"private value"}).as_object().unwrap().clone());
        let debug = format!("{payload:?}");
        assert!(!debug.contains("private value"));
        assert!(debug.contains("metadata_keys: Some(1)"));
    }
}
