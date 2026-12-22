//! The optional WebView2 Fixed Version runtime appended to the DLL by
//! `scripts/embed-webview2-runtime.ps1`, for systems without an installed WebView2.
//!
//! The payload lies behind the last PE section (an overlay). The loader does not map it, so it
//! takes no address space of a 32-bit 1C process and is read from disk only when it has to be
//! unpacked. An ordinary DLL has no payload; the only difference is one read of the PE header.
//!
//! Overlay layout: magic (16 bytes), manifest length (u32 LE), reserved (u32), cabinet length
//! (u64 LE), manifest (JSON), cabinet. An Authenticode signature may follow.

use super::cabinet::{self, CabinetSource, Outcome, Totals};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Registry::*;

const MAGIC: &[u8; 16] = b"EBC-WEBVIEW2-RT1";
const HEADER_LEN: usize = 32;
const MAX_MANIFEST_LEN: u32 = 64 * 1024;
const BROWSER_EXE: &str = "msedgewebview2.exe";
const MARKER: &str = ".complete";
const LOCK_FILE: &str = ".lock";
pub const FOLDER_VARIABLE: &str = "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER";
/// The oldest installed runtime preferred to the embedded one.
const MIN_INSTALLED_MAJOR: u32 = 109;
/// A holder of the lock that needs longer than this is stuck.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const RENAME_TIMEOUT: Duration = Duration::from_secs(10);
/// Free space to leave besides the runtime itself.
const SPACE_RESERVE: u64 = 64 * 1024 * 1024;

pub enum RuntimeState {
    /// Folder of the embedded runtime, or None: the UI uses the runtime of the system.
    Ready(Option<PathBuf>),
    Cancelled,
}

#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    version: String,
    arch: String,
    /// SHA-256 of the cabinet.
    sha256: String,
    /// Folder of msedgewebview2.exe inside the cabinet; empty for its root.
    folder: String,
    files: u64,
    bytes: u64,
}

impl Manifest {
    /// Name of the runtime directory. The parts are restricted to safe characters.
    fn identity(&self) -> anyhow::Result<String> {
        let version_ok = self.version.split('.').count() == 4
            && self
                .version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
        let hash_ok =
            self.sha256.len() == 64 && self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !version_ok || !hash_ok {
            bail!("Invalid manifest of the embedded WebView2 runtime");
        }
        if self.arch != std::env::consts::ARCH {
            bail!("The embedded WebView2 runtime is built for {}", self.arch);
        }
        Ok(format!(
            "{}-{}-{}",
            self.version,
            self.arch,
            self.sha256[..16].to_ascii_lowercase()
        ))
    }

    fn browser_folder(&self, root: &Path) -> anyhow::Result<PathBuf> {
        if self.folder.is_empty() {
            return Ok(root.to_path_buf());
        }
        Ok(root.join(cabinet::safe_relative_path(&self.folder)?))
    }
}

/// Written as the last file of an unpacked runtime.
#[derive(Serialize, Deserialize)]
struct Marker {
    identity: String,
    files: Vec<(String, u64)>,
}

struct Payload {
    file: PathBuf,
    cabinet_offset: u64,
    cabinet_length: u64,
    manifest: Manifest,
}

