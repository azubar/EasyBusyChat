//! Raw WinHTTP transport for the Easy Busy REST API.
//!
//! One WinHTTP session per process; each request gets its own timeouts from the operation
//! deadline, never follows redirects, and is closed by `OperationControl::cancel` to abort it.
//! On Windows 7 / Server 2008 R2 the IE proxy settings (static proxy, WPAD, PAC) are applied by
//! hand, because WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY needs Windows 8.1.
use super::{
    authorization_value, header_safe_token, validation_failure, ApiFailure, ApiResponse,
    ApiTransport, OperationControl, MAX_RESPONSE_BYTES,
};
use serde_json::{json, Value};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock, PoisonError};
use windows_sys::Win32::Networking::WinHttp::*;

#[derive(Clone)]
pub(crate) struct WinHttpTransport {
    pub(super) base: ParsedBaseUrl,
    pub(super) access_token: String,
    pub(super) control: std::sync::Arc<OperationControl>,
}

#[derive(Clone)]
pub(super) struct ParsedBaseUrl {
    pub(super) secure: bool,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) base_path: String,
}

impl ParsedBaseUrl {
    pub(super) fn parse(value: &str) -> Result<Self, ApiFailure> {
        let value = value.trim().trim_end_matches('/');
        let (secure, rest, default_port) = if let Some(rest) = value.strip_prefix("https://") {
            (true, rest, 443)
        } else if let Some(rest) = value.strip_prefix("http://") {
            (false, rest, 80)
        } else {
            return Err(validation_failure(
                "api_validation_failed",
                "apiBaseUrl must use http or https",
            ));
        };
        let (authority, base_path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.is_empty() || authority.contains('@') {
            return Err(validation_failure(
                "api_validation_failed",
                "apiBaseUrl host is invalid",
            ));
        }
        let (host, port) = if authority.starts_with('[') {
            let end = authority.find(']').ok_or_else(|| {
                validation_failure("api_validation_failed", "apiBaseUrl IPv6 host is invalid")
            })?;
            let host = authority[1..end].to_string();
            let port = authority[end + 1..]
                .strip_prefix(':')
                .map(str::parse::<u16>)
                .transpose()
                .map_err(|_| {
                    validation_failure("api_validation_failed", "apiBaseUrl port is invalid")
                })?
                .unwrap_or(default_port);
            (host, port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            let port = port.parse::<u16>().map_err(|_| {
                validation_failure("api_validation_failed", "apiBaseUrl port is invalid")
            })?;
            (host.to_string(), port)
        } else {
            (authority.to_string(), default_port)
        };
        Ok(Self {
            secure,
            host,
            port,
            base_path: if base_path.is_empty() {
                String::new()
            } else {
                format!("/{}", base_path.trim_matches('/'))
            },
        })
    }

    pub(super) fn request_path(&self, path: &str) -> String {
        format!("{}{}", self.base_path, path)
    }

    /// The absolute URL of `request_path` (for WinHttpGetProxyForUrl).
    pub(super) fn url(&self, request_path: &str) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{scheme}://{host}:{}{request_path}", self.port)
    }
}

impl ApiTransport for WinHttpTransport {
    fn checkpoint(&self) -> Result<(), ApiFailure> {
        self.control.checkpoint()
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure> {
        self.request_with_auth(method, path, body, true)
    }
    fn request_anonymous(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure> {
        self.request_with_auth(method, path, body, false)
    }
}

impl WinHttpTransport {
    fn request_with_auth(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        authorized: bool,
    ) -> Result<ApiResponse, ApiFailure> {
        self.control.checkpoint()?;
        // CR/LF would let the token inject headers; nothing is sent with such a token.
        if authorized && !header_safe_token(&self.access_token) {
            return Err(ApiFailure {
                code: "api_unauthorized",
                message: "Access token contains control characters".to_string(),
                partial_result: None,
            });
        }
        unsafe { self.request_inner(method, path, body, authorized) }.map_err(|mut error| {
            // A request aborted by cancel() fails with whatever WinHTTP reports for a closed
            // handle; report the cancellation instead.
            if self.control.is_cancelled()
                && matches!(
                    error.code,
                    "api_timeout" | "api_network_error" | "api_tls_error"
                )
            {
                error.code = "api_cancelled";
                error.message = "Operation cancelled".to_string();
            }
            if method == "POST"
                && matches!(
                    error.code,
                    "api_cancelled"
                        | "api_timeout"
                        | "api_network_error"
                        | "api_tls_error"
                        | "api_invalid_response"
                )
            {
                error.partial_result =
                    Some(json!({"outcomeUnknown":true,"reconcileBeforeRetry":true}));
            }
            error
        })
    }

    unsafe fn request_inner(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        authorized: bool,
    ) -> Result<ApiResponse, ApiFailure> {
        let session = Session::get()?;
        let request_path = self.base.request_path(path);
        // Windows 7: the WPAD / PAC lookup cannot be cancelled and may take seconds, so it runs
        // before the request timeouts are taken from the operation deadline.
        let auto_proxy = session.legacy.as_ref().and_then(|legacy| {
            legacy.resolve_auto_proxy(session.handle(), &self.base.url(&request_path))
        });
        self.control.checkpoint()?;

        let host = wide(&self.base.host);
        let connection = WinHttpConnect(session.handle(), host.as_ptr(), self.base.port, 0);
        if connection.is_null() {
            return Err(network_failure("WinHttpConnect failed"));
        }
        let _connection = WinHttpHandle(connection);

        let method = wide(method);
        let path = wide(&request_path);
        let flags = if self.base.secure {
            WINHTTP_FLAG_SECURE
        } else {
            0
        };
        let request = WinHttpOpenRequest(
            connection,
            method.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            std::ptr::null(),
            flags,
        );
        if request.is_null() {
            return Err(network_failure("WinHttpOpenRequest failed"));
        }
        // Registered in the OperationControl: cancel() closes it and aborts a blocked call.
        // From here the handle is only used through `active` (see ActiveRequest::locked).
        let active = ActiveRequest::attach(request, &self.control)?;

        // Timeouts per request: the session is shared, the deadline belongs to the operation.
        let remaining = self.control.remaining_ms()?;
        active.locked(|request| {
            if WinHttpSetTimeouts(
                request,
                remaining.min(10_000),
                remaining.min(10_000),
                remaining,
                remaining,
            ) == 0
            {
                return Err(network_failure("WinHttpSetTimeouts failed"));
            }
            // Never follow redirects: WinHTTP would re-send Authorization to the new location.
            // A 3xx is then reported like any other unexpected status.
            let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            if WinHttpSetOption(
                request,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&policy as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            ) == 0
            {
                return Err(network_failure("WinHttpSetOption(REDIRECT_POLICY) failed"));
            }
            if let Some(proxy) = &auto_proxy {
                proxy.apply(request);
            }
            Ok(())
        })??;

        let body_bytes = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|_| ApiFailure {
                code: "api_validation_failed",
                message: "Request JSON serialization failed".to_string(),
                partial_result: None,
            })?
            .unwrap_or_default();
        let authorization = if authorized {
            format!(
                "Authorization: {}\r\n",
                authorization_value(&self.access_token)
            )
        } else {
            String::new()
        };
        let headers = wide(&format!(
            "{authorization}Accept: application/json\r\nContent-Type: application/json\r\n"
        ));
        let body_ptr = if body_bytes.is_empty() {
            null_mut()
        } else {
            body_bytes.as_ptr() as *mut c_void
        };
        self.control.checkpoint()?;
        let sent = WinHttpSendRequest(
            active.for_blocking_call()?,
            headers.as_ptr(),
            u32::MAX,
            body_ptr,
            body_bytes.len() as u32,
            body_bytes.len() as u32,
            0,
        );
        if sent == 0 {
            return Err(network_failure("WinHttpSendRequest failed"));
        }
        self.control.checkpoint()?;
        if WinHttpReceiveResponse(active.for_blocking_call()?, null_mut()) == 0 {
            return Err(network_failure("WinHttpReceiveResponse failed"));
        }
        self.control.checkpoint()?;

        let mut status = 0u32;
        active.locked(|request| {
            let mut status_size = std::mem::size_of::<u32>() as u32;
            if WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status as *mut _ as *mut c_void,
                &mut status_size,
                null_mut(),
            ) == 0
            {
                return Err(network_failure("WinHttpQueryHeaders failed"));
            }
            Ok(())
        })??;

        let mut bytes = Vec::new();
        loop {
            let remaining = self.control.remaining_ms()?;
            active.locked(|request| {
                WinHttpSetTimeouts(request, remaining, remaining, remaining, remaining)
            })?;
            let mut available = 0u32;
            if WinHttpQueryDataAvailable(active.for_blocking_call()?, &mut available) == 0 {
                return Err(network_failure("WinHttpQueryDataAvailable failed"));
            }
            if available == 0 {
                break;
            }
            if bytes.len() + available as usize > MAX_RESPONSE_BYTES {
                if !(200..300).contains(&status) {
                    return Ok(ApiResponse {
                        status,
                        body: Value::Null,
                    });
                }
                return Err(validation_failure(
                    "api_invalid_response",
                    "Easy Busy API response exceeds 4 MiB",
                ));
            }
            let start = bytes.len();
            bytes.resize(start + available as usize, 0);
            let mut read = 0u32;
            if WinHttpReadData(
                active.for_blocking_call()?,
                bytes[start..].as_mut_ptr() as *mut c_void,
                available,
                &mut read,
            ) == 0
            {
                return Err(network_failure("WinHttpReadData failed"));
            }
            bytes.truncate(start + read as usize);
        }

        let body = if bytes.trim_ascii().is_empty() {
            Value::Null
        } else {
            match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(_) if !(200..300).contains(&status) => Value::Null,
                Err(_) => {
                    return Err(validation_failure(
                        "api_invalid_response",
                        "Easy Busy API returned invalid JSON",
                    ))
                }
            }
        };
        Ok(ApiResponse { status, body })
    }
}

