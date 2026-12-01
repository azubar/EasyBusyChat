#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    easy_busy_chat_ui::run();
}

/// Windows 7 / Server 2008 R2 build: the WebView2 loader imports advapi32!EventSetInformation
/// (Windows 8+). advapi32 is delay-loaded (ui/build.rs), and this hook substitutes a stub for
/// any export the OS lacks, so the loader's telemetry setup fails softly instead of aborting.
#[cfg(target_vendor = "win7")]
mod delay_load {
    use std::ffi::{c_char, c_void, CStr};

    const DLI_FAIL_GET_PROC: u32 = 4;
    const ERROR_NOT_SUPPORTED: u32 = 50;

    #[repr(C)]
    struct DelayLoadInfo {
        cb: u32,
        pidd: *const c_void,
        ppfn: *mut *const c_void,
        sz_dll: *const c_char,
        f_import_by_name: i32,
        sz_proc_name: *const c_char,
        hmod_cur: *mut c_void,
        pfn_cur: *const c_void,
        dw_last_error: u32,
    }

    extern "system" fn event_set_information(_: u64, _: u32, _: *mut c_void, _: u32) -> u32 {
        ERROR_NOT_SUPPORTED
    }

    unsafe extern "system" fn failure_hook(notify: u32, info: *mut DelayLoadInfo) -> *const c_void {
        if notify != DLI_FAIL_GET_PROC || info.is_null() || (*info).f_import_by_name == 0 {
            return std::ptr::null();
        }
        // x86 import names may carry a stdcall "@N" suffix.
        let name = CStr::from_ptr((*info).sz_proc_name).to_bytes();
        match name.split(|&b| b == b'@').next().unwrap_or(name) {
            b"EventSetInformation" => event_set_information as *const c_void,
            _ => std::ptr::null(),
        }
    }

    #[used]
    #[no_mangle]
    static __pfnDliFailureHook2: unsafe extern "system" fn(
        u32,
        *mut DelayLoadInfo,
    ) -> *const c_void = failure_hook;
}
