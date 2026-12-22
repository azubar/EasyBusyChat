//! Extraction of a cabinet with the FDI of the system `cabinet.dll` (present on every Windows,
//! including Windows 7), so no decompressor is linked into the DLL. The library is loaded only
//! for an extraction.
//!
//! The declarations are local because the FDI callbacks are `__cdecl`, while `windows-sys`
//! declares them as `system` (stdcall on x86), which corrupts the stack of a 32-bit process.

use anyhow::{anyhow, bail, Context};
use std::cell::Cell;
use std::ffi::{c_char, c_void, CStr, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapAlloc, HeapFree};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

const CPU_UNKNOWN: i32 = -1;
const NOTIFY_PARTIAL_FILE: i32 = 1;
const NOTIFY_COPY_FILE: i32 = 2;
const NOTIFY_CLOSE_FILE: i32 = 3;
const NOTIFY_NEXT_CABINET: i32 = 4;
const NAME_IS_UTF8: u16 = 0x80;
const IO_ERROR: u32 = u32::MAX;

#[repr(C)]
struct Erf {
    operation: i32,
    kind: i32,
    error: i32,
}

#[repr(C)]
struct Notification {
    size: i32,
    name: *const c_char,
    name2: *const c_char,
    name3: *const c_char,
    user: *mut c_void,
    handle: isize,
    date: u16,
    time: u16,
    attributes: u16,
    set_id: u16,
    cabinet: u16,
    folder: u16,
    error: i32,
}

type FdiCreate = unsafe extern "C" fn(
    unsafe extern "C" fn(u32) -> *mut c_void,
    unsafe extern "C" fn(*mut c_void),
    unsafe extern "C" fn(*const c_char, i32, i32) -> isize,
    unsafe extern "C" fn(isize, *mut c_void, u32) -> u32,
    unsafe extern "C" fn(isize, *const c_void, u32) -> u32,
    unsafe extern "C" fn(isize) -> i32,
    unsafe extern "C" fn(isize, i32, i32) -> i32,
    i32,
    *mut Erf,
) -> *mut c_void;
type FdiCopy = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    i32,
    unsafe extern "C" fn(i32, *mut Notification) -> isize,
    Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    *mut c_void,
) -> i32;
type FdiDestroy = unsafe extern "C" fn(*mut c_void) -> i32;

/// The cabinet: a byte range of a file.
pub struct CabinetSource<'a> {
    pub path: &'a Path,
    pub offset: u64,
    pub length: u64,
}

/// Totals taken from the manifest; a cabinet that differs is not the one it describes.
pub struct Totals {
    pub files: u64,
    pub bytes: u64,
}

pub enum Outcome {
    /// Extracted files (relative path, size).
    Extracted(Vec<(String, u64)>),
    Cancelled,
}

struct Session<'a> {
    source: &'a CabinetSource<'a>,
    destination: &'a Path,
    totals: &'a Totals,
    cancelled: &'a dyn Fn() -> bool,
    was_cancelled: bool,
    error: Option<anyhow::Error>,
    files: Vec<(String, u64)>,
    bytes: u64,
}

/// What an FDI file handle (a leaked Box) refers to.
enum Handle {
    Cabinet {
        file: File,
        position: u64,
    },
    Output {
        file: File,
        name: String,
        expected: u64,
        written: u64,
    },
}

thread_local! {
    /// FDI passes no context to its I/O callbacks and calls them on the calling thread. The
    /// pointer is erased to 'static and valid only inside `extract`.
    static SESSION: Cell<*mut Session<'static>> = const { Cell::new(std::ptr::null_mut()) };
}

fn with_session<T>(action: impl FnOnce(&mut Session<'static>) -> T) -> Option<T> {
    // SAFETY: set by `extract` on this thread for the duration of FDICopy; calls do not nest.
    unsafe { SESSION.get().as_mut() }.map(action)
}

fn record(error: anyhow::Error) {
    with_session(|session| {
        session.error.get_or_insert(error);
    });
}

/// Turns a file name of the archive into a relative path below the destination. Rejects
/// everything that could leave it or address something other than an ordinary file.
pub fn safe_relative_path(name: &str) -> anyhow::Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in name.split(['\\', '/']) {
        let stem = part.split('.').next().unwrap_or("").trim_end();
        let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
            .iter()
            .any(|device| stem.eq_ignore_ascii_case(device))
            // COM1-COM9, LPT1-LPT9 and their superscript digits.
            || (stem.chars().count() == 4
                && stem.get(..3).is_some_and(|prefix| {
                    prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT")
                })
                && !stem.ends_with(|last: char| last.is_ascii_alphabetic()));
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part.contains([':', '*', '?', '"', '<', '>', '|'])
            || part.chars().any(char::is_control)
            || device
        {
            bail!("Unsafe file name in the runtime archive: {name:?}");
        }
        path.push(part);
    }
    Ok(path)
}

