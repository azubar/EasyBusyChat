use easy_busy_chat_ipc_protocol::{command_log_summary, FrameError, NdjsonDecoder};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
/// NDJSON frame limit of the pipe in both directions (the DLL decoder uses the same value).
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const EVENT_QUEUE_CAPACITY: usize = 256;
/// Page events may fill the queue only up to here; the rest stays free for this process's own
/// events (commandResult, token_refreshed), so a busy page cannot crowd them out.
const PAGE_EVENT_QUEUE_LIMIT: usize = 192;
/// Operations awaiting a page answer; a page that never answers cannot grow this without bound.
const MAX_PAGE_OPERATIONS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafeHandle(pub HANDLE);

unsafe impl Send for SafeHandle {}
unsafe impl Sync for SafeHandle {}

/// Command from DLL
#[derive(serde::Deserialize)]
pub struct IpcCommand {
    pub action: String,
    #[serde(rename = "operationId", default)]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// Event to DLL
#[derive(serde::Serialize, Debug)]
pub struct IpcEvent {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

/// Configuration change of a page command, made once the page reports success, so a value the
/// page rejected never reaches get_config (and with it a reload).
#[derive(Clone, Debug, PartialEq)]
pub enum ConfigUpdate {
    ChatMenuActions(serde_json::Value),
    WebPluginSettings(serde_json::Value),
}

impl ConfigUpdate {
    pub fn apply(self, config: &mut crate::ChatConfig) {
        match self {
            Self::ChatMenuActions(actions) => config.chat_menu_actions = Some(actions),
            Self::WebPluginSettings(settings) => config.web_plugin_settings = Some(settings),
        }
    }
}

/// A command handed to page JavaScript, which posts its commandResult itself.
#[derive(Clone, Debug, PartialEq)]
pub struct PageOperation {
    /// False for an internal id (command without operationId): the DLL expects no result.
    pub forward: bool,
    pub on_success: Option<ConfigUpdate>,
}

/// Operation ids whose result may come from the page. A page commandResult with any other id
/// (or a second one for the same id) is dropped, so page script cannot answer 1C operations
/// it was never given.
#[derive(Default)]
pub struct PageOperations {
    pending: VecDeque<(String, PageOperation)>,
}

impl PageOperations {
    pub fn expect(&mut self, operation_id: String, operation: PageOperation) {
        self.pending.retain(|(id, _)| *id != operation_id);
        if self.pending.len() >= MAX_PAGE_OPERATIONS {
            if let Some((id, _)) = self.pending.pop_front() {
                log::warn!("Page operation expired without a result: operationId={id}");
            }
        }
        self.pending.push_back((operation_id, operation));
    }

