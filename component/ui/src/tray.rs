//! Notification area icon with the number of unread chats, and the same number as an overlay on
//! the taskbar button. While the icon exists, closing the window only hides it.

use crate::easybusy_api::{ApiFailure, EasyBusyApiClient, OperationControl};
use crate::{AppState, ChatConfig};
use serde_json::Value;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::Duration;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Wry};

const TRAY_ID: &str = "easybusy-tray";
const MENU_OPEN: &str = "tray-open";
const MENU_QUIT: &str = "tray-quit";
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Page events arrive in bursts, and the service counts a chat as read slightly after it opens.
const SETTLE: Duration = Duration::from_millis(1500);
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

const ICON_SIZE: u32 = 32;
const OVERLAY_SIZE: u32 = 16;

pub struct Tray {
    icon: TrayIcon<Wry>,
    open: MenuItem<Wry>,
    quit: MenuItem<Wry>,
    wake: SyncSender<()>,
    /// Unread chats shown now; kept when a later fetch fails.
    unread: std::sync::atomic::AtomicU64,
}

struct Texts {
    open: &'static str,
    quit: &'static str,
    unread: &'static str,
}

fn texts(lang: &str) -> Texts {
    let lang = lang.to_ascii_lowercase();
    if lang.starts_with("ru") {
        Texts {
            open: "Открыть EasyBusy Chat",
            quit: "Выйти",
            unread: "непрочитанных чатов",
        }
    } else if lang.starts_with("en") {
        Texts {
            open: "Open EasyBusy Chat",
            quit: "Exit",
            unread: "unread chats",
        }
    } else {
        Texts {
            open: "Відкрити EasyBusy Chat",
            quit: "Вийти",
            unread: "непрочитаних чатів",
        }
    }
}

fn tooltip(lang: &str, unread: u64) -> String {
    if unread == 0 {
        "EasyBusy Chat".to_string()
    } else {
        format!("EasyBusy Chat — {}: {unread}", texts(lang).unread)
    }
}

/// Shows the chat window, restoring it from the tray or the taskbar.
pub(crate) fn show_window(app: &AppHandle) -> tauri::Result<()> {
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };
    if window.is_minimized().unwrap_or(false) {
        window.unminimize()?;
    }
    window.show()?;
    window.set_focus()?;
    // A hidden window loses its taskbar button together with the overlay.
    apply_overlay(app);
    Ok(())
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let defaults = texts("");
    let open = MenuItem::with_id(app, MENU_OPEN, defaults.open, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, MENU_QUIT, defaults.quit, true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip(tooltip("", 0))
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN => open_from_tray(app),
            MENU_QUIT => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                open_from_tray(tray.app_handle());
            }
        });
    if let Some(icon) = icon_with_badge(app, 0) {
        builder = builder.icon(icon);
    }
    let icon = builder.build(app)?;
    let (wake, signals) = std::sync::mpsc::sync_channel(1);
    app.manage(Tray {
        icon,
        open,
        quit,
        wake,
        unread: Default::default(),
    });
    let app = app.clone();
    std::thread::spawn(move || poll(app, signals));
    Ok(())
}

fn open_from_tray(app: &AppHandle) {
    if let Err(error) = show_window(app) {
        log::warn!("Cannot show the chat window from the tray: {error}");
    }
}

/// Asks for a fresh count soon. Without a tray this does nothing.
pub(crate) fn refresh_soon(app: &AppHandle) {
    if let Some(tray) = app.try_state::<Tray>() {
        // A full channel already holds a wake-up.
        let _ = tray.wake.try_send(());
    }
}

/// Page events after which the number of unread chats may differ.
pub(crate) fn changes_unread(event: &str) -> bool {
    matches!(
        event,
        "reactReady" | "notification" | "chatOpened" | "chat_closed" | "unread_changed"
    )
}