unsafe extern "C" fn allocate(size: u32) -> *mut c_void {
    HeapAlloc(GetProcessHeap(), 0, size as usize)
}

unsafe extern "C" fn release(memory: *mut c_void) {
    if !memory.is_null() {
        HeapFree(GetProcessHeap(), 0, memory);
    }
}

unsafe extern "C" fn open(_name: *const c_char, _flags: i32, _mode: i32) -> isize {
    match with_session(|session| File::open(session.source.path)) {
        Some(Ok(file)) => Box::into_raw(Box::new(Handle::Cabinet { file, position: 0 })) as isize,
        Some(Err(error)) => {
            record(anyhow::Error::new(error).context("Cannot open the runtime archive"));
            -1
        }
        None => -1,
    }
}

unsafe extern "C" fn read(handle: isize, buffer: *mut c_void, size: u32) -> u32 {
    let Handle::Cabinet { file, position } = &mut *(handle as *mut Handle) else {
        return IO_ERROR;
    };
    let result = with_session(|session| -> std::io::Result<Option<u32>> {
        if (session.cancelled)() {
            session.was_cancelled = true;
            return Ok(None);
        }
        let available = session.source.length.saturating_sub(*position);
        let count = u64::from(size).min(available) as usize;
        file.seek(SeekFrom::Start(session.source.offset + *position))?;
        // SAFETY: FDI passes a buffer of `size` bytes and count <= size.
        file.read_exact(unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, count) })?;
        *position += count as u64;
        Ok(Some(count as u32))
    });
    match result {
        Some(Ok(Some(count))) => count,
        Some(Err(error)) => {
            record(anyhow::Error::new(error).context("Cannot read the runtime archive"));
            IO_ERROR
        }
        _ => IO_ERROR,
    }
}

unsafe extern "C" fn write(handle: isize, buffer: *const c_void, size: u32) -> u32 {
    let Handle::Output {
        file,
        name,
        expected,
        written,
    } = &mut *(handle as *mut Handle)
    else {
        return IO_ERROR;
    };
    if *written + u64::from(size) > *expected {
        record(anyhow!("{name} is larger than its archive entry"));
        return IO_ERROR;
    }
    // SAFETY: FDI passes a buffer of `size` bytes.
    let data = std::slice::from_raw_parts(buffer as *const u8, size as usize);
    if let Err(error) = file.write_all(data) {
        record(anyhow::Error::new(error).context(format!("Cannot write {name}")));
        return IO_ERROR;
    }
    *written += u64::from(size);
    size
}

unsafe extern "C" fn close(handle: isize) -> i32 {
    drop(Box::from_raw(handle as *mut Handle));
    0
}

unsafe extern "C" fn seek(handle: isize, distance: i32, origin: i32) -> i32 {
    let Handle::Cabinet { position, .. } = &mut *(handle as *mut Handle) else {
        return -1;
    };
    let base = match origin {
        0 => 0,
        1 => *position as i64,
        2 => with_session(|session| session.source.length as i64).unwrap_or(0),
        _ => return -1,
    };
    match i32::try_from(base + i64::from(distance)) {
        Ok(target) if target >= 0 => {
            *position = target as u64;
            target
        }
        _ => -1,
    }
}

unsafe extern "C" fn notify(kind: i32, notification: *mut Notification) -> isize {
    let notification = &*notification;
    let result = match kind {
        NOTIFY_COPY_FILE => with_session(|session| begin_file(session, notification)),
        // FDI considers the file closed even when this callback fails.
        NOTIFY_CLOSE_FILE => Some(finish_file(*Box::from_raw(
            notification.handle as *mut Handle,
        ))),
        NOTIFY_PARTIAL_FILE | NOTIFY_NEXT_CABINET => {
            Some(Err(anyhow!("The runtime archive is not a single cabinet")))
        }
        _ => return 0,
    };
    match result {
        Some(Ok(value)) => value,
        Some(Err(error)) => {
            record(error);
            -1
        }
        None => -1,
    }
}

