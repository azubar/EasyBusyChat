use crate::easybusy_api::{
    clean_text, ApiFailure, ChatOpPayload, DraftPayload, EasyBusyApiClient, RefreshCredentials,
    RefreshedTokens, ResolveIdentityPayload, WebhookPayload,
};
use crate::{AppState, ChatConfig};
use serde_json::Value;
use tauri::command;
use tauri::Manager;

fn event_payload_from_webview_message(data: &Value) -> Value {
    let mut event_payload = data.get("payload").cloned().unwrap_or_else(|| {
        let mut legacy_payload = data.clone();
        if let Some(object) = legacy_payload.as_object_mut() {
            object.remove("event");
        }
        legacy_payload
    });

    if let (Some(req_id), Some(payload)) = (data.get("reqId"), event_payload.as_object_mut()) {
        payload.entry("reqId").or_insert_with(|| req_id.clone());
    }

    event_payload
}

/// Largest page message accepted: far below the 1 MiB pipe frame, so a page event can never
/// cost the DLL connection.
pub(crate) const MAX_PAGE_MESSAGE_BYTES: usize = 256 * 1024;

/// A page `commandResult`: accepted only for an operation handed to the page (see
/// `ipc::PageOperations`). Returns whether to forward it to the DLL and the configuration
/// change to make; `None` drops it.
pub(crate) fn accept_page_command_result(
    operations: &mut crate::ipc::PageOperations,
    payload: &Value,
) -> Option<(bool, Option<crate::ipc::ConfigUpdate>)> {
    let operation = operations.take(payload.get("operationId")?.as_str()?)?;
    let succeeded = payload.get("success") == Some(&Value::Bool(true));
    Some((
        operation.forward,
        operation.on_success.filter(|_| succeeded),
    ))
}

/// A new document starts loading (first load, F5, reload): the page is not ready until it
/// reports reactReady again.
pub(crate) fn page_load_started(state: &AppState) {
    state
        .page_ready
        .store(false, std::sync::atomic::Ordering::Release);
}

/// Called from JS polyfill when template.html sends
/// a message via chrome.webview.postMessage()
#[command]
pub fn on_webview_message(app_handle: tauri::AppHandle, payload: String) {
    let state = app_handle.state::<AppState>();
    if payload.len() > MAX_PAGE_MESSAGE_BYTES {
        log::warn!(
            "WebView message exceeds the page message limit: len={}",
            payload.len()
        );
        return;
    }
    // Parse JSON from JS
    if let Ok(data) = serde_json::from_str::<serde_json::Value>(&payload) {
        let event_type = data
            .get("event")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        // Event type whitelist for defense in depth
        let event_whitelist = [
            "browserReady",
            "webviewReady",
            "reactReady",
            "chatOpened",
            "chat_action",
            "notification",
            "hostClosed",
            "navigationCompleted",
            "error",
            "action_result",
            "console_log",
            "commandResult",
            "chat_actions_request",
            "auth_error",
            "chat_closed",
            "plugin_load_error",
            "unread_changed",
            "calls_changed",
            "microphone_unavailable",
            "call_incoming",
            "call_offer_closed",
            "call_outgoing",
            "call_answered",
            "call_connected",
            "call_ended",
            "call_recording",
            "call_summary",
            "call_confirmation_closed",
        ];

        if INTERNAL_EVENTS.contains(&event_type.as_str()) {
            // Generated only by this process (token refresh); the page can never forge it.
            log::warn!("WebView sent internal-only event type: {}", event_type);
            return;
        }

        if event_type == HOST_DRAFT_APPLIED {
            // Internal answer of applyDraft; never forwarded to 1C.
            let event_payload = event_payload_from_webview_message(&data);
            if let Some((operation_id, page)) = draft_ack(&event_payload) {
                if let Some(sender) = state.draft_acks.lock().unwrap().remove(&operation_id) {
                    let _ = sender.send(page);
                }
            }
            return;
        }

        if !event_whitelist.contains(&event_type.as_str()) {
            log::warn!("WebView sent disallowed event type: {}", event_type);
            return;
        }

        if event_type == "console_log" {
            // Never persist arbitrary console arguments (chat text, tokens, etc.).
            log::debug!("WebView console diagnostic received");
            return;
        }

        log::info!(
            "WebView event accepted: event={}, payload_len={}",
            event_type,
            payload.len()
        );

        match event_type.as_str() {
            "webviewReady" => state
                .page_ready
                .store(false, std::sync::atomic::Ordering::Release),
            "reactReady" => state
                .page_ready
                .store(true, std::sync::atomic::Ordering::Release),
            _ => {}
        }
        if crate::tray::changes_unread(&event_type) {
            crate::tray::refresh_soon(&app_handle);
        }

        // Forward event into Named Pipe -> DLL
        let mut event_payload = event_payload_from_webview_message(&data);
        if let Some(sanitized) = sanitize_page_event(&event_type, &event_payload) {
            event_payload = sanitized;
        }
        sanitize_event_metadata(&event_type, &mut event_payload);
        if event_type == "auth_error"
            && event_payload.get("source").and_then(Value::as_str) == Some("plugin")
            && state.refresher.has_credentials()
        {
            // A plugin-side 401: try one automatic refresh; report the error only if it fails.
            let rejected = state
                .config
                .lock()
                .unwrap()
                .as_ref()
                .map(|config| config.access_token.clone());
            if let Some(rejected) = rejected {
                let app = app_handle.clone();
                let event = crate::ipc::IpcEvent {
                    event: event_type.clone(),
                    payload: Some(event_payload),
                };
                tauri::async_runtime::spawn_blocking(move || {
                    if !auto_refresh_after_unauthorized(&app, &rejected) {
                        crate::ipc::send_event_to_dll(&app, event);
                    }
                });
                return;
            }
        }
        if event_type == "unread_changed" {
            // Counts are added by a providers fetch; at most one runs at a time.
            schedule_unread_refresh(&app_handle, event_payload);
            return;
        }
        if event_type == "commandResult" {
            let accepted = accept_page_command_result(
                &mut state.page_operations.lock().unwrap(),
                &event_payload,
            );
            let Some((forward, update)) = accepted else {
                log::warn!("WebView sent a commandResult for an operation it was not given");
                return;
            };
            if let Some(update) = update {
                if let Some(config) = state.config.lock().unwrap().as_mut() {
                    update.apply(config);
                }
            }
            if !forward {
                return;
            }
        }
        let event = crate::ipc::IpcEvent {
            event: event_type.clone(),
            payload: Some(event_payload),
        };

        if let Some(ref server) = *state.pipe_server.lock().unwrap() {
            if matches!(
                event_type.as_str(),
                "commandResult" | "webviewReady" | "reactReady"
            ) {
                // The answer to a host command (checked above) and the page readiness the DLL
                // waits on before navigating: neither may be dropped under queue pressure.
                server.send_event(event);
            } else {
                server.send_page_event(event);
            }
        } else {
            log::warn!(
                "WebView event accepted but pipe server is not initialized: event={}",
                event_type
            );
        }
    } else {
        log::warn!(
            "Failed to parse WebView payload as JSON: len={}",
            payload.len()
        );
    }
}

#[command]
pub fn get_config(state: tauri::State<AppState>) -> Option<Value> {
    let config = state.config.lock().unwrap().clone()?;
    let current = easy_busy_chat_ipc_protocol::plugin_csp::page_signature(
        config.web_plugin_settings.as_ref(),
    );
    let loaded = state.loaded_page_signature.lock().unwrap().clone();
    let mut value = serde_json::to_value(config).ok()?;
    // The page was served with another CSP or plugin URL (pluginUrl / cspSources changed):
    // it reloads once instead of loading the plugin under the old policy.
    if loaded.is_some_and(|loaded| loaded != current) {
        value["cspReloadRequired"] = Value::Bool(true);
    }
    Some(value)
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveCommandRequest {
    pub action: String,
    pub operation_id: String,
    pub payload: ResolveIdentityPayload,
}

#[cfg(test)]
pub(crate) fn resolve_contact_chat_blocking(
    config: Option<ChatConfig>,
    request: ResolveCommandRequest,
) -> serde_json::Value {
    resolve_contact_chat_with_control(
        config,
        request,
        std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
            std::time::Duration::from_secs(25),
        )),
    )
}