const USER_AGENT: &str = "EasyBusyChatTauriRust/0.3";
/// Session defaults; every request sets its own timeouts from the operation deadline. They also
/// bound the WPAD / PAC lookups of WinHttpGetProxyForUrl on Windows 7.
const SESSION_TIMEOUT_MS: i32 = 10_000;
/// After a failed WinHttpGetProxyForUrl (no WPAD, PAC unreachable), requests use the session
/// proxy for this long instead of repeating a lookup that can take seconds.
const AUTO_PROXY_RETRY: std::time::Duration = std::time::Duration::from_secs(600);

/// The process-wide WinHTTP session. WinHTTP sessions are thread-safe; sharing one keeps the
/// connection pool and TLS sessions between requests, and the Windows 7 fallback is decided
/// once instead of on every request.
struct Session {
    handle: usize,
    /// Set on Windows 7 / Server 2008 R2, where WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY (Windows
    /// 8.1+) is rejected.
    legacy: Option<LegacyProxy>,
}

static SESSION: OnceLock<Session> = OnceLock::new();

impl Session {
    fn get() -> Result<&'static Session, ApiFailure> {
        if let Some(session) = SESSION.get() {
            return Ok(session);
        }
        // A failed open is not cached: the next request tries again.
        let mut opened = Some(unsafe { Session::open() }?);
        let session = SESSION.get_or_init(|| opened.take().unwrap());
        // Another thread won the race: its session is used, ours is closed on drop.
        drop(opened);
        Ok(session)
    }

    fn handle(&self) -> *mut c_void {
        self.handle as *mut c_void
    }

    unsafe fn open() -> Result<Self, ApiFailure> {
        let agent = wide(USER_AGENT);
        let session = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        );
        let (session, legacy) = if !session.is_null() {
            (session, None)
        } else if windows_sys::Win32::Foundation::GetLastError()
            == windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER
        {
            // Windows 7 / Server 2008 R2: no automatic proxy, so the IE proxy settings of the
            // current user are applied by hand (DEFAULT_PROXY alone only sees `netsh winhttp`).
            let ie = IeProxyConfig::current_user();
            let proxy = ie.proxy.as_deref().map(wide);
            let bypass = ie.proxy_bypass.as_deref().map(wide);
            let mut session = match &proxy {
                Some(proxy) => WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                    proxy.as_ptr(),
                    bypass.as_ref().map_or(null(), |bypass| bypass.as_ptr()),
                    0,
                ),
                None => null_mut(),
            };
            let static_proxy = !session.is_null();
            if session.is_null() {
                if proxy.is_some() {
                    // An IE proxy string WinHTTP rejects must not cost the API.
                    log::warn!(
                        "WinHttpOpen with the IE proxy failed (Windows error {}); using the default proxy",
                        windows_sys::Win32::Foundation::GetLastError()
                    );
                }
                session = WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                    null(),
                    null(),
                    0,
                );
            }
            if session.is_null() {
                return Err(network_failure("WinHttpOpen failed"));
            }
            // WinHTTP defaults to TLS 1.0 there (TLS 1.2 needs KB3140245), so request TLS 1.2
            // explicitly. Without the update the option is refused; requests still go out, and
            // TLS failures then name the likely cause.
            let protocols: u32 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
            let tls12_unavailable = WinHttpSetOption(
                session,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                (&protocols as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            ) == 0;
            let legacy = LegacyProxy {
                auto_detect: ie.auto_detect,
                auto_config_url: ie.auto_config_url.as_deref().map(wide),
                auto_proxy_retry_at: Mutex::new(None),
                tls12_unavailable,
            };
            log::info!(
                "WinHTTP legacy proxy mode: static proxy {}, auto-detect {}, PAC {}, TLS 1.2 {}",
                static_proxy,
                legacy.auto_detect,
                legacy.auto_config_url.is_some(),
                if tls12_unavailable {
                    "unavailable"
                } else {
                    "enabled"
                }
            );
            (session, Some(legacy))
        } else {
            return Err(network_failure("WinHttpOpen failed"));
        };
        let session = Session {
            handle: session as usize,
            legacy,
        };
        WinHttpSetTimeouts(
            session.handle(),
            SESSION_TIMEOUT_MS,
            SESSION_TIMEOUT_MS,
            SESSION_TIMEOUT_MS,
            SESSION_TIMEOUT_MS,
        );
        Ok(session)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.handle());
        }
    }
}

