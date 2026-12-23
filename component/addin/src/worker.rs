use crate::calls::CallRequest;
use crate::chat_ops::ChatOpRequest;
use crate::contact_identity::NormalizedIdentity;
use crate::draft::DraftRequest;
use crate::event_queue::EventQueue;
use crate::ipc::PipeClient;
use crate::operations::OperationStore;
use crate::process::UiProcess;
use crate::token_refresh::{credentials_payload, refresh_auth_error_event, RefreshCredentials};
use crate::web_plugin_settings::{effective_plugin_lang, WebPluginSettings};
use crate::webhook::WebhookRequest;
use native_api_1c::native_api_1c_core::ffi::connection::Connection;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const COMMAND_QUEUE_CAPACITY: usize = 256;
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const API_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const NAVIGATION_RETRY_AFTER: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub struct RuntimeConfig {
    pub api_base_url: String,
    pub company_id: String,
    pub access_token: String,
    pub pipe_name: String,
    pub connection: Arc<Option<&'static Connection>>,
    pub chat_menu_actions: Option<Value>,
}

pub enum WorkerAction {
    Configure(RuntimeConfig),
    SetChatMenuActions(Value),
    /// Sends the stored web plugin settings to a connected UI; without one they wait for Open.
    ApplyWebPluginSettings,
    Open,
    /// Navigates a connected UI once its page reports reactReady (Navigate / BeginNavigate).
    Navigate {
        hash: String,
    },
    OpenChat {
        account_id: String,
        provider: String,
        chat_id: String,
    },
    EnsureContact {
        provider: String,
        account_id: String,
        identity: NormalizedIdentity,
        contact_name: String,
    },
    OpenChatByIdentity {
        provider: String,
        account_id: String,
        identity: NormalizedIdentity,
        contact_name: String,
        chat_type: i32,
    },
    /// Replaces the access token of the stored configuration and of a connected UI.
    SetAccessToken(String),
    Webhook(WebhookRequest),
    /// GET /{companyId}/providers through the UI process, without showing the window.
    GetUnreadCounts,
    /// Saves (POST) or clears (DELETE) a chat draft; never sends a message.
    SetDraft(DraftRequest),
    StartCall(CallRequest),
    /// 0.8.0 chat metadata / assignment / tag / user / read operations (pipe `chatOperation`).
    ChatOperation(ChatOpRequest),
    /// Hands the refresh credentials stored by SetRefreshToken to a connected UI.
    SyncRefreshToken,
    /// POST /plugin/{integrationClient}/auth/refreshtoken through the UI process.
    RefreshAccessToken,
    Send {
        action: &'static str,
        payload: Option<Value>,
    },
    Close,
    EnableLog(String),
    DisableLog,
    #[cfg(test)]
    Noop,
}