fn resolve_contact_chat_with_control(
    config: Option<ChatConfig>,
    request: ResolveCommandRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> serde_json::Value {
    let operation_id = request.operation_id.clone();
    let action = request.action.clone();
    let payload = request.payload;

    let Some(config) = config else {
        return command_failure(
            &operation_id,
            "ui_not_connected",
            "Easy Busy configuration is not available",
            None,
        );
    };

    let resolved = match EasyBusyApiClient::new_with_control(config, control) {
        Ok(client) => match action.as_str() {
            "ensureContact" => client.ensure_contact(&payload),
            "openChatByIdentity" => client.resolve_chat(&payload),
            _ => Err(crate::easybusy_api::ApiFailure {
                code: "api_validation_failed",
                message: "Unsupported identity command".to_string(),
                partial_result: None,
            }),
        },
        Err(error) => Err(error),
    };

    match resolved {
        Ok(result) => serde_json::json!({
            "operationId": operation_id,
            "success": true,
            "code": if action == "ensureContact" { "contact_resolved" } else { "chat_resolved" },
            "message": if action == "ensureContact" { "Contact resolved" } else { "Chat resolved" },
            "result": result,
        }),
        Err(error) => command_failure(
            &operation_id,
            error.code,
            &error.message,
            error.partial_result,
        ),
    }
}

pub(crate) async fn resolve_registered_contact_chat(
    app_handle: tauri::AppHandle,
    request: ResolveCommandRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> serde_json::Value {
    let operation_id = request.operation_id.clone();
    let action = request.action.clone();
    run_registered_api_operation(
        app_handle,
        operation_id,
        action,
        control,
        move |config, control| resolve_contact_chat_with_control(config, request.clone(), control),
    )
    .await
}

/// `webhook` pipe command (GetWebhook/SetWebhook/DeleteWebhook in the Native API).
#[derive(Clone, Debug)]
pub struct WebhookCommandRequest {
    pub operation_id: String,
    pub payload: WebhookPayload,
}

/// Native API operation name for a webhook payload (auth_error.action).
fn webhook_operation_action(payload: &WebhookPayload) -> &'static str {
    crate::easybusy_api::webhook_method(payload)
        .map(crate::easybusy_api::WebhookMethod::operation_action)
        .unwrap_or("webhook")
}

pub(crate) fn webhook_with_control(
    config: Option<ChatConfig>,
    request: WebhookCommandRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> serde_json::Value {
    let operation_id = request.operation_id;
    let Some(config) = config else {
        return command_failure(
            &operation_id,
            "ui_not_connected",
            "Easy Busy configuration is not available",
            None,
        );
    };
    match EasyBusyApiClient::new_with_control(config, control)
        .and_then(|client| client.webhook(&request.payload))
    {
        Ok(outcome) => serde_json::json!({
            "operationId": operation_id,
            "success": true,
            "code": outcome.code,
            "message": "Webhook operation completed",
            "result": outcome.result,
        }),
        Err(error) => command_failure(
            &operation_id,
            error.code,
            &error.message,
            error.partial_result,
        ),
    }
}

pub(crate) async fn run_registered_webhook(
    app_handle: tauri::AppHandle,
    request: WebhookCommandRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> serde_json::Value {
    let operation_id = request.operation_id.clone();
    let action = webhook_operation_action(&request.payload).to_string();
    run_registered_api_operation(
        app_handle,
        operation_id,
        action,
        control,
        move |config, control| webhook_with_control(config, request.clone(), control),
    )
    .await
}

/// Internal page -> host answer of `window.easybusyHostApi.applyDraft` (never sent to 1C).
pub(crate) const HOST_DRAFT_APPLIED: &str = "hostDraftApplied";
/// applyDraft results of the page plus the host-side outcomes.
const DRAFT_PAGE_STATES: [&str; 8] = [
    "busy",
    "not_supported",
    "shown",
    "not_open",
    "not_rendered",
    "unavailable",
    "error",
    "unknown",
];
const DRAFT_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const MAX_PAGE_ID_CHARS: usize = 256;
const MAX_PLUGIN_ERROR_MESSAGE_CHARS: usize = 500;

fn draft_ack(payload: &Value) -> Option<(String, String)> {
    let operation_id = payload.get("operationId")?.as_str()?.to_string();
    let page = payload
        .get("page")
        .and_then(Value::as_str)
        .filter(|page| DRAFT_PAGE_STATES.contains(page))
        .unwrap_or("unknown")
        .to_string();
    Some((operation_id, page))
}

/// JSON as a JavaScript expression; U+2028/U+2029 are escaped for older parsers.
fn js_literal(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Script evaluated in the page after a successful SetDraft. It calls
/// `window.easybusyHostApi.applyDraft({provider, accountId, chatId, text})` when the page
/// exposes it and answers with `hostDraftApplied {operationId, page}`.
pub(crate) fn apply_draft_script(operation_id: &str, arguments: &Value) -> String {
    host_api_script("applyDraft", operation_id, arguments)
}

/// `window.easybusyHostApi.<method>(arguments)` answered by `hostDraftApplied`.
pub(crate) fn host_api_script(method: &str, operation_id: &str, arguments: &Value) -> String {
    let id = js_literal(&Value::String(operation_id.to_string()));
    let arguments = js_literal(arguments);
    format!(
        "(async()=>{{const id={id};let page='unavailable';try{{const api=window.easybusyHostApi;\
if(api&&typeof api.{method}==='function'){{const r=await api.{method}({arguments});\
page=typeof r==='string'?r:'unknown';}}}}catch(e){{page='error';}}\
try{{window.easybusychat.postMessage({{event:'{HOST_DRAFT_APPLIED}',payload:{{operationId:id,page:page}}}});}}catch(e){{}}}})();"
    )
}

/// Whitelisted payloads of the page events added since 0.7.1; `None` for every other event.
pub(crate) fn sanitize_page_event(event: &str, payload: &Value) -> Option<Value> {
    let fields: &[(&str, usize)] = match event {
        "chat_closed" => &[
            ("provider", 64),
            ("accountId", MAX_PAGE_ID_CHARS),
            ("chatId", MAX_PAGE_ID_CHARS),
        ],
        "unread_changed" => &[
            ("reason", 64),
            ("provider", 64),
            ("accountId", MAX_PAGE_ID_CHARS),
            ("chatId", MAX_PAGE_ID_CHARS),
        ],
        "calls_changed" => &[("provider", 64), ("accountId", MAX_PAGE_ID_CHARS)],
        "microphone_unavailable" => &[("reason", 64)],
        "plugin_load_error" => &[("stage", 64), ("message", MAX_PLUGIN_ERROR_MESSAGE_CHARS)],
        "call_incoming"
        | "call_offer_closed"
        | "call_outgoing"
        | "call_answered"
        | "call_connected"
        | "call_ended"
        | "call_recording"
        | "call_summary"
        | "call_confirmation_closed" => &[
            ("callId", MAX_PAGE_ID_CHARS),
            ("offerId", MAX_PAGE_ID_CHARS),
            ("companyId", MAX_PAGE_ID_CHARS),
            ("contactName", 200),
            ("contactPhone", 64),
            ("messageId", MAX_PAGE_ID_CHARS),
            ("result", 64),
            ("reason", 64),
            ("source", 64),
            ("provider", 64),
            ("accountId", MAX_PAGE_ID_CHARS),
            ("chatId", MAX_PAGE_ID_CHARS),
            ("direction", 64),
            ("number", 64),
            ("name", 200),
            ("state", 64),
            ("error", 200),
            ("recordingState", 64),
            ("createdAt", 64),
            ("startedAt", 64),
            ("connectedAt", 64),
            ("endedAt", 64),
            ("expiresAt", 64),
        ],
        _ => return None,
    };
    let mut sanitized = serde_json::Map::new();
    for (key, max) in fields {
        if let Some(text) = clean_text(payload.get(*key), *max) {
            sanitized.insert(key.to_string(), Value::String(text));
        }
    }
    for key in ["answeredHere", "hasRecording"] {
        if let Some(flag) = payload.get(key).filter(|value| value.is_boolean()) {
            sanitized.insert(key.to_string(), flag.clone());
        }
    }
    for key in ["generation", "timestamp", "durationSec", "ringSec"] {
        if let Some(number) = payload.get(key).filter(|value| value.is_u64()) {
            sanitized.insert(key.to_string(), number.clone());
        }
    }
    Some(Value::Object(sanitized))
}

/// At most one providers fetch for `unread_changed` runs at a time; events arriving meanwhile
/// collapse into one trailing fetch carrying the newest event.
#[derive(Default)]
pub struct UnreadRefresh {
    in_flight: bool,
    pending: Option<Value>,
}

impl UnreadRefresh {
    /// Returns the payload to fetch for now, or `None` when a fetch is already running.
    pub fn begin(&mut self, payload: Value) -> Option<Value> {
        if self.in_flight {
            self.pending = Some(payload);
            return None;
        }
        self.in_flight = true;
        Some(payload)
    }

    /// Called after a fetch: the next coalesced payload, or `None` (and idle) when none waits.
    pub fn finish(&mut self) -> Option<Value> {
        let next = self.pending.take();
        if next.is_none() {
            self.in_flight = false;
        }
        next
    }
}

/// Adds the counts (same shape as the GetUnreadCounts result) or `countsError`.
pub(crate) fn enrich_unread_changed(
    mut payload: Value,
    counts: Result<Value, crate::easybusy_api::ApiFailure>,
) -> Value {
    if !payload.is_object() {
        payload = serde_json::json!({});
    }
    match counts {
        Ok(counts) => {
            for key in ["totalUnreadChatCount", "providers", "accounts"] {
                payload[key] = counts.get(key).cloned().unwrap_or(Value::Null);
            }
        }
        Err(error) => payload["countsError"] = Value::String(error.code.to_string()),
    }
    payload
}

fn schedule_unread_refresh(app_handle: &tauri::AppHandle, payload: Value) {
    let Some(first) = app_handle
        .state::<AppState>()
        .unread_refresh
        .lock()
        .unwrap()
        .begin(payload)
    else {
        log::debug!("unread_changed coalesced into the running providers fetch");
        return;
    };
    let app = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut next = Some(first);
        let fetch = |config: Option<ChatConfig>| match config {
            Some(config) => EasyBusyApiClient::new_with_control(
                config,
                std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
                    std::time::Duration::from_secs(15),
                )),
            )
            .and_then(|client| client.unread_counts()),
            None => Err(crate::easybusy_api::ApiFailure {
                code: "ui_not_connected",
                message: "Easy Busy configuration is not available".to_string(),
                partial_result: None,
            }),
        };
        let is_unauthorized = |counts: &Result<Value, ApiFailure>| {
            counts
                .as_ref()
                .is_err_and(|error| error.code == "api_unauthorized")
        };
        while let Some(payload) = next {
            let config = app.state::<AppState>().config.lock().unwrap().clone();
            let rejected = config.as_ref().map(|config| config.access_token.clone());
            let mut counts = fetch(config);
            // Same as the API commands: one automatic refresh and one retry.
            if is_unauthorized(&counts)
                && rejected.is_some_and(|rejected| auto_refresh_after_unauthorized(&app, &rejected))
            {
                counts = fetch(app.state::<AppState>().config.lock().unwrap().clone());
            }
            let unauthorized = is_unauthorized(&counts);
            crate::ipc::send_event_to_dll(
                &app,
                crate::ipc::IpcEvent {
                    event: "unread_changed".to_string(),
                    payload: Some(enrich_unread_changed(payload, counts)),
                },
            );
            if unauthorized {
                let failed = command_failure("", "api_unauthorized", "", None);
                if let Some(event) = auth_error_event(&failed, "unreadChanged") {
                    crate::ipc::send_event_to_dll(&app, event);
                }
            }
            next = app
                .state::<AppState>()
                .unread_refresh
                .lock()
                .unwrap()
                .finish();
        }
    });
}