/// Windows 7 / Server 2008 R2 proxy handling (the session itself uses the static IE proxy, or
/// DEFAULT_PROXY when there is none or WinHTTP rejects it).
struct LegacyProxy {
    /// IE "Automatically detect settings" (WPAD).
    auto_detect: bool,
    /// IE "Use automatic configuration script" (PAC URL), NUL-terminated.
    auto_config_url: Option<Vec<u16>>,
    auto_proxy_retry_at: Mutex<Option<std::time::Instant>>,
    /// WINHTTP_OPTION_SECURE_PROTOCOLS = TLS 1.2 was refused (KB3140245 not installed).
    tls12_unavailable: bool,
}

impl LegacyProxy {
    /// Resolves WPAD / PAC for `url`; `None` keeps the session proxy. Blocks for the lookup
    /// (bounded by the session timeouts) and cannot be cancelled, so it runs before the
    /// request handle exists.
    unsafe fn resolve_auto_proxy(&self, session: *mut c_void, url: &str) -> Option<AutoProxy> {
        if !self.auto_detect && self.auto_config_url.is_none() {
            return None;
        }
        {
            let retry_at = self
                .auto_proxy_retry_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if retry_at.is_some_and(|at| std::time::Instant::now() < at) {
                return None;
            }
        }
        let mut options = WINHTTP_AUTOPROXY_OPTIONS {
            dwFlags: 0,
            dwAutoDetectFlags: 0,
            lpszAutoConfigUrl: null(),
            lpvReserved: null_mut(),
            dwReserved: 0,
            fAutoLogonIfChallenged: 1,
        };
        if self.auto_detect {
            options.dwFlags |= WINHTTP_AUTOPROXY_AUTO_DETECT;
            options.dwAutoDetectFlags =
                WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
        }
        if let Some(url) = &self.auto_config_url {
            options.dwFlags |= WINHTTP_AUTOPROXY_CONFIG_URL;
            options.lpszAutoConfigUrl = url.as_ptr();
        }
        let url = wide(url);
        let mut info = WINHTTP_PROXY_INFO {
            dwAccessType: 0,
            lpszProxy: null_mut(),
            lpszProxyBypass: null_mut(),
        };
        if WinHttpGetProxyForUrl(session, url.as_ptr(), &mut options, &mut info) == 0 {
            let error = windows_sys::Win32::Foundation::GetLastError();
            log::info!(
                "WinHttpGetProxyForUrl failed (Windows error {error}); using the session proxy"
            );
            *self
                .auto_proxy_retry_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner) =
                Some(std::time::Instant::now() + AUTO_PROXY_RETRY);
            return None;
        }
        Some(AutoProxy(info))
    }
}

