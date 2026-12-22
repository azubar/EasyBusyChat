use crate::ipc::SafeHandle;
use std::os::windows::io::IntoRawHandle;
use std::process::Command;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;

/// How long a UI that received `quit` may take to exit on its own (WebView2 flushes its profile)
/// on Close or a restart, where the 1C thread is not waiting for the worker.
pub const QUIT_GRACE_MS: u32 = 3000;
/// The same grace while the component is being destroyed (Done / DLL unload): the 1C thread
/// joins the worker, so the whole stop stays within about 1.5 s (grace + `KILL_WAIT_MS`), below
/// the 2.5 s (500 ms + 2 s) the original stop could take. A UI that exits normally needs well
/// under a second.
pub const DONE_QUIT_GRACE_MS: u32 = 1000;
/// Grace for a UI that could not be asked to quit (pipe already gone).
pub const NO_QUIT_GRACE_MS: u32 = 500;
/// How long to wait for the process object after TerminateProcess. The kill itself is
/// asynchronous but normally takes milliseconds; dropping the kill-on-close job right after
/// ends the whole process tree anyway, so a longer wait would only block the caller.
const KILL_WAIT_MS: u32 = 500;
const UI_LOG_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The launched EasyBusyUI.exe. Owns the process handle and, when the host allows it, a
/// kill-on-close job: if 1C dies, the system closes the job handle and ends the UI with it.
pub struct UiProcess {
    pid: u32,
    handle: SafeHandle,
    job: Option<SafeHandle>,
}

impl UiProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn handle(&self) -> HANDLE {
        self.handle.0
    }

    /// Waits up to `grace_ms` for the UI to exit, then terminates it. After a natural exit the
    /// job no longer kills on close, so WebView2 child processes can finish writing the profile.
    pub fn stop(self, grace_ms: u32) {
        if terminate_ui(self.handle.0, grace_ms) {
            if let Some(job) = self.job {
                set_job_limits(job.0, JOB_OBJECT_LIMIT_BREAKAWAY_OK);
            }
        }
    }
}

impl Drop for UiProcess {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle.0);
            if let Some(job) = self.job {
                CloseHandle(job.0);
            }
        }
    }
}

/// Launch EasyBusyUI.exe as a child process. `webview_runtime` is the folder of the embedded
/// WebView2 runtime; without it the UI inherits the settings of the host and the system.
pub fn launch_ui(
    exe_path: &str,
    pipe_name: &str,
    profile: &easy_busy_chat_ipc_protocol::auth_profile::AuthProfile,
    log_path: Option<&std::path::Path>,
    webview_runtime: Option<&std::path::Path>,
) -> anyhow::Result<UiProcess> {
    let mut cmd = Command::new(exe_path);
    cmd.arg("--pipe-name").arg(pipe_name).arg("--hidden");
    cmd.arg("--profile-key").arg(profile.key());
    // An inherited WebView2 override must not collapse isolated profiles.
    cmd.env_remove("WEBVIEW2_USER_DATA_FOLDER");
    if let Some(folder) = webview_runtime {
        cmd.env(crate::extractor::FOLDER_VARIABLE, folder);
    }

    cmd.env_remove("EASYBUSYCHAT_UI_LOG_FILE");
    if let Some(log_path) = log_path {
        remove_stale_ui_logs(log_path, UI_LOG_MAX_AGE);
        cmd.env("EASYBUSYCHAT_UI_LOG_FILE", ui_log_path(log_path, pipe_name));
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (0x00000008) | CREATE_BREAKAWAY_FROM_JOB (0x01000000)
        cmd.creation_flags(0x00000008 | 0x01000000);
    }

    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if retry_without_breakaway(error.raw_os_error(), current_process_in_job()) => {
            use std::os::windows::process::CommandExt;
            // Some hosts disallow breakaway. Staying in the host job still permits a normal UI launch.
            cmd.creation_flags(0x00000008);
            cmd.spawn()?
        }
        Err(error) => return Err(error.into()),
    };
    let pid = child.id();
    // Take ownership of the process handle itself: nothing can fail between spawn and owning it.
    let handle = SafeHandle(child.into_raw_handle() as HANDLE);
    let job = kill_on_close_job(handle.0);

    Ok(UiProcess { pid, handle, job })
}

/// Places the UI into a new job that kills it when the last job handle closes (1C exit or
/// crash). Breakaway stays allowed for WebView2/Chromium, which on Windows 7 must move its
/// own children into its own jobs. Windows 7 has no nested jobs: if 1C itself runs in a job
/// and the UI could not break away, assignment fails and the UI simply runs without the job.
fn kill_on_close_job(process: HANDLE) -> Option<SafeHandle> {
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        log::warn!("CreateJobObjectW failed: error {}", unsafe {
            GetLastError()
        });
        return None;
    }
    if !set_job_limits(
        job,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    ) {
        log::warn!("SetInformationJobObject failed: error {}", unsafe {
            GetLastError()
        });
        unsafe {
            CloseHandle(job);
        }
        return None;
    }
    if unsafe { AssignProcessToJobObject(job, process) } == 0 {
        log::warn!(
            "EasyBusyUI was not placed into a kill-on-close job: error {}",
            unsafe { GetLastError() }
        );
        unsafe {
            CloseHandle(job);
        }
        return None;
    }
    Some(SafeHandle(job))
}

fn set_job_limits(job: HANDLE, limit_flags: u32) -> bool {
    let mut info = unsafe { std::mem::zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() };
    info.BasicLimitInformation.LimitFlags = limit_flags;
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
    }
}

fn current_process_in_job() -> bool {
    let mut in_job = 0;
    unsafe {
        IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) != 0 && in_job != 0
    }
}