    pub fn take(&mut self, operation_id: &str) -> Option<PageOperation> {
        let index = self.pending.iter().position(|(id, _)| id == operation_id)?;
        self.pending.remove(index).map(|(_, operation)| operation)
    }
}

/// Splits a command's configuration change into (apply now, apply on page success). While the
/// page is still loading, its setter may not exist yet (the command then fails) and its own
/// get_config in onConfigReady would read the old value, so the change is stored at once; a
/// ready page stores it only after it has accepted the value.
fn schedule_config_update(
    update: Option<ConfigUpdate>,
    page_ready: bool,
) -> (Option<ConfigUpdate>, Option<ConfigUpdate>) {
    if page_ready {
        (None, update)
    } else {
        (update, None)
    }
}

/// Id for a page command without operationId whose answer is still needed (settings).
fn internal_page_operation_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("ui-internal-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// The NDJSON frame of an event. A frame over the limit is never written (the DLL would drop
/// the connection): a commandResult becomes a correlated failure, anything else is dropped.
fn event_frame(event: &IpcEvent) -> Option<Vec<u8>> {
    let mut data = serde_json::to_vec(event).ok()?;
    if data.len() < MAX_FRAME_BYTES {
        data.push(b'\n');
        return Some(data);
    }
    let operation_id = event
        .payload
        .as_ref()
        .filter(|_| event.event == "commandResult")
        .and_then(|payload| payload.get("operationId"))
        .and_then(serde_json::Value::as_str);
    let Some(operation_id) = operation_id else {
        log::warn!(
            "Dropping oversized IPC event: event={}, bytes={}",
            event.event,
            data.len()
        );
        return None;
    };
    log::warn!(
        "Command result exceeds the IPC frame limit: operationId={operation_id}, bytes={}",
        data.len()
    );
    let failure = IpcEvent {
        event: "commandResult".to_string(),
        payload: Some(crate::commands::command_failure(
            operation_id,
            "result_too_large",
            "Command result exceeds the 1 MiB IPC frame limit",
            None,
        )),
    };
    let mut data = serde_json::to_vec(&failure).ok()?;
    data.push(b'\n');
    (data.len() <= MAX_FRAME_BYTES).then_some(data)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventSource {
    /// Generated by this process: losing it would leave a 1C operation waiting.
    Host,
    /// Forwarded from the page: dropped under pressure, never a reason to disconnect.
    Page,
}

#[derive(Debug, PartialEq, Eq)]
enum QueueOutcome {
    Queued,
    /// A page event while the queue holds PAGE_EVENT_QUEUE_LIMIT events or more.
    PageDropped,
    Full,
    Stopped,
}

/// Bounded queue to the pipe writer, with the number of events waiting in it.
struct EventQueue {
    tx: std::sync::mpsc::SyncSender<IpcEvent>,
    queued: Arc<AtomicUsize>,
}

impl EventQueue {
    fn new() -> (Self, std::sync::mpsc::Receiver<IpcEvent>, Arc<AtomicUsize>) {
        let (tx, rx) = std::sync::mpsc::sync_channel::<IpcEvent>(EVENT_QUEUE_CAPACITY);
        let queued = Arc::new(AtomicUsize::new(0));
        let queue = Self {
            tx,
            queued: queued.clone(),
        };
        (queue, rx, queued)
    }

    fn push(&self, event: IpcEvent, source: EventSource) -> QueueOutcome {
        if source == EventSource::Page
            && self.queued.load(Ordering::Acquire) >= PAGE_EVENT_QUEUE_LIMIT
        {
            return QueueOutcome::PageDropped;
        }
        self.queued.fetch_add(1, Ordering::AcqRel);
        match self.tx.try_send(event) {
            Ok(()) => QueueOutcome::Queued,
            Err(error) => {
                self.queued.fetch_sub(1, Ordering::AcqRel);
                match error {
                    std::sync::mpsc::TrySendError::Full(_) if source == EventSource::Page => {
                        QueueOutcome::PageDropped
                    }
                    std::sync::mpsc::TrySendError::Full(_) => QueueOutcome::Full,
                    std::sync::mpsc::TrySendError::Disconnected(_) => QueueOutcome::Stopped,
                }
            }
        }
    }
}

fn send_command_result(app_handle: &tauri::AppHandle, payload: serde_json::Value) {
    send_event_to_dll(
        app_handle,
        IpcEvent {
            event: "commandResult".to_string(),
            payload: Some(payload),
        },
    );
}

/// Queues an event to the DLL through the pipe server (same path as WebView events).
pub(crate) fn send_event_to_dll(app_handle: &tauri::AppHandle, event: IpcEvent) {
    use tauri::Manager;
    let state = app_handle.state::<crate::AppState>();
    let pipe_server = state.pipe_server.lock().unwrap();
    if let Some(server) = pipe_server.as_ref() {
        server.send_event(event);
    } else {
        log::warn!(
            "Cannot send event because pipe server is unavailable: event={}",
            event.event
        );
    }
}

/// Registers an API operation on the pipe reader; on failure the commandResult is sent here.
fn register_api_operation(
    app_handle: &tauri::AppHandle,
    operation_id: &str,
) -> Option<std::sync::Arc<crate::easybusy_api::OperationControl>> {
    use tauri::Manager;
    let registered = app_handle
        .state::<crate::AppState>()
        .api_operations
        .lock()
        .unwrap()
        .register(operation_id);
    match registered {
        Ok(control) => Some(control),
        Err(code) => {
            send_command_result(
                app_handle,
                crate::commands::command_failure(
                    operation_id,
                    code,
                    "API operation cannot start",
                    None,
                ),
            );
            None
        }
    }
}

/// `setRefreshToken`: `null` clears, `{integrationClient, refreshToken}` sets.
fn apply_refresh_credentials(
    app_handle: &tauri::AppHandle,
    operation_id: &str,
    payload: &serde_json::Value,
) -> serde_json::Value {
    use tauri::Manager;
    let refresher = &app_handle.state::<crate::AppState>().refresher;
    if payload.is_null() {
        refresher.set_credentials(None);
        return serde_json::json!({"operationId":operation_id,"success":true,"code":"refresh_token_cleared"});
    }
    match serde_json::from_value::<crate::easybusy_api::RefreshCredentials>(payload.clone()) {
        Ok(credentials) if credentials.is_valid() => {
            refresher.set_credentials(Some(credentials));
            serde_json::json!({"operationId":operation_id,"success":true,"code":"refresh_token_set"})
        }
        _ => crate::commands::command_failure(
            operation_id,
            "invalid_refresh_token",
            "Invalid refresh credentials",
            None,
        ),
    }
}

/// Helper to write all bytes to a synchronous Windows pipe handle.
fn pipe_write_all(handle: HANDLE, mut bytes: &[u8]) -> Result<(), &'static str> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !bytes.is_empty() {
        if std::time::Instant::now() >= deadline {
            return Err("Pipe write deadline exceeded");
        }
        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                handle,
                bytes.as_ptr(),
                bytes.len().min(4096) as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err("WriteFile returned 0");
        }
        if written == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        bytes = &bytes[written as usize..];
    }
    Ok(())
}

fn set_pipe_nonblocking(handle: HANDLE, context: &str) -> bool {
    let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    let ok = unsafe {
        SetNamedPipeHandleState(handle, &mode, std::ptr::null_mut(), std::ptr::null_mut())
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        log::warn!(
            "Failed to switch pipe handle to nonblocking mode: context={}, error={}",
            context,
            err
        );
        false
    } else {
        log::info!(
            "Pipe handle switched to nonblocking mode: context={}",
            context
        );
        true
    }
}

struct PipeConnection {
    handle: SafeHandle,
    failed: std::sync::atomic::AtomicBool,
}
impl PipeConnection {
    fn disconnect(&self) {
        if !self.failed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            unsafe {
                DisconnectNamedPipe(self.handle.0);
            }
        }
    }
}
impl Drop for PipeConnection {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle.0);
        }
    }
}

pub struct PipeServer {
    _active_handle: Arc<Mutex<Option<Arc<PipeConnection>>>>,
    events: EventQueue,
}

