pub mod api_operations;
pub mod commands;
pub mod downloads;
pub mod easybusy_api;
pub mod ipc;
#[path = "../../addin/src/logger.rs"]
pub mod logger;
pub mod media;
pub mod profile;
pub mod token_refresh;
pub mod tray;

use serde_json::Value;
use std::sync::Mutex;
use tauri::Manager;

#[derive(Clone, serde::Serialize, serde::Deserialize, Debug)]
pub struct ChatConfig {
    #[serde(rename = "companyId")]
    pub company_id: String,
    #[serde(rename = "accessToken")]
    pub access_token: String,
    #[serde(rename = "apiBaseUrl")]
    pub api_base_url: String,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(rename = "chatMenuActions", default)]
    pub chat_menu_actions: Option<Value>,
    /// lang, muted and theme, already validated and merged by the DLL.
    #[serde(rename = "webPluginSettings", default)]
    pub web_plugin_settings: Option<Value>,
}

fn default_generation() -> u64 {
    1
}

// Global state of Tauri app
pub struct AppState {
    pub auth_profile: easy_busy_chat_ipc_protocol::auth_profile::AuthProfile,
    pub pipe_name: String,
    pub pipe_server: Mutex<Option<ipc::PipeServer>>,
    pub config: Mutex<Option<ChatConfig>>,
    pub api_operations: Mutex<api_operations::ApiOperations>,
    /// Token applied by setAccessToken in this process; a later setConfig carrying it passes
    /// the auth-profile check (the WebView2 profile stays the one chosen at UI start).
    pub rotated_token: Mutex<Option<RotatedAccessToken>>,
    /// True between the page's reactReady and the next webviewReady (page re-initialising).
    pub page_ready: std::sync::atomic::AtomicBool,
    /// SetDraft operations waiting for the page's applyDraft answer (`hostDraftApplied`).
    pub draft_acks: Mutex<std::collections::HashMap<String, std::sync::mpsc::Sender<String>>>,
    /// Coalesces providers fetches that enrich `unread_changed` events.
    pub unread_refresh: Mutex<commands::UnreadRefresh>,
    /// Refresh credentials (SetRefreshToken) and single-flight access-token refresh (0.8.0).
    pub refresher: token_refresh::TokenRefresher,
    /// Commands handed to page JavaScript; only their commandResult is accepted from the page.
    pub page_operations: Mutex<ipc::PageOperations>,
    /// plugin_csp::page_signature the page was last served with (CSP header and plugin URL);
    /// get_config asks the page to reload when the current settings differ.
    pub loaded_page_signature: Mutex<Option<String>>,
}

impl AppState {
    pub fn new(
        auth_profile: easy_busy_chat_ipc_protocol::auth_profile::AuthProfile,
        pipe_name: String,
    ) -> Self {
        Self {
            auth_profile,
            pipe_name,
            pipe_server: Mutex::new(None),
            config: Mutex::new(None),
            api_operations: Mutex::new(api_operations::ApiOperations::default()),
            rotated_token: Mutex::new(None),
            page_ready: std::sync::atomic::AtomicBool::new(false),
            draft_acks: Mutex::new(std::collections::HashMap::new()),
            unread_refresh: Mutex::new(commands::UnreadRefresh::default()),
            refresher: token_refresh::TokenRefresher::default(),
            page_operations: Mutex::new(ipc::PageOperations::default()),
            loaded_page_signature: Mutex::new(None),
        }
    }
}

/// Access token accepted through setAccessToken for the api/company of the config at that time.
/// No Debug/Serialize on purpose: it holds a credential.
#[derive(Clone)]
pub struct RotatedAccessToken {
    api_base_url: String,
    company_id: String,
    access_token: String,
}

impl RotatedAccessToken {
    pub fn for_config(config: &ChatConfig) -> Self {
        Self {
            api_base_url: config.api_base_url.clone(),
            company_id: config.company_id.clone(),
            access_token: config.access_token.clone(),
        }
    }

    fn matches(&self, config: &ChatConfig) -> bool {
        self.api_base_url == config.api_base_url
            && self.company_id == config.company_id
            && self.access_token == config.access_token
    }
}

/// setConfig auth check: the bootstrap profile, or a token rotated in this process for the
/// same api/company.
pub fn auth_context_accepted(
    profile: &easy_busy_chat_ipc_protocol::auth_profile::AuthProfile,
    rotated: Option<&RotatedAccessToken>,
    config: &ChatConfig,
) -> bool {
    profile.accepts(
        &config.api_base_url,
        &config.company_id,
        &config.access_token,
    ) || rotated.is_some_and(|rotated| rotated.matches(config))
}

fn init_logging() {
    logger::install();
    if let Some(path) = std::env::var_os("EASYBUSYCHAT_UI_LOG_FILE") {
        let _ = logger::enable(path.to_str());
    }
}