fn retry_without_breakaway(os_error: Option<i32>, in_job: bool) -> bool {
    os_error == Some(ERROR_ACCESS_DENIED as i32) && in_job
}

/// Check if the process with the given handle is alive
pub fn is_process_alive(handle: HANDLE) -> bool {
    unsafe {
        let mut exit_code: u32 = 0;
        let result = GetExitCodeProcess(handle, &mut exit_code);
        result != 0 && exit_code == 259 // STILL_ACTIVE is 259
    }
}

/// Get process exit code (returns Some(exit_code) if exited, None if still running or failed to query)
pub fn get_process_exit_code(handle: HANDLE) -> Option<u32> {
    unsafe {
        let mut exit_code: u32 = 0;
        let result = GetExitCodeProcess(handle, &mut exit_code);
        if result != 0 && exit_code != 259 {
            Some(exit_code)
        } else {
            None
        }
    }
}

/// Terminate the UI process using its process handle without writing to the IPC pipe.
///
/// This function must not depend on a possibly blocked Named Pipe. It waits up to `grace_ms`
/// for a natural exit and then force-terminates the child process. Returns true when the
/// process exited on its own.
pub fn terminate_ui(handle: HANDLE, grace_ms: u32) -> bool {
    let wait_before_kill = unsafe { WaitForSingleObject(handle, grace_ms) };
    if wait_before_kill == WAIT_OBJECT_0 {
        log::info!("EasyBusyUI process exited before forced termination");
        return true;
    }

    log::warn!("EasyBusyUI did not exit in time; forcing process termination");
    unsafe {
        TerminateProcess(handle, 1);
    }

    let wait_after_kill = unsafe { WaitForSingleObject(handle, KILL_WAIT_MS) };
    if wait_after_kill == WAIT_OBJECT_0 {
        log::info!("EasyBusyUI process terminated");
    } else {
        log::warn!(
            "EasyBusyUI process termination was requested but wait returned {}",
            wait_after_kill
        );
    }
    false
}

pub fn ui_log_path(base: &std::path::Path, pipe: &str) -> std::path::PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    pipe.hash(&mut hash);
    base.with_extension(format!("ui-{:016x}.log", hash.finish()))
}

/// Whether `name` is a UI log of `ui_log_path(base, ..)` or its rotated `.1` copy.
fn is_ui_log_name(base: &std::path::Path, name: &str) -> bool {
    let Some(stem) = base.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let Some(rest) = name
        .strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix(".ui-"))
    else {
        return false;
    };
    let hash = rest
        .strip_suffix(".log")
        .or_else(|| rest.strip_suffix(".log.1"));
    hash.is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// UI logs are per session (the name hashes the pipe name); remove those not written for
/// `max_age`. Best effort: errors are ignored.
fn remove_stale_ui_logs(base: &std::path::Path, max_age: Duration) {
    let directory = match base.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| is_ui_log_name(base, name)) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn breakaway_fallback_is_limited_to_access_denied_inside_a_job() {
        assert!(retry_without_breakaway(Some(5), true));
        assert!(!retry_without_breakaway(Some(5), false));
        assert!(!retry_without_breakaway(Some(2), true));
        assert!(!retry_without_breakaway(None, true));
    }

    #[test]
    fn ui_log_names_match_only_ui_logs_of_the_same_base() {
        let base = std::path::Path::new(r"C:\logs\EasyBusyChatAddIn.log");
        let current = ui_log_path(base, r"\\.\pipe\EasyBusyChat-c-1-1-ab");
        let current = current.file_name().unwrap().to_str().unwrap();
        assert!(is_ui_log_name(base, current));
        assert!(is_ui_log_name(base, &format!("{current}.1")));
        assert!(!is_ui_log_name(base, "EasyBusyChatAddIn.log"));
        assert!(!is_ui_log_name(base, "EasyBusyChatAddIn.log.1"));
        assert!(!is_ui_log_name(base, "EasyBusyChatAddIn.ui-xyz.log"));
        assert!(!is_ui_log_name(base, "Other.ui-0123456789abcdef.log"));
        assert!(!is_ui_log_name(
            base,
            "EasyBusyChatAddIn.ui-0123456789abcdef.txt"
        ));
    }

    #[test]
    fn stale_ui_logs_are_removed_and_fresh_ones_kept() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/ui-log-cleanup-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let base = root.join("session.log");
        let ui_log = ui_log_path(&base, "pipe");
        let other = root.join("session.log.1");
        for path in [&ui_log, &other] {
            std::fs::write(path, b"x").unwrap();
        }
        remove_stale_ui_logs(&base, Duration::from_secs(3600));
        assert!(ui_log.exists());
        remove_stale_ui_logs(&base, Duration::ZERO);
        assert!(!ui_log.exists());
        assert!(other.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn job_kills_its_process_when_the_last_handle_closes() {
        // The target itself, not a shell around it: the assertion is about this very process.
        let child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let handle = child.into_raw_handle() as HANDLE;
        let Some(job) = kill_on_close_job(handle) else {
            // Windows 7 inside a host job without breakaway: nothing to verify.
            eprintln!(
                "SKIPPED job_kills_its_process_when_the_last_handle_closes:                  the process could not be assigned to a job (nested jobs unavailable)"
            );
            unsafe {
                TerminateProcess(handle, 1);
                CloseHandle(handle);
            }
            return;
        };
        assert!(is_process_alive(handle));
        unsafe {
            CloseHandle(job.0);
        }
        assert_eq!(unsafe { WaitForSingleObject(handle, 5000) }, WAIT_OBJECT_0);
        unsafe {
            CloseHandle(handle);
        }
    }
}