/// Decides which runtime the UI uses and unpacks the embedded one when it is needed. Order:
/// the folder set by the administrator (environment variable, then the WebView2 policy), an
/// installed WebView2 Runtime, the embedded runtime.
pub fn prepare(
    dll: &Path,
    root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<RuntimeState> {
    let Some(payload) = Payload::locate(dll)? else {
        return Ok(RuntimeState::Ready(None));
    };
    if let Some(reason) = system_runtime() {
        log::info!("Embedded WebView2 runtime is not used: {reason}");
        return Ok(RuntimeState::Ready(None));
    }
    let started = Instant::now();
    let Some(folder) = payload.unpack(root, cancelled)? else {
        return Ok(RuntimeState::Cancelled);
    };
    log::info!(
        "Embedded WebView2 runtime {} is ready in {} ms",
        payload.manifest.version,
        started.elapsed().as_millis()
    );
    Ok(RuntimeState::Ready(Some(folder)))
}

impl Payload {
    fn locate(dll: &Path) -> anyhow::Result<Option<Self>> {
        let mut file = File::open(dll).with_context(|| format!("Cannot open {}", dll.display()))?;
        let length = file.metadata()?.len();
        let Some(start) = overlay_offset(&mut file)? else {
            return Ok(None);
        };
        if start + (HEADER_LEN as u64) > length {
            return Ok(None);
        }
        let mut header = [0u8; HEADER_LEN];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut header)?;
        if &header[..16] != MAGIC {
            return Ok(None);
        }
        let manifest_length = u32::from_le_bytes(header[16..20].try_into()?);
        let cabinet_length = u64::from_le_bytes(header[24..32].try_into()?);
        let cabinet_offset = start + HEADER_LEN as u64 + u64::from(manifest_length);
        if manifest_length > MAX_MANIFEST_LEN
            || cabinet_offset
                .checked_add(cabinet_length)
                .is_none_or(|end| end > length)
        {
            bail!("The DLL is truncated: the embedded WebView2 runtime is incomplete");
        }
        let mut manifest = vec![0u8; manifest_length as usize];
        file.read_exact(&mut manifest)?;
        Ok(Some(Self {
            file: dll.to_path_buf(),
            cabinet_offset,
            cabinet_length,
            manifest: serde_json::from_slice(&manifest)
                .context("Invalid manifest of the embedded WebView2 runtime")?,
        }))
    }

    /// Returns the folder of msedgewebview2.exe, or None when cancelled.
    fn unpack(&self, root: &Path, cancelled: &dyn Fn() -> bool) -> anyhow::Result<Option<PathBuf>> {
        let identity = self.manifest.identity()?;
        let directory = root.join(&identity);
        let folder = self.manifest.browser_folder(&directory)?;
        if !is_complete(&directory, &identity, &folder) {
            std::fs::create_dir_all(root)
                .with_context(|| format!("Cannot create {}", root.display()))?;
            let Some(_lock) = lock(&root.join(LOCK_FILE), cancelled)? else {
                return Ok(None);
            };
            // Another 1C process may have unpacked it while this one waited.
            if !is_complete(&directory, &identity, &folder) {
                let staging = root.join(format!("{identity}.{}.tmp", std::process::id()));
                let result = self.unpack_locked(root, &identity, &staging, cancelled);
                if !matches!(result, Ok(true)) {
                    let _ = std::fs::remove_dir_all(&staging);
                }
                if !result? {
                    return Ok(None);
                }
                if !is_complete(&directory, &identity, &folder) {
                    bail!("The unpacked WebView2 runtime is incomplete");
                }
            }
        }
        super::mark_used(&directory);
        Ok(Some(folder))
    }

    /// Unpacks into `staging` and renames it, so the final directory only ever appears
    /// complete. A crash leaves a staging directory for the next holder of the lock.
    fn unpack_locked(
        &self,
        root: &Path,
        identity: &str,
        staging: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<bool> {
        super::remove_unused_directories(root, identity, Duration::ZERO, |name| {
            super::is_version_directory(name) && name.ends_with(".tmp")
        });
        check_free_space(root, self.manifest.bytes.saturating_add(SPACE_RESERVE))?;
        if !self.verify_hash(cancelled)? {
            return Ok(false);
        }
        std::fs::create_dir_all(staging)
            .with_context(|| format!("Cannot create {}", staging.display()))?;
        let source = CabinetSource {
            path: &self.file,
            offset: self.cabinet_offset,
            length: self.cabinet_length,
        };
        let totals = Totals {
            files: self.manifest.files,
            bytes: self.manifest.bytes,
        };
        let files = match cabinet::extract(&source, staging, &totals, cancelled)? {
            Outcome::Extracted(files) => files,
            Outcome::Cancelled => return Ok(false),
        };
        let marker = serde_json::to_vec(&Marker {
            identity: identity.to_string(),
            files,
        })?;
        super::write_new_file(&staging.join(MARKER), &marker)?;

        let directory = root.join(identity);
        if directory.exists() {
            // Damaged. In use it cannot be moved, and the running browser must not lose files.
            let damaged = root.join(format!("{identity}.damaged.{}.tmp", std::process::id()));
            std::fs::rename(&directory, &damaged).with_context(|| {
                format!(
                    "The WebView2 runtime in {} is damaged and in use; close other chat windows",
                    directory.display()
                )
            })?;
            let _ = std::fs::remove_dir_all(&damaged);
        }
        // An antivirus scanning the new files can hold them for a moment.
        let started = Instant::now();
        while let Err(error) = std::fs::rename(staging, &directory) {
            if started.elapsed() >= RENAME_TIMEOUT {
                return Err(anyhow::Error::new(error)
                    .context(format!("Cannot create {}", directory.display())));
            }
            if cancelled() {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(true)
    }

    fn verify_hash(&self, cancelled: &dyn Fn() -> bool) -> anyhow::Result<bool> {
        let mut file = File::open(&self.file)?;
        file.seek(SeekFrom::Start(self.cabinet_offset))?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut remaining = self.cabinet_length;
        while remaining > 0 {
            if cancelled() {
                return Ok(false);
            }
            let count = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..count])?;
            hash.update(&buffer[..count]);
            remaining -= count as u64;
        }
        if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&self.manifest.sha256) {
            bail!("The embedded WebView2 runtime is damaged (SHA-256 mismatch)");
        }
        Ok(true)
    }
}

