mod cabinet;
mod runtime;

use std::path::{Path, PathBuf};
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::*;

pub use runtime::{RuntimeState, FOLDER_VARIABLE};

const IDR_EASYBUSYUI_EXE: u16 = 101;
const RT_RCDATA: *const u16 = 10 as *const u16;
/// Written into an extracted version's directory at every start; its age tells an unused one.
const USED_FILE: &str = ".used";
const UNUSED_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Prepares the WebView2 runtime embedded in this DLL, if there is one and the system has no
/// usable runtime. The first call can take a minute; `cancelled` is polled meanwhile.
pub fn prepare_webview_runtime(cancelled: &dyn Fn() -> bool) -> anyhow::Result<RuntimeState> {
    let root = ExeExtractor::get_extraction_directory().join("webview2");
    let state = runtime::prepare(&ExeExtractor::get_dll_path()?, &root, cancelled)?;
    // The runtime in use has just been marked, so its age protects it.
    remove_unused_directories(&root, "", UNUSED_MAX_AGE, is_version_directory);
    Ok(state)
}

/// Directories this component creates: `<version>-<arch>-<hash>`, optionally with a suffix.
fn is_version_directory(name: &str) -> bool {
    let mut parts = name.splitn(3, '-');
    parts
        .next()
        .is_some_and(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        && matches!(parts.next(), Some("x86" | "x86_64"))
        && parts.next().is_some_and(|rest| {
            rest.len() >= 16 && rest.as_bytes()[..16].iter().all(u8::is_ascii_hexdigit)
        })
}

fn mark_used(directory: &Path) {
    if let Err(error) = std::fs::write(directory.join(USED_FILE), b"1") {
        log::warn!("Cannot mark {} as used: {error}", directory.display());
    }
}

/// Removes subdirectories accepted by `is_own` that were not used for `max_age`. A directory
/// with a running executable cannot be renamed, so it stays. Best effort.
fn remove_unused_directories(root: &Path, keep: &str, max_age: Duration, is_own: fn(&str) -> bool) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == keep || !is_own(name) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let unused = std::fs::metadata(path.join(USED_FILE))
            .or_else(|_| std::fs::metadata(&path))
            .and_then(|data| data.modified())
            .is_ok_and(|time| time.elapsed().unwrap_or_default() >= max_age);
        if !unused {
            continue;
        }
        let doomed = if name.ends_with(".tmp") {
            path
        } else {
            let doomed = root.join(format!("{name}.{}.tmp", std::process::id()));
            if std::fs::rename(&path, &doomed).is_err() {
                continue;
            }
            doomed
        };
        match std::fs::remove_dir_all(&doomed) {
            Ok(()) => log::info!("Removed unused {name}"),
            Err(error) => log::warn!("Cannot remove unused {name}: {error}"),
        }
    }
}

fn write_new_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

/// Compares a file with `data` without reading the whole file into memory.
fn file_matches(path: &Path, data: &[u8]) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.len() == data.len() as u64)
    {
        return false;
    }
    let mut buffer = vec![0u8; 64 * 1024];
    data.chunks(buffer.len()).all(|expected| {
        let actual = &mut buffer[..expected.len()];
        file.read_exact(actual).is_ok() && actual == expected
    })
}

pub struct ExeExtractor;