impl PipeServer {
    pub fn start(pipe_name: String, app_handle: tauri::AppHandle) -> Self {
        let active_handle = Arc::new(Mutex::new(None));
        let active_handle_clone = active_handle.clone();

        let (events, rx, queued) = EventQueue::new();

        std::thread::spawn(move || {
            Self::run_loop(pipe_name, app_handle, active_handle_clone);
        });

        let active_handle_writer = active_handle.clone();
        std::thread::spawn(move || {
            while let Ok(event) = rx.recv() {
                queued.fetch_sub(1, Ordering::AcqRel);
                let event_name = event.event.clone();
                // Keep the connection alive throughout the write without holding the mutex.
                let handle_opt = {
                    let handle_lock = active_handle_writer.lock().unwrap();
                    handle_lock.clone()
                };

                if let Some(safe_handle) = handle_opt {
                    if safe_handle
                        .failed
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        continue;
                    }
                    let handle = safe_handle.handle.0;
                    // An oversized event never costs the connection (see event_frame).
                    let Some(data) = event_frame(&event) else {
                        continue;
                    };
                    let bytes = data.as_slice();
                    // Name and size only: payloads (e.g. token_refreshed) are never logged.
                    log::info!(
                        "Writing event to DLL pipe: {}",
                        easy_busy_chat_ipc_protocol::event_log_summary(&event_name, bytes.len())
                    );
                    if let Err(e) = pipe_write_all(handle, bytes) {
                        safe_handle.disconnect();
                        log::error!("Pipe write_all failed for event {}: {}", event_name, e);
                    } else {
                        log::info!("Event written to DLL pipe: event={}", event_name);
                    }
                } else {
                    log::warn!(
                        "Cannot write event to DLL pipe because no client is connected: event={}",
                        event_name
                    );
                }
            }
        });

