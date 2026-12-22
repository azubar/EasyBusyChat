//! Permission policy of the window: the plugin's voice calls need the microphone, nothing needs
//! the camera, the location or the sensors.
//!
//! The microphone is never granted here. The page runs a remotely loaded script, so WebView2's
//! own prompt asks the user; this handler only refuses what must never reach that prompt.
//!
//! WebView2 remembers the answer in the profile. "Allow" stays; "Block" lasts until the next
//! start of the window, because the window has no site settings where it could be undone.

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, GetNonDefaultPermissionSettingsCompletedHandler, PermissionRequestedEventHandler,
    SetPermissionStateCompletedHandler,
};
use windows::core::{Interface, HSTRING, PWSTR};

/// Sent with the page: other origins get no microphone even when they are framed by it, and no
/// document in the window gets the camera or the location.
pub const PERMISSIONS_POLICY: &str = "microphone=(self), camera=(), geolocation=()";

/// Registers the handler on the window's WebView2 (runs on the UI thread).
pub fn attach(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    window.with_webview(|webview| {
        if let Err(error) = unsafe { register(&webview) } {
            // The Permissions-Policy header still applies.
            log::error!("Permission handler not registered: {error}");
        }
        if let Err(error) = unsafe { forget_blocked_microphone(&webview) } {
            // An older runtime (109 on Windows 7) has no such API: a blocked microphone stays.
            log::info!("Stored microphone permission not checked: {error}");
        }
    })
}

unsafe fn register(webview: &tauri::webview::PlatformWebview) -> windows::core::Result<()> {
    let core = webview.controller().CoreWebView2()?;
    let mut token = 0i64;
    core.add_PermissionRequested(
        &PermissionRequestedEventHandler::create(Box::new(|_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
            args.PermissionKind(&mut kind)?;
            let mut uri = PWSTR::null();
            args.Uri(&mut uri)?;
            if is_refused(kind, &take_pwstr(uri)) {
                log::warn!("Page permission refused: kind={}", kind.0);
                args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
            } else {
                log::info!("Page permission left to the user: kind={}", kind.0);
            }
            Ok(())
        })),
        &mut token,
    )
}

/// A remembered "Block" of the app origin goes back to "ask".
unsafe fn forget_blocked_microphone(
    webview: &tauri::webview::PlatformWebview,
) -> windows::core::Result<()> {
    let core: ICoreWebView2_13 = webview.controller().CoreWebView2()?.cast()?;
    let profile: ICoreWebView2Profile4 = core.Profile()?.cast()?;
    let target = profile.clone();
    profile.GetNonDefaultPermissionSettings(
        &GetNonDefaultPermissionSettingsCompletedHandler::create(Box::new(
            move |result, settings| {
                result?;
                let Some(settings) = settings else {
                    return Ok(());
                };
                let mut count = 0;
                settings.Count(&mut count)?;
                for index in 0..count {
                    let setting = settings.GetValueAtIndex(index)?;
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    setting.PermissionKind(&mut kind)?;
                    let mut state = COREWEBVIEW2_PERMISSION_STATE::default();
                    setting.PermissionState(&mut state)?;
                    let mut origin = PWSTR::null();
                    setting.PermissionOrigin(&mut origin)?;
                    let origin = take_pwstr(origin);
                    if kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE
                        && state == COREWEBVIEW2_PERMISSION_STATE_DENY
                        && is_app_origin(&origin)
                    {
                        log::info!("Microphone was blocked earlier; the next call asks again");
                        target.SetPermissionState(
                            kind,
                            &HSTRING::from(origin),
                            COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
                            &SetPermissionStateCompletedHandler::create(Box::new(|result| result)),
                        )?;
                    }
                }
                Ok(())
            },
        )),
    )
}

/// The microphone is for the component's own page only. Everything not listed (notifications,
/// clipboard, ...) keeps WebView2's default behaviour.
fn is_refused(kind: COREWEBVIEW2_PERMISSION_KIND, uri: &str) -> bool {
    match kind {
        COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => !is_app_origin(uri),
        COREWEBVIEW2_PERMISSION_KIND_CAMERA
        | COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION
        | COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS
        | COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES => true,
        _ => false,
    }
}

fn is_app_origin(uri: &str) -> bool {
    tauri::webview::Url::parse(uri).is_ok_and(|url| {
        url.scheme() == "https" && url.host_str() == Some("tauri.localhost") && url.port().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "https://tauri.localhost/";

    #[test]
    fn microphone_reaches_the_prompt_only_for_the_app_origin() {
        assert!(!is_refused(COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, APP));
        for other in [
            "https://chats.easy-busy.cloud/",
            "https://www.youtube.com/",
            "https://tauri.localhost.evil.test/",
            "https://tauri.localhost:8443/",
            "http://tauri.localhost/",
            "about:blank",
            "null",
            "",
        ] {
            assert!(
                is_refused(COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, other),
                "{other}"
            );
        }
    }

    #[test]
    fn camera_and_location_are_always_refused_and_other_kinds_keep_the_default() {
        for kind in [
            COREWEBVIEW2_PERMISSION_KIND_CAMERA,
            COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION,
            COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS,
            COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES,
        ] {
            assert!(is_refused(kind, APP));
        }
        for kind in [
            COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS,
            COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ,
        ] {
            assert!(!is_refused(kind, APP));
        }
    }
}