/// File offset behind the last PE section, or None when the file is not a PE image.
fn overlay_offset(file: &mut File) -> std::io::Result<Option<u64>> {
    let mut header = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.take(4096).read_to_end(&mut header)?;
    Ok(parse_overlay_offset(&header))
}

fn parse_overlay_offset(header: &[u8]) -> Option<u64> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(header.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(header.get(at..at + 4)?.try_into().ok()?));
    if header.get(..2)? != b"MZ" {
        return None;
    }
    let pe = u32_at(60)? as usize;
    if pe > header.len() || header.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = usize::from(u16_at(pe + 6)?);
    let table = pe + 24 + usize::from(u16_at(pe + 20)?);
    let mut end = 0;
    for index in 0..sections {
        let section = table + index * 40;
        let (size, start) = (u32_at(section + 16)?, u32_at(section + 20)?);
        if size > 0 {
            end = end.max(u64::from(start) + u64::from(size));
        }
    }
    (end > 0).then_some(end)
}

/// Cheap check of an unpacked runtime: the marker is written last and lists every file with
/// its size, so no content is read.
fn is_complete(directory: &Path, identity: &str, folder: &Path) -> bool {
    let Ok(bytes) = std::fs::read(directory.join(MARKER)) else {
        return false;
    };
    let Ok(marker) = serde_json::from_slice::<Marker>(&bytes) else {
        return false;
    };
    marker.identity == identity
        && !marker.files.is_empty()
        && folder.join(BROWSER_EXE).is_file()
        && marker.files.iter().all(|(name, size)| {
            cabinet::safe_relative_path(name).is_ok_and(|name| {
                std::fs::metadata(directory.join(name))
                    .is_ok_and(|data| data.is_file() && data.len() == *size)
            })
        })
}

/// Exclusive lock between processes: a file opened without sharing. The system closes it when
/// its owner ends, also after a crash. Returns None when cancelled.
fn lock(path: &Path, cancelled: &dyn Fn() -> bool) -> anyhow::Result<Option<File>> {
    let started = Instant::now();
    loop {
        if cancelled() {
            return Ok(None);
        }
        match File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path)
        {
            Ok(file) => return Ok(Some(file)),
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                if started.elapsed() >= LOCK_TIMEOUT {
                    bail!("Another process has been unpacking the WebView2 runtime for too long");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("Cannot open the lock {}", path.display())));
            }
        }
    }
}

fn check_free_space(directory: &Path, required: u64) -> anyhow::Result<()> {
    let wide: Vec<u16> = directory.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    let known = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } != 0;
    if known && available < required {
        bail!(
            "Not enough disk space for the WebView2 runtime in {}: {} MB needed, {} MB free",
            directory.display(),
            required / (1024 * 1024),
            available / (1024 * 1024)
        );
    }
    Ok(())
}