        Self {
            _active_handle: active_handle,
            events,
        }
    }

    fn run_loop(
        pipe_name: String,
        app_handle: tauri::AppHandle,
        active_handle: Arc<Mutex<Option<Arc<PipeConnection>>>>,
    ) {
        let pipe_name_w: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();

        // Secure Named Pipe: fail closed if security attributes cannot be initialized (Hypothesis 26)
        let user_sa = match UserSecurityAttributes::new() {
            Some(sa) => sa,
            None => {
                log::error!("Security violation: failed to create user security attributes. Named pipe server will not start.");
                return;
            }
        };
        let sa_ptr = user_sa.as_ptr();
        // Whether this process has owned the pipe name (a recreate after a disconnect).
        let mut owned_before = false;
        let mut failed_creates = 0u32;

        loop {
            // FIRST_PIPE_INSTANCE: fail instead of joining a pipe that another process created
            // under this name. The previous instance is closed at the end of the last pass (a
            // writer still holding it for a moment only makes this retry).
            // REJECT_REMOTE_CLIENTS: local clients only (Vista+).
            let pipe_handle = unsafe {
                CreateNamedPipeW(
                    pipe_name_w.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    sa_ptr,
                )
            };

            if pipe_handle == INVALID_HANDLE_VALUE {
                let error = unsafe { GetLastError() };
                failed_creates += 1;
                log::error!("CreateNamedPipeW failed, error={}", error);
                if pipe_create_failure(error, owned_before, failed_creates)
                    == PipeCreateFailure::Exit
                {
                    // Another process holds this pipe name: never serve (or wait for) it.
                    log::error!("Pipe name is held by another process. Exiting.");
                    app_handle.exit(1);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
            owned_before = true;
            failed_creates = 0;

            log::info!("Named Pipe server listening on {}", pipe_name);

            let connected = unsafe { ConnectNamedPipe(pipe_handle, std::ptr::null_mut()) != 0 };
            let error = unsafe { GetLastError() };
            let is_connected = connected || (error == ERROR_PIPE_CONNECTED);

            if !is_connected {
                log::error!("ConnectNamedPipe failed, error={}", error);
                unsafe {
                    CloseHandle(pipe_handle);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }

            log::info!("Client connected to named pipe");
            if !set_pipe_nonblocking(pipe_handle, "server command reader") {
                unsafe {
                    DisconnectNamedPipe(pipe_handle);
                    CloseHandle(pipe_handle);
                }
                continue;
            }

            let connection = Arc::new(PipeConnection {
                handle: SafeHandle(pipe_handle),
                failed: std::sync::atomic::AtomicBool::new(false),
            });
            {
                let mut active = active_handle.lock().unwrap();
                *active = Some(connection.clone());
            }

            let mut buffer = vec![0u8; 65536];
            let mut decoder = NdjsonDecoder::new(1024 * 1024);

            loop {
                if connection.failed.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let mut bytes_read = 0u32;
                let result = unsafe {
                    ReadFile(
                        pipe_handle,
                        buffer.as_mut_ptr(),
                        buffer.len() as u32,
                        &mut bytes_read,
                        std::ptr::null_mut(),
                    )
                };

                if result == 0 {
                    let error = unsafe { GetLastError() };
                    if error == ERROR_NO_DATA {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        continue;
                    }
                    log::info!("Client disconnected from named pipe, read_error={}", error);
                    break;
                }

                if bytes_read == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    continue;
                }

                // A bad frame is skipped; the frames after it are still read.
                for frame in decoder.push_lossy(&buffer[..bytes_read as usize]) {
                    let line = match frame {
                        Ok(line) => line,
                        Err(FrameError::TooLarge) => {
                            log::warn!("Command frame exceeds 1 MiB and is skipped");
                            continue;
                        }
                        Err(FrameError::InvalidUtf8) => {
                            log::warn!("Command frame contains invalid UTF-8 and is skipped");
                            continue;
                        }
                    };
                    if let Ok(cmd) = serde_json::from_str::<IpcCommand>(&line) {
                        Self::handle_command(cmd, &app_handle);
                    } else {
                        log::warn!("Failed to parse IPC command: bytes={}", line.len());
                    }
                }
            }

            {
                let mut active = active_handle.lock().unwrap();
                *active = None;
            }

            connection.disconnect();
            // Closes the instance (PipeConnection::drop) unless the writer still holds it.
            drop(connection);
        }
    }

    fn handle_command(cmd: IpcCommand, app_handle: &tauri::AppHandle) {
        use tauri::Manager;
        log::debug!(
            "Received command: {}",
            command_log_summary(&cmd.action, &cmd.payload)
        );
        if cmd.action == "quit" {
            app_handle.exit(0);
            return;
        }
        if cmd.action == "cancelOperation" {
            if let Some(id) = cmd
                .payload
                .get("operationId")
                .and_then(serde_json::Value::as_str)
            {
                app_handle
                    .state::<crate::AppState>()
                    .api_operations
                    .lock()
                    .unwrap()
                    .cancel(id);
            }
            return;
        }
        if matches!(cmd.action.as_str(), "ensureContact" | "openChatByIdentity") {
            let Some(id) = cmd
                .operation_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                return;
            };
            let payload = match serde_json::from_value(cmd.payload) {
                Ok(value) => value,
                Err(_) => {
                    send_command_result(
                        app_handle,
                        crate::commands::command_failure(
                            &id,
                            "api_validation_failed",
                            "Invalid identity payload",
                            None,
                        ),
                    );
                    return;
                }
            };
            let request = crate::commands::ResolveCommandRequest {
                action: cmd.action,
                operation_id: id,
                payload,
            };
            // Register on the pipe reader before spawning, so the next cancel
            // frame always finds the control even if the executor is busy.
            let Some(control) = register_api_operation(app_handle, &request.operation_id) else {
                return;
            };
            let app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let response =
                    crate::commands::resolve_registered_contact_chat(app.clone(), request, control)
                        .await;
                send_command_result(&app, response);
            });
            return;
        }
        if cmd.action == "webhook" {
            let Some(id) = cmd
                .operation_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                return;
            };
            let payload = match serde_json::from_value(cmd.payload) {
                Ok(value) => value,
                Err(_) => {
                    send_command_result(
                        app_handle,
                        crate::commands::command_failure(
                            &id,
                            "api_validation_failed",
                            "Invalid webhook payload",
                            None,
                        ),
                    );
                    return;
                }
            };
            let request = crate::commands::WebhookCommandRequest {
                operation_id: id,
                payload,
            };
            let Some(control) = register_api_operation(app_handle, &request.operation_id) else {
                return;
            };
            let app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let response =
                    crate::commands::run_registered_webhook(app.clone(), request, control).await;
                send_command_result(&app, response);
            });
            return;
        }
        if cmd.action == "setRefreshToken" {
            // Credentials only; no page or API interaction. Never logged.
            let Some(id) = cmd
                .operation_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                return;
            };
            let response = apply_refresh_credentials(app_handle, &id, &cmd.payload);
            send_command_result(app_handle, response);
            return;
        }
        if cmd.action == "refreshAccessToken" {
            let Some(id) = cmd
                .operation_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                return;
            };
            // The DLL also passes its current credentials, so a missed setRefreshToken cannot
            // leave this process with stale ones.
            if cmd.payload.is_object() {
                if let Ok(credentials) = serde_json::from_value(cmd.payload.clone()) {
                    app_handle
                        .state::<crate::AppState>()
                        .refresher
                        .set_credentials(Some(credentials));
                }
            }
            let Some(control) = register_api_operation(app_handle, &id) else {
                return;
            };
            let app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let response =
                    crate::commands::run_registered_refresh(app.clone(), id, control).await;
                send_command_result(&app, response);
            });
            return;
        }
        if cmd.action == "chatOperation" {
            let Some(id) = cmd
                .operation_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                return;
            };
            let payload = match serde_json::from_value(cmd.payload) {
                Ok(value) => value,
                Err(_) => {
                    send_command_result(
                        app_handle,
                        crate::commands::command_failure(
                            &id,
                            "api_validation_failed",
                            "Invalid chat operation payload",
                            None,
                        ),
                    );
                    return;
                }
            };
            let request = crate::commands::ChatOpRequest {
                operation_id: id,
                payload,
            };
            let Some(control) = register_api_operation(app_handle, &request.operation_id) else {
                return;
            };
            let app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let response =
                    crate::commands::run_registered_chat_op(app.clone(), request, control).await;
                send_command_result(&app, response);
            });
            return;
        }
        if matches!(
            cmd.action.as_str(),
            "getUnreadCounts" | "setDraft" | "startCall"
        ) {
            let Some(id) = cmd
                .operation_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                return;
            };
            let request = match crate::commands::HostApiRequest::parse(&cmd.action, id, cmd.payload)
            {
                Ok(request) => request,
                Err(response) => {
                    send_command_result(app_handle, response);
                    return;
                }
            };
            let Some(control) = register_api_operation(app_handle, &request.operation_id) else {
                return;
            };
            let app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let response =
                    crate::commands::run_registered_host_api(app.clone(), request, control).await;
                send_command_result(&app, response);
            });
            return;
        }
        let app = app_handle.clone();
        let id = cmd.operation_id.clone();
        let schedule = app_handle.run_on_main_thread(move || {
            let result = Self::apply_command(&cmd, &app);
            // JavaScript commands acknowledge themselves after the handler runs.
            if let Some(id) = cmd.operation_id.as_deref() {
                match result {
                    Ok(true) => send_command_result(&app, serde_json::json!({"operationId":id,"success":true,"code":"command_applied"})),
                    Err(error) => send_command_result(&app, crate::commands::command_failure(id, "command_failed", &error, None)),
                    Ok(false) => {},
                }
            }
        });
        if schedule.is_err() {
            if let Some(id) = id {
                send_command_result(
                    app_handle,
                    crate::commands::command_failure(
                        &id,
                        "ui_unavailable",
                        "Cannot schedule UI command",
                        None,
                    ),
                );
            }
        }
    }

    fn apply_command(cmd: &IpcCommand, app: &tauri::AppHandle) -> Result<bool, String> {
        use serde_json::Value;
        use tauri::Manager;
        let text = |key: &str| {
            cmd.payload
                .get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("Missing string: {key}"))
        };
        if cmd.action == "setLogging" {
            if cmd.payload.get("enabled").and_then(Value::as_bool) == Some(true) {
                crate::logger::enable(Some(text("path")?)).map_err(|error| error.to_string())?;
            } else {
                crate::logger::disable();
            }
            return Ok(true);
        }
        let window = app
            .get_webview_window("main")
            .ok_or("Main window is unavailable")?;
        let mut on_success = None;
        let body = match cmd.action.as_str() {
            "open" => {
                // show() alone leaves a minimized window on the taskbar.
                if window.is_minimized().unwrap_or(false) {
                    window.unminimize().map_err(|e| e.to_string())?;
                }
                window.show().map_err(|e| e.to_string())?;
                window.set_focus().map_err(|e| e.to_string())?;
                return Ok(true);
            }
            "close" => {
                window.hide().map_err(|e| e.to_string())?;
                return Ok(true);
            }
            "resize" => {
                let number = |key| {
                    cmd.payload
                        .get(key)
                        .and_then(Value::as_f64)
                        .ok_or_else(|| format!("Missing number: {key}"))
                };
                window
                    .set_position(tauri::LogicalPosition::new(
                        number("left")?.clamp(-10000.0, 10000.0),
                        number("top")?.clamp(-10000.0, 10000.0),
                    ))
                    .map_err(|e| e.to_string())?;
                window
                    .set_size(tauri::LogicalSize::new(
                        number("width")?.clamp(100.0, 4096.0),
                        number("height")?.clamp(100.0, 4096.0),
                    ))
                    .map_err(|e| e.to_string())?;
                keep_on_screen(&window);
                return Ok(true);
            }
            "setConfig" => {
                let config: crate::ChatConfig = serde_json::from_value(cmd.payload.clone())
                    .map_err(|_| "Invalid configuration")?;
                let state = app.state::<crate::AppState>();
                let rotated = state.rotated_token.lock().unwrap().clone();
                if !crate::auth_context_accepted(&state.auth_profile, rotated.as_ref(), &config) {
                    return Err(
                        "Authentication context changed; restart UI with its own profile".into(),
                    );
                }
                *app.state::<crate::AppState>().config.lock().unwrap() = Some(config);
                // Refresh credentials stay outside the page-visible configuration.
                state.refresher.set_credentials(
                    cmd.payload
                        .get("refresh")
                        .and_then(|refresh| serde_json::from_value(refresh.clone()).ok()),
                );
                "await window.onConfigReady();".to_string()
            }
            "setAccessToken" => {
                let token = text("accessToken")?;
                if token.trim().is_empty() {
                    return Err("Missing string: accessToken".into());
                }
                let state = app.state::<crate::AppState>();
                {
                    let mut config = state.config.lock().unwrap();
                    let config = config
                        .as_mut()
                        .ok_or("Easy Busy configuration is not available")?;
                    config.access_token = token.to_string();
                    *state.rotated_token.lock().unwrap() =
                        Some(crate::RotatedAccessToken::for_config(config));
                }
                format!(
                    "result = await window.setAccessToken({});",
                    serde_json::to_string(token).unwrap()
                )
            }
            "navigate" => format!(
                "await window.navigateChat({});",
                serde_json::to_string(text("hash")?).unwrap()
            ),
            "postMessage" => format!("window.easybusychat.__dispatchMessage({});", cmd.payload),
            // Acknowledge synchronous evaluation, not arbitrary future side effects.
            "executeScript" => format!(
                "(0,eval)({});",
                serde_json::to_string(text("script")?).unwrap()
            ),
            "setChatMenuActions" => {
                let actions = cmd
                    .payload
                    .get("actions")
                    .filter(|v| v.is_array())
                    .ok_or("Missing actions array")?;
                // Stored once a ready page has accepted the list (see schedule_config_update).
                on_success = Some(ConfigUpdate::ChatMenuActions(actions.clone()));
                format!("if (await window.setChatMenuActions({actions}) === false) throw new Error('Invalid actions');")
            }
            "setWebPluginSettings" => {
                let settings = cmd
                    .payload
                    .get("settings")
                    .filter(|v| v.is_object())
                    .ok_or("Missing settings object")?;
                // A page reload reads get_config, so keep it in step with the live page:
                // stored once a ready page has applied them (see schedule_config_update).
                on_success = Some(ConfigUpdate::WebPluginSettings(settings.clone()));
                format!("result = await window.setWebPluginSettings({settings});")
            }
            "mute" => {
                let muted = cmd
                    .payload
                    .get("mute")
                    .and_then(Value::as_bool)
                    .ok_or("Missing mute boolean")?;
                format!("await window.setMutedState({muted});")
            }
            "showNotification" => format!(
                "window.showHtmlNotification({},{});",
                serde_json::to_string(text("title")?).unwrap(),
                serde_json::to_string(text("text")?).unwrap()
            ),
            _ => return Err("Unsupported command".into()),
        };
        // The page posts the commandResult itself; only ids registered here are accepted.
        let state = app.state::<crate::AppState>();
        let (apply_now, on_success) =
            schedule_config_update(on_success, state.page_ready.load(Ordering::Acquire));
        if let Some(update) = apply_now {
            if let Some(config) = state.config.lock().unwrap().as_mut() {
                update.apply(config);
            }
        }
        let forward = cmd.operation_id.as_deref().is_some_and(|id| !id.is_empty());
        let script_id = if forward {
            cmd.operation_id.clone()
        } else {
            on_success.as_ref().map(|_| internal_page_operation_id())
        };
        let page_operations = &state.page_operations;
        if let Some(id) = &script_id {
            page_operations.lock().unwrap().expect(
                id.clone(),
                PageOperation {
                    forward,
                    on_success,
                },
            );
        }
        let id = serde_json::to_string(&script_id).unwrap();
        let script = format!(
            r#"(async()=>{{ const id={id}; let result; try {{ {body}
            if(id) window.easybusychat.postMessage({{event:'commandResult',payload:{{operationId:id,success:true,code:'command_applied',result:result}}}});
        }} catch(error) {{ if(id) window.easybusychat.postMessage({{event:'commandResult',payload:{{operationId:id,success:false,code:'command_failed',message:String(error && error.message || error)}}}}); }} }})();"#
        );
        if let Err(error) = window.eval(&script) {
            if let Some(id) = &script_id {
                page_operations.lock().unwrap().take(id);
            }
            return Err(error.to_string());
        }
        Ok(false)
    }

    /// Event generated by this process. A full queue disconnects, so the DLL resynchronises
    /// instead of waiting for a lost result.
    pub fn send_event(&self, event: IpcEvent) {
        self.queue_event(event, EventSource::Host);
    }

    /// Event forwarded from the page: dropped while the queue is busy, never disconnects.
    pub fn send_page_event(&self, event: IpcEvent) {
        self.queue_event(event, EventSource::Page);
    }

    fn queue_event(&self, event: IpcEvent, source: EventSource) {
        let event_name = event.event.clone();
        log::info!("Queueing event to DLL pipe: event={}", event_name);
        match self.events.push(event, source) {
            QueueOutcome::Queued => {}
            QueueOutcome::PageDropped => {
                log::warn!(
                    "Dropping page event because IPC queue is busy: event={}",
                    event_name
                );
            }
            QueueOutcome::Full => {
                if let Some(connection) = self._active_handle.lock().unwrap().as_ref() {
                    connection.disconnect();
                }
                log::warn!(
                    "Dropping event because IPC queue is full: event={}",
                    event_name
                );
            }
            QueueOutcome::Stopped => {
                log::error!("IPC event writer is stopped: event={}", event_name);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PipeCreateFailure {
    Retry,
    Exit,
}

/// CreateNamedPipeW with FIRST_PIPE_INSTANCE fails with ACCESS_DENIED (or PIPE_BUSY) while an
/// instance of the name exists. Before this process ever owned the name, that instance belongs
/// to another process: exit. After a disconnect it is our previous instance, still held by the
/// writer for a moment: retry, for up to about 10 s. Other errors keep the old retry.
fn pipe_create_failure(error: u32, owned_before: bool, failed_creates: u32) -> PipeCreateFailure {
    const MAX_RECREATE_ATTEMPTS: u32 = 20;
    let name_taken = matches!(error, ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY);
    if name_taken && (!owned_before || failed_creates >= MAX_RECREATE_ATTEMPTS) {
        PipeCreateFailure::Exit
    } else {
        PipeCreateFailure::Retry
    }
}

/// Screen rectangle in physical pixels: x, y, width, height.
type ScreenRect = (i32, i32, u32, u32);

fn rects_intersect(a: ScreenRect, b: ScreenRect) -> bool {
    let right = |r: ScreenRect| i64::from(r.0) + i64::from(r.2);
    let bottom = |r: ScreenRect| i64::from(r.1) + i64::from(r.3);
    i64::from(a.0) < right(b)
        && i64::from(b.0) < right(a)
        && i64::from(a.1) < bottom(b)
        && i64::from(b.1) < bottom(a)
}

/// Top-left corner that centers a window of `size` on `monitor`.
fn centered_position(monitor: ScreenRect, size: (u32, u32)) -> (i32, i32) {
    // Never left of / above the monitor: the title bar stays reachable.
    let offset = |area: u32, window: u32| (area.saturating_sub(window) / 2) as i32;
    (
        monitor.0.saturating_add(offset(monitor.2, size.0)),
        monitor.1.saturating_add(offset(monitor.3, size.1)),
    )
}

/// After a resize: a window that no monitor shows any part of goes to the center of the
/// primary monitor. Best effort; the resize itself already succeeded.
fn keep_on_screen(window: &tauri::WebviewWindow) {
    let (Ok(position), Ok(size), Ok(monitors)) = (
        window.outer_position(),
        window.outer_size(),
        window.available_monitors(),
    ) else {
        return;
    };
    let rect = |position: &tauri::PhysicalPosition<i32>, size: &tauri::PhysicalSize<u32>| {
        (position.x, position.y, size.width, size.height)
    };
    let window_rect = rect(&position, &size);
    if monitors
        .iter()
        .any(|monitor| rects_intersect(window_rect, rect(monitor.position(), monitor.size())))
    {
        return;
    }
    let Ok(Some(primary)) = window.primary_monitor() else {
        return;
    };
    let (x, y) = centered_position(
        rect(primary.position(), primary.size()),
        (size.width, size.height),
    );
    log::warn!("Window is outside every monitor; centering it on the primary monitor");
    if let Err(error) = window.set_position(tauri::PhysicalPosition::new(x, y)) {
        log::warn!("Cannot move the window back on screen: {error}");
    }
}

unsafe fn get_current_user_sid() -> Option<Vec<u32>> {
    let mut token: HANDLE = std::ptr::null_mut();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
        return None;
    }

    let mut len = 0;
    GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
    if len == 0 {
        CloseHandle(token);
        return None;
    }

    let mut buf = vec![0u8; len as usize];
    if GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as *mut _, len, &mut len) == 0 {
        CloseHandle(token);
        return None;
    }
    CloseHandle(token);

    let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
    let sid_len = GetLengthSid(token_user.User.Sid) as usize;
    let mut sid = vec![0u32; sid_len.div_ceil(4)];
    std::ptr::copy_nonoverlapping(
        token_user.User.Sid as *const u8,
        sid.as_mut_ptr() as *mut u8,
        sid_len,
    );
    Some(sid)
}

pub struct SecurityDescriptorHelper {
    _sd: Box<SECURITY_DESCRIPTOR>,
    _acl: Vec<u32>,
    _sid: Vec<u32>,
}

pub struct UserSecurityAttributes {
    sa: SECURITY_ATTRIBUTES,
    _helper: SecurityDescriptorHelper,
}

impl UserSecurityAttributes {
    pub fn new() -> Option<Self> {
        unsafe {
            let sid = get_current_user_sid()?;
            let sid_len = sid.len() * 4;

            let acl_size =
                std::mem::size_of::<ACL>() + std::mem::size_of::<ACCESS_ALLOWED_ACE>() + sid_len
                    - std::mem::size_of::<u32>();

            let mut acl = vec![0u32; acl_size.div_ceil(4)];
            let acl_ptr = acl.as_mut_ptr() as *mut ACL;

            if InitializeAcl(acl_ptr, acl_size as u32, ACL_REVISION) == 0 {
                return None;
            }

            let access_mask = GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE;
            let sid_buffer = sid;

            if AddAccessAllowedAce(
                acl_ptr,
                ACL_REVISION,
                access_mask,
                sid_buffer.as_ptr() as *const _ as *mut _,
            ) == 0
            {
                return None;
            }

            let mut sd = Box::new(std::mem::zeroed::<SECURITY_DESCRIPTOR>());
            if InitializeSecurityDescriptor(
                sd.as_mut() as *mut _ as *mut _,
                SECURITY_DESCRIPTOR_REVISION,
            ) == 0
            {
                return None;
            }

            if SetSecurityDescriptorDacl(sd.as_mut() as *mut _ as *mut _, 1, acl_ptr, 0) == 0 {
                return None;
            }

            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.as_mut() as *mut _ as *mut _,
                bInheritHandle: 0,
            };

            Some(Self {
                sa,
                _helper: SecurityDescriptorHelper {
                    _sd: sd,
                    _acl: acl,
                    _sid: sid_buffer,
                },
            })
        }
    }

    pub fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        &self.sa
    }
}