impl ExeExtractor {
    /// Get HMODULE of this DLL
    fn get_dll_hmodule() -> anyhow::Result<HMODULE> {
        let mut hmodule: HMODULE = std::ptr::null_mut();
        unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                Self::get_dll_hmodule as *const u16,
                &mut hmodule,
            );
        }
        if hmodule.is_null() {
            return Err(anyhow::anyhow!("GetModuleHandleExW failed"));
        }
        Ok(hmodule)
    }

    fn get_dll_path() -> anyhow::Result<PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        let hmodule = Self::get_dll_hmodule()?;
        let mut path_buf = vec![0u16; 32768];

        let len =
            unsafe { GetModuleFileNameW(hmodule, path_buf.as_mut_ptr(), path_buf.len() as u32) };

        if len == 0 || len == path_buf.len() as u32 {
            return Err(anyhow::anyhow!(
                "GetModuleFileNameW failed or path was truncated"
            ));
        }

        Ok(std::ffi::OsString::from_wide(&path_buf[..len as usize]).into())
    }

    /// Find DLL directory path
    pub fn get_dll_directory() -> anyhow::Result<PathBuf> {
        let path = Self::get_dll_path()?;
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Invalid DLL path"))?;
        Ok(parent.to_path_buf())
    }

    /// Get target directory for UI extraction (prefers per-user local app data directory for security and writeability)
    pub fn get_extraction_directory() -> PathBuf {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let path = PathBuf::from(local_app_data).join("EasyBusyChat");
            let _ = std::fs::create_dir_all(&path);
            if path.exists() {
                return path;
            }
        }
        Self::get_dll_directory().unwrap_or_else(|_| std::env::temp_dir())
    }

    pub fn extract_if_needed() -> anyhow::Result<String> {
        use sha2::{Digest, Sha256};
        static IDENTITY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let data = Self::resource_bytes()?;
        let identity = IDENTITY.get_or_init(|| {
            format!(
                "{}-{}-{:x}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::ARCH,
                Sha256::digest(data)
            )
        });
        let bin = Self::get_extraction_directory().join("bin");
        let directory = bin.join(identity);
        let path = directory.join("EasyBusyUI.exe");
        Self::publish_resource(&path, data)?;
        mark_used(&directory);
        remove_unused_directories(&bin, identity, UNUSED_MAX_AGE, is_version_directory);
        Ok(path.to_string_lossy().into_owned())
    }

    fn publish_resource(path: &Path, data: &[u8]) -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);
        if file_matches(path, data) {
            return Ok(());
        }
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| anyhow::anyhow!("Artifact has no parent directory"))?,
        )?;
        let temp = path.with_extension(format!(
            "exe.{}.{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> anyhow::Result<()> {
            write_new_file(&temp, data)?;
            if let Err(error) = std::fs::rename(&temp, path) {
                if !file_matches(path, data) {
                    return Err(error.into());
                }
            }
            Ok(())
        })();
        if temp.exists() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    fn resource_bytes() -> anyhow::Result<&'static [u8]> {
        let hmodule = Self::get_dll_hmodule()?;
        unsafe {
            let hrsrc = FindResourceW(hmodule, IDR_EASYBUSYUI_EXE as *const u16, RT_RCDATA);
            if hrsrc.is_null() {
                return Err(anyhow::anyhow!("FindResourceW failed"));
            }
            let size = SizeofResource(hmodule, hrsrc);
            if size == 0 {
                return Err(anyhow::anyhow!("SizeofResource returned 0"));
            }
            let hglobal = LoadResource(hmodule, hrsrc);
            if hglobal.is_null() {
                return Err(anyhow::anyhow!("LoadResource failed"));
            }
            let data_ptr = LockResource(hglobal) as *const u8;
            if data_ptr.is_null() {
                return Err(anyhow::anyhow!("LockResource failed"));
            }
            Ok(std::slice::from_raw_parts(data_ptr, size as usize))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_artifacts_coexist_and_corruption_is_not_trusted() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/artifact-test");
        let first = root.join("version-one/EasyBusyUI.exe");
        let second = root.join("version-two/EasyBusyUI.exe");
        ExeExtractor::publish_resource(&first, b"first").unwrap();
        ExeExtractor::publish_resource(&second, b"second").unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        std::fs::write(&first, b"wrong").unwrap();
        ExeExtractor::publish_resource(&first, b"first").unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
    }

    #[test]
    fn file_comparison_covers_size_and_every_block() {
        let path = std::env::temp_dir().join(format!("ebc-compare-{}", std::process::id()));
        let data = vec![5u8; 150_000];
        std::fs::write(&path, &data).unwrap();
        assert!(file_matches(&path, &data));
        assert!(!file_matches(&path, &data[1..]));
        let mut other = data.clone();
        *other.last_mut().unwrap() = 6;
        assert!(!file_matches(&path, &other));
        std::fs::remove_file(&path).unwrap();
        assert!(!file_matches(&path, &data));
    }

    #[test]
    fn only_own_unused_versions_are_removed() {
        let root = std::env::temp_dir().join(format!("ebc-unused-{}", std::process::id()));
        let hash = "0123456789abcdef";
        let current = format!("0.8.6-x86_64-{hash}");
        let used = format!("0.8.5-x86_64-{hash}");
        let running = format!("0.8.4-x86-{hash}");
        let old = format!("0.8.3-x86-{hash}");
        let names = [
            current.as_str(),
            &used,
            &running,
            &old,
            "foreign",
            "1-arm64-x",
        ];
        let past = std::time::SystemTime::now() - 2 * UNUSED_MAX_AGE;
        for name in names {
            let directory = root.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            mark_used(&directory);
            if name != used {
                std::fs::File::options()
                    .write(true)
                    .open(directory.join(USED_FILE))
                    .unwrap()
                    .set_modified(past)
                    .unwrap();
            }
        }
        // An open file blocks the rename like a running executable does.
        let open = std::fs::File::open(root.join(&running).join(USED_FILE)).unwrap();
        remove_unused_directories(&root, &current, UNUSED_MAX_AGE, is_version_directory);
        drop(open);
        for name in names {
            assert_eq!(root.join(name).exists(), name != old, "{name}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