struct WorkerCommand {
    operation_id: String,
    action: WorkerAction,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessSnapshot {
    pub process_started: bool,
    pub pipe_connected: bool,
    pub webview_ready: bool,
    pub react_ready: bool,
    pub chat_opened: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSelection {
    pub generation: u64,
    pub provider: String,
    pub account_id: String,
    pub chat_id: String,
}

impl ChatSelection {
    pub fn matches(
        &self,
        generation: u64,
        provider: &str,
        account_id: &str,
        chat_id: &str,
    ) -> bool {
        self.generation == generation
            && self.provider.eq_ignore_ascii_case(provider)
            && self.account_id == account_id
            && self.chat_id == chat_id
    }
}

pub struct SharedState {
    pub connected: Arc<AtomicBool>,
    /// Id of the pipe connection allowed to update `connected` and the readiness flags.
    pub pipe_connection: Arc<AtomicU64>,
    pub generation: AtomicU64,
    pub readiness: RwLock<ReadinessSnapshot>,
    pub operations: OperationStore,
    pub events: Arc<EventQueue>,
    /// Makes "snapshot, then push" of an operation atomic: the push queue keeps only the last
    /// event of an operation, so an older snapshot must never land after a newer one.
    publish_lock: Mutex<()>,
    pub last_error: RwLock<String>,
    push_events_enabled: AtomicBool,
    pub webview_ready: Arc<AtomicBool>,
    pub browser_ready: Arc<AtomicBool>,
    pub chat_selection: Arc<RwLock<Option<ChatSelection>>>,
    /// The single settings state for SetWebPluginSettings and MuteNotifications. It belongs to
    /// the component instance, so Close/Open and a repeated Init keep it.
    pub web_plugin_settings: RwLock<WebPluginSettings>,
    /// SetRefreshToken credentials (memory only; Init clears them). Sent to the UI with
    /// setConfig and setRefreshToken so it can refresh the access token on its own.
    pub refresh_credentials: RwLock<Option<RefreshCredentials>>,
    shutdown_requested: AtomicBool,
    push_connection: RwLock<Arc<Option<&'static Connection>>>,
    /// The connected UI pipe, shared with the reply lane so answers to chat actions
    /// do not wait behind a long open/resolve operation on the command worker.
    live_pipe: RwLock<Option<Arc<PipeClient>>>,
}

impl SharedState {
    pub fn new() -> Self {
        Self {
            connected: Arc::new(AtomicBool::new(false)),
            pipe_connection: Arc::new(AtomicU64::new(0)),
            generation: AtomicU64::new(0),
            readiness: RwLock::new(ReadinessSnapshot::default()),
            operations: OperationStore::new(),
            events: Arc::new(EventQueue::new()),
            publish_lock: Mutex::new(()),
            last_error: RwLock::new(String::new()),
            push_events_enabled: AtomicBool::new(false),
            webview_ready: Arc::new(AtomicBool::new(false)),
            browser_ready: Arc::new(AtomicBool::new(false)),
            chat_selection: Arc::new(RwLock::new(None)),
            web_plugin_settings: RwLock::new(WebPluginSettings::default()),
            refresh_credentials: RwLock::new(None),
            shutdown_requested: AtomicBool::new(false),
            push_connection: RwLock::new(Arc::new(None)),
            live_pipe: RwLock::new(None),
        }
    }

    pub fn set_push_events_enabled(&self, enabled: bool) {
        self.push_events_enabled.store(enabled, Ordering::Release);
        self.events.set_push_enabled(enabled);
    }

    pub fn connection_state_json(&self) -> String {
        let mut readiness = self.readiness.read().clone();
        readiness.pipe_connected = self.connected.load(Ordering::Acquire);
        readiness.webview_ready = self.webview_ready.load(Ordering::Acquire);
        readiness.react_ready = self.browser_ready.load(Ordering::Acquire);
        readiness.chat_opened = self.chat_selection.read().is_some();
        serde_json::json!({
            "generation": self.generation.load(Ordering::Acquire),
            "connected": readiness.pipe_connected,
            "readiness": readiness,
            "pushEventsEnabled": self.push_events_enabled.load(Ordering::Acquire),
            "droppedEvents": self.events.dropped_count(),
            "lastError": self.last_error.read().clone(),
        })
        .to_string()
    }

    pub fn cancel_operation(&self, operation_id: &str) -> bool {
        let cancelled = self.operations.cancel(operation_id);
        if cancelled {
            self.publish_operation(operation_id);
        }
        cancelled
    }

    pub fn publish_operation_snapshot(&self, operation_id: &str) {
        self.publish_operation(operation_id);
    }

    pub fn set_public_error(&self, message: &str) {
        self.set_error(message);
    }

    fn publish_operation(&self, operation_id: &str) {
        let _publish = self.publish_lock.lock();
        if let Some(event) = self.operations.event_json(operation_id) {
            self.events.push(event);
        }
    }

    fn set_error(&self, message: impl Into<String>) {
        *self.last_error.write() = message.into();
    }

    fn clear_error(&self) {
        self.last_error.write().clear();
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct EnqueueError {
    /// The operation, already finished as `failed` with the reason in its code.
    pub operation_id: String,
}

pub struct WorkerHandle {
    /// The threads block on these channels; dropping the senders ends them.
    sender: Option<mpsc::SyncSender<WorkerCommand>>,
    reply_sender: Option<mpsc::SyncSender<(String, Value)>>,
    pub shared: Arc<SharedState>,
    thread: Option<JoinHandle<()>>,
    dispatcher_thread: Option<JoinHandle<()>>,
    reply_thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub fn start(shared: Arc<SharedState>) -> anyhow::Result<Self> {
        let mut handle = Self {
            sender: None,
            reply_sender: None,
            shared,
            thread: None,
            dispatcher_thread: None,
            reply_thread: None,
        };
        if let Err(error) = handle.spawn_threads() {
            handle.shutdown();
            return Err(error.into());
        }
        Ok(handle)
    }

    fn spawn_threads(&mut self) -> std::io::Result<()> {
        let shared = self.shared.clone();
        self.dispatcher_thread = Some(
            std::thread::Builder::new()
                .name("external-event-dispatcher".into())
                .spawn(move || dispatch_host_events(&shared))?,
        );

        let (reply_sender, reply_receiver) = mpsc::sync_channel(COMMAND_QUEUE_CAPACITY);
        self.reply_sender = Some(reply_sender);
        let shared = self.shared.clone();
        self.reply_thread = Some(
            std::thread::Builder::new()
                .name("easybusy-reply-lane".into())
                .spawn(move || reply_loop(reply_receiver, &shared))?,
        );

        let (sender, receiver) = mpsc::sync_channel(COMMAND_QUEUE_CAPACITY);
        self.sender = Some(sender);
        let shared = self.shared.clone();
        self.thread = Some(
            std::thread::Builder::new()
                .name("easybusy-command-worker".into())
                .spawn(move || {
                    let mut runtime = WorkerRuntime::new();
                    worker_loop(receiver, &shared, &mut runtime);
                    runtime.shutdown(&shared);
                })?,
        );
        Ok(())
    }

    /// Queues a PostMessage payload: on the reply lane when the UI pipe is already connected,
    /// otherwise on the ordinary command queue, which keeps the queued-until-open behaviour.
    pub fn enqueue_post_message(&self, payload: Value) -> Result<String, EnqueueError> {
        const ACTION: &str = "postMessage";
        let connected = self
            .shared
            .live_pipe
            .read()
            .as_ref()
            .is_some_and(|client| client.is_connected());
        if connected {
            return self.submit(ACTION, self.reply_sender.as_ref(), |id| (id, payload));
        }
        self.enqueue(
            ACTION,
            WorkerAction::Send {
                action: ACTION,
                payload: Some(payload),
            },
        )
    }

    pub fn enqueue(&self, action_name: &str, action: WorkerAction) -> Result<String, EnqueueError> {
        self.submit(action_name, self.sender.as_ref(), |operation_id| {
            WorkerCommand {
                operation_id,
                action,
            }
        })
    }

    fn submit<T>(
        &self,
        action_name: &str,
        sender: Option<&mpsc::SyncSender<T>>,
        command: impl FnOnce(String) -> T,
    ) -> Result<String, EnqueueError> {
        let generation = self.shared.generation.load(Ordering::Acquire);
        let operation_id = self.shared.operations.create(action_name, generation);
        // Before the command is handed over: the worker may finish it at once.
        self.shared.publish_operation(&operation_id);
        let (code, message) =
            match sender.map(|sender| sender.try_send(command(operation_id.clone()))) {
                Some(Ok(())) => return Ok(operation_id),
                Some(Err(mpsc::TrySendError::Full(_))) => ("queue_full", "Command queue is full"),
                Some(Err(mpsc::TrySendError::Disconnected(_))) | None => {
                    ("worker_stopped", "Command worker is not running")
                }
            };
        self.reject(&operation_id, code, message);
        Err(EnqueueError { operation_id })
    }

    pub fn shutdown(&mut self) {
        self.shared.set_push_events_enabled(false);
        self.shared
            .shutdown_requested
            .store(true, Ordering::Release);
        self.shared.events.wake_push_waiter();
        self.sender.take();
        self.reply_sender.take();
        // Never detach DLL code or a callback holding a borrowed host interface.
        for thread in [
            self.thread.take(),
            self.dispatcher_thread.take(),
            self.reply_thread.take(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = thread.join();
        }
        *self.shared.live_pipe.write() = None;
    }

    fn reject(&self, operation_id: &str, code: &'static str, message: &str) {
        self.shared.operations.fail(operation_id, code, message);
        self.shared.set_error(message);
        self.shared.publish_operation(operation_id);
    }

    #[cfg(test)]
    fn for_test(capacity: usize) -> (Self, mpsc::Receiver<WorkerCommand>) {
        let (sender, receiver) = mpsc::sync_channel(capacity);
        (
            Self {
                sender: Some(sender),
                reply_sender: None,
                shared: Arc::new(SharedState::new()),
                thread: None,
                dispatcher_thread: None,
                reply_thread: None,
            },
            receiver,
        )
    }
}

fn dispatch_host_events(shared: &SharedState) {
    loop {
        shared.events.wait_push(&shared.shutdown_requested);
        if shared.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        let connection = **shared.push_connection.read();
        let Some(connection) = connection else {
            // Push was enabled before Init: the events wait for the host connection.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let Some(event) = shared.events.pop_push() else {
            continue;
        };
        if !shared.push_events_enabled.load(Ordering::Acquire) {
            continue;
        }
        if let Ok(event) = serde_json::from_str::<Value>(&event) {
            let name = event
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let payload = event
                .get("payload")
                .map(Value::to_string)
                .unwrap_or_default();
            if !connection.external_event("EasyBusyChat", name, &payload) {
                shared.events.record_dropped();
            }
        }
    }
}

/// The page address that selects a chat in the plugin.
fn chat_hash(provider: &str, account_id: &str, chat_id: &str) -> String {
    format!(
        "#provider={}&accountid={}&chatid={}",
        url_encode(provider),
        url_encode(account_id),
        url_encode(chat_id),
    )
}

fn url_encode(input: &str) -> String {
    let mut encoded = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

struct WorkerRuntime {
    config: Option<RuntimeConfig>,
    ui_process: Option<UiProcess>,
    pipe_client: Option<Arc<PipeClient>>,
    /// Whether the running UI's window was shown by Open/OpenChat. A reopen after a repeated
    /// Init restores this visibility instead of always showing the window.
    window_shown: bool,
    /// The refresh token the UI was last given (or got from its own refresh), to tell a
    /// rotation of the current credentials from one of credentials 1C has replaced since.
    ui_refresh_token: Option<String>,
}

impl WorkerRuntime {
    fn new() -> Self {
        Self {
            config: None,
            ui_process: None,
            pipe_client: None,
            window_shown: false,
            ui_refresh_token: None,
        }
    }

    fn ui_connected(&self) -> bool {
        self.pipe_client
            .as_ref()
            .is_some_and(|client| client.is_connected())
    }

    fn execute(
        &mut self,
        operation_id: &str,
        action: WorkerAction,
        shared: &Arc<SharedState>,
    ) -> OperationResult {
        if !matches!(action, WorkerAction::Configure(_)) {
            self.absorb_refreshed_tokens(shared);
        }
        match action {
            WorkerAction::Configure(mut config) => {
                *shared.push_connection.write() = config.connection.clone();
                if let Some(connection) = config.connection.as_ref() {
                    let _ = connection.set_event_buffer_depth(1000);
                }
                // Unpredictable for other sessions on the same host (RDS).
                config.pipe_name =
                    format!("{}-{}", config.pipe_name, crate::ipc::random_pipe_suffix());
                // Only a UI that is still running is restarted: when the user has closed the
                // window its process is gone, and a repeated Init must not bring it back.
                let reopen = self
                    .ui_process
                    .as_ref()
                    .is_some_and(|process| crate::process::is_process_alive(process.handle()));
                let show = self.window_shown;
                self.shutdown(shared);
                // A new Init is a new authentication context. The old UI is stopped and its
                // reader joined, so no late token_refreshed of it can be captured after this.
                shared.events.discard_captured_tokens();
                self.ui_refresh_token = None;
                self.config = Some(config);
                if reopen {
                    self.start_ui(operation_id, shared, show)
                } else {
                    OperationResult::completed("configured", "Configuration applied")
                }
            }
            WorkerAction::SetChatMenuActions(actions) => {
                let Some(config) = self.config.as_mut() else {
                    return OperationResult::failed(
                        "not_initialized",
                        "Call Init before SetChatMenuActions",
                    );
                };
                config.chat_menu_actions = Some(actions.clone());
                if self.ui_connected() {
                    self.send(
                        operation_id,
                        shared,
                        "setChatMenuActions",
                        Some(serde_json::json!({ "actions": actions })),
                    )
                } else {
                    OperationResult::completed(
                        "chat_menu_actions_configured",
                        "Chat menu actions will be sent with initial configuration",
                    )
                }
            }
            WorkerAction::ApplyWebPluginSettings => {
                if !self.ui_connected() {
                    return OperationResult::completed_with_result(
                        "web_plugin_settings_stored",
                        "Settings are stored and will be applied when the chat window opens",
                        Some(stored_settings_result(&shared.web_plugin_settings.read())),
                    );
                }
                // Always the latest merged state: a later call may already have changed it.
                let settings = shared.web_plugin_settings.read().to_value();
                let sent = self.send(
                    operation_id,
                    shared,
                    "setWebPluginSettings",
                    Some(serde_json::json!({ "settings": settings })),
                );
                if sent.is_completed() {
                    OperationResult::completed_with_result(
                        "web_plugin_settings_applied",
                        "Settings applied in the chat window",
                        sent.result,
                    )
                } else {
                    sent
                }
            }
            WorkerAction::Open => self.open_ui(operation_id, shared),
            WorkerAction::Navigate { hash } => self.navigate(operation_id, shared, hash),
            WorkerAction::OpenChat {
                account_id,
                provider,
                chat_id,
            } => self.open_chat(operation_id, shared, &account_id, &provider, &chat_id),
            WorkerAction::EnsureContact {
                provider,
                account_id,
                identity,
                contact_name,
            } => self.api_request(
                operation_id,
                shared,
                "ensureContact",
                serde_json::json!({
                    "provider": provider,
                    "accountId": account_id,
                    "identity": identity,
                    "contactName": contact_name,
                    "chatType": 0,
                }),
            ),
            WorkerAction::OpenChatByIdentity {
                provider,
                account_id,
                identity,
                contact_name,
                chat_type,
            } => self.open_chat_by_identity(
                operation_id,
                shared,
                &provider,
                &account_id,
                &identity,
                &contact_name,
                chat_type,
            ),
            WorkerAction::SetAccessToken(access_token) => {
                self.set_access_token(operation_id, shared, access_token)
            }
            WorkerAction::Webhook(request) => {
                self.api_request(operation_id, shared, "webhook", request.payload())
            }
            WorkerAction::GetUnreadCounts => self.api_request(
                operation_id,
                shared,
                "getUnreadCounts",
                serde_json::json!({}),
            ),
            WorkerAction::SetDraft(request) => {
                self.api_request(operation_id, shared, "setDraft", request.payload())
            }
            WorkerAction::StartCall(request) => {
                // The confirmation must be visible and the plugin rendered.
                let opened = self.open_ui(operation_id, shared);
                if !opened.is_completed() {
                    return opened;
                }
                if let Err(result) = self.wait_for_browser_ready(operation_id, shared) {
                    return result;
                }
                self.execute_api_command(operation_id, shared, "startCall", request.payload())
            }
            WorkerAction::ChatOperation(request) => {
                self.api_request(operation_id, shared, "chatOperation", request.payload())
            }
            WorkerAction::SyncRefreshToken => self.sync_refresh_token(operation_id, shared),
            WorkerAction::RefreshAccessToken => self.refresh_access_token(operation_id, shared),
            WorkerAction::Send { action, payload } => {
                self.send(operation_id, shared, action, payload)
            }
            WorkerAction::Close => {
                self.shutdown(shared);
                shared.events.push(
                    serde_json::json!({
                        "event": "shutdownCompleted",
                        "payload": {
                            "generation": shared.generation.load(Ordering::Acquire),
                        }
                    })
                    .to_string(),
                );
                OperationResult::completed("shutdown_completed", "UI shutdown completed")
            }
            WorkerAction::EnableLog(path) => match crate::logger::enable(Some(&path)) {
                Ok(path) => {
                    if let Some(config) = self.config.as_ref().filter(|_| self.ui_connected()) {
                        let ui_path = crate::process::ui_log_path(&path, &config.pipe_name);
                        self.send(
                            operation_id,
                            shared,
                            "setLogging",
                            Some(serde_json::json!({"enabled":true,"path":ui_path})),
                        )
                    } else {
                        OperationResult::completed("logging_enabled", "Logging enabled")
                    }
                }
                Err(error) => OperationResult::failed("log_enable_failed", error.to_string()),
            },
            WorkerAction::DisableLog => {
                let result = if self.ui_connected() {
                    self.send(
                        operation_id,
                        shared,
                        "setLogging",
                        Some(serde_json::json!({"enabled":false})),
                    )
                } else {
                    OperationResult::completed("logging_disabled", "Logging disabled")
                };
                crate::logger::disable();
                result
            }
            #[cfg(test)]
            WorkerAction::Noop => OperationResult::completed("ok", ""),
        }
    }

    /// The stored token is what a later UI start uses (setConfig and the WebView2 profile key);
    /// a connected UI gets it immediately. The token is never logged or put into a result.
    fn set_access_token(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        access_token: String,
    ) -> OperationResult {
        let Some(config) = self.config.as_mut() else {
            return OperationResult::failed("not_initialized", "Call Init before SetAccessToken");
        };
        config.access_token.clone_from(&access_token);
        if !self.ui_connected() {
            return OperationResult::completed(
                "access_token_stored",
                "Access token stored; it will be used when the chat window opens",
            );
        }
        let sent = self.send(
            operation_id,
            shared,
            "setAccessToken",
            Some(access_token_payload(&access_token)),
        );
        if sent.is_completed() {
            OperationResult::completed_with_result(
                "access_token_applied",
                "Access token applied in the chat window",
                sent.result,
            )
        } else {
            sent
        }
    }

    /// Applies tokens of a `token_refreshed` event (manual or automatic refresh in the UI) to
    /// the stored configuration and credentials, exactly like SetAccessToken stores a token:
    /// the connected UI already uses them; a later UI start sends them with setConfig.
    /// A rotated refresh token replaces only the credentials it was issued for, never the ones
    /// SetRefreshToken has stored in the meantime.
    fn absorb_refreshed_tokens(&mut self, shared: &SharedState) {
        let Some(tokens) = shared.events.take_captured_tokens() else {
            return;
        };
        if let Some(config) = self.config.as_mut() {
            config.access_token = tokens.access_token;
        }
        let Some(latest) = tokens.refresh_tokens.last() else {
            return;
        };
        if let Some(credentials) = shared.refresh_credentials.write().as_mut() {
            let current = &credentials.refresh_token;
            if self.ui_refresh_token.as_ref() == Some(current)
                || tokens.refresh_tokens.contains(current)
            {
                credentials.refresh_token.clone_from(latest);
            }
        }
        self.ui_refresh_token = Some(latest.clone());
    }

    fn sync_refresh_token(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
    ) -> OperationResult {
        let credentials = shared.refresh_credentials.read().clone();
        let (code, message) = if credentials.is_some() {
            ("refresh_token_set", "Refresh token stored in memory")
        } else {
            ("refresh_token_cleared", "Refresh token cleared")
        };
        if self.ui_connected() {
            let sent = self.send(
                operation_id,
                shared,
                "setRefreshToken",
                Some(credentials_payload(credentials.as_ref())),
            );
            if !sent.is_completed() {
                return sent;
            }
            self.ui_refresh_token = credentials.map(|credentials| credentials.refresh_token);
        }
        OperationResult::completed(code, message)
    }

    /// Manual refresh. The UI applies the new token like SetAccessToken (no remount, the open
    /// chat stays), emits `token_refreshed` and answers without any token in the result.
    fn refresh_access_token(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
    ) -> OperationResult {
        if self.config.is_none() {
            return OperationResult::failed(
                "not_initialized",
                "Call Init before RefreshAccessToken",
            );
        }
        let Some(credentials) = shared.refresh_credentials.read().clone() else {
            shared
                .events
                .push(refresh_auth_error_event("refresh_token_not_set"));
            return OperationResult::failed(
                "refresh_token_not_set",
                "Call SetRefreshToken before RefreshAccessToken",
            );
        };
        let ready = self.start_ui(operation_id, shared, false);
        if !ready.is_completed() {
            return ready;
        }
        let payload = credentials.payload();
        self.ui_refresh_token = Some(credentials.refresh_token);
        let mut result =
            self.execute_api_command(operation_id, shared, "refreshAccessToken", payload);
        self.absorb_refreshed_tokens(shared);
        result.result = result.result.map(strip_token_fields);
        result
    }

    fn open_ui(&mut self, operation_id: &str, shared: &Arc<SharedState>) -> OperationResult {
        self.start_ui(operation_id, shared, true)
    }

    /// Starts/connects the UI process. `show` brings the window forward; API-only identity
    /// operations keep it hidden and do not depend on the chat plugin being loaded.
    fn start_ui(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        show: bool,
    ) -> OperationResult {
        if self.config.is_none() {
            return OperationResult::failed("not_initialized", "Call Init before Open");
        }

        if self.ensure_connected(shared) {
            if !show {
                return OperationResult::completed("ui_connected", "UI is connected");
            }
            return self.show_window(operation_id, shared);
        }

        self.shutdown(shared);
        // The old reader is joined: tokens it delivered last belong to the new UI as well.
        self.absorb_refreshed_tokens(shared);
        let Some(config) = self.config.clone() else {
            return OperationResult::failed("not_initialized", "Call Init before Open");
        };
        let generation = shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        shared.operations.set_generation(operation_id, generation);
        shared.publish_operation(operation_id);
        shared.browser_ready.store(false, Ordering::Release);
        shared.webview_ready.store(false, Ordering::Release);
        *shared.chat_selection.write() = None;
        *shared.readiness.write() = ReadinessSnapshot::default();

        let exe_path = match crate::extractor::ExeExtractor::extract_if_needed() {
            Ok(path) => path,
            Err(error) => {
                return OperationResult::failed("ui_extract_failed", error.to_string());
            }
        };
        // The first start can unpack hundreds of megabytes: OPEN_TIMEOUT starts after it, and a
        // queued Close stops it instead of waiting for a UI that would be closed at once.
        let webview_runtime = match crate::extractor::prepare_webview_runtime(&|| {
            shared.shutdown_requested.load(Ordering::Acquire)
                || shared.operations.is_cancelled(operation_id)
                || shared.operations.has_queued("close")
        }) {
            Ok(crate::extractor::RuntimeState::Ready(folder)) => folder,
            Ok(crate::extractor::RuntimeState::Cancelled) => return OperationResult::cancelled(),
            Err(error) => {
                return OperationResult::failed("ui_extract_failed", format!("{error:#}"));
            }
        };
        let ui_log_path = crate::logger::current_path();
        let profile = easy_busy_chat_ipc_protocol::auth_profile::AuthProfile::for_context(
            &config.api_base_url,
            &config.company_id,
            &config.access_token,
        );
        let process = match crate::process::launch_ui(
            &exe_path,
            &config.pipe_name,
            &profile,
            ui_log_path.as_deref(),
            webview_runtime.as_deref(),
        ) {
            Ok(process) => process,
            Err(error) => {
                return OperationResult::failed("ui_launch_failed", error.to_string());
            }
        };
        let (pid, handle) = (process.pid(), process.handle());
        self.ui_process = Some(process);
        shared.readiness.write().process_started = true;

        let started = Instant::now();
        while started.elapsed() < OPEN_TIMEOUT {
            if shared.shutdown_requested.load(Ordering::Acquire)
                || shared.operations.is_cancelled(operation_id)
            {
                self.shutdown(shared);
                return OperationResult::cancelled();
            }
            if !crate::process::is_process_alive(handle) {
                let exit_code = crate::process::get_process_exit_code(handle).unwrap_or(0);
                self.shutdown(shared);
                return OperationResult::failed(
                    "ui_exited",
                    format!("UI exited before pipe connection, code {exit_code}"),
                );
            }

            match PipeClient::connect(&config.pipe_name, pid, shared, 250) {
                Ok(client) => {
                    let client = Arc::new(client);
                    *shared.live_pipe.write() = Some(client.clone());
                    self.pipe_client = Some(client);
                    shared.connected.store(true, Ordering::Release);
                    shared.readiness.write().pipe_connected = true;
                    if let Err(error) = self.send_config_and_state(&config, shared) {
                        self.shutdown(shared);
                        return OperationResult::failed("config_send_failed", error);
                    }
                    if !show {
                        return OperationResult::completed("ui_connected", "UI is connected");
                    }
                    return self.show_window(operation_id, shared);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }

        self.shutdown(shared);
        OperationResult::timed_out("pipe_connect_timeout", "UI pipe connection timed out")
    }

    fn show_window(&mut self, operation_id: &str, shared: &Arc<SharedState>) -> OperationResult {
        let shown = self.send(operation_id, shared, "open", None);
        if shown.is_completed() {
            self.window_shown = true;
        }
        shown
    }

    /// Waits until the page reports reactReady. A page that is loading or reloading (new
    /// plugin sources, new configuration) clears the flag with webviewReady first.
    fn wait_for_browser_ready(
        &self,
        operation_id: &str,
        shared: &Arc<SharedState>,
    ) -> Result<(), OperationResult> {
        let client = self.pipe_client.as_ref();
        wait_until_browser_ready(
            shared,
            operation_id,
            || client.is_some_and(|client| client.is_connected()),
            READY_TIMEOUT,
        )
    }

    /// Navigate / BeginNavigate: like OpenChat, never reaches a page before it is ready.
    fn navigate(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        hash: String,
    ) -> OperationResult {
        if !self.ui_connected() {
            return OperationResult::failed("ui_not_connected", "UI pipe is not connected");
        }
        if let Err(result) = self.wait_for_browser_ready(operation_id, shared) {
            return result;
        }
        self.send(
            operation_id,
            shared,
            "navigate",
            Some(serde_json::json!({ "hash": hash })),
        )
    }

    fn open_chat(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        account_id: &str,
        provider: &str,
        chat_id: &str,
    ) -> OperationResult {
        let hash = chat_hash(provider, account_id, chat_id);
        let opened = self.open_ui(operation_id, shared);
        if !opened.is_completed() {
            return opened;
        }

        if let Err(result) = self.wait_for_browser_ready(operation_id, shared) {
            return result;
        }

        *shared.chat_selection.write() = None;
        let result = self.send(
            operation_id,
            shared,
            "navigate",
            Some(serde_json::json!({ "hash": hash })),
        );
        if !result.is_completed() {
            return result;
        }

        let generation = shared.generation.load(Ordering::Acquire);
        let started = Instant::now();
        let mut navigation_retried = false;
        loop {
            if shared.shutdown_requested.load(Ordering::Acquire)
                || shared.operations.is_cancelled(operation_id)
            {
                return OperationResult::cancelled();
            }
            if shared
                .chat_selection
                .read()
                .as_ref()
                .is_some_and(|selection| {
                    selection.matches(generation, provider, account_id, chat_id)
                })
            {
                return OperationResult::completed(
                    "chat_opened",
                    format!("Chat opened: {provider}/{account_id}/{chat_id}"),
                );
            }
            // The plugin can drop its own chat fetch when its state changes mid-request and
            // then never retries; one more navigation remounts it with the same selection.
            if !navigation_retried && started.elapsed() >= NAVIGATION_RETRY_AFTER {
                navigation_retried = true;
                let retried = self.send(
                    operation_id,
                    shared,
                    "navigate",
                    Some(serde_json::json!({ "hash": hash })),
                );
                if !retried.is_completed() {
                    return retried;
                }
                continue;
            }
            if started.elapsed() >= READY_TIMEOUT {
                return OperationResult::timed_out(
                    "chat_open_timeout",
                    "Matching chatOpened event timed out",
                );
            }
            if !self.ui_connected() {
                return OperationResult::failed("ui_disconnected", "UI pipe disconnected");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// An Easy Busy API command through the UI process, without showing the window.
    fn api_request(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        action: &'static str,
        payload: Value,
    ) -> OperationResult {
        let ready = self.start_ui(operation_id, shared, false);
        if !ready.is_completed() {
            return ready;
        }
        self.execute_api_command(operation_id, shared, action, payload)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_chat_by_identity(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        provider: &str,
        account_id: &str,
        identity: &NormalizedIdentity,
        contact_name: &str,
        chat_type: i32,
    ) -> OperationResult {
        let resolved = self.api_request(
            operation_id,
            shared,
            "openChatByIdentity",
            serde_json::json!({
                "provider": provider,
                "accountId": account_id,
                "identity": identity,
                "contactName": contact_name,
                "chatType": chat_type,
            }),
        );
        if !resolved.is_completed() {
            return resolved;
        }

        let mut result = resolved.result.unwrap_or_else(|| serde_json::json!({}));
        let Some(chat_id) = result
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .and_then(json_scalar_to_string)
        else {
            return OperationResult::failed_with_result(
                "api_invalid_response",
                "Resolved chat does not contain an id",
                Some(mark_opened(result, false)),
            );
        };

        let opened = self.open_chat(operation_id, shared, account_id, provider, &chat_id);
        result = mark_opened(result, opened.is_completed());

        match opened.state {
            ResultState::Completed => {
                OperationResult::completed_with_result("chat_opened", "Chat opened", Some(result))
            }
            ResultState::Cancelled => OperationResult::cancelled_with_result(Some(result)),
            ResultState::TimedOut => OperationResult::timed_out_with_result(
                "chat_open_timeout",
                opened.message,
                Some(result),
            ),
            ResultState::Failed => OperationResult::failed_with_result(
                "chat_open_failed",
                opened.message,
                Some(result),
            ),
        }
    }

    /// Sends an Easy Busy API command (ensureContact, openChatByIdentity, webhook) to the UI and
    /// waits for its commandResult with the shared API timeout/cancel semantics.
    fn execute_api_command(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        action: &'static str,
        payload: Value,
    ) -> OperationResult {
        let Some(client) = self.pipe_client.as_ref() else {
            return OperationResult::failed("ui_not_connected", "UI pipe is not connected");
        };
        if let Err(error) = client.send_correlated_command(action, operation_id, Some(payload)) {
            return OperationResult::failed("pipe_write_failed", error.to_string());
        }

        let started = Instant::now();
        loop {
            if shared.shutdown_requested.load(Ordering::Acquire)
                || shared.operations.is_cancelled(operation_id)
            {
                let _ = client.send_command(
                    "cancelOperation",
                    Some(serde_json::json!({"operationId":operation_id})),
                );
                return OperationResult::cancelled_with_result(Some(
                    serde_json::json!({"outcomeUnknown":true,"reconcileBeforeRetry":true}),
                ));
            }
            if let Some(response) = shared.events.take_command_result(operation_id) {
                return operation_result_from_command_response(response);
            }
            if started.elapsed() >= API_COMMAND_TIMEOUT {
                let _ = client.send_command(
                    "cancelOperation",
                    Some(serde_json::json!({"operationId":operation_id})),
                );
                return OperationResult::timed_out_with_result(
                    "api_timeout",
                    "Easy Busy API command timed out",
                    Some(serde_json::json!({"outcomeUnknown":true,"reconcileBeforeRetry":true})),
                );
            }
            if !self.ui_connected() {
                return OperationResult::failed("ui_disconnected", "UI pipe disconnected");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn ensure_connected(&mut self, shared: &Arc<SharedState>) -> bool {
        let connected = self.ui_connected();
        shared.connected.store(connected, Ordering::Release);
        shared.readiness.write().pipe_connected = connected;
        connected
    }

    fn send_config_and_state(
        &mut self,
        config: &RuntimeConfig,
        shared: &SharedState,
    ) -> Result<(), String> {
        let Some(client) = self.pipe_client.as_ref() else {
            return Err("UI pipe is not connected".to_string());
        };
        // Web plugin settings travel with the configuration, so the page applies them
        // before its first renderChatsApp call. The payload is built first: the settings
        // locks guard 1C calls and must not be held during the pipe write.
        let refresh = shared.refresh_credentials.read().clone();
        let payload = initial_config_payload(
            config,
            shared.generation.load(Ordering::Acquire),
            &shared.web_plugin_settings.read(),
            refresh.as_ref(),
        );
        client
            .send_command("setConfig", Some(payload))
            .map_err(|error| error.to_string())?;
        self.ui_refresh_token = refresh.map(|credentials| credentials.refresh_token);
        Ok(())
    }

    fn send(
        &mut self,
        operation_id: &str,
        shared: &Arc<SharedState>,
        action: &'static str,
        payload: Option<Value>,
    ) -> OperationResult {
        let Some(client) = self.pipe_client.as_ref() else {
            return OperationResult::failed("ui_not_connected", "UI pipe is not connected");
        };
        send_and_wait(client, operation_id, shared, action, payload)
    }

    fn shutdown(&mut self, shared: &Arc<SharedState>) {
        let quit_sent = self
            .pipe_client
            .as_ref()
            .is_some_and(|client| client.send_command("quit", None).is_ok());
        *shared.live_pipe.write() = None;
        // The reply lane may still hold the client; disconnect stops its reader regardless.
        if let Some(client) = self.pipe_client.take() {
            client.disconnect();
        }
        if let Some(process) = self.ui_process.take() {
            // Done / DLL unload runs this on the 1C thread's join: keep that path short.
            let destroying = shared.shutdown_requested.load(Ordering::Acquire);
            process.stop(match (quit_sent, destroying) {
                (false, _) => crate::process::NO_QUIT_GRACE_MS,
                (true, true) => crate::process::DONE_QUIT_GRACE_MS,
                (true, false) => crate::process::QUIT_GRACE_MS,
            });
        }
        self.window_shown = false;
        shared.connected.store(false, Ordering::Release);
        shared.browser_ready.store(false, Ordering::Release);
        shared.webview_ready.store(false, Ordering::Release);
        *shared.chat_selection.write() = None;
        *shared.readiness.write() = ReadinessSnapshot::default();
    }
}

/// Polls the page readiness flag; Err carries the operation's final result.
fn wait_until_browser_ready(
    shared: &SharedState,
    operation_id: &str,
    connected: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), OperationResult> {
    let started = Instant::now();
    while !shared.browser_ready.load(Ordering::Acquire) {
        if shared.shutdown_requested.load(Ordering::Acquire)
            || shared.operations.is_cancelled(operation_id)
        {
            return Err(OperationResult::cancelled());
        }
        if started.elapsed() >= timeout {
            return Err(OperationResult::timed_out(
                "react_ready_timeout",
                "React chat readiness timed out",
            ));
        }
        if !connected() {
            return Err(OperationResult::failed(
                "ui_disconnected",
                "UI pipe disconnected",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn send_and_wait(
    client: &PipeClient,
    operation_id: &str,
    shared: &SharedState,
    action: &'static str,
    payload: Option<Value>,
) -> OperationResult {
    if let Err(error) = client.send_correlated_command(action, operation_id, payload) {
        return OperationResult::failed("pipe_write_failed", error.to_string());
    }
    let started = Instant::now();
    loop {
        if let Some(response) = shared.events.take_command_result(operation_id) {
            return operation_result_from_command_response(response);
        }
        if shared.shutdown_requested.load(Ordering::Acquire)
            || shared.operations.is_cancelled(operation_id)
        {
            return OperationResult::cancelled_with_result(Some(
                serde_json::json!({"outcomeUnknown":true}),
            ));
        }
        if !client.is_connected() {
            return OperationResult::failed(
                "ui_disconnected",
                "UI pipe disconnected before acknowledgement",
            );
        }
        if started.elapsed() >= READY_TIMEOUT {
            return OperationResult::timed_out(
                "command_ack_timeout",
                "UI did not acknowledge the command",
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Delivers PostMessage replies (e.g. action_result for chat menu actions) while the command
/// worker may be busy for minutes opening a chat. The UI waits only 30 s for such replies.
fn reply_loop(receiver: mpsc::Receiver<(String, Value)>, shared: &Arc<SharedState>) {
    // Ends when WorkerHandle::shutdown drops the sender; commands still queued are not run.
    while let Ok((operation_id, payload)) = receiver.recv() {
        if shared.shutdown_requested.load(Ordering::Acquire) {
            break;
        }
        if shared.operations.is_cancelled(&operation_id) {
            shared.publish_operation(&operation_id);
            continue;
        }
        if !shared.operations.mark_running(&operation_id) {
            continue;
        }
        shared.publish_operation(&operation_id);
        let client = shared.live_pipe.read().clone();
        let result = match client {
            Some(client) if client.is_connected() => {
                send_and_wait(&client, &operation_id, shared, "postMessage", Some(payload))
            }
            _ => OperationResult::failed("ui_not_connected", "UI pipe is not connected"),
        };
        finish_operation(shared, &operation_id, result);
    }
}

fn initial_config_payload(
    config: &RuntimeConfig,
    generation: u64,
    web_plugin_settings: &WebPluginSettings,
    refresh: Option<&RefreshCredentials>,
) -> Value {
    serde_json::json!({
        "apiBaseUrl": config.api_base_url,
        "companyId": config.company_id,
        "accessToken": config.access_token,
        "generation": generation,
        "chatMenuActions": config.chat_menu_actions,
        "webPluginSettings": web_plugin_settings.to_value(),
        // Kept by the UI process outside the page-visible configuration.
        "refresh": credentials_payload(refresh),
    })
}

/// Defense in depth: an operation result never carries a token.
fn strip_token_fields(result: Value) -> Value {
    match result {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(key, _)| !key.to_ascii_lowercase().contains("token"))
                .map(|(key, value)| (key, strip_token_fields(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(strip_token_fields).collect()),
        other => other,
    }
}

fn access_token_payload(access_token: &str) -> Value {
    serde_json::json!({ "accessToken": access_token })
}

/// Result of SetWebPluginSettings while no chat window is connected (contract 0.7.0 §7).
fn stored_settings_result(settings: &WebPluginSettings) -> Value {
    serde_json::json!({
        "lang": settings.lang,
        "effectiveLang": effective_plugin_lang(&settings.lang),
        "rendered": false,
        "appliedOnFirstRender": true,
    })
}

enum ResultState {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

struct OperationResult {
    state: ResultState,
    code: String,
    message: String,
    result: Option<Value>,
}

impl OperationResult {
    fn completed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::completed_with_result(code, message, None)
    }

    fn completed_with_result(
        code: impl Into<String>,
        message: impl Into<String>,
        result: Option<Value>,
    ) -> Self {
        Self {
            state: ResultState::Completed,
            code: code.into(),
            message: message.into(),
            result,
        }
    }

    fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::failed_with_result(code, message, None)
    }

    fn failed_with_result(
        code: impl Into<String>,
        message: impl Into<String>,
        result: Option<Value>,
    ) -> Self {
        Self {
            state: ResultState::Failed,
            code: code.into(),
            message: message.into(),
            result,
        }
    }

    fn cancelled() -> Self {
        Self::cancelled_with_result(None)
    }

    fn cancelled_with_result(result: Option<Value>) -> Self {
        Self {
            state: ResultState::Cancelled,
            code: "cancelled".to_string(),
            message: "Operation cancelled".to_string(),
            result,
        }
    }

    fn timed_out(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::timed_out_with_result(code, message, None)
    }

    fn timed_out_with_result(
        code: impl Into<String>,
        message: impl Into<String>,
        result: Option<Value>,
    ) -> Self {
        Self {
            state: ResultState::TimedOut,
            code: code.into(),
            message: message.into(),
            result,
        }
    }

    fn is_completed(&self) -> bool {
        matches!(self.state, ResultState::Completed)
    }
}

fn operation_result_from_command_response(response: Value) -> OperationResult {
    let success = response
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let code = response
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or(if success {
            "command_completed"
        } else {
            "api_invalid_response"
        })
        .to_string();
    let message = response
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(if success {
            "Command completed"
        } else {
            "Easy Busy command failed"
        })
        .to_string();
    let result = response.get("result").cloned();

    if success {
        OperationResult::completed_with_result(code, message, result)
    } else if code == "api_cancelled" {
        OperationResult::cancelled_with_result(result)
    } else if code == "api_timeout" {
        OperationResult::timed_out_with_result(code, message, result)
    } else {
        OperationResult::failed_with_result(code, message, result)
    }
}

fn json_scalar_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn mark_opened(mut result: Value, opened: bool) -> Value {
    if !result.is_object() {
        result = serde_json::json!({ "resolved": result });
    }
    if let Some(object) = result.as_object_mut() {
        object.insert("opened".to_string(), Value::Bool(opened));
    }
    result
}

fn worker_loop(
    receiver: mpsc::Receiver<WorkerCommand>,
    shared: &Arc<SharedState>,
    runtime: &mut WorkerRuntime,
) {
    // Ends when WorkerHandle::shutdown drops the sender; commands still queued are not run.
    while let Ok(command) = receiver.recv() {
        if shared.shutdown_requested.load(Ordering::Acquire) {
            break;
        }
        if shared.operations.is_cancelled(&command.operation_id) {
            shared.publish_operation(&command.operation_id);
            continue;
        }
        if !shared.operations.mark_running(&command.operation_id) {
            continue;
        }
        shared.publish_operation(&command.operation_id);

        let result = runtime.execute(&command.operation_id, command.action, shared);
        finish_operation(shared, &command.operation_id, result);
    }
}

fn finish_operation(shared: &SharedState, operation_id: &str, outcome: OperationResult) {
    let OperationResult {
        state,
        code,
        message,
        result,
    } = outcome;
    let operations = &shared.operations;
    if matches!(state, ResultState::Failed | ResultState::TimedOut) {
        shared.set_error(message.as_str());
    }
    let changed = match state {
        ResultState::Completed => {
            operations.complete_with_result(operation_id, &code, &message, result)
        }
        ResultState::Failed => operations.fail_with_result(operation_id, &code, &message, result),
        // Not `cancel`: that refuses `configure`, which would then stay `running` forever.
        ResultState::Cancelled => operations.finish_cancelled(operation_id, result),
        ResultState::TimedOut => {
            operations.time_out_with_result(operation_id, &code, &message, result)
        }
    };
    if changed {
        if matches!(state, ResultState::Completed) {
            shared.clear_error();
        }
        shared.publish_operation(operation_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn failure_code(handle: &WorkerHandle, error: &EnqueueError) -> String {
        let operation = handle.shared.operations.snapshot(&error.operation_id);
        operation.unwrap().code
    }

    #[test]
    fn enqueue_rejects_immediately_when_bounded_queue_is_full() {
        let (handle, _receiver) = WorkerHandle::for_test(1);

        assert!(handle.enqueue("noop", WorkerAction::Noop).is_ok());
        let error = handle
            .enqueue("noop", WorkerAction::Noop)
            .expect_err("second command must be rejected");

        assert_eq!(failure_code(&handle, &error), "queue_full");
    }

    #[test]
    fn pull_is_default_and_push_requires_explicit_opt_in() {
        let shared = SharedState::new();

        assert!(!shared.push_events_enabled.load(Ordering::Relaxed));
        shared.set_push_events_enabled(true);
        assert!(shared.push_events_enabled.load(Ordering::Relaxed));
    }

    #[test]
    fn cancelled_result_finishes_a_running_configure() {
        // A repeated Init interrupted by shutdown returns Cancelled from start_ui/open.
        let shared = SharedState::new();
        let id = shared.operations.create("configure", 1);
        assert!(shared.operations.mark_running(&id));

        finish_operation(&shared, &id, OperationResult::cancelled());

        let status: serde_json::Value =
            serde_json::from_str(&shared.operations.status_json(&id)).unwrap();
        assert_eq!(status["state"], "cancelled");
        assert!(shared.events.has_events());
    }

    #[test]
    fn navigation_waits_for_react_ready() {
        let shared = std::sync::Arc::new(SharedState::new());
        let id = shared.operations.create("navigate", 1);
        let page = shared.clone();
        let ready_later = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            page.browser_ready.store(true, Ordering::Release);
        });
        let started = std::time::Instant::now();
        let waited =
            wait_until_browser_ready(&shared, &id, || true, std::time::Duration::from_secs(5));
        ready_later.join().unwrap();
        assert!(waited.is_ok());
        assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    }

    #[test]
    fn navigation_wait_times_out_disconnects_and_cancels() {
        let shared = SharedState::new();
        let id = shared.operations.create("navigate", 1);
        let code = |result: Result<(), OperationResult>| result.map(|_| ()).unwrap_err().code;
        let timeout = std::time::Duration::from_millis(60);
        assert_eq!(
            code(wait_until_browser_ready(&shared, &id, || true, timeout)),
            "react_ready_timeout"
        );
        assert_eq!(
            code(wait_until_browser_ready(&shared, &id, || false, timeout)),
            "ui_disconnected"
        );
        assert!(shared.operations.cancel(&id));
        assert!(wait_until_browser_ready(&shared, &id, || true, timeout).is_err());
    }

    #[test]
    fn rejected_enqueue_finishes_operation_with_failure_event() {
        let (handle, _receiver) = WorkerHandle::for_test(1);
        let _first = handle.enqueue("noop", WorkerAction::Noop).unwrap();

        let error = handle.enqueue("navigate", WorkerAction::Noop).unwrap_err();
        let status: serde_json::Value =
            serde_json::from_str(&handle.shared.operations.status_json(&error.operation_id))
                .unwrap();

        assert_eq!(status["state"], "failed");
        assert_eq!(status["code"], "queue_full");
        assert!(handle.shared.events.has_events());
    }

    #[test]
    fn command_result_maps_success_and_partial_failure() {
        let success = operation_result_from_command_response(serde_json::json!({
            "operationId": "op-1",
            "success": true,
            "code": "chat_resolved",
            "result": { "chat": { "id": 77 } }
        }));
        assert!(success.is_completed());
        assert_eq!(success.result.unwrap()["chat"]["id"], 77);

        let failure = operation_result_from_command_response(serde_json::json!({
            "operationId": "op-2",
            "success": false,
            "code": "api_validation_failed",
            "message": "invalid",
            "result": { "contact": { "id": "42" } }
        }));
        assert!(matches!(failure.state, ResultState::Failed));
        assert_eq!(failure.result.unwrap()["contact"]["id"], "42");
    }

    #[test]
    fn initial_config_payload_contains_chat_menu_actions() {
        let actions = serde_json::json!([{"id": "view_contact"}]);
        let config = RuntimeConfig {
            api_base_url: "https://api.easy-busy.cloud".to_string(),
            company_id: "company-1".to_string(),
            access_token: "secret".to_string(),
            pipe_name: r"\\.\pipe\EasyBusyChat-test".to_string(),
            connection: Arc::new(None),
            chat_menu_actions: Some(actions.clone()),
        };

        let settings = WebPluginSettings {
            lang: "en-US".to_string(),
            muted: true,
            ..Default::default()
        };
        let payload = initial_config_payload(&config, 3, &settings, None);

        assert_eq!(payload["generation"], 3);
        assert_eq!(payload["chatMenuActions"], actions);
        assert_eq!(payload["webPluginSettings"]["lang"], "en-US");
        assert_eq!(payload["webPluginSettings"]["muted"], true);
        assert_eq!(
            payload["webPluginSettings"]["theme"]["colors"],
            serde_json::json!({})
        );
    }

    #[test]
    fn settings_without_ui_are_stored_and_reported_as_not_yet_applied() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let result = runtime.execute("op-settings", WorkerAction::ApplyWebPluginSettings, &shared);
        assert!(result.is_completed());
        assert_eq!(result.code, "web_plugin_settings_stored");
        assert_eq!(
            result.result.unwrap(),
            serde_json::json!({
                "lang": "uk-UA",
                "effectiveLang": "uk-UA",
                "rendered": false,
                "appliedOnFirstRender": true,
            })
        );

        shared.web_plugin_settings.write().lang = "kk-KZ".to_string();
        let result = runtime.execute("op-settings", WorkerAction::ApplyWebPluginSettings, &shared);
        let result = result.result.unwrap();
        assert_eq!(result["lang"], "kk-KZ");
        assert_eq!(result["effectiveLang"], "ru-RU");
    }

    fn test_config(access_token: &str) -> RuntimeConfig {
        RuntimeConfig {
            api_base_url: "https://api.easy-busy.cloud".to_string(),
            company_id: "company-1".to_string(),
            access_token: access_token.to_string(),
            pipe_name: r"\\.\pipe\EasyBusyChat-test".to_string(),
            connection: Arc::new(None),
            chat_menu_actions: None,
        }
    }

    #[test]
    fn set_access_token_requires_configuration() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let result = runtime.execute(
            "op-token",
            WorkerAction::SetAccessToken("rotated".to_string()),
            &shared,
        );
        assert!(matches!(result.state, ResultState::Failed));
        assert_eq!(result.code, "not_initialized");
        assert!(!result.message.contains("rotated"));
    }

    #[test]
    fn set_access_token_without_ui_is_stored_for_the_next_start() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        assert!(runtime
            .execute(
                "op-configure",
                WorkerAction::Configure(test_config("initial")),
                &shared
            )
            .is_completed());
        let result = runtime.execute(
            "op-token",
            WorkerAction::SetAccessToken("rotated-token".to_string()),
            &shared,
        );
        assert!(result.is_completed());
        assert_eq!(result.code, "access_token_stored");
        assert!(result.result.is_none());
        assert!(!result.message.contains("rotated-token"));
        let config = runtime.config.as_ref().unwrap();
        assert_eq!(config.access_token, "rotated-token");
        // A later UI start sends the rotated token with setConfig.
        let payload = initial_config_payload(config, 1, &WebPluginSettings::default(), None);
        assert_eq!(payload["accessToken"], "rotated-token");
    }

    #[test]
    fn set_access_token_ipc_payload_matches_contract() {
        assert_eq!(
            access_token_payload("token-1"),
            serde_json::json!({"accessToken":"token-1"})
        );
    }

    #[test]
    fn webhook_without_configuration_fails_before_starting_ui() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let request = WebhookRequest::set("", "https://hooks.example.com/x", "secret").unwrap();
        let result = runtime.execute("op-webhook", WorkerAction::Webhook(request), &shared);
        assert!(matches!(result.state, ResultState::Failed));
        assert_eq!(result.code, "not_initialized");
        assert!(!shared.readiness.read().process_started);
    }

    #[test]
    fn unread_counts_and_draft_without_configuration_fail_before_starting_ui() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let result = runtime.execute("op-unread", WorkerAction::GetUnreadCounts, &shared);
        assert!(matches!(result.state, ResultState::Failed));
        assert_eq!(result.code, "not_initialized");
        let request = DraftRequest::new("Telegram", "acc", "1", "secret draft").unwrap();
        let result = runtime.execute("op-draft", WorkerAction::SetDraft(request), &shared);
        assert!(matches!(result.state, ResultState::Failed));
        assert_eq!(result.code, "not_initialized");
        assert!(!result.message.contains("secret"));
        assert!(!shared.readiness.read().process_started);
    }

    #[test]
    fn unread_and_draft_command_results_pass_through() {
        let loaded = operation_result_from_command_response(serde_json::json!({
            "operationId": "op-1", "success": true, "code": "unread_counts_loaded",
            "result": {"totalUnreadChatCount": 3, "providers": [], "accounts": []}
        }));
        assert!(loaded.is_completed());
        assert_eq!(loaded.code, "unread_counts_loaded");
        assert_eq!(loaded.result.unwrap()["totalUnreadChatCount"], 3);
        let cleared = operation_result_from_command_response(serde_json::json!({
            "operationId": "op-2", "success": true, "code": "draft_cleared",
            "result": {"provider":"Telegram","accountId":"a","chatId":"1","cleared":true,"pageNotified":false}
        }));
        assert_eq!(cleared.code, "draft_cleared");
        assert_eq!(cleared.result.unwrap()["cleared"], true);
    }

    #[test]
    fn webhook_command_result_code_and_result_pass_through() {
        let loaded = operation_result_from_command_response(serde_json::json!({
            "operationId": "op-1",
            "success": true,
            "code": "webhook_loaded",
            "result": {"configured": true, "scope": "company", "accountId": null, "webhook": {"url": "https://x"}}
        }));
        assert!(loaded.is_completed());
        assert_eq!(loaded.code, "webhook_loaded");
        assert_eq!(loaded.result.unwrap()["scope"], "company");

        let unauthorized = operation_result_from_command_response(serde_json::json!({
            "operationId": "op-2",
            "success": false,
            "code": "api_unauthorized",
            "message": "Unauthorized"
        }));
        assert!(matches!(unauthorized.state, ResultState::Failed));
        assert_eq!(unauthorized.code, "api_unauthorized");
    }

    #[test]
    fn chat_operation_and_refresh_without_configuration_fail_before_starting_ui() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let request = ChatOpRequest::get_tags("").unwrap();
        let result = runtime.execute("op-tags", WorkerAction::ChatOperation(request), &shared);
        assert_eq!(result.code, "not_initialized");
        let result = runtime.execute("op-refresh", WorkerAction::RefreshAccessToken, &shared);
        assert_eq!(result.code, "not_initialized");
        assert!(!shared.readiness.read().process_started);
    }

    #[test]
    fn refresh_without_refresh_token_fails_with_auth_error_event() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        runtime.execute("op-c", WorkerAction::Configure(test_config("old")), &shared);
        while shared.events.pop().is_some() {}
        let result = runtime.execute("op-refresh", WorkerAction::RefreshAccessToken, &shared);
        assert!(matches!(result.state, ResultState::Failed));
        assert_eq!(result.code, "refresh_token_not_set");
        let event: Value = serde_json::from_str(&shared.events.pop().unwrap()).unwrap();
        assert_eq!(event["event"], "auth_error");
        assert_eq!(event["payload"]["code"], "refresh_token_not_set");
        assert!(!shared.readiness.read().process_started);
    }

    #[test]
    fn sync_refresh_token_without_ui_reports_set_or_cleared_without_the_token() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        *shared.refresh_credentials.write() =
            RefreshCredentials::parse("client", "refresh-secret").unwrap();
        let result = runtime.execute("op-s", WorkerAction::SyncRefreshToken, &shared);
        assert_eq!(result.code, "refresh_token_set");
        assert!(result.result.is_none());
        assert!(!result.message.contains("refresh-secret"));
        *shared.refresh_credentials.write() = None;
        let result = runtime.execute("op-s", WorkerAction::SyncRefreshToken, &shared);
        assert_eq!(result.code, "refresh_token_cleared");
    }

    #[test]
    fn refreshed_tokens_from_the_ui_replace_the_stored_ones_like_set_access_token() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        runtime.execute(
            "op-c",
            WorkerAction::Configure(test_config("old-access")),
            &shared,
        );
        *shared.refresh_credentials.write() =
            RefreshCredentials::parse("client", "old-refresh").unwrap();
        runtime.ui_refresh_token = Some("old-refresh".to_string());
        shared.events.push(
            r#"{"event":"token_refreshed","payload":{"accessToken":"new-access","refreshToken":"new-refresh","source":"auto"}}"#
                .to_string(),
        );
        runtime.execute("op-n", WorkerAction::Noop, &shared);
        let config = runtime.config.as_ref().unwrap();
        assert_eq!(config.access_token, "new-access");
        let credentials = shared.refresh_credentials.read().clone().unwrap();
        assert_eq!(credentials.refresh_token, "new-refresh");
        assert_eq!(credentials.integration_client, "client");
        let payload =
            initial_config_payload(config, 1, &WebPluginSettings::default(), Some(&credentials));
        assert_eq!(payload["accessToken"], "new-access");
        assert_eq!(
            payload["refresh"],
            serde_json::json!({"integrationClient":"client","refreshToken":"new-refresh"})
        );
        // A refresh token set by 1C wins over a rotation of the one it replaced, even when
        // the UI reports that rotation only afterwards.
        shared
            .refresh_credentials
            .write()
            .as_mut()
            .unwrap()
            .refresh_token = "set-by-1c".to_string();
        shared.events.push(
            r#"{"event":"token_refreshed","payload":{"accessToken":"newer","refreshToken":"captured"}}"#
                .to_string(),
        );
        runtime.execute("op-n", WorkerAction::Noop, &shared);
        assert_eq!(
            shared
                .refresh_credentials
                .read()
                .clone()
                .unwrap()
                .refresh_token,
            "set-by-1c"
        );
        assert_eq!(runtime.config.as_ref().unwrap().access_token, "newer");
        // A new Init drops captured tokens.
        shared
            .events
            .push(r#"{"event":"token_refreshed","payload":{"accessToken":"stale"}}"#.to_string());
        runtime.execute(
            "op-c",
            WorkerAction::Configure(test_config("init-token")),
            &shared,
        );
        runtime.execute("op-n", WorkerAction::Noop, &shared);
        assert_eq!(runtime.config.as_ref().unwrap().access_token, "init-token");
    }

    #[test]
    fn a_rotation_1c_has_stored_already_is_followed_by_the_next_one() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        runtime.execute("op-c", WorkerAction::Configure(test_config("a")), &shared);
        runtime.ui_refresh_token = Some("r0".to_string());
        // 1C stored r1 from the first event; the UI rotated again before the worker looked.
        *shared.refresh_credentials.write() = RefreshCredentials::parse("client", "r1").unwrap();
        for (access, refresh) in [("a1", "r1"), ("a2", "r2")] {
            shared.events.push(
                serde_json::json!({"event":"token_refreshed",
                    "payload":{"accessToken":access,"refreshToken":refresh}})
                .to_string(),
            );
        }
        runtime.execute("op-n", WorkerAction::Noop, &shared);
        assert_eq!(runtime.config.as_ref().unwrap().access_token, "a2");
        let credentials = shared.refresh_credentials.read().clone().unwrap();
        assert_eq!(credentials.refresh_token, "r2");
    }

    #[test]
    fn repeated_init_does_not_reopen_a_window_the_user_closed() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let (name, server) = crate::ipc::test_pipe_server();
        let client = PipeClient::connect(&name, std::process::id(), &shared, 1000).unwrap();
        runtime.pipe_client = Some(Arc::new(client));
        runtime.window_shown = true;
        drop(server);
        let result = runtime.execute("op-c", WorkerAction::Configure(test_config("a")), &shared);
        assert_eq!(result.code, "configured");
        assert!(runtime.pipe_client.is_none());
        assert!(!shared.readiness.read().process_started);
    }

    #[test]
    fn idle_threads_stop_promptly_on_shutdown() {
        let mut handle = WorkerHandle::start(Arc::new(SharedState::new())).unwrap();
        handle.shared.set_push_events_enabled(true);
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        handle.shutdown();
        assert!(started.elapsed() < Duration::from_secs(1));
        let error = handle.enqueue("noop", WorkerAction::Noop).unwrap_err();
        assert_eq!(failure_code(&handle, &error), "worker_stopped");
    }

    #[test]
    fn a_fast_command_reports_queued_before_its_result() {
        let mut handle = WorkerHandle::start(Arc::new(SharedState::new())).unwrap();
        for _ in 0..50 {
            let id = handle.enqueue("noop", WorkerAction::Noop).unwrap();
            let started = Instant::now();
            let mut states = Vec::new();
            while states.last().is_none_or(|state| state != "completed") {
                assert!(started.elapsed() < Duration::from_secs(5), "{states:?}");
                let Some(event) = handle.shared.events.pop() else {
                    std::thread::yield_now();
                    continue;
                };
                let event: Value = serde_json::from_str(&event).unwrap();
                assert_eq!(event["payload"]["operationId"], id);
                states.push(event["payload"]["state"].as_str().unwrap().to_string());
            }
            assert_eq!(states, ["queued", "running", "completed"]);
        }
        handle.shutdown();
    }

    #[test]
    fn chat_hash_escapes_every_part() {
        assert_eq!(
            chat_hash("Signal", "a&b", "-1 2"),
            "#provider=Signal&accountid=a%26b&chatid=-1%202"
        );
    }

    #[test]
    fn operation_results_never_carry_token_fields() {
        let stripped = strip_token_fields(serde_json::json!({
            "refreshRotated": true, "source": "manual", "accessToken": "x",
            "nested": [{"token": "y", "keep": 1}]
        }));
        assert_eq!(
            stripped,
            serde_json::json!({"refreshRotated":true,"source":"manual","nested":[{"keep":1}]})
        );
    }

    #[test]
    fn repeated_configure_keeps_web_plugin_settings() {
        let shared = Arc::new(SharedState::new());
        shared.web_plugin_settings.write().lang = "pl-PL".to_string();
        let mut runtime = WorkerRuntime::new();
        for company in ["company-1", "company-2"] {
            let config = RuntimeConfig {
                api_base_url: "https://api.easy-busy.cloud".to_string(),
                company_id: company.to_string(),
                access_token: "secret".to_string(),
                pipe_name: r"\\.\pipe\EasyBusyChat-test".to_string(),
                connection: Arc::new(None),
                chat_menu_actions: None,
            };
            assert!(runtime
                .execute("op-configure", WorkerAction::Configure(config), &shared)
                .is_completed());
        }
        assert_eq!(shared.web_plugin_settings.read().lang, "pl-PL");
    }

    #[test]
    fn every_configure_gets_an_unpredictable_pipe_name() {
        let shared = Arc::new(SharedState::new());
        let mut runtime = WorkerRuntime::new();
        let mut names = Vec::new();
        for _ in 0..2 {
            runtime.execute(
                "op-configure",
                WorkerAction::Configure(test_config("secret")),
                &shared,
            );
            names.push(runtime.config.as_ref().unwrap().pipe_name.clone());
        }
        let prefix = r"\\.\pipe\EasyBusyChat-test-";
        assert!(names
            .iter()
            .all(|name| name.len() == prefix.len() + 32 && name.starts_with(prefix)));
        assert_ne!(names[0], names[1]);
        // Without a running UI a repeated Init neither starts nor shows a window.
        assert!(!runtime.window_shown);
        assert!(runtime.ui_process.is_none());
    }

    #[test]
    fn chat_selection_requires_matching_generation_provider_account_and_chat() {
        let selection = ChatSelection {
            generation: 7,
            provider: "TELEGRAM".to_string(),
            account_id: "account-1".to_string(),
            chat_id: "chat-9".to_string(),
        };

        assert!(selection.matches(7, "telegram", "account-1", "chat-9"));
        assert!(!selection.matches(6, "telegram", "account-1", "chat-9"));
        assert!(!selection.matches(7, "telegram", "account-2", "chat-9"));
        assert!(!selection.matches(7, "telegram", "account-1", "chat-8"));
    }
    #[test]
    fn local_api_failure_is_published_to_push_without_a_ui_pipe() {
        let shared = SharedState::new();
        shared.set_push_events_enabled(true);
        let id = shared.operations.create("openChatByIdentity", 1);
        shared
            .operations
            .fail(&id, "api_validation_failed", "The Id field is required.");
        shared.publish_operation_snapshot(&id);
        let push: Value = serde_json::from_str(&shared.events.pop_push().unwrap()).unwrap();
        assert_eq!(push["event"], "operation");
        assert_eq!(push["payload"]["operationId"], id);
        assert_eq!(push["payload"]["message"], "The Id field is required.");
        assert!(shared.events.pop().is_some());
    }
}