#[cfg(test)]
mod direct_identity_command_tests {
    use super::IpcCommand;

    #[test]
    fn deserializes_direct_correlated_identity_command() {
        let command: IpcCommand = serde_json::from_value(serde_json::json!({
            "action": "ensureContact",
            "operationId": "op-1234-25",
            "payload": {
                "provider": "telegram",
                "accountId": "account-1",
                "identity": { "type": "username", "value": "ivan_petrenko" },
                "contactName": "Ivan Petrenko",
                "chatType": 0
            }
        }))
        .expect("valid direct command");

        assert_eq!(command.action, "ensureContact");
        assert_eq!(command.operation_id.as_deref(), Some("op-1234-25"));
        assert_eq!(command.payload["identity"]["type"], "username");
    }
}

#[cfg(test)]
mod page_and_queue_tests {
    use super::*;
    use serde_json::json;

    fn event(name: &str, payload: serde_json::Value) -> IpcEvent {
        IpcEvent {
            event: name.into(),
            payload: Some(payload),
        }
    }

    #[test]
    fn page_operations_accept_each_expected_id_once() {
        let mut operations = PageOperations::default();
        let update = ConfigUpdate::ChatMenuActions(json!(["view_contact"]));
        operations.expect(
            "op-1".into(),
            PageOperation {
                forward: true,
                on_success: Some(update.clone()),
            },
        );
        assert!(operations.take("op-forged").is_none());
        let taken = operations.take("op-1").unwrap();
        assert!(taken.forward);
        assert_eq!(taken.on_success, Some(update));
        assert!(
            operations.take("op-1").is_none(),
            "a second answer is dropped"
        );
    }