fn begin_file(session: &mut Session, notification: &Notification) -> anyhow::Result<isize> {
    // SAFETY: FDI passes a zero-terminated name.
    let raw = unsafe { CStr::from_ptr(notification.name) };
    let name = raw
        .to_str()
        .ok()
        .filter(|name| notification.attributes & NAME_IS_UTF8 != 0 || name.is_ascii())
        .ok_or_else(|| anyhow!("Unreadable file name in the runtime archive"))?;
    let relative = safe_relative_path(name)?;
    let size = u64::try_from(notification.size).context("Invalid file size in the archive")?;
    session.bytes += size;
    if session.files.len() as u64 >= session.totals.files || session.bytes > session.totals.bytes {
        bail!("The runtime archive holds more data than its manifest declares");
    }
    let path = session.destination.join(&relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Cannot create {}", parent.display()))?;
    }
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("Cannot create {}", path.display()))?;
    let name = relative.to_string_lossy().into_owned();
    session.files.push((name.clone(), size));
    Ok(Box::into_raw(Box::new(Handle::Output {
        file,
        name,
        expected: size,
        written: 0,
    })) as isize)
}

fn finish_file(handle: Handle) -> anyhow::Result<isize> {
    let Handle::Output {
        file,
        name,
        expected,
        written,
    } = handle
    else {
        bail!("Unexpected archive handle");
    };
    if written != expected {
        bail!("{name} is truncated in the runtime archive");
    }
    // Later launches check sizes only, so the data must reach the disk before the marker.
    file.sync_all()
        .with_context(|| format!("Cannot flush {name}"))?;
    Ok(1)
}

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.0);
        }
    }
}

impl Library {
    /// Loads cabinet.dll by its full system path: the DLL search order would try the
    /// directory of the host application first.
    fn load() -> anyhow::Result<Self> {
        let mut buffer = [0u16; 512];
        let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if length == 0 || length as usize >= buffer.len() {
            bail!("GetSystemDirectoryW failed");
        }
        let path =
            PathBuf::from(OsString::from_wide(&buffer[..length as usize])).join("cabinet.dll");
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return Err(anyhow::Error::new(std::io::Error::last_os_error())
                .context(format!("Cannot load {}", path.display())));
        }
        Ok(Self(module))
    }

    /// # Safety
    /// `T` must be the function pointer type of the export.
    unsafe fn function<T>(&self, name: &CStr) -> anyhow::Result<T> {
        let address = GetProcAddress(self.0, name.as_ptr() as *const u8)
            .ok_or_else(|| anyhow!("cabinet.dll does not export {name:?}"))?;
        Ok(std::mem::transmute_copy(&address))
    }
}

/// Extracts all files of the cabinet below `destination`.
pub fn extract(
    source: &CabinetSource,
    destination: &Path,
    totals: &Totals,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Outcome> {
    if source.length > i32::MAX as u64 {
        bail!("The runtime archive is larger than 2 GB");
    }
    let library = Library::load()?;
    // SAFETY: the types repeat the declarations of fdi.h.
    let (create, copy, destroy) = unsafe {
        (
            library.function::<FdiCreate>(c"FDICreate")?,
            library.function::<FdiCopy>(c"FDICopy")?,
            library.function::<FdiDestroy>(c"FDIDestroy")?,
        )
    };
    let mut session = Session {
        source,
        destination,
        totals,
        cancelled,
        was_cancelled: false,
        error: None,
        files: Vec::new(),
        bytes: 0,
    };
    let mut erf = Erf {
        operation: 0,
        kind: 0,
        error: 0,
    };
    SESSION.set(std::ptr::addr_of_mut!(session).cast());
    let succeeded = unsafe {
        let context = create(
            allocate,
            release,
            open,
            read,
            write,
            close,
            seek,
            CPU_UNKNOWN,
            &mut erf,
        );
        !context.is_null() && {
            let copied = copy(
                context,
                c"runtime.cab".as_ptr(),
                c"".as_ptr(),
                0,
                notify,
                None,
                std::ptr::null_mut(),
            );
            destroy(context);
            copied != 0
        }
    };
    SESSION.set(std::ptr::null_mut());
    if session.was_cancelled {
        return Ok(Outcome::Cancelled);
    }
    if let Some(error) = session.error {
        return Err(error);
    }
    if !succeeded {
        bail!(
            "The runtime archive cannot be unpacked (FDI error {}, {})",
            erf.operation,
            erf.kind
        );
    }
    if session.files.len() as u64 != totals.files || session.bytes != totals.bytes {
        bail!("The runtime archive does not match its manifest");
    }
    Ok(Outcome::Extracted(session.files))
}