/// Why the runtime of the system is used instead of the embedded one, if it is.
fn system_runtime() -> Option<String> {
    if let Some(folder) = std::env::var_os(FOLDER_VARIABLE).filter(|value| !value.is_empty()) {
        if has_browser(&folder) {
            return Some(format!("{FOLDER_VARIABLE} is set"));
        }
        log::warn!("{FOLDER_VARIABLE} is ignored: the folder has no {BROWSER_EXE}");
    }
    // The environment variable passed to the UI would override this policy.
    const POLICY: &str = r"Software\Policies\Microsoft\Edge\WebView2\BrowserExecutableFolder";
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        for name in ["EasyBusyUI.exe", "*"] {
            if registry_string(root, POLICY, name, 0)
                .is_some_and(|folder| has_browser(OsStr::new(&folder)))
            {
                return Some("the BrowserExecutableFolder policy is set".into());
            }
        }
    }
    // Keys documented for detecting the Evergreen runtime; per machine in the 32-bit view.
    const CLIENT: &str =
        r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER]
        .into_iter()
        .find_map(|root| {
            let version = registry_string(root, CLIENT, "pv", KEY_WOW64_32KEY)?;
            let location = registry_string(root, CLIENT, "location", KEY_WOW64_32KEY)?;
            let folder = Path::new(&location).join(&version);
            (is_new_enough(&version) && has_browser(folder.as_os_str()))
                .then(|| format!("WebView2 Runtime {version} is installed"))
        })
}

fn has_browser(folder: &OsStr) -> bool {
    Path::new(folder).join(BROWSER_EXE).is_file()
}

fn is_new_enough(version: &str) -> bool {
    version
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= MIN_INSTALLED_MAJOR)
}