fn acquire_single_instance_mutex(pipe_name: &str) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // Use the Local namespace to isolate the mutex to the current user session
    // to prevent cross-session attacks and conflicts.
    let mutex_name = format!("Local\\{}", pipe_name.replace('\\', "_"));
    let mutex_name_w: Vec<u16> = mutex_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    // Restrict access permissions on the mutex so only the current user can open/interact with it.
    // Fail closed if we cannot generate secure security attributes.
    let user_sa = match ipc::UserSecurityAttributes::new() {
        Some(sa) => sa,
        None => {
            log::error!("Failed to create user-restricted security attributes for single instance Mutex. Failing closed.");
            return false;
        }
    };
    let sa_ptr = user_sa.as_ptr();

    unsafe {
        let handle = CreateMutexW(sa_ptr, 1, mutex_name_w.as_ptr());
        if handle.is_null() {
            return false;
        }
        let error = GetLastError();
        if error == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return false;
        }
        // Note: We deliberately leak/keep the mutex handle open for the lifetime of this process.
        // It will be cleaned up by the operating system when the process exits.
    }
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_logging();

    // 1. CLI args
    let args: Vec<String> = std::env::args().collect();
    let pipe_name = match args
        .iter()
        .position(|a| a == "--pipe-name")
        .and_then(|i| args.get(i + 1))
    {
        Some(name) => name.clone(),
        None => {
            eprintln!("Usage: EasyBusyUI --pipe-name <pipe-name> [--hidden]");
            std::process::exit(1);
        }
    };

    // 2. Single-instance guard
    if !acquire_single_instance_mutex(&pipe_name) {
        log::warn!("Another instance of EasyBusyUI for this pipe is already running. Exiting.");
        std::process::exit(0);
    }

    // Assign the profile before Tauri creates any configured WebView.
    let mut context = tauri::generate_context!();
    let auth_profile = match profile::prepare_context(&mut context, &args) {
        Ok(profile) => profile,
        Err(error) => {
            eprintln!("Cannot initialize isolated WebView2 profile: {error}");
            std::process::exit(1);
        }
    };

    // 3. Tauri Builder
    tauri::Builder::default()
        .manage(AppState::new(auth_profile, pipe_name.clone()))
        .invoke_handler(tauri::generate_handler![
            commands::on_webview_message,
            commands::get_config,
        ])
        // With a tray icon, the close button hides the window; "Exit" in the tray menu (or the
        // host's quit) ends the process.
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. }
                if window.try_state::<tray::Tray>().is_some() =>
            {
                api.prevent_close();
                if let Err(error) = window.hide() {
                    log::warn!("Cannot hide the chat window: {error}");
                }
            }
            tauri::WindowEvent::Focused(true) => tray::apply_overlay(window.app_handle()),
            _ => {}
        })
        .setup(move |app| {
            for config in app.config().app.windows.clone() {
                let window = profile::build_window(app, &config)?;
                downloads::attach(&window)?;
                media::attach(&window)?;
            }
            // Without the icon the chat still works, and the close button ends the process.
            if let Err(error) = tray::create(app.handle()) {
                log::warn!("Cannot create the tray icon: {error}");
            }
            let handle = app.handle().clone();

            // Start Named Pipe server
            let server = ipc::PipeServer::start(pipe_name, handle);
            app.state::<AppState>()
                .pipe_server
                .lock()
                .unwrap()
                .replace(server);

            Ok(())
        })
        .run(context)
        .expect("error while running tauri application");
}

#[cfg(test)]
mod rotated_token_tests {
    use super::*;
    use easy_busy_chat_ipc_protocol::auth_profile::AuthProfile;

    fn config(api: &str, company: &str, token: &str) -> ChatConfig {
        ChatConfig {
            company_id: company.into(),
            access_token: token.into(),
            api_base_url: api.into(),
            generation: 1,
            chat_menu_actions: None,
            web_plugin_settings: None,
        }
    }

    #[test]
    fn rotated_token_is_accepted_only_for_same_api_and_company() {
        let profile = AuthProfile::for_context("https://api.test", "company", "synthetic-a");
        let original = config("https://api.test", "company", "synthetic-a");
        let rotated_config = config("https://api.test", "company", "synthetic-b");
        assert!(auth_context_accepted(&profile, None, &original));
        assert!(!auth_context_accepted(&profile, None, &rotated_config));

        let rotated = RotatedAccessToken::for_config(&rotated_config);
        assert!(auth_context_accepted(
            &profile,
            Some(&rotated),
            &rotated_config
        ));
        assert!(auth_context_accepted(&profile, Some(&rotated), &original));
        for other in [
            config("https://api.test", "company", "synthetic-c"),
            config("https://api.test", "other", "synthetic-b"),
            config("https://other.test", "company", "synthetic-b"),
        ] {
            assert!(!auth_context_accepted(&profile, Some(&rotated), &other));
        }
    }
}
