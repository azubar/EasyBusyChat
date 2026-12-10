//! Files the page downloads (attachments, voice messages, images): the user chooses where to
//! save them in the Windows "Save As" dialog.
//!
//! Without this handler WebView2 saved every download silently to the Downloads folder: the
//! window showed no dialog and no notification, so a download looked like it did nothing.
//!
//! The dialog is shown outside the WebView2 event handler (deferral + run_on_main_thread):
//! a modal loop inside the handler would re-enter WebView2. Windows remembers the last folder
//! chosen in the dialog for this program; Downloads is the default for the first save.

use std::path::{Path, PathBuf};

use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Deferral, ICoreWebView2DownloadStartingEventArgs, ICoreWebView2_4,
};
use webview2_com::{take_pwstr, DownloadStartingEventHandler};
use windows::core::{Interface, HRESULT, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileSaveDialog, IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
    FOS_NOREADONLYRETURN, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
};

/// Name offered when WebView2 suggests none.
const FALLBACK_FILE_NAME: &str = "download";

/// Registers the handler on the window's WebView2 (runs on the UI thread).
pub fn attach(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    use tauri::Manager;
    let app = window.app_handle().clone();
    window.with_webview(move |webview| {
        if let Err(error) = unsafe { register(&webview, app) } {
            // WebView2 then keeps its default behaviour (silent save to Downloads).
            log::error!("Download handler not registered: {error}");
        }
    })
}

unsafe fn register(
    webview: &tauri::webview::PlatformWebview,
    app: tauri::AppHandle,
) -> windows::core::Result<()> {
    let controller = webview.controller();
    let mut parent = HWND::default();
    controller.ParentWindow(&mut parent)?;
    let core: ICoreWebView2_4 = controller.CoreWebView2()?.cast()?;
    let parent = parent.0 as isize;
    let mut token = 0i64;
    core.add_DownloadStarting(
        &DownloadStartingEventHandler::create(Box::new(move |_, args| {
            if let Some(args) = args {
                on_download_starting(&app, parent, args)?;
            }
            Ok(())
        })),
        &mut token,
    )
}

/// The WebView2 objects of one download, used only on the UI thread.
struct PendingDownload {
    args: ICoreWebView2DownloadStartingEventArgs,
    deferral: ICoreWebView2Deferral,
    parent: isize,
    suggested: PathBuf,
}

/// Moves a PendingDownload through run_on_main_thread: the closure runs on the same UI
/// thread that received the event, so the COM objects never leave their thread.
struct UiThreadOnly(PendingDownload);
unsafe impl Send for UiThreadOnly {}

unsafe fn on_download_starting(
    app: &tauri::AppHandle,
    parent: isize,
    args: ICoreWebView2DownloadStartingEventArgs,
) -> windows::core::Result<()> {
    let mut path = PWSTR::null();
    args.ResultFilePath(&mut path)?;
    let suggested = PathBuf::from(take_pwstr(path));
    let deferral = args.GetDeferral()?;
    // No WebView2 download flyout: the saved file is where the user chose.
    args.SetHandled(true)?;
    let pending = UiThreadOnly(PendingDownload {
        args: args.clone(),
        deferral: deferral.clone(),
        parent,
        suggested,
    });
    if let Err(error) = app.run_on_main_thread(move || {
        let pending = pending;
        unsafe { finish(pending.0) };
    }) {
        // The closure was dropped: release the download to its default path.
        log::warn!("Save dialog not scheduled ({error}); saving to the default folder");
        deferral.Complete()?;
    }
    Ok(())
}

