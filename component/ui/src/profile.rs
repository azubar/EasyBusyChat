use easy_busy_chat_ipc_protocol::auth_profile::AuthProfile;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::webview::Url;

/// Auth profiles (one per access token) not used for this long are removed at UI start.
const PROFILE_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Touched at every UI start: WebView2 rarely changes the profile directory itself.
const PROFILE_LAST_USED_MARKER: &str = "last-used";
/// Minimum interval between two links opened in the system browser.
const EXTERNAL_OPEN_INTERVAL: Duration = Duration::from_millis(500);
/// A stale profile is renamed to `<key>.removing-<pid>` before it is deleted (see
/// remove_stale_profiles); the name never parses as a profile key.
const PROFILE_TOMBSTONE_INFIX: &str = ".removing-";

/// Called before Builder::run creates windows; no shared-profile fallback.
pub fn prepare_context(
    context: &mut tauri::Context<tauri::Wry>,
    args: &[String],
) -> Result<AuthProfile, &'static str> {
    let key = args
        .iter()
        .position(|arg| arg == "--profile-key")
        .and_then(|index| args.get(index + 1))
        .ok_or("Missing --profile-key from DLL bootstrap")?;
    let profile = AuthProfile::parse(key)?;
    let local_data = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?;
    configure_windows(context.config_mut(), &profile, Path::new(&local_data))?;
    let current = profile.data_directory(Path::new(&local_data))?;
    // Marked before WebView2 starts, so a cleanup in another UI sees the profile as used.
    mark_profile_used(&current);
    cleanup_stale_profiles(current);
    // Called before Tauri starts WebView2 or worker threads.
    std::env::remove_var("WEBVIEW2_USER_DATA_FOLDER");
    Ok(profile)
}

pub fn configure_windows(
    config: &mut tauri::utils::config::Config,
    profile: &AuthProfile,
    local_data: &Path,
) -> Result<(), &'static str> {
    let directory = profile.data_directory(local_data)?;
    if config.app.windows.is_empty() {
        return Err("No configured application window");
    }
    for window in &mut config.app.windows {
        window.data_directory = Some(directory.clone());
        // Build explicitly in setup: Tauri 2.11's config conversion does not
        // propagate data_directory into WebviewAttributes.
        window.create = false;
    }
    Ok(())
}

pub fn build_window<M: tauri::Manager<tauri::Wry>>(
    manager: &M,
    config: &tauri::utils::config::WindowConfig,
) -> anyhow::Result<tauri::WebviewWindow> {
    let directory = config
        .data_directory
        .clone()
        .ok_or_else(|| anyhow::anyhow!("Missing isolated WebView2 directory"))?;
    let app = manager.app_handle().clone();
    Ok(tauri::WebviewWindowBuilder::from_config(manager, config)?
        .data_directory(directory)
        // The built-in CSP (tauri.conf.json, with Tauri's hashes) plus the sources of the
        // current pluginUrl / cspSources settings, at every load of the page.
        .on_web_resource_request(move |_request, response| extend_page_csp(&app, response))
        // Main frame only: the plugin's iframes (CSP frame-src) navigate as before.
        .on_navigation(|url| {
            if is_app_url(url) {
                return true;
            }
            leave_for_system_browser(url, "navigation");
            false
        })
        .on_new_window(|url, _features| {
            leave_for_system_browser(&url, "new window");
            tauri::webview::NewWindowResponse::Deny
        })
        .on_page_load(|window, payload| {
            use tauri::Manager;
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Started) {
                if let Some(state) = window.try_state::<crate::AppState>() {
                    crate::commands::page_load_started(&state);
                }
            }
        })
        .build()?)
}

/// Only HTML responses of the app carry Tauri's CSP header.
fn extend_page_csp(
    app: &tauri::AppHandle,
    response: &mut tauri::http::Response<std::borrow::Cow<'static, [u8]>>,
) {
    use easy_busy_chat_ipc_protocol::plugin_csp;
    use tauri::Manager;
    if !response.headers().contains_key("Content-Security-Policy") {
        return;
    }
    response.headers_mut().insert(
        "Permissions-Policy",
        tauri::http::HeaderValue::from_static(crate::media::PERMISSIONS_POLICY),
    );
    let Some(state) = app.try_state::<crate::AppState>() else {
        return;
    };
    let settings = state
        .config
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|config| config.web_plugin_settings.clone());
    let sources = plugin_csp::extra_sources(settings.as_ref());
    *state.loaded_page_signature.lock().unwrap() =
        Some(plugin_csp::page_signature(settings.as_ref()));
    if sources.is_empty() {
        return;
    }
    let Some(header) = response.headers_mut().get_mut("Content-Security-Policy") else {
        return;
    };
    let Ok(policy) = header.to_str() else {
        return;
    };
    match tauri::http::HeaderValue::from_str(&plugin_csp::extend_policy(policy, &sources)) {
        Ok(value) => {
            *header = value;
            log::info!("Page CSP extended with {} source(s)", sources.len());
        }
        Err(_) => log::warn!("Page CSP not extended: invalid header value"),
    }
}