fn config_language(config: Option<&ChatConfig>) -> String {
    config
        .and_then(|config| config.web_plugin_settings.as_ref())
        .and_then(|settings| settings.get("lang"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn fetch(config: ChatConfig) -> Result<u64, ApiFailure> {
    let control = Arc::new(OperationControl::new(FETCH_TIMEOUT));
    let counts = EasyBusyApiClient::new_with_control(config, control)?.unread_counts()?;
    Ok(total_unread(&counts))
}

fn total_unread(counts: &Value) -> u64 {
    counts
        .get("totalUnreadChatCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Polls while a configuration is set; page events only bring the next fetch closer.
fn poll(app: AppHandle, signals: Receiver<()>) {
    // A token the service rejected is not retried until 1C (or a refresh) replaces it.
    let mut rejected: Option<String> = None;
    loop {
        match signals.recv_timeout(POLL_INTERVAL) {
            Ok(()) => {
                std::thread::sleep(SETTLE);
                while signals.try_recv().is_ok() {}
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let config = app.state::<AppState>().config.lock().unwrap().clone();
        let Some(config) = config else {
            continue;
        };
        let lang = config_language(Some(&config));
        let token = config.access_token.clone();
        if rejected.as_ref() == Some(&token) {
            continue;
        }
        match fetch(config) {
            Ok(unread) => show_unread(&app, &lang, unread),
            Err(error) if error.code == "api_unauthorized" => {
                // Silent: 1C gets auth_error from its own commands and from the page.
                if !crate::commands::auto_refresh_after_unauthorized(&app, &token) {
                    rejected = Some(token);
                } else {
                    refresh_soon(&app);
                }
            }
            Err(error) => log::debug!("Unread count is not available: {}", error.code),
        }
    }
}

fn show_unread(app: &AppHandle, lang: &str, unread: u64) {
    let Some(tray) = app.try_state::<Tray>() else {
        return;
    };
    let previous = tray
        .unread
        .swap(unread, std::sync::atomic::Ordering::AcqRel);
    let words = texts(lang);
    let _ = tray.open.set_text(words.open);
    let _ = tray.quit.set_text(words.quit);
    let _ = tray.icon.set_tooltip(Some(tooltip(lang, unread)));
    if previous != unread {
        log::info!("Unread chats: {unread}");
        if let Some(icon) = icon_with_badge(app, unread) {
            if let Err(error) = tray.icon.set_icon(Some(icon)) {
                log::warn!("Cannot update the tray icon: {error}");
            }
        }
    }
    apply_overlay(app);
}

/// Puts the current number on the taskbar button (or removes it).
pub(crate) fn apply_overlay(app: &AppHandle) {
    let (Some(tray), Some(window)) = (app.try_state::<Tray>(), app.get_webview_window("main"))
    else {
        return;
    };
    let unread = tray.unread.load(std::sync::atomic::Ordering::Acquire);
    let overlay = (unread > 0).then(|| {
        let mut pixels = vec![0; (OVERLAY_SIZE * OVERLAY_SIZE * 4) as usize];
        draw_badge(&mut pixels, OVERLAY_SIZE, unread, Badge::OVERLAY);
        Image::new_owned(pixels, OVERLAY_SIZE, OVERLAY_SIZE)
    });
    if let Err(error) = window.set_overlay_icon(overlay) {
        log::debug!("Cannot set the taskbar overlay: {error}");
    }
}

fn icon_with_badge(app: &AppHandle, unread: u64) -> Option<Image<'static>> {
    let source = app.default_window_icon()?;
    let mut pixels = resize(source.rgba(), source.width(), source.height(), ICON_SIZE);
    if unread > 0 {
        draw_badge(&mut pixels, ICON_SIZE, unread, Badge::TRAY);
    }
    Some(Image::new_owned(pixels, ICON_SIZE, ICON_SIZE))
}

/// Square RGBA resize by averaging (alpha weighted), so a large source stays smooth.
fn resize(source: &[u8], width: u32, height: u32, size: u32) -> Vec<u8> {
    let mut result = vec![0; (size * size * 4) as usize];
    if width == 0 || height == 0 || source.len() < (width * height * 4) as usize {
        return result;
    }
    for y in 0..size {
        for x in 0..size {
            let (left, top) = (x * width / size, y * height / size);
            let right = ((x + 1) * width / size).max(left + 1);
            let bottom = ((y + 1) * height / size).max(top + 1);
            let mut color = [0u64; 3];
            let mut alpha = 0u64;
            for sy in top..bottom {
                for sx in left..right {
                    let i = ((sy * width + sx) * 4) as usize;
                    let a = u64::from(source[i + 3]);
                    for (channel, sum) in color.iter_mut().enumerate() {
                        *sum += u64::from(source[i + channel]) * a;
                    }
                    alpha += a;
                }
            }
            let i = ((y * size + x) * 4) as usize;
            if alpha > 0 {
                for (channel, sum) in color.iter().enumerate() {
                    result[i + channel] = (sum / alpha) as u8;
                }
                result[i + 3] = (alpha / u64::from((right - left) * (bottom - top))) as u8;
            }
        }
    }
    result
}

/// Badge geometry: a red pill in the top right corner of the icon.
#[derive(Clone, Copy)]
struct Badge {
    height: u32,
    /// Size of one font pixel.
    scale: u32,
}

impl Badge {
    const TRAY: Self = Self {
        height: 20,
        scale: 2,
    };
    const OVERLAY: Self = Self {
        height: 16,
        scale: 1,
    };
}

/// 5x7 glyphs, one row per byte, the high bit of the five on the left.
const DIGITS: [[u8; 7]; 10] = [
    [14, 17, 19, 21, 25, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [30, 1, 1, 14, 1, 1, 30],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 30, 1, 1, 17, 14],
    [6, 8, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 2, 12],
];
const PLUS: [u8; 7] = [0, 4, 4, 31, 4, 4, 0];

/// Only one digit is readable at this size.
fn badge_glyphs(unread: u64) -> Vec<[u8; 7]> {
    if unread > 9 {
        vec![DIGITS[9], PLUS]
    } else {
        vec![DIGITS[unread as usize]]
    }
}

fn draw_badge(pixels: &mut [u8], size: u32, unread: u64, badge: Badge) {
    const RED: [u8; 4] = [229, 57, 53, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    let glyphs = badge_glyphs(unread);
    let count = glyphs.len() as u32;
    let text_width = (count * 5 + count - 1) * badge.scale;
    let width = (text_width + 4 * badge.scale).max(badge.height).min(size);
    let left = size - width;
    let radius = badge.height as f32 / 2.0;
    // 4x4 supersampling for a smooth edge.
    for y in 0..badge.height.min(size) {
        for x in left..size {
            let mut inside = 0u32;
            for sample in 0..16 {
                let px = x as f32 + (sample % 4) as f32 / 4.0 + 0.125;
                let py = y as f32 + (sample / 4) as f32 / 4.0 + 0.125;
                let centre = px.clamp(left as f32 + radius, size as f32 - radius);
                if (px - centre).powi(2) + (py - radius).powi(2) <= radius * radius {
                    inside += 1;
                }
            }
            if inside == 0 {
                continue;
            }
            let i = ((y * size + x) * 4) as usize;
            let under = u32::from(pixels[i + 3]) * (16 - inside) / 16;
            let over = 255 * inside / 16;
            let alpha = over + under;
            for channel in 0..3 {
                pixels[i + channel] = ((u32::from(RED[channel]) * over
                    + u32::from(pixels[i + channel]) * under)
                    / alpha) as u8;
            }
            pixels[i + 3] = alpha.min(255) as u8;
        }
    }
    let origin_x = left + (width - text_width) / 2;
    let origin_y = (badge.height - 7 * badge.scale) / 2;
    for (index, glyph) in glyphs.iter().enumerate() {
        let glyph_x = origin_x + index as u32 * 6 * badge.scale;
        for (row, bits) in glyph.iter().enumerate() {
            for column in 0..5 {
                if bits & (16 >> column) == 0 {
                    continue;
                }
                for dy in 0..badge.scale {
                    for dx in 0..badge.scale {
                        let x = glyph_x + column * badge.scale + dx;
                        let y = origin_y + row as u32 * badge.scale + dy;
                        let i = ((y * size + x) * 4) as usize;
                        pixels[i..i + 4].copy_from_slice(&WHITE);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(pixels: &[u8], size: u32, x: u32, y: u32) -> &[u8] {
        let i = ((y * size + x) * 4) as usize;
        &pixels[i..i + 4]
    }

    #[test]
    fn badge_stays_in_the_top_right_corner_and_caps_at_nine_plus() {
        for (size, badge) in [(ICON_SIZE, Badge::TRAY), (OVERLAY_SIZE, Badge::OVERLAY)] {
            for unread in [1, 8, 9, 10, 1000] {
                let mut pixels = vec![0; (size * size * 4) as usize];
                draw_badge(&mut pixels, size, unread, badge);
                assert_eq!(
                    pixel(&pixels, size, size - badge.height / 2, 0)[0],
                    229,
                    "{unread}"
                );
                assert_eq!(pixel(&pixels, size, 0, size - 1)[3], 0, "{unread}");
                assert!(pixels.chunks(4).any(|p| p == [255, 255, 255, 255]));
            }
        }
        assert_eq!(badge_glyphs(10), badge_glyphs(1000));
        assert_ne!(badge_glyphs(9), badge_glyphs(10));
    }

    #[test]
    fn resize_averages_opaque_pixels_and_ignores_transparent_colour() {
        // 2x2 -> 1x1: two opaque white, two transparent black.
        let source = [
            255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255,
        ];
        assert_eq!(resize(&source, 2, 2, 1), vec![255, 255, 255, 127]);
        assert_eq!(resize(&[], 0, 0, 2), vec![0; 16]);
    }

    #[test]
    fn counts_and_tooltip() {
        assert_eq!(
            total_unread(&serde_json::json!({"totalUnreadChatCount": 3})),
            3
        );
        assert_eq!(total_unread(&serde_json::json!({})), 0);
        assert_eq!(tooltip("uk-UA", 0), "EasyBusy Chat");
        assert_eq!(tooltip("en-US", 2), "EasyBusy Chat — unread chats: 2");
        assert_eq!(
            tooltip("ru-RU", 1),
            "EasyBusy Chat — непрочитанных чатов: 1"
        );
    }
}