unsafe fn finish(pending: PendingDownload) {
    let extension = file_type_extension(&pending.suggested);
    match choose_path(HWND(pending.parent as _), &pending.suggested) {
        Ok(Some(path)) => match pending
            .args
            .SetResultFilePath(&HSTRING::from(path.as_os_str()))
        {
            Ok(()) => log::info!("Download saved by user choice: extension={extension:?}"),
            Err(error) => log::warn!("Chosen download path rejected: {error}"),
        },
        Ok(None) => {
            log::info!("Download cancelled in the save dialog: extension={extension:?}");
            if let Err(error) = pending.args.SetCancel(true) {
                log::warn!("Download not cancelled: {error}");
            }
        }
        // The file still downloads to the folder WebView2 suggested.
        Err(error) => log::warn!("Save dialog failed ({error}); saving to the default folder"),
    }
    if let Err(error) = pending.deferral.Complete() {
        log::warn!("Download deferral not completed: {error}");
    }
}

/// `Ok(None)` when the user closes the dialog.
unsafe fn choose_path(parent: HWND, suggested: &Path) -> windows::core::Result<Option<PathBuf>> {
    let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
    dialog.SetFileName(&HSTRING::from(suggested_file_name(suggested)))?;

    // Kept alive until Show returns: the filter specs point into them.
    let filter = file_type_extension(suggested).map(|extension| {
        (
            HSTRING::from(format!("*.{extension}")),
            HSTRING::from(extension),
        )
    });
    let all_name = HSTRING::from("*.*");
    if let Some((pattern, extension)) = &filter {
        dialog.SetFileTypes(&[
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(pattern.as_ptr()),
                pszSpec: PCWSTR(pattern.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(all_name.as_ptr()),
                pszSpec: PCWSTR(all_name.as_ptr()),
            },
        ])?;
        dialog.SetFileTypeIndex(1)?;
        dialog.SetDefaultExtension(extension)?;
    }
    if let Some(folder) = suggested
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
            &HSTRING::from(folder.as_os_str()),
            None,
        ) {
            // Default only: the folder chosen last time wins.
            dialog.SetDefaultFolder(&item)?;
        }
    }
    let options = dialog.GetOptions()?;
    dialog.SetOptions(
        options
            | FOS_OVERWRITEPROMPT
            | FOS_FORCEFILESYSTEM
            | FOS_PATHMUSTEXIST
            | FOS_NOREADONLYRETURN,
    )?;

    if let Err(error) = dialog.Show(Some(parent)) {
        if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            return Ok(None);
        }
        return Err(error);
    }
    let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
    let chosen = path.to_string();
    CoTaskMemFree(Some(path.0 as _));
    Ok(Some(PathBuf::from(chosen?)))
}

fn suggested_file_name(suggested: &Path) -> String {
    suggested
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| FALLBACK_FILE_NAME.to_string())
}

/// The extension offered as the dialog's file type: short and alphanumeric only.
fn file_type_extension(suggested: &Path) -> Option<String> {
    let extension = suggested.extension()?.to_str()?;
    (!extension.is_empty()
        && extension.len() <= 16
        && extension.chars().all(|c| c.is_ascii_alphanumeric()))
    .then(|| extension.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_type_extension_accepts_simple_extensions() {
        let path = Path::new(r"X:\Downloads\c780bcbf.WAV");
        assert_eq!(file_type_extension(path).as_deref(), Some("wav"));
        assert_eq!(
            file_type_extension(Path::new("Замовлення_клієнта.pdf")).as_deref(),
            Some("pdf")
        );
    }

    #[test]
    fn file_type_extension_rejects_odd_extensions() {
        assert_eq!(file_type_extension(Path::new("noext")), None);
        assert_eq!(file_type_extension(Path::new("a.tar gz")), None);
        assert_eq!(
            file_type_extension(Path::new("a.verylongextension123")),
            None
        );
        assert_eq!(file_type_extension(Path::new("a.")), None);
    }

    #[test]
    fn suggested_file_name_falls_back() {
        assert_eq!(
            suggested_file_name(Path::new(r"C:\Downloads\voice.wav")),
            "voice.wav"
        );
        assert_eq!(suggested_file_name(Path::new("")), FALLBACK_FILE_NAME);
    }
}