    #[test]
    fn page_operations_are_bounded_oldest_first() {
        let mut operations = PageOperations::default();
        for i in 0..MAX_PAGE_OPERATIONS + 1 {
            operations.expect(
                format!("op-{i}"),
                PageOperation {
                    forward: true,
                    on_success: None,
                },
            );
        }
        assert!(operations.take("op-0").is_none());
        assert!(operations.take("op-1").is_some());
        assert!(operations
            .take(&format!("op-{MAX_PAGE_OPERATIONS}"))
            .is_some());
    }

    #[test]
    fn internal_page_operation_ids_are_unique() {
        let first = internal_page_operation_id();
        assert!(first.starts_with("ui-internal-"));
        assert_ne!(first, internal_page_operation_id());
    }

    #[test]
    fn config_update_waits_for_success_only_on_a_ready_page() {
        let update = ConfigUpdate::WebPluginSettings(json!({"lang":"en-US"}));
        assert_eq!(
            schedule_config_update(Some(update.clone()), true),
            (None, Some(update.clone()))
        );
        assert_eq!(
            schedule_config_update(Some(update.clone()), false),
            (Some(update), None),
            "a loading page reads get_config itself, so the value is stored at once"
        );
        assert_eq!(schedule_config_update(None, false), (None, None));
    }