/// The app's own page (frontendDist through the custom protocol; useHttpsScheme on Windows).
pub(crate) fn is_app_url(url: &Url) -> bool {
    match url.scheme() {
        "tauri" => true,
        "http" | "https" => url.host_str() == Some("tauri.localhost") && url.port().is_none(),
        "about" => url.path() == "blank",
        _ => false,
    }
}

/// A link the system browser may open: http(s) only.
pub(crate) fn external_browser_url(url: &Url) -> Option<&str> {
    matches!(url.scheme(), "http" | "https").then(|| url.as_str())
}

fn leave_for_system_browser(url: &Url, kind: &str) {
    // Scheme and host only: a URL may carry a token.
    let host = url.host_str().unwrap_or("");
    match external_browser_url(url) {
        Some(external) => {
            log::info!(
                "Opening {kind} in the system browser: scheme={}, host={host}",
                url.scheme()
            );
            open_in_system_browser(external.to_string());
        }
        None => log::warn!("Blocked {kind}: scheme={}, host={host}", url.scheme()),
    }
}

/// Opened on its own thread (never on the UI thread), at most one link per
/// EXTERNAL_OPEN_INTERVAL so a page cannot flood the desktop with tabs.
fn open_in_system_browser(url: String) {
    use std::sync::Mutex;
    static LAST_OPEN: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST_OPEN.lock().unwrap();
        let now = std::time::Instant::now();
        if last.is_some_and(|at| now.duration_since(at) < EXTERNAL_OPEN_INTERVAL) {
            log::warn!("System browser request ignored: too frequent");
            return;
        }
        *last = Some(now);
    }
    std::thread::spawn(move || browser::open(&url));
}

/// The command line handing `url` to explorer.exe; `None` for a URL that cannot be quoted
/// safely (a quote or control character would end the argument or add another one).
pub(crate) fn explorer_command_line(explorer: &Path, url: &str) -> Option<String> {
    let unsafe_char = |c: char| c == '"' || c.is_control();
    if url.is_empty() || url.chars().any(unsafe_char) {
        return None;
    }
    let explorer = explorer.to_str()?;
    if explorer.chars().any(unsafe_char) {
        return None;
    }
    Some(format!("\"{explorer}\" \"{url}\""))
}

mod browser {
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, PROCESS_INFORMATION, STARTUPINFOW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn explorer_path() -> Option<PathBuf> {
        let windows = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir"))?;
        Some(PathBuf::from(windows).join("explorer.exe"))
    }

    /// Hands the URL to explorer.exe, which opens it in the default browser. The UI runs in
    /// the DLL's kill-on-close job, so explorer is started outside it (breakaway); otherwise
    /// a browser started from the UI would die with 1C. Where breakaway is not allowed (or
    /// there is no job) it is started normally; the browser itself is then launched by the
    /// shell, not by that explorer process.
    pub(super) fn open(url: &str) {
        let Some(explorer) = explorer_path() else {
            log::warn!("System browser unavailable: SystemRoot is not set");
            return;
        };
        let Some(command_line) = super::explorer_command_line(&explorer, url) else {
            log::warn!("System browser request refused: URL cannot be quoted");
            return;
        };
        let Some(application) = explorer.to_str().map(wide) else {
            return;
        };
        let started =
            start(&application, &command_line, CREATE_BREAKAWAY_FROM_JOB).or_else(|error| {
                log::info!(
                    "Starting the browser outside the job failed (Windows error {error}); \
                     starting it normally"
                );
                start(&application, &command_line, 0)
            });
        if let Err(error) = started {
            log::warn!("Cannot open the system browser (Windows error {error})");
        }
    }

    fn start(application: &[u16], command_line: &str, flags: u32) -> Result<(), u32> {
        // CreateProcessW may write to the command line buffer.
        let mut command_line = wide(command_line);
        unsafe {
            let mut startup: STARTUPINFOW = std::mem::zeroed();
            startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut process: PROCESS_INFORMATION = std::mem::zeroed();
            if CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                std::ptr::null(),
                &startup,
                &mut process,
            ) == 0
            {
                return Err(GetLastError());
            }
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
        }
        Ok(())
    }
}