fn registry_string(root: HKEY, key: &str, name: &str, view: u32) -> Option<String> {
    let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let mut handle: HKEY = std::ptr::null_mut();
    let mut buffer = vec![0u16; 2048];
    let mut size = (buffer.len() * 2) as u32;
    let mut kind = 0;
    unsafe {
        if RegOpenKeyExW(
            root,
            wide(key).as_ptr(),
            0,
            KEY_QUERY_VALUE | view,
            &mut handle,
        ) != 0
        {
            return None;
        }
        let status = RegQueryValueExW(
            handle,
            wide(name).as_ptr(),
            std::ptr::null(),
            &mut kind,
            buffer.as_mut_ptr().cast(),
            &mut size,
        );
        RegCloseKey(handle);
        if status != 0 || kind != REG_SZ {
            return None;
        }
    }
    buffer.truncate(size as usize / 2);
    let text = String::from_utf16_lossy(&buffer);
    let text = text.trim_end_matches('\0');
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ebc-runtime-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const BROWSER_SIZE: usize = 300_000;

    /// Synthetic runtime: names of the cabinet entries and their contents.
    fn runtime_files() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            (
                r"rt\msedgewebview2.exe",
                (0..BROWSER_SIZE as u64)
                    .map(|i| ((i * i) >> 7) as u8)
                    .collect(),
            ),
            (r"rt\Locales\uk.pak", vec![7; 50_000]),
            (r"rt\empty.dat", Vec::new()),
        ]
    }

    fn cabinet(directory: &Path, files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut ddf = String::from(
            ".OPTION EXPLICIT\r\n.Set Cabinet=ON\r\n.Set Compress=ON\r\n.Set CompressionType=LZX\r\n\
             .Set CompressionMemory=21\r\n.Set MaxDiskSize=0\r\n.Set CabinetNameTemplate=t.cab\r\n\
             .Set DiskDirectoryTemplate=.\r\n.Set RptFileName=nul\r\n.Set InfFileName=nul\r\n",
        );
        for (index, (name, content)) in files.iter().enumerate() {
            std::fs::write(directory.join(format!("in{index}")), content).unwrap();
            ddf.push_str(&format!("\"in{index}\" \"{name}\"\r\n"));
        }
        std::fs::write(directory.join("t.ddf"), ddf).unwrap();
        let output = std::process::Command::new("makecab.exe")
            .args(["/F", "t.ddf"])
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        std::fs::read(directory.join("t.cab")).unwrap()
    }

    /// The smallest image `parse_overlay_offset` accepts: one section ending at 512.
    fn image() -> Vec<u8> {
        let mut image = vec![0u8; 512];
        image[..2].copy_from_slice(b"MZ");
        image[60] = 64;
        image[64..68].copy_from_slice(b"PE\0\0");
        image[70] = 1;
        image[88 + 16..88 + 20].copy_from_slice(&256u32.to_le_bytes());
        image[88 + 20..88 + 24].copy_from_slice(&256u32.to_le_bytes());
        image
    }

    fn write_dll(path: &Path, cabinet: &[u8], files: u64, bytes: u64) -> Payload {
        let manifest = serde_json::json!({
            "version": "109.0.1518.140",
            "arch": std::env::consts::ARCH,
            "sha256": format!("{:x}", Sha256::digest(cabinet)),
            "folder": "rt",
            "files": files,
            "bytes": bytes,
        })
        .to_string();
        let mut dll = image();
        dll.extend_from_slice(MAGIC);
        dll.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
        dll.extend_from_slice(&[0; 4]);
        dll.extend_from_slice(&(cabinet.len() as u64).to_le_bytes());
        dll.extend_from_slice(manifest.as_bytes());
        dll.extend_from_slice(cabinet);
        dll.extend_from_slice(b"signature that follows");
        std::fs::write(path, dll).unwrap();
        Payload::locate(path).unwrap().unwrap()
    }

    fn sample(directory: &Path) -> Payload {
        let files = runtime_files();
        let bytes = files.iter().map(|(_, content)| content.len() as u64).sum();
        write_dll(
            &directory.join("test.dll"),
            &cabinet(directory, &files),
            files.len() as u64,
            bytes,
        )
    }

    fn unpacked(payload: &Payload, root: &Path) -> PathBuf {
        payload.unpack(root, &|| false).unwrap().unwrap()
    }

    fn names(root: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != LOCK_FILE)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn ordinary_files_have_no_payload() {
        let directory = TestDirectory::new("plain");
        let path = directory.0.join("plain.dll");
        let mut signed = image();
        signed.extend_from_slice(&[1; 100]);
        for content in [image(), b"not an image".to_vec(), signed] {
            std::fs::write(&path, content).unwrap();
            assert!(Payload::locate(&path).unwrap().is_none());
        }
        // The test executable itself has a regular PE header.
        let own = std::env::current_exe().unwrap();
        assert!(overlay_offset(&mut File::open(&own).unwrap())
            .unwrap()
            .is_some_and(|end| end <= std::fs::metadata(&own).unwrap().len()));
        assert!(Payload::locate(&own).unwrap().is_none());
    }

    #[test]
    fn runtime_is_unpacked_once_and_repaired_when_damaged() {
        let directory = TestDirectory::new("repair");
        let payload = sample(&directory.0);
        let root = directory.0.join("webview2");
        let folder = unpacked(&payload, &root);
        let version = folder.parent().unwrap();
        for (name, content) in runtime_files() {
            assert_eq!(std::fs::read(version.join(name)).unwrap(), content);
        }
        // A complete runtime is not unpacked again: the changed content (same size) stays.
        let locale = folder.join(r"Locales\uk.pak");
        std::fs::write(&locale, vec![8; 50_000]).unwrap();
        assert_eq!(unpacked(&payload, &root), folder);
        assert_eq!(std::fs::read(&locale).unwrap()[0], 8);
        // A truncated or missing file, or an unusable marker, means unpacking again.
        let marker = version.join(MARKER);
        let damages: [&dyn Fn(); 4] = [
            &|| std::fs::write(&locale, b"short").unwrap(),
            &|| std::fs::remove_file(folder.join(BROWSER_EXE)).unwrap(),
            &|| std::fs::write(&marker, b"{\"identity\":").unwrap(),
            &|| std::fs::remove_file(&marker).unwrap(),
        ];
        for damage in damages {
            std::fs::write(&locale, vec![8; 50_000]).unwrap();
            damage();
            assert_eq!(unpacked(&payload, &root), folder);
            assert_eq!(std::fs::read(&locale).unwrap(), vec![7; 50_000]);
        }
        assert_eq!(names(&root).len(), 1, "{:?}", names(&root));
    }

    #[test]
    fn staging_left_by_a_crash_is_replaced() {
        let directory = TestDirectory::new("crash");
        let payload = sample(&directory.0);
        let root = directory.0.join("webview2");
        let identity = payload.manifest.identity().unwrap();
        for pid in [std::process::id(), 1] {
            let staging = root.join(format!("{identity}.{pid}.tmp"));
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::write(staging.join("partial"), b"x").unwrap();
        }
        unpacked(&payload, &root);
        assert_eq!(names(&root), [identity]);
    }

    #[test]
    fn parallel_starts_unpack_one_runtime() {
        let directory = TestDirectory::new("parallel");
        let payload = Arc::new(sample(&directory.0));
        let root = directory.0.join("webview2");
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (payload, root) = (payload.clone(), root.clone());
                std::thread::spawn(move || unpacked(&payload, &root))
            })
            .collect();
        for thread in threads {
            let folder = thread.join().unwrap();
            assert_eq!(
                std::fs::metadata(folder.join(BROWSER_EXE)).unwrap().len(),
                BROWSER_SIZE as u64
            );
        }
        assert_eq!(names(&root), [payload.manifest.identity().unwrap()]);
    }

    #[test]
    fn truncated_and_corrupted_payloads_are_rejected() {
        let directory = TestDirectory::new("corrupt");
        let payload = sample(&directory.0);
        let root = directory.0.join("webview2");
        let good = std::fs::read(&payload.file).unwrap();
        let end = (payload.cabinet_offset + payload.cabinet_length) as usize;

        std::fs::write(&payload.file, &good[..end - 1]).unwrap();
        let error = Payload::locate(&payload.file).err().unwrap().to_string();
        assert!(error.contains("truncated"), "{error}");

        let mut damaged = good.clone();
        damaged[end - 100] ^= 0xff;
        std::fs::write(&payload.file, damaged).unwrap();
        let error = payload.unpack(&root, &|| false).unwrap_err().to_string();
        assert!(error.contains("SHA-256"), "{error}");

        // A valid hash over broken data: the decompressor has to report it.
        let mut cab = good[payload.cabinet_offset as usize..end].to_vec();
        let middle = cab.len() / 2;
        cab[middle] ^= 0xff;
        let broken = write_dll(&payload.file, &cab, 3, payload.manifest.bytes);
        assert!(broken.unpack(&root, &|| false).is_err());
        assert!(names(&root).is_empty(), "{:?}", names(&root));
    }

    #[test]
    fn archive_must_match_its_manifest() {
        let directory = TestDirectory::new("totals");
        let files = runtime_files();
        let bytes: u64 = files.iter().map(|(_, content)| content.len() as u64).sum();
        let cab = cabinet(&directory.0, &files);
        let root = directory.0.join("webview2");
        for (count, size) in [(2, bytes), (3, bytes - 1), (4, bytes), (3, bytes + 1)] {
            let payload = write_dll(&directory.0.join("test.dll"), &cab, count, size);
            assert!(payload.unpack(&root, &|| false).is_err());
        }
        assert!(names(&root).is_empty());
    }

    #[test]
    fn traversal_names_do_not_leave_the_directory() {
        for name in [
            r"..\evil",
            r"a\..\..\evil",
            "a/../evil",
            r"\evil",
            r"C:\evil",
            "C:evil",
            r"\\server\share",
            r"a\\b",
            ".",
            "",
            "file:stream",
            "nul",
            r"a\COM1.txt",
            "dot.",
            "space ",
            "new\nline",
        ] {
            assert!(cabinet::safe_relative_path(name).is_err(), "{name:?}");
        }
        for name in [
            "msedge.dll",
            r"Trust Protection Lists\Mu\Other",
            "a/b.pak",
            "command.dll",
            "..data",
        ] {
            assert!(cabinet::safe_relative_path(name).is_ok(), "{name:?}");
        }

        // The same through the real decompressor: names are not covered by checksums.
        let directory = TestDirectory::new("traversal");
        let mut cab = cabinet(&directory.0, &[("AAAevil.txt", vec![1; 10])]);
        let at = cab.windows(7).position(|part| part == b"AAAevil").unwrap();
        cab[at..at + 3].copy_from_slice(br"..\");
        let payload = write_dll(&directory.0.join("test.dll"), &cab, 1, 10);
        let root = directory.0.join("webview2");
        let error = payload.unpack(&root, &|| false).unwrap_err().to_string();
        assert!(error.contains("Unsafe file name"), "{error}");
        assert!(names(&root).is_empty());
    }

    #[test]
    fn cancellation_stops_unpacking_and_waiting() {
        let directory = TestDirectory::new("cancel");
        let payload = sample(&directory.0);
        let root = directory.0.join("webview2");
        // Cancelled at every possible check, including those inside the decompressor.
        let completed = (0..1000).any(|allowed| {
            let checks = AtomicUsize::new(0);
            let cancelled = || checks.fetch_add(1, Ordering::Relaxed) >= allowed;
            if payload.unpack(&root, &cancelled).unwrap().is_some() {
                assert!(allowed > 3);
                return true;
            }
            assert!(names(&root).is_empty(), "{:?}", names(&root));
            false
        });
        assert!(completed);

        std::fs::remove_dir_all(root.join(payload.manifest.identity().unwrap())).unwrap();
        let _held = lock(&root.join(LOCK_FILE), &|| false).unwrap().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let setter = stop.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            setter.store(true, Ordering::Release);
        });
        let result = payload.unpack(&root, &|| stop.load(Ordering::Acquire));
        assert!(result.unwrap().is_none());
        thread.join().unwrap();
    }

    #[test]
    fn manifest_names_are_restricted() {
        let manifest = Manifest {
            version: "109.0.1518.140".into(),
            arch: std::env::consts::ARCH.into(),
            sha256: "AB".repeat(32),
            folder: String::new(),
            files: 1,
            bytes: 1,
        };
        let identity = manifest.identity().unwrap();
        assert!(super::super::is_version_directory(&identity), "{identity}");
        for version in ["", "109", r"..\..\a.b", "1.2.3.x", "1.2.3."] {
            let mut bad = manifest.clone();
            bad.version = version.into();
            assert!(bad.identity().is_err(), "{version}");
        }
        let mut bad = manifest.clone();
        bad.arch = "arm64".into();
        assert!(bad.identity().is_err());
        bad = manifest;
        bad.folder = r"..\x".into();
        assert!(bad.browser_folder(Path::new("root")).is_err());
    }

    #[test]
    fn installed_runtime_must_be_recent() {
        assert!(is_new_enough("109.0.1518.140"));
        assert!(is_new_enough("159.0.4402.72"));
        assert!(!is_new_enough("108.0.1462.76"));
        assert!(!is_new_enough("0.0.0.0"));
        assert!(!is_new_enough(""));
    }

    /// Checks a DLL made by scripts/embed-webview2-runtime.ps1.
    #[test]
    fn packaged_dll_unpacks() {
        let Some(dll) = std::env::var_os("EASYBUSYCHAT_TEST_PACKAGED_DLL") else {
            eprintln!("SKIPPED packaged_dll_unpacks: EASYBUSYCHAT_TEST_PACKAGED_DLL is not set");
            return;
        };
        let directory = TestDirectory::new("packaged");
        let payload = Payload::locate(Path::new(&dll)).unwrap().unwrap();
        let started = Instant::now();
        let folder = unpacked(&payload, &directory.0);
        let first = started.elapsed();
        assert!(has_browser(folder.as_os_str()));
        let started = Instant::now();
        unpacked(&payload, &directory.0);
        eprintln!("first {first:?}, next {:?}", started.elapsed());
    }
}