/// `getUnreadCounts` and `setDraft` pipe commands (0.7.1).
#[derive(Clone, Debug)]
pub enum HostApiCommand {
    UnreadCounts,
    SetDraft(DraftPayload),
    /// Prototype: opens the plugin's call confirmation; no API request.
    StartCall(Value),
}

#[derive(Clone, Debug)]
pub struct HostApiRequest {
    pub operation_id: String,
    pub command: HostApiCommand,
}

impl HostApiRequest {
    /// Parses the pipe payload; the error is the commandResult to send back.
    pub fn parse(action: &str, operation_id: String, payload: Value) -> Result<Self, Value> {
        let command = match action {
            "getUnreadCounts" => HostApiCommand::UnreadCounts,
            "setDraft" => match serde_json::from_value(payload) {
                Ok(payload) => HostApiCommand::SetDraft(payload),
                Err(_) => {
                    return Err(command_failure(
                        &operation_id,
                        "api_validation_failed",
                        "Invalid draft payload",
                        None,
                    ))
                }
            },
            "startCall" => HostApiCommand::StartCall(payload),
            _ => {
                return Err(command_failure(
                    &operation_id,
                    "api_validation_failed",
                    "Unsupported command",
                    None,
                ))
            }
        };
        Ok(Self {
            operation_id,
            command,
        })
    }

    fn operation_action(&self) -> &'static str {
        match self.command {
            HostApiCommand::UnreadCounts => "getUnreadCounts",
            HostApiCommand::SetDraft(_) => "setDraft",
            HostApiCommand::StartCall(_) => "startCall",
        }
    }
}