/// Best effort on a background thread, never failing startup: marks the current profile as
/// used and removes sibling auth profiles unused for PROFILE_RETENTION.
fn cleanup_stale_profiles(current: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("profile-cleanup".into())
        .spawn(move || {
            let removed = remove_stale_profiles(&current, SystemTime::now(), PROFILE_RETENTION);
            if removed > 0 {
                log::info!("Removed unused WebView2 auth profiles: count={removed}");
            }
        });
    if spawned.is_err() {
        log::warn!("Cannot start the WebView2 profile cleanup");
    }
}

fn mark_profile_used(profile: &Path) {
    let marked = std::fs::create_dir_all(profile)
        .and_then(|_| std::fs::write(profile.join(PROFILE_LAST_USED_MARKER), b""));
    if let Err(error) = marked {
        log::warn!("Cannot mark the WebView2 profile as used: {error}");
    }
}

/// The later of the profile directory's and the marker's modification time.
fn profile_last_used(profile: &Path) -> Option<SystemTime> {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let directory = modified(profile);
    let marker = modified(&profile.join(PROFILE_LAST_USED_MARKER));
    directory.max(marker)
}

/// WebView2 (Chromium) keeps `EBWebView\lockfile` open without delete sharing while a browser
/// process uses the profile, e.g. the UI of another 1C session with another token.
fn profile_in_use(profile: &Path) -> bool {
    match std::fs::remove_file(profile.join("EBWebView").join("lockfile")) {
        Ok(()) => false,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn is_stale(profile: &Path, now: SystemTime, retention: Duration) -> bool {
    profile_last_used(profile)
        .and_then(|last_used| now.duration_since(last_used).ok())
        .is_some_and(|age| age >= retention)
}

/// The profile key of a tombstone name (`<key>.removing-<pid>`).
fn tombstone_key(name: &str) -> Option<&str> {
    let (key, pid) = name.split_once(PROFILE_TOMBSTONE_INFIX)?;
    (AuthProfile::parse(key).is_ok() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        .then_some(key)
}

/// Removes the auth-profile directories next to `current` (never `current` itself, only
/// names of the profile-key form) that are unused for `retention` and not open.
pub(crate) fn remove_stale_profiles(current: &Path, now: SystemTime, retention: Duration) -> usize {
    let (Some(root), Some(current_name)) = (current.parent(), current.file_name()) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.eq_ignore_ascii_case(current_name)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if tombstone_key(name).is_some() {
            // Left behind by an interrupted cleanup; still checked for age.
            if is_stale(&path, now, retention) && std::fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
            continue;
        }
        if AuthProfile::parse(name).is_err()
            || !is_stale(&path, now, retention)
            || profile_in_use(&path)
        {
            continue;
        }
        if remove_stale_profile(&path, now, retention) {
            removed += 1;
        }
    }
    removed
}

/// Another UI may be starting on this profile right now. Renaming fails while any file in it
/// is open (WebView2 running); after the rename the marker is checked again, because that UI
/// marks the profile before WebView2 starts. A profile used meanwhile is renamed back.
fn remove_stale_profile(path: &Path, now: SystemTime, retention: Duration) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let tombstone = path.with_file_name(format!(
        "{name}{PROFILE_TOMBSTONE_INFIX}{}",
        std::process::id()
    ));
    if let Err(error) = std::fs::rename(path, &tombstone) {
        log::info!("Unused WebView2 profile kept (in use?): {error}");
        return false;
    }
    if !is_stale(&tombstone, now, retention) {
        log::info!("WebView2 profile was used during cleanup; kept");
        if let Err(error) = std::fs::rename(&tombstone, path) {
            log::warn!("Cannot restore a WebView2 profile renamed for cleanup: {error}");
        }
        return false;
    }
    match std::fs::remove_dir_all(&tombstone) {
        Ok(()) => true,
        Err(error) => {
            log::warn!("Cannot remove an unused WebView2 profile: {error}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_separates_actual_window_configs_and_preserves_release_settings() {
        let base: tauri::utils::config::Config =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let root = std::env::temp_dir();
        let first = AuthProfile::for_context("api", "company", "synthetic-a");
        let second = AuthProfile::for_context("api", "company", "synthetic-b");
        let mut a = base.clone();
        let mut b = base.clone();
        configure_windows(&mut a, &first, &root).unwrap();
        configure_windows(&mut b, &second, &root).unwrap();
        assert_ne!(
            a.app.windows[0].data_directory,
            b.app.windows[0].data_directory
        );
        configure_windows(&mut b, &first, &root).unwrap();
        assert_eq!(
            a.app.windows[0].data_directory,
            b.app.windows[0].data_directory
        );
        assert!(a.app.windows[0].use_https_scheme);
        assert!(!a.app.windows[0].create);
        assert_eq!(a.app.windows[0].devtools, Some(true));
        assert_eq!(a.app.security.csp, base.app.security.csp);
    }

    #[test]
    fn top_level_navigation_stays_on_the_app_page() {
        let url = |text: &str| Url::parse(text).unwrap();
        for app in [
            "https://tauri.localhost/",
            "https://tauri.localhost/index.html#provider=Telegram&chatid=1",
            "http://tauri.localhost/",
            "tauri://localhost/",
            "about:blank",
        ] {
            assert!(is_app_url(&url(app)), "{app}");
        }
        for other in [
            "https://chats.easy-busy.cloud/",
            "https://tauri.localhost.evil.test/",
            "https://tauri.localhost:8443/",
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "about:srcdoc",
        ] {
            assert!(!is_app_url(&url(other)), "{other}");
        }
        assert_eq!(
            external_browser_url(&url("https://example.test/a?b=1")),
            Some("https://example.test/a?b=1")
        );
        for refused in [
            "file:///C:/Windows/System32/calc.exe",
            "ms-settings:display",
            "mailto:a@example.test",
        ] {
            assert!(external_browser_url(&url(refused)).is_none(), "{refused}");
        }
    }

    #[test]
    fn stale_auth_profiles_are_removed_except_current_recent_and_open_ones() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!(
            "easybusy-profile-cleanup-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let key = |c: char| c.to_string().repeat(64);
        let current = root.join(key('a'));
        let stale = root.join(key('b'));
        let recent = root.join(key('c'));
        let open = root.join(key('d'));
        let foreign = root.join("not-a-profile");
        for dir in [&current, &stale, &recent, &open, &foreign] {
            std::fs::create_dir_all(dir.join("EBWebView")).unwrap();
        }
        // Pretend 31 days have passed; `recent` was used "later" than that.
        let now = SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
        std::fs::File::create(recent.join(PROFILE_LAST_USED_MARKER))
            .unwrap()
            .set_modified(now)
            .unwrap();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(open.join("EBWebView").join("lockfile"))
            .unwrap();

        assert_eq!(remove_stale_profiles(&current, now, PROFILE_RETENTION), 1);
        assert!(current.exists() && recent.exists() && open.exists() && foreign.exists());
        assert!(!stale.exists());
        // Nothing is old enough without the simulated time.
        assert_eq!(
            remove_stale_profiles(&current, SystemTime::now(), PROFILE_RETENTION),
            0
        );

        drop(lock);
        assert_eq!(remove_stale_profiles(&current, now, PROFILE_RETENTION), 1);
        assert!(!open.exists());
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            3,
            "no tombstone is left behind"
        );
        mark_profile_used(&current);
        assert!(current.join(PROFILE_LAST_USED_MARKER).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_used_during_cleanup_is_restored_and_tombstones_are_collected() {
        let root = std::env::temp_dir().join(format!(
            "easybusy-profile-tombstone-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let key = |c: char| c.to_string().repeat(64);
        let profile = root.join(key('e'));
        mark_profile_used(&profile);
        // The age re-check after the rename sees the fresh marker: renamed back.
        assert!(!remove_stale_profile(
            &profile,
            SystemTime::now(),
            PROFILE_RETENTION
        ));
        assert!(profile.join(PROFILE_LAST_USED_MARKER).exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);

        let now = SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
        assert!(remove_stale_profile(&profile, now, PROFILE_RETENTION));
        assert!(!profile.exists());

        let leftover = root.join(format!("{}{PROFILE_TOMBSTONE_INFIX}42", key('f')));
        std::fs::create_dir_all(&leftover).unwrap();
        let current = root.join(key('a'));
        assert_eq!(
            remove_stale_profiles(&current, SystemTime::now(), PROFILE_RETENTION),
            0,
            "a recent tombstone is kept"
        );
        assert_eq!(remove_stale_profiles(&current, now, PROFILE_RETENTION), 1);
        assert!(!leftover.exists());
        assert_eq!(tombstone_key(&format!("{}.removing-x", key('f'))), None);
        assert_eq!(tombstone_key(&key('f')), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn external_urls_are_quoted_for_explorer_or_refused() {
        let explorer = Path::new(r"C:\Windows\explorer.exe");
        assert_eq!(
            explorer_command_line(explorer, "https://example.test/a?b=1&c=%22").as_deref(),
            Some(r#""C:\Windows\explorer.exe" "https://example.test/a?b=1&c=%22""#)
        );
        for refused in [
            "",
            "https://example.test/\" /select,C:\\",
            "https://example.test/\r\nx",
            "https://example.test/\u{7f}",
        ] {
            assert!(
                explorer_command_line(explorer, refused).is_none(),
                "{refused:?}"
            );
        }
        // Url serialisation never yields a quote or control character.
        let url = Url::parse("https://example.test/a b\"c").unwrap();
        assert!(explorer_command_line(explorer, url.as_str()).is_some());
    }
}