    #[test]
    fn config_update_sets_only_its_field() {
        let mut config: crate::ChatConfig = serde_json::from_value(json!({
            "companyId": "c", "accessToken": "t", "apiBaseUrl": "https://api.test"
        }))
        .unwrap();
        ConfigUpdate::WebPluginSettings(json!({"lang":"en-US"})).apply(&mut config);
        assert_eq!(config.web_plugin_settings, Some(json!({"lang":"en-US"})));
        assert!(config.chat_menu_actions.is_none());
        ConfigUpdate::ChatMenuActions(json!([])).apply(&mut config);
        assert_eq!(config.chat_menu_actions, Some(json!([])));
    }

    #[test]
    fn oversized_command_result_becomes_a_correlated_failure() {
        let small = event_frame(&event("commandResult", json!({"operationId":"op-1"}))).unwrap();
        assert!(small.ends_with(b"\n"));

        let huge = "x".repeat(MAX_FRAME_BYTES);
        let frame = event_frame(&event(
            "commandResult",
            json!({"operationId":"op-big","success":true,"result":huge}),
        ))
        .unwrap();
        assert!(frame.len() < 1024);
        let value: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(value["event"], "commandResult");
        assert_eq!(value["payload"]["operationId"], "op-big");
        assert_eq!(value["payload"]["success"], false);
        assert_eq!(value["payload"]["code"], "result_too_large");

        assert!(event_frame(&event("notification", json!({"text":huge}))).is_none());
        assert!(event_frame(&event("commandResult", json!({"result":huge}))).is_none());
    }