/// The API part of getUnreadCounts/setDraft (no page interaction).
pub(crate) fn host_api_with_control(
    config: Option<ChatConfig>,
    request: &HostApiRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> Value {
    let operation_id = &request.operation_id;
    let Some(config) = config else {
        return command_failure(
            operation_id,
            "ui_not_connected",
            "Easy Busy configuration is not available",
            None,
        );
    };
    let client = match EasyBusyApiClient::new_with_control(config, control) {
        Ok(client) => client,
        Err(error) => {
            return command_failure(
                operation_id,
                error.code,
                &error.message,
                error.partial_result,
            )
        }
    };
    let outcome = match &request.command {
        // Done by the page, see run_registered_host_api.
        HostApiCommand::StartCall(_) => Ok(("call_pending", "Call requested", Value::Null)),
        HostApiCommand::UnreadCounts => client
            .unread_counts()
            .map(|result| ("unread_counts_loaded", "Unread counts loaded", result)),
        HostApiCommand::SetDraft(payload) => client.set_draft(payload).map(|outcome| {
            let message = if outcome.code == "draft_cleared" {
                "Draft cleared"
            } else {
                "Draft saved"
            };
            (outcome.code, message, outcome.result)
        }),
    };
    match outcome {
        Ok((code, message, result)) => serde_json::json!({
            "operationId": operation_id,
            "success": true,
            "code": code,
            "message": message,
            "result": result,
        }),
        Err(error) => command_failure(
            operation_id,
            error.code,
            &error.message,
            error.partial_result,
        ),
    }
}

/// Hands a saved/cleared draft to the loaded page. Returns (pageNotified, page).
fn notify_page_of_draft(
    app_handle: &tauri::AppHandle,
    operation_id: &str,
    payload: &DraftPayload,
) -> (bool, String) {
    let state = app_handle.state::<AppState>();
    if !state.page_ready.load(std::sync::atomic::Ordering::Acquire) {
        return (false, "not_loaded".to_string());
    }
    let script = apply_draft_script(operation_id, &payload.page_arguments());
    match run_page_script(app_handle, operation_id, script) {
        Some(page) => (
            matches!(page.as_str(), "shown" | "not_open" | "not_rendered"),
            page,
        ),
        None => (false, "no_response".to_string()),
    }
}

/// Evaluates a `host_api_script` and waits for the page's short answer.
fn run_page_script(
    app_handle: &tauri::AppHandle,
    operation_id: &str,
    script: String,
) -> Option<String> {
    let state = app_handle.state::<AppState>();
    let (sender, receiver) = std::sync::mpsc::channel();
    state
        .draft_acks
        .lock()
        .unwrap()
        .insert(operation_id.to_string(), sender);
    let app = app_handle.clone();
    let scheduled = app_handle.run_on_main_thread(move || match app.get_webview_window("main") {
        Some(window) => {
            if window.eval(&script).is_err() {
                log::warn!("page script could not be evaluated");
            }
        }
        None => log::warn!("page script skipped: main window is unavailable"),
    });
    let page = if scheduled.is_ok() {
        receiver.recv_timeout(DRAFT_ACK_TIMEOUT).ok()
    } else {
        None
    };
    state.draft_acks.lock().unwrap().remove(operation_id);
    page
}

fn start_call_in_page(
    app_handle: &tauri::AppHandle,
    operation_id: &str,
    arguments: &Value,
) -> Value {
    let script = host_api_script("startCall", operation_id, arguments);
    let page = if app_handle
        .state::<AppState>()
        .page_ready
        .load(std::sync::atomic::Ordering::Acquire)
    {
        run_page_script(app_handle, operation_id, script)
    } else {
        Some("not_rendered".to_string())
    };
    let (code, message) = match page.as_deref() {
        Some("shown") => {
            return serde_json::json!({
                "operationId": operation_id,
                "success": true,
                "code": "call_confirmation_shown",
                "message": "The plugin asks the user to start the call",
                "result": {},
            })
        }
        Some("busy") => ("call_busy", "Another call is active"),
        Some("unavailable") => (
            "calls_unavailable",
            "Calls are not enabled for this account",
        ),
        Some("not_supported") => (
            "calls_not_supported",
            "The loaded web plugin or view cannot start calls",
        ),
        Some("not_rendered") => ("page_not_ready", "The chat page is not ready"),
        _ => ("call_failed", "The page did not start the call"),
    };
    command_failure(operation_id, code, message, None)
}

pub(crate) async fn run_registered_host_api(
    app_handle: tauri::AppHandle,
    request: HostApiRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> Value {
    let operation_id = request.operation_id.clone();
    let action = request.operation_action().to_string();
    let notify_app = app_handle.clone();
    run_registered_api_operation(
        app_handle,
        operation_id,
        action,
        control,
        move |config, control| {
            if let HostApiCommand::StartCall(arguments) = &request.command {
                return start_call_in_page(&notify_app, &request.operation_id, arguments);
            }
            let mut response = host_api_with_control(config, &request, control);
            if let (HostApiCommand::SetDraft(payload), Some(true)) = (
                &request.command,
                response.get("success").and_then(Value::as_bool),
            ) {
                let (notified, page) =
                    notify_page_of_draft(&notify_app, &request.operation_id, payload);
                response["result"]["pageNotified"] = Value::Bool(notified);
                response["result"]["page"] = Value::String(page);
            }
            response
        },
    )
    .await
}

/// Events that only this process generates; a page message with such a name is dropped.
pub(crate) const INTERNAL_EVENTS: [&str; 1] = ["token_refreshed"];
const MAX_EVENT_METADATA_KEYS: usize = 100;

/// `chatOpened` / `chat_action` may carry `metadata` (0.8.0): an object of string values with
/// at most 100 keys. Anything else is removed; the rest of the payload is untouched.
pub(crate) fn sanitize_event_metadata(event: &str, payload: &mut Value) {
    if !matches!(event, "chatOpened" | "chat_action") {
        return;
    }
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    let valid = object.get("metadata").is_none_or(|metadata| {
        metadata.as_object().is_some_and(|map| {
            map.len() <= MAX_EVENT_METADATA_KEYS && map.values().all(Value::is_string)
        })
    });
    if !valid {
        object.remove("metadata");
    }
}

/// `chatOperation` pipe command (0.8.0 metadata, assignment, tag, user and read operations).
#[derive(Clone, Debug)]
pub struct ChatOpRequest {
    pub operation_id: String,
    pub payload: ChatOpPayload,
}

pub(crate) fn chat_op_with_control(
    config: Option<ChatConfig>,
    request: &ChatOpRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> Value {
    let operation_id = &request.operation_id;
    let Some(config) = config else {
        return command_failure(
            operation_id,
            "ui_not_connected",
            "Easy Busy configuration is not available",
            None,
        );
    };
    match EasyBusyApiClient::new_with_control(config, control)
        .and_then(|client| client.chat_operation(&request.payload))
    {
        Ok(outcome) => serde_json::json!({
            "operationId": operation_id,
            "success": true,
            "code": outcome.code,
            "message": outcome.message,
            "result": outcome.result,
        }),
        Err(error) => command_failure(
            operation_id,
            error.code,
            &error.message,
            error.partial_result,
        ),
    }
}

pub(crate) async fn run_registered_chat_op(
    app_handle: tauri::AppHandle,
    request: ChatOpRequest,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> Value {
    let operation_id = request.operation_id.clone();
    let action = crate::easybusy_api::CHAT_OPS
        .iter()
        .find(|op| **op == request.payload.op)
        .copied()
        .unwrap_or("chatOperation")
        .to_string();
    run_registered_api_operation(
        app_handle,
        operation_id,
        action,
        control,
        move |config, control| chat_op_with_control(config, &request, control),
    )
    .await
}

const AUTO_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `token_refreshed` to the DLL: the one place a token deliberately leaves the component.
/// The pipe writer logs only the event name.
pub(crate) fn token_refreshed_event(
    tokens: &RefreshedTokens,
    source: &str,
) -> crate::ipc::IpcEvent {
    let mut payload = serde_json::json!({
        "accessToken": tokens.access_token,
        "source": source,
    });
    if let Some(refresh_token) = &tokens.refresh_token {
        payload["refreshToken"] = Value::String(refresh_token.clone());
    }
    crate::ipc::IpcEvent {
        event: "token_refreshed".to_string(),
        payload: Some(payload),
    }
}

/// The page update of SetAccessToken: `window.setAccessToken(token)` (no remount).
pub(crate) fn set_access_token_script(token: &str) -> String {
    let token = js_literal(&Value::String(token.to_string()));
    format!(
        "(async()=>{{try{{if(typeof window.setAccessToken==='function'){{await window.setAccessToken({token});}}}}catch(e){{}}}})();"
    )
}

/// Applies a refreshed access token exactly like setAccessToken (config, accepted rotated
/// token for a later setConfig, live page) and reports it to the DLL.
fn apply_refreshed_token(
    app: &tauri::AppHandle,
    tokens: &RefreshedTokens,
    source: &str,
) -> Result<(), ApiFailure> {
    let state = app.state::<AppState>();
    {
        let mut config = state.config.lock().unwrap();
        let config = config.as_mut().ok_or_else(|| ApiFailure {
            code: "ui_not_connected",
            message: "Easy Busy configuration is not available".to_string(),
            partial_result: None,
        })?;
        config.access_token = tokens.access_token.clone();
        *state.rotated_token.lock().unwrap() = Some(crate::RotatedAccessToken::for_config(config));
    }
    let script = set_access_token_script(&tokens.access_token);
    let window_app = app.clone();
    let scheduled = app.run_on_main_thread(move || {
        if let Some(window) = window_app.get_webview_window("main") {
            if window.eval(&script).is_err() {
                log::warn!("setAccessToken after refresh could not be evaluated");
            }
        }
    });
    if scheduled.is_err() {
        log::warn!("setAccessToken after refresh could not be scheduled");
    }
    crate::ipc::send_event_to_dll(app, token_refreshed_event(tokens, source));
    Ok(())
}

/// Calls the refresh endpoint with the current configuration and applies the result.
fn refresh_and_apply(
    app: &tauri::AppHandle,
    credentials: &RefreshCredentials,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
    source: &str,
) -> Result<Option<String>, crate::token_refresh::RefreshError> {
    use crate::token_refresh::RefreshError;
    let config = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| ApiFailure {
            code: "ui_not_connected",
            message: "Easy Busy configuration is not available".to_string(),
            partial_result: None,
        })
        .map_err(RefreshError::from)?;
    let tokens = EasyBusyApiClient::new_with_control(config, control)
        .and_then(|client| client.refresh_access_token(credentials))
        .map_err(RefreshError::from)?;
    if let Err(error) = apply_refreshed_token(app, &tokens, source) {
        // The old refresh token is spent: 1C must still store the rotated one.
        crate::ipc::send_event_to_dll(app, token_refreshed_event(&tokens, source));
        return Err(RefreshError {
            failure: error,
            rotated_refresh_token: tokens.refresh_token.clone(),
        });
    }
    Ok(tokens.refresh_token)
}

fn current_access_token(app: &tauri::AppHandle) -> Option<String> {
    app.state::<AppState>()
        .config
        .lock()
        .unwrap()
        .as_ref()
        .map(|config| config.access_token.clone())
}

/// One automatic refresh after `api_unauthorized` for `rejected` (single-flight, at most once
/// per 60 s). True when the caller should retry once because the token is now different.
pub(crate) fn auto_refresh_after_unauthorized(app: &tauri::AppHandle, rejected: &str) -> bool {
    let state = app.state::<AppState>();
    if !state.refresher.has_credentials() {
        return false;
    }
    let changed = || current_access_token(app).is_some_and(|token| token != rejected);
    let outcome =
        state
            .refresher
            .refresh_auto(std::time::Instant::now(), &changed, |credentials| {
                refresh_and_apply(
                    app,
                    credentials,
                    std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
                        AUTO_REFRESH_TIMEOUT,
                    )),
                    "auto",
                )
            });
    log::info!("Automatic access token refresh: {outcome:?}");
    matches!(
        outcome,
        crate::token_refresh::AutoRefresh::Refreshed
            | crate::token_refresh::AutoRefresh::TokenChanged
    )
}

/// `auth_error` of a failed RefreshAccessToken (`source: "refresh"`).
pub(crate) fn refresh_auth_error_event(
    code: &str,
    api_code: Option<&Value>,
) -> crate::ipc::IpcEvent {
    let mut payload = serde_json::json!({
        "source": "refresh",
        "code": code,
        "action": "refreshAccessToken",
    });
    if let Some(api_code) = api_code.filter(|value| value.is_string()) {
        payload["apiCode"] = api_code.clone();
    }
    crate::ipc::IpcEvent {
        event: "auth_error".to_string(),
        payload: Some(payload),
    }
}

/// commandResult of a manual refresh. Never contains a token.
pub(crate) fn manual_refresh_response(
    operation_id: &str,
    outcome: Result<crate::token_refresh::Refreshed, ApiFailure>,
) -> Value {
    match outcome {
        Ok(refreshed) => serde_json::json!({
            "operationId": operation_id,
            "success": true,
            "code": "access_token_refreshed",
            "message": "Access token refreshed and applied",
            "result": {"refreshRotated": refreshed.refresh_rotated, "source": "manual"},
        }),
        Err(error) => {
            let code = match error.code {
                "refresh_token_not_set" | "api_cancelled" | "api_timeout" | "ui_not_connected" => {
                    error.code
                }
                _ => "token_refresh_failed",
            };
            command_failure(operation_id, code, &error.message, error.partial_result)
        }
    }
}

/// `refreshAccessToken` pipe command (RefreshAccessToken / BeginRefreshAccessToken).
pub(crate) async fn run_registered_refresh(
    app_handle: tauri::AppHandle,
    operation_id: String,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
) -> Value {
    let app = app_handle.clone();
    let id = operation_id.clone();
    let response = match tauri::async_runtime::spawn_blocking(move || {
        // Bounded by the operation's deadline and cancel while another refresh runs.
        let outcome = app
            .state::<AppState>()
            .refresher
            .refresh_manual_with_control(&control, |credentials| {
                refresh_and_apply(&app, credentials, control.clone(), "manual")
            });
        manual_refresh_response(&id, outcome)
    })
    .await
    {
        Ok(response) => response,
        Err(_) => command_failure(
            &operation_id,
            "token_refresh_failed",
            "Token refresh worker failed",
            None,
        ),
    };
    app_handle
        .state::<AppState>()
        .api_operations
        .lock()
        .unwrap()
        .finish(&operation_id);
    if response.get("success") == Some(&Value::Bool(false)) {
        let code = response
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("token_refresh_failed");
        let api_code = response
            .get("result")
            .and_then(|result| result.get("apiCode"));
        crate::ipc::send_event_to_dll(&app_handle, refresh_auth_error_event(code, api_code));
    }
    response
}

/// `auth_error` event for a failed API commandResult with code `api_unauthorized`.
pub(crate) fn auth_error_event(response: &Value, action: &str) -> Option<crate::ipc::IpcEvent> {
    (response.get("success") == Some(&Value::Bool(false))
        && response.get("code").and_then(Value::as_str) == Some("api_unauthorized"))
    .then(|| crate::ipc::IpcEvent {
        event: "auth_error".to_string(),
        payload: Some(serde_json::json!({
            "source": "api",
            "code": "api_unauthorized",
            "status": 401,
            "action": action,
        })),
    })
}

/// Runs a registered API operation on the blocking pool once config is available, frees the
/// registry slot and, for HTTP 401, also emits `auth_error` to the DLL.
async fn run_registered_api_operation<F>(
    app_handle: tauri::AppHandle,
    operation_id: String,
    action: String,
    control: std::sync::Arc<crate::easybusy_api::OperationControl>,
    run: F,
) -> serde_json::Value
where
    F: Fn(Option<ChatConfig>, std::sync::Arc<crate::easybusy_api::OperationControl>) -> Value
        + Send
        + 'static,
{
    let config_source = app_handle.clone();
    let response = match tauri::async_runtime::spawn_blocking(move || {
        // Identity commands no longer wait for the chat plugin, so they can arrive right after
        // setConfig, which is applied on the main thread. Give it a short window to land.
        let mut config = None;
        for _ in 0..100 {
            config = config_source
                .state::<AppState>()
                .config
                .lock()
                .unwrap()
                .clone();
            if config.is_some() || control.checkpoint().is_err() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let rejected = config.as_ref().map(|config| config.access_token.clone());
        let response = run(config, control.clone());
        // 0.8.0: with a refresh token, one automatic refresh and one retry.
        if is_unauthorized(&response) {
            if let Some(rejected) = rejected {
                if auto_refresh_after_unauthorized(&config_source, &rejected)
                    && control.checkpoint().is_ok()
                {
                    let config = config_source
                        .state::<AppState>()
                        .config
                        .lock()
                        .unwrap()
                        .clone();
                    return run(config, control);
                }
            }
        }
        response
    })
    .await
    {
        Ok(response) => response,
        Err(_) => command_failure(
            &operation_id,
            "api_server_error",
            "Easy Busy API worker failed",
            Some(serde_json::json!({"outcomeUnknown":true})),
        ),
    };
    app_handle
        .state::<AppState>()
        .api_operations
        .lock()
        .unwrap()
        .finish(&operation_id);
    if let Some(event) = auth_error_event(&response, &action) {
        crate::ipc::send_event_to_dll(&app_handle, event);
    }
    response
}

fn is_unauthorized(response: &Value) -> bool {
    response.get("success") == Some(&Value::Bool(false))
        && response.get("code").and_then(Value::as_str) == Some("api_unauthorized")
}

pub(crate) fn command_failure(
    operation_id: &str,
    code: &str,
    message: &str,
    result: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut response = serde_json::json!({
        "operationId": operation_id,
        "success": false,
        "code": code,
        "message": message,
    });
    if let Some(result) = result {
        response["result"] = result;
    }
    response
}

#[cfg(test)]
mod readiness_contract {
    use serde_json::json;

    const FRONTEND: &str = include_str!("../frontend/index.html");

    #[test]
    fn missing_config_returns_correlated_failure_without_network() {
        let request = serde_json::from_value(json!({
            "action":"ensureContact", "operationId":"unconfigured-operation",
            "payload":{"provider":"telegram","accountId":"account","identity":{"type":"phone","value":"+380501234567"}}
        })).unwrap();
        let response = super::resolve_contact_chat_blocking(None, request);
        assert_eq!(response["operationId"], "unconfigured-operation");
        assert_eq!(response["success"], false);
        assert_eq!(response["code"], "ui_not_connected");
    }

    #[test]
    fn chat_action_copies_outer_req_id_into_payload() {
        let message = json!({
            "event": "chat_action",
            "reqId": 42,
            "payload": {
                "actionId": "view_contact",
                "chatId": "chat-1"
            }
        });

        let payload = super::event_payload_from_webview_message(&message);

        assert_eq!(payload["actionId"], "view_contact");
        assert_eq!(payload["chatId"], "chat-1");
        assert_eq!(payload["reqId"], 42);
    }

    #[test]
    fn payload_req_id_is_not_overwritten() {
        let message = json!({
            "event": "chat_action",
            "reqId": 42,
            "payload": {
                "actionId": "view_contact",
                "reqId": 7
            }
        });

        let payload = super::event_payload_from_webview_message(&message);

        assert_eq!(payload["reqId"], 7);
    }

    #[test]
    fn page_invokes_only_the_two_permitted_commands() {
        // Identity commands come over the pipe only; the page has no API bridge of its own.
        assert!(!FRONTEND.contains("host_command"));
        assert!(!FRONTEND.contains("resolve_contact_chat"));
        let mut invoked: Vec<&str> = FRONTEND
            .split(".invoke('")
            .skip(1)
            .filter_map(|rest| rest.split('\'').next())
            .collect();
        invoked.sort_unstable();
        invoked.dedup();
        assert_eq!(invoked, ["get_config", "on_webview_message"]);

        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        assert_eq!(
            capability["permissions"],
            json!(["allow-on-webview-message", "allow-get-config"]),
            "no core window/event/menu/tray permissions for the remote plugin"
        );
    }

    #[test]
    fn page_command_results_are_accepted_only_for_page_operations() {
        use crate::ipc::{ConfigUpdate, PageOperation, PageOperations};
        let mut operations = PageOperations::default();
        let update = ConfigUpdate::WebPluginSettings(json!({"lang":"en-US"}));
        let expect = |operations: &mut PageOperations, id: &str, forward| {
            operations.expect(
                id.into(),
                PageOperation {
                    forward,
                    on_success: Some(update.clone()),
                },
            )
        };
        assert!(super::accept_page_command_result(
            &mut operations,
            &json!({"operationId":"op-1c","success":true})
        )
        .is_none());

        expect(&mut operations, "op-ok", true);
        assert_eq!(
            super::accept_page_command_result(
                &mut operations,
                &json!({"operationId":"op-ok","success":true,"code":"command_applied"})
            ),
            Some((true, Some(update.clone())))
        );
        assert!(
            super::accept_page_command_result(
                &mut operations,
                &json!({"operationId":"op-ok","success":true})
            )
            .is_none(),
            "replayed result"
        );

        // A rejected value is reported to 1C but never stored.
        expect(&mut operations, "op-bad", true);
        assert_eq!(
            super::accept_page_command_result(
                &mut operations,
                &json!({"operationId":"op-bad","success":false,"code":"command_failed"})
            ),
            Some((true, None))
        );

        // Internal id: stored, not forwarded.
        expect(&mut operations, "ui-internal-1", false);
        assert_eq!(
            super::accept_page_command_result(
                &mut operations,
                &json!({"operationId":"ui-internal-1","success":true})
            ),
            Some((false, Some(update)))
        );
        assert!(
            super::accept_page_command_result(&mut operations, &json!({"success":true})).is_none()
        );
    }

    #[test]
    fn page_load_resets_readiness() {
        use std::sync::atomic::Ordering;
        let state = crate::AppState::new(
            easy_busy_chat_ipc_protocol::auth_profile::AuthProfile::for_context("a", "c", "t"),
            "pipe".into(),
        );
        state.page_ready.store(true, Ordering::Release);
        super::page_load_started(&state);
        assert!(!state.page_ready.load(Ordering::Acquire));
    }

    #[test]
    fn page_message_limit_stays_far_below_the_pipe_frame() {
        const _: () = assert!(super::MAX_PAGE_MESSAGE_BYTES * 2 < 1024 * 1024);
        let source = include_str!("commands.rs");
        let start = source.find("pub fn on_webview_message").unwrap();
        let body = &source[start..];
        assert!(
            body.find("MAX_PAGE_MESSAGE_BYTES").unwrap()
                < body.find("serde_json::from_str").unwrap(),
            "checked before parsing"
        );
    }

    #[test]
    fn config_ready_only_announces_webview_readiness() {
        let start = FRONTEND.find("window.onConfigReady").unwrap();
        let end = FRONTEND[start..].find("window.hostNavigating").unwrap() + start;
        let block = &FRONTEND[start..end];

        assert!(block.contains("postHostEvent('webviewReady'"));
        assert!(!block.contains("postHostEvent('browserReady'"));
        assert!(!block.contains("postHostEvent('reactReady'"));
    }

    #[test]
    fn react_ready_is_emitted_after_render_call() {
        let render = FRONTEND
            .find("window.renderChatsApp('chat_container'")
            .unwrap();
        let ready = FRONTEND.find("postHostEvent('reactReady'").unwrap();

        assert!(ready > render);
        assert!(FRONTEND.contains("disableBrowserNotifications: chatSettings.muted"));
    }

    #[test]
    fn open_chat_callback_emits_matching_selection() {
        let start = FRONTEND.find("onOpenChat: async function").unwrap();
        let end = FRONTEND[start..].find("function showMessage").unwrap() + start;
        let block = &FRONTEND[start..end];

        assert!(block.contains("postHostEvent('chatOpened'"));
        assert!(block.contains("provider:"));
        assert!(block.contains("accountId:"));
        assert!(block.contains("chatId:"));
    }

    #[test]
    fn frontend_exposes_runtime_chat_action_settings() {
        assert!(FRONTEND.contains("var chatActionSettings ="));
        assert!(FRONTEND.contains("window.setChatMenuActions = function (actions)"));
        assert!(FRONTEND.contains("view_contact"));
        assert!(FRONTEND.contains("create_opportunity"));
    }

    #[test]
    fn open_chat_applies_current_action_settings() {
        let start = FRONTEND.find("onOpenChat: async function").unwrap();
        let end = FRONTEND[start..].find("function showMessage").unwrap() + start;
        let block = &FRONTEND[start..end];

        assert!(block.contains("applyChatActionSettings("));
        assert!(FRONTEND.contains("actionSetting.label"));
        assert!(FRONTEND.contains("actionSetting.description"));
    }

    #[test]
    fn configured_chat_actions_are_applied_before_first_render() {
        let start = FRONTEND.find("function loadConfigAndInit()").unwrap();
        let end = FRONTEND[start..].find("window.onConfigReady").unwrap() + start;
        let block = &FRONTEND[start..end];

        let apply = block
            .find("window.setChatMenuActions(config.chatMenuActions)")
            .expect("configured chat actions must be applied during config loading");
        let initialize = block
            .find("initializeChat()")
            .expect("config loading must initialize the chat");

        assert!(apply < initialize);
    }

    #[test]
    fn web_plugin_settings_are_applied_before_first_render_and_updated_in_place() {
        let start = FRONTEND.find("function loadConfigAndInit()").unwrap();
        let end = FRONTEND[start..].find("window.onConfigReady").unwrap() + start;
        let block = &FRONTEND[start..end];
        let apply = block
            .find("window.setWebPluginSettings(config.webPluginSettings)")
            .expect("stored settings must be applied during config loading");
        assert!(apply < block.find("initializeChat()").unwrap());

        let start = FRONTEND
            .find("window.setWebPluginSettings = function")
            .unwrap();
        let end = FRONTEND[start..].find("window.setMutedState").unwrap() + start;
        let update = &FRONTEND[start..end];
        assert!(update.contains("renderPlugin(lastRenderSelection)"));
        assert!(!update.contains("unmountChatsApp"));
        assert!(!update.contains("initializeChat("));
        assert!(FRONTEND.contains("theme: pluginTheme"));
    }

    #[test]
    fn auth_error_event_is_built_only_for_unauthorized_failures() {
        let failed = super::command_failure("op-1", "api_unauthorized", "HTTP 401", None);
        let event = super::auth_error_event(&failed, "ensureContact").unwrap();
        assert_eq!(event.event, "auth_error");
        assert_eq!(
            event.payload.unwrap(),
            json!({"source":"api","code":"api_unauthorized","status":401,"action":"ensureContact"})
        );
        assert!(super::auth_error_event(
            &super::command_failure("op-1", "api_forbidden", "HTTP 403", None),
            "ensureContact"
        )
        .is_none());
        assert!(super::auth_error_event(
            &json!({"operationId":"op-1","success":true,"code":"api_unauthorized"}),
            "webhook"
        )
        .is_none());
    }

    #[test]
    fn webhook_operation_action_follows_native_api_names() {
        for (method, action) in [
            ("GET", "getWebhook"),
            ("POST", "setWebhook"),
            ("delete", "deleteWebhook"),
            ("PUT", "webhook"),
        ] {
            let payload: crate::easybusy_api::WebhookPayload =
                serde_json::from_value(json!({"method": method, "accountId": ""})).unwrap();
            assert_eq!(super::webhook_operation_action(&payload), action);
        }
    }

    #[test]
    fn webhook_without_config_fails_without_network() {
        let request = super::WebhookCommandRequest {
            operation_id: "op-webhook".into(),
            payload: serde_json::from_value(json!({"method":"GET"})).unwrap(),
        };
        let response = super::webhook_with_control(
            None,
            request,
            std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
                std::time::Duration::from_secs(1),
            )),
        );
        assert_eq!(response["operationId"], "op-webhook");
        assert_eq!(response["code"], "ui_not_connected");
    }

    #[test]
    fn webhook_invalid_url_fails_validation_before_network() {
        // apiBaseUrl is a reserved non-resolvable host; validation must reject first.
        let config: crate::ChatConfig = serde_json::from_value(json!({
            "companyId": "company", "accessToken": "token", "apiBaseUrl": "https://api.invalid"
        }))
        .unwrap();
        let request = super::WebhookCommandRequest {
            operation_id: "op-webhook".into(),
            payload: serde_json::from_value(
                json!({"method":"POST","accountId":"","url":"http://hooks.example.test/x","bearerToken":"hook-secret"}),
            )
            .unwrap(),
        };
        let response = super::webhook_with_control(
            Some(config),
            request,
            std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
                std::time::Duration::from_secs(1),
            )),
        );
        assert_eq!(response["success"], false);
        assert_eq!(response["code"], "api_validation_failed");
        assert!(!response.to_string().contains("hook-secret"));
    }

    #[test]
    fn new_0_7_events_are_whitelisted() {
        let source = include_str!("commands.rs");
        let start = source.find("let event_whitelist = [").unwrap();
        let end = source[start..].find("];").unwrap() + start;
        let list = &source[start..end];
        assert!(list.contains("\"chat_actions_request\""));
        assert!(list.contains("\"auth_error\""));
        for event in ["chat_closed", "plugin_load_error", "unread_changed"] {
            assert!(list.contains(&format!("\"{event}\"")), "{event}");
        }
    }

    #[test]
    fn page_events_keep_only_whitelisted_clean_fields() {
        let closed = super::sanitize_page_event(
            "chat_closed",
            &json!({"provider":"Telegram","accountId":"acc","chatId":42,"generation":3,
                    "href":"https://x/#token=secret","accessToken":"secret","timestamp":1}),
        )
        .unwrap();
        assert_eq!(
            closed,
            json!({"provider":"Telegram","accountId":"acc","chatId":"42","generation":3,"timestamp":1})
        );
        let long = format!("bad\u{0}\n{}", "x".repeat(600));
        let error = super::sanitize_page_event(
            "plugin_load_error",
            &json!({"stage":"loader","message":long,"stack":"secret"}),
        )
        .unwrap();
        assert_eq!(error["stage"], "loader");
        let message = error["message"].as_str().unwrap();
        assert_eq!(message.chars().count(), 500);
        assert!(message.starts_with("badxxx"));
        assert!(error.get("stack").is_none());
        let unread = super::sanitize_page_event(
            "unread_changed",
            &json!({"reason":"notification","provider":"Telegram","accountId":"a","chatId":"1",
                    "totalUnreadChatCount":999,"accounts":["forged"]}),
        )
        .unwrap();
        assert_eq!(
            unread,
            json!({"reason":"notification","provider":"Telegram","accountId":"a","chatId":"1"}),
            "counts can only come from the host fetch"
        );
        let calls = super::sanitize_page_event(
            "calls_changed",
            &json!({"provider":"Telegram","accountId":"a","name":"caller","generation":2}),
        );
        assert_eq!(
            calls,
            Some(json!({"provider":"Telegram","accountId":"a","generation":2}))
        );
        let microphone = super::sanitize_page_event(
            "microphone_unavailable",
            &json!({"reason":"denied","message":"x","timestamp":5}),
        );
        assert_eq!(microphone, Some(json!({"reason":"denied","timestamp":5})));
        assert!(super::sanitize_page_event("chatOpened", &json!({})).is_none());
    }

    #[test]
    fn unread_changed_is_enriched_with_counts_or_counts_error() {
        let counts = json!({"totalUnreadChatCount":2,"providers":[{"provider":"Telegram","totalUnreadChatCount":2}],
                            "accounts":[{"provider":"Telegram","accountId":"a","unreadChatCount":2}]});
        let event =
            json!({"reason":"chat_opened","provider":"Telegram","accountId":"a","chatId":"1"});
        let enriched = super::enrich_unread_changed(event.clone(), Ok(counts.clone()));
        assert_eq!(enriched["reason"], "chat_opened");
        assert_eq!(enriched["totalUnreadChatCount"], 2);
        assert_eq!(enriched["accounts"], counts["accounts"]);
        assert_eq!(enriched["providers"], counts["providers"]);
        assert!(enriched.get("countsError").is_none());
        let failed = super::enrich_unread_changed(
            event,
            Err(crate::easybusy_api::ApiFailure {
                code: "api_unauthorized",
                message: "x".into(),
                partial_result: None,
            }),
        );
        assert_eq!(failed["countsError"], "api_unauthorized");
        assert!(failed.get("totalUnreadChatCount").is_none());
        assert!(failed.get("accounts").is_none());
    }

    #[test]
    fn unread_refresh_runs_one_fetch_and_coalesces_bursts() {
        let mut refresh = super::UnreadRefresh::default();
        assert_eq!(refresh.begin(json!(1)), Some(json!(1)));
        for n in 2..=5 {
            assert_eq!(refresh.begin(json!(n)), None, "fetch already in flight");
        }
        // One trailing fetch with the newest event, then idle.
        assert_eq!(refresh.finish(), Some(json!(5)));
        assert_eq!(refresh.finish(), None);
        assert_eq!(refresh.begin(json!(6)), Some(json!(6)));
        assert_eq!(refresh.finish(), None);
    }

    #[test]
    fn apply_draft_script_guards_the_page_api_and_encodes_arguments() {
        let arguments = json!({"provider":"Telegram","accountId":"a","chatId":"1",
                               "text":"x'\"</script>\u{2028}`${alert(1)}`"});
        let script = super::apply_draft_script("op-'1", &arguments);
        assert!(script.contains("const api=window.easybusyHostApi;"));
        assert!(script.contains("if(api&&typeof api.applyDraft==='function')"));
        assert!(script.contains(&format!(
            "api.applyDraft({})",
            serde_json::to_string(&arguments)
                .unwrap()
                .replace('\u{2028}', "\\u2028")
        )));
        assert!(script.contains("const id=\"op-'1\";"));
        assert!(script.contains("event:'hostDraftApplied'"));
        assert!(!script.contains('\u{2028}'));
        assert_eq!(
            super::draft_ack(&json!({"operationId":"op","page":"shown"})),
            Some(("op".to_string(), "shown".to_string()))
        );
        assert_eq!(
            super::draft_ack(&json!({"operationId":"op","page":"<img>"}))
                .unwrap()
                .1,
            "unknown"
        );
        assert!(super::draft_ack(&json!({"page":"shown"})).is_none());
    }

    #[test]
    fn host_api_requests_parse_and_fail_without_config_or_network() {
        let unread =
            super::HostApiRequest::parse("getUnreadCounts", "op-u".into(), json!({})).unwrap();
        assert_eq!(unread.operation_action(), "getUnreadCounts");
        let draft = super::HostApiRequest::parse(
            "setDraft",
            "op-d".into(),
            json!({"provider":"Telegram","accountId":"a","chatId":"1","text":"private"}),
        )
        .unwrap();
        assert_eq!(draft.operation_action(), "setDraft");
        assert!(!format!("{draft:?}").contains("private"));
        let invalid =
            super::HostApiRequest::parse("setDraft", "op-x".into(), json!({"text":1})).unwrap_err();
        assert_eq!(invalid["code"], "api_validation_failed");
        assert_eq!(invalid["operationId"], "op-x");
        for request in [unread, draft] {
            let response = super::host_api_with_control(
                None,
                &request,
                std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
                    std::time::Duration::from_secs(1),
                )),
            );
            assert_eq!(response["success"], false);
            assert_eq!(response["code"], "ui_not_connected");
            assert_eq!(response["operationId"], request.operation_id);
        }
    }

    #[test]
    fn token_refreshed_is_internal_and_never_accepted_from_the_page() {
        assert_eq!(super::INTERNAL_EVENTS, ["token_refreshed"]);
        let source = include_str!("commands.rs");
        let start = source.find("let event_whitelist = [").unwrap();
        let end = source[start..].find("];").unwrap() + start;
        assert!(!source[start..end].contains("\"token_refreshed\""));
    }

    #[test]
    fn token_refreshed_event_carries_tokens_and_source_only() {
        let tokens = crate::easybusy_api::RefreshedTokens {
            access_token: "new-access".into(),
            refresh_token: None,
        };
        let event = super::token_refreshed_event(&tokens, "auto");
        assert_eq!(event.event, "token_refreshed");
        assert_eq!(
            event.payload.unwrap(),
            json!({"accessToken":"new-access","source":"auto"})
        );
        let tokens = crate::easybusy_api::RefreshedTokens {
            access_token: "a".into(),
            refresh_token: Some("r".into()),
        };
        assert_eq!(
            super::token_refreshed_event(&tokens, "manual")
                .payload
                .unwrap(),
            json!({"accessToken":"a","refreshToken":"r","source":"manual"})
        );
        let script = super::set_access_token_script("tok'en\u{2028}");
        assert!(script.contains("typeof window.setAccessToken==='function'"));
        assert!(script.contains("await window.setAccessToken(\"tok'en\\u2028\")"));
    }

    #[test]
    fn manual_refresh_response_has_no_token_and_maps_failures() {
        let ok = super::manual_refresh_response(
            "op-r",
            Ok(crate::token_refresh::Refreshed {
                refresh_rotated: true,
            }),
        );
        assert_eq!(ok["code"], "access_token_refreshed");
        assert_eq!(
            ok["result"],
            json!({"refreshRotated":true,"source":"manual"})
        );
        for (code, expected) in [
            ("refresh_token_not_set", "refresh_token_not_set"),
            ("token_refresh_failed", "token_refresh_failed"),
            ("invalid_refresh_token", "token_refresh_failed"),
            ("api_cancelled", "api_cancelled"),
        ] {
            let failed = super::manual_refresh_response(
                "op-r",
                Err(crate::easybusy_api::ApiFailure {
                    code,
                    message: "m".into(),
                    partial_result: None,
                }),
            );
            assert_eq!(failed["success"], false);
            assert_eq!(failed["code"], expected);
        }
        let event = super::refresh_auth_error_event(
            "token_refresh_failed",
            Some(&json!("api_unauthorized")),
        );
        assert_eq!(event.event, "auth_error");
        assert_eq!(
            event.payload.unwrap(),
            json!({"source":"refresh","code":"token_refresh_failed","action":"refreshAccessToken","apiCode":"api_unauthorized"})
        );
    }

    #[test]
    fn chat_events_keep_valid_metadata_and_drop_invalid_metadata() {
        let mut payload =
            json!({"provider":"TikTok","metadata":{"1c.order":"7","k":"v"},"extra":1});
        super::sanitize_event_metadata("chatOpened", &mut payload);
        assert_eq!(payload["metadata"], json!({"1c.order":"7","k":"v"}));
        assert_eq!(payload["extra"], 1);
        for bad in [json!({"k":1}), json!("x"), json!(["a"]), json!({"k":null})] {
            let mut payload = json!({"actionId":"a","metadata":bad});
            super::sanitize_event_metadata("chat_action", &mut payload);
            assert!(payload.get("metadata").is_none());
            assert_eq!(payload["actionId"], "a");
        }
        let many: serde_json::Map<String, serde_json::Value> =
            (0..101).map(|i| (format!("k{i}"), json!("v"))).collect();
        let mut payload = json!({ "metadata": many });
        super::sanitize_event_metadata("chatOpened", &mut payload);
        assert!(payload.get("metadata").is_none());
        let mut other = json!({"metadata": {"k": 1}});
        super::sanitize_event_metadata("notification", &mut other);
        assert_eq!(other["metadata"]["k"], 1, "other events are untouched");
        let mut without = json!({"provider":"Telegram"});
        super::sanitize_event_metadata("chatOpened", &mut without);
        assert_eq!(without, json!({"provider":"Telegram"}));
    }

    #[test]
    fn chat_op_without_config_fails_without_network() {
        let request = super::ChatOpRequest {
            operation_id: "op-c".into(),
            payload: serde_json::from_value(json!({"op":"getTags"})).unwrap(),
        };
        let response = super::chat_op_with_control(
            None,
            &request,
            std::sync::Arc::new(crate::easybusy_api::OperationControl::new(
                std::time::Duration::from_secs(1),
            )),
        );
        assert_eq!(response["code"], "ui_not_connected");
        assert_eq!(response["operationId"], "op-c");
    }

    #[test]
    fn unauthorized_detection_matches_auth_error_rules() {
        assert!(super::is_unauthorized(&super::command_failure(
            "o",
            "api_unauthorized",
            "",
            None
        )));
        assert!(!super::is_unauthorized(&super::command_failure(
            "o",
            "api_forbidden",
            "",
            None
        )));
        assert!(!super::is_unauthorized(
            &json!({"success":true,"code":"api_unauthorized"})
        ));
    }

    #[test]
    fn chat_config_carries_web_plugin_settings() {
        let config: crate::ChatConfig = serde_json::from_value(json!({
            "companyId": "company", "accessToken": "token", "apiBaseUrl": "https://api.easy-busy.cloud",
            "webPluginSettings": {"lang": "en-US", "muted": true, "theme": {"colors": {}}}
        }))
        .unwrap();
        assert_eq!(config.web_plugin_settings.unwrap()["lang"], "en-US");
    }
}