/// A proxy found by WinHttpGetProxyForUrl; its strings are freed on drop.
struct AutoProxy(WINHTTP_PROXY_INFO);

impl AutoProxy {
    /// Sets the proxy on a request; on failure the request keeps the session proxy.
    unsafe fn apply(&self, request: *mut c_void) {
        if WinHttpSetOption(
            request,
            WINHTTP_OPTION_PROXY,
            (&self.0 as *const WINHTTP_PROXY_INFO).cast(),
            std::mem::size_of::<WINHTTP_PROXY_INFO>() as u32,
        ) == 0
        {
            log::warn!("WinHttpSetOption(PROXY) failed; using the session proxy");
        }
    }
}

impl Drop for AutoProxy {
    fn drop(&mut self) {
        unsafe {
            global_free(self.0.lpszProxy);
            global_free(self.0.lpszProxyBypass);
        }
    }
}

/// WinHttpGetIEProxyConfigForCurrentUser, copied into owned strings (the originals are freed).
#[derive(Default)]
struct IeProxyConfig {
    auto_detect: bool,
    auto_config_url: Option<String>,
    proxy: Option<String>,
    proxy_bypass: Option<String>,
}

impl IeProxyConfig {
    unsafe fn current_user() -> Self {
        let mut raw = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
            fAutoDetect: 0,
            lpszAutoConfigUrl: null_mut(),
            lpszProxy: null_mut(),
            lpszProxyBypass: null_mut(),
        };
        if WinHttpGetIEProxyConfigForCurrentUser(&mut raw) == 0 {
            return Self::default();
        }
        let config = Self {
            auto_detect: raw.fAutoDetect != 0,
            auto_config_url: owned_wide(raw.lpszAutoConfigUrl),
            proxy: owned_wide(raw.lpszProxy),
            proxy_bypass: owned_wide(raw.lpszProxyBypass),
        };
        global_free(raw.lpszAutoConfigUrl);
        global_free(raw.lpszProxy);
        global_free(raw.lpszProxyBypass);
        config
    }
}