    #[test]
    fn page_events_never_take_the_reserved_queue_space() {
        let (queue, rx, queued) = EventQueue::new();
        for _ in 0..PAGE_EVENT_QUEUE_LIMIT {
            assert_eq!(
                queue.push(event("chatOpened", json!({})), EventSource::Page),
                QueueOutcome::Queued
            );
        }
        assert_eq!(
            queue.push(event("chatOpened", json!({})), EventSource::Page),
            QueueOutcome::PageDropped
        );
        for _ in PAGE_EVENT_QUEUE_LIMIT..EVENT_QUEUE_CAPACITY {
            assert_eq!(
                queue.push(event("commandResult", json!({})), EventSource::Host),
                QueueOutcome::Queued
            );
        }
        assert_eq!(
            queue.push(event("commandResult", json!({})), EventSource::Host),
            QueueOutcome::Full
        );
        assert_eq!(queued.load(Ordering::Acquire), EVENT_QUEUE_CAPACITY);
        // The writer side frees space again.
        rx.recv().unwrap();
        queued.fetch_sub(1, Ordering::AcqRel);
        assert_eq!(
            queue.push(event("commandResult", json!({})), EventSource::Host),
            QueueOutcome::Queued
        );
        drop(rx);
        assert_eq!(
            queue.push(event("commandResult", json!({})), EventSource::Host),
            QueueOutcome::Stopped
        );
    }

    #[test]
    fn taken_pipe_name_exits_but_recreate_after_disconnect_retries() {
        use PipeCreateFailure::*;
        assert_eq!(pipe_create_failure(ERROR_ACCESS_DENIED, false, 1), Exit);
        assert_eq!(pipe_create_failure(ERROR_PIPE_BUSY, false, 1), Exit);
        assert_eq!(pipe_create_failure(ERROR_ACCESS_DENIED, true, 1), Retry);
        assert_eq!(pipe_create_failure(ERROR_ACCESS_DENIED, true, 19), Retry);
        assert_eq!(pipe_create_failure(ERROR_ACCESS_DENIED, true, 20), Exit);
        assert_eq!(
            pipe_create_failure(ERROR_NOT_ENOUGH_MEMORY, false, 100),
            Retry
        );
    }

    #[test]
    fn off_screen_detection_and_centering() {
        let primary = (0, 0, 1920, 1080);
        let second = (1920, 0, 1280, 1024);
        let monitors = [primary, second];
        let on_screen = |rect| monitors.iter().any(|m| rects_intersect(rect, *m));
        assert!(on_screen((100, 100, 800, 600)));
        assert!(
            on_screen((3000, 900, 800, 600)),
            "partly on the second monitor"
        );
        assert!(on_screen((-799, -599, 800, 600)), "one pixel visible");
        assert!(!on_screen((-800, 0, 800, 600)), "touching edges only");
        assert!(!on_screen((3200, 0, 800, 600)));
        assert!(!on_screen((0, 1080, 800, 600)));
        assert_eq!(centered_position(primary, (800, 600)), (560, 240));
        assert_eq!(centered_position(second, (800, 600)), (2160, 212));
        // A window larger than the monitor keeps its title bar on it.
        assert_eq!(
            centered_position((-1024, 0, 1024, 768), (2048, 900)),
            (-1024, 0)
        );
    }
}