/// A NUL-terminated wide string from WinHTTP; `None` when null or blank.
unsafe fn owned_wide(value: *const u16) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let mut len = 0;
    while *value.add(len) != 0 {
        len += 1;
    }
    let text = String::from_utf16_lossy(std::slice::from_raw_parts(value, len));
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

unsafe fn global_free(value: *mut u16) {
    if !value.is_null() {
        windows_sys::Win32::Foundation::GlobalFree(value.cast());
    }
}

fn tls12_unavailable() -> bool {
    SESSION
        .get()
        .and_then(|session| session.legacy.as_ref())
        .is_some_and(|legacy| legacy.tls12_unavailable)
}

/// The request handle while a request runs. It is registered in the OperationControl, so
/// `cancel` can close it; whoever takes it from there closes it, so it is closed exactly once.
struct ActiveRequest<'a> {
    handle: *mut c_void,
    control: &'a OperationControl,
    registered: bool,
}

impl<'a> ActiveRequest<'a> {
    fn attach(handle: *mut c_void, control: &'a OperationControl) -> Result<Self, ApiFailure> {
        let mut active = Self {
            handle,
            control,
            registered: false,
        };
        // On error (already cancelled) the unregistered handle is closed on drop.
        active.registered = control.attach_request(handle as usize)?;
        Ok(active)
    }

    /// Runs `call` with the request handle while holding the lock `cancel` takes before it
    /// closes the handle, so the handle cannot be closed (and its value reused by another
    /// request) during the call. Only for calls that do not wait on the network: `cancel`
    /// waits for them. `Err(api_cancelled)` once `cancel` has closed the handle.
    fn locked<T>(&self, call: impl FnOnce(*mut c_void) -> T) -> Result<T, ApiFailure> {
        if !self.registered {
            // Not visible to cancel(): only this request ever closes it.
            return Ok(call(self.handle));
        }
        let active = self.control.active_request();
        match *active {
            Some(handle) => Ok(call(handle as *mut c_void)),
            None => Err(validation_failure("api_cancelled", "Operation cancelled")),
        }
    }

    /// The handle for a blocking call, checked under the lock right before it, so a cancelled
    /// request does not hand a closed handle value to WinHTTP. A cancel during the call closes
    /// the handle, which aborts it.
    fn for_blocking_call(&self) -> Result<*mut c_void, ApiFailure> {
        self.locked(|handle| handle)
    }
}

impl Drop for ActiveRequest<'_> {
    fn drop(&mut self) {
        let handle = if self.registered {
            // None: cancel() already closed it.
            self.control.detach_request()
        } else {
            Some(self.handle as usize)
        };
        if let Some(handle) = handle {
            close_handle(handle);
        }
    }
}

/// Closes a WinHTTP handle held as `usize` (OperationControl stays Send + Sync).
pub(super) fn close_handle(handle: usize) {
    if handle != 0 {
        unsafe {
            WinHttpCloseHandle(handle as *mut c_void);
        }
    }
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn network_failure(message: &str) -> ApiFailure {
    let win32_code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    failure_from_win32(message, win32_code, tls12_unavailable())
}

pub(super) fn failure_from_win32(
    message: &str,
    win32_code: u32,
    tls12_unavailable: bool,
) -> ApiFailure {
    let code = match win32_code {
        12002 => "api_timeout",
        12175 | 12037 | 12038 | 12045 => "api_tls_error",
        _ => "api_network_error",
    };
    let mut message = format!("{message} (Windows error {win32_code})");
    // 12030: the server dropped a TLS 1.0 handshake.
    if tls12_unavailable && (code == "api_tls_error" || win32_code == 12030) {
        message.push_str(
            "; TLS 1.2 is not enabled for WinHTTP on this system \
             (Windows 7 / Server 2008 R2: install KB3140245 and enable TLS 1.2 in Schannel)",
        );
    }
    ApiFailure {
        code,
        message,
        partial_result: None,
    }
}
