use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use image::{imageops::FilterType, ImageFormat, RgbImage};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::io::Cursor;
use std::path::Path;
use tauri::WebviewWindow;

use crate::models::StagedScreenshot;

#[cfg(windows)]
fn get_hwnd(window: &WebviewWindow) -> Option<windows::Win32::Foundation::HWND> {
    let handle = window.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => {
            Some(windows::Win32::Foundation::HWND(h.hwnd.get() as *mut std::ffi::c_void))
        }
        _ => None,
    }
}

/// Apply or clear OS hardware screen-capture exclusion for a window.
/// Returns `true` when the display affinity actually changed.
/// Windows 10 2004+ / Windows 11 uses `WDA_EXCLUDEFROMCAPTURE` (completely invisible on capture),
/// falling back to `WDA_MONITOR` on older Windows versions; `enabled == false` sets `WDA_NONE`.
/// macOS uses `NSWindow.setSharingType(.none)` via Tauri's `set_content_protected`.
pub fn set_window_content_protection(window: &WebviewWindow, enabled: bool) -> bool {
    #[cfg(windows)]
    if let Some(hwnd) = get_hwnd(window) {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
            WDA_MONITOR, WDA_NONE,
        };
        unsafe {
            let mut cur: u32 = 0;
            let has_cur = GetWindowDisplayAffinity(hwnd, &mut cur).is_ok();
            if enabled {
                if has_cur && (cur == WDA_EXCLUDEFROMCAPTURE.0 || cur == WDA_MONITOR.0) {
                    return false;
                }
                if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() {
                    let _ = SetWindowDisplayAffinity(hwnd, WDA_MONITOR);
                }
                return true;
            } else {
                if has_cur && cur == WDA_NONE.0 {
                    return false;
                }
                let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
                return true;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window.set_content_protected(enabled);
        return false;
    }
    #[cfg(windows)]
    false
}

/// Force Win32 DWM and WebView2 Chromium to immediately re-present the live HTML
/// frame after changing `SetWindowDisplayAffinity` or `GWL_EXSTYLE` on Windows 10/11.
/// Prevents the blank white frame caused by a detached WebView2 composition surface.
pub fn force_webview_repaint(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        if let Some(hwnd) = get_hwnd(window) {
            use windows::Win32::Graphics::Gdi::{
                RedrawWindow, RDW_ALLCHILDREN, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW,
            };
            unsafe {
                let _ = RedrawWindow(
                    hwnd,
                    None,
                    None,
                    RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_FRAME,
                );
            }
        }
        let _ = window.with_webview(|wv| unsafe {
            let ctrl = wv.controller();
            let _ = ctrl.NotifyParentWindowPositionChanged();
            let _ = ctrl.SetIsVisible(false);
            let _ = ctrl.SetIsVisible(true);
        });
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Convenience helper that enables OS hardware screen-capture exclusion (always used for Overlay).
pub fn apply_content_protection(window: &WebviewWindow) {
    set_window_content_protection(window, true);
}

/// Toggle focus-steal shield (`WS_EX_NOACTIVATE` on Windows, `set_focusable` on macOS/Linux)
/// so clicking overlay controls never steals OS foreground focus from meetings or editors.
pub fn set_overlay_no_activate(window: &WebviewWindow, no_activate: bool) {
    #[cfg(windows)]
    if let Some(hwnd) = get_hwnd(window) {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_APPWINDOW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        };
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let flags = (WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0) as isize;
            let next = if no_activate {
                (ex | flags) & !(WS_EX_APPWINDOW.0 as isize)
            } else {
                ((ex & !(WS_EX_NOACTIVATE.0 as isize)) | (WS_EX_TOOLWINDOW.0 as isize))
                    & !(WS_EX_APPWINDOW.0 as isize)
            };
            if next != ex {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window.set_focusable(!no_activate);
    }
}

/// Update overlay opacity cleanly via Win32 `WS_EX_LAYERED` + optional mouse click-through
/// (and `set_ignore_cursor_events` on macOS/Linux).
pub fn set_overlay_opacity_and_clickthrough(window: &WebviewWindow, opacity: f64, click_through: bool) {
    #[cfg(windows)]
    if let Some(hwnd) = get_hwnd(window) {
        use windows::Win32::Foundation::COLORREF;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE,
            LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT,
        };
        let clamped = opacity.clamp(0.0, 1.0);
        let alpha = (clamped * 255.0).round() as u8;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let want_ex = if click_through {
                ex | (WS_EX_LAYERED.0 as isize) | (WS_EX_TRANSPARENT.0 as isize)
            } else {
                (ex | (WS_EX_LAYERED.0 as isize)) & !(WS_EX_TRANSPARENT.0 as isize)
            };
            if want_ex != ex {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want_ex);
            }
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = opacity;
        let _ = window.set_ignore_cursor_events(click_through);
    }
}

/// Force a window off (or back onto) the OS taskbar / Dock switcher.
/// Returns `true` when the extended style actually changed.
pub fn set_window_taskbar_hidden(window: &WebviewWindow, hidden: bool) -> bool {
    #[cfg(windows)]
    if let Some(hwnd) = get_hwnd(window) {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_APPWINDOW,
            WS_EX_TOOLWINDOW,
        };
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next = if hidden {
                (ex | (WS_EX_TOOLWINDOW.0 as isize)) & !(WS_EX_APPWINDOW.0 as isize)
            } else {
                (ex & !(WS_EX_TOOLWINDOW.0 as isize)) | (WS_EX_APPWINDOW.0 as isize)
            };
            if next != ex {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                return true;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window.set_skip_taskbar(hidden);
    }
    false
}

#[cfg(target_os = "macos")]
static MAC_CAFFEINATE: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

pub fn set_keep_awake(active: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
        };
        unsafe {
            if active {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
            } else {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(mut guard) = MAC_CAFFEINATE.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if active {
                let pid = std::process::id().to_string();
                if let Ok(child) = std::process::Command::new("/usr/bin/caffeinate")
                    .args(["-d", "-i", "-m", "-w", &pid])
                    .spawn()
                {
                    *guard = Some(child);
                }
            }
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = active;
    }
}

/// Staged screenshots are downscaled to this width before JPEG encoding.
const STAGED_SHOT_WIDTH: u32 = 1024;

fn staged_target_dims(w: u32, h: u32) -> (u32, u32) {
    let w = w.max(1);
    let h = h.max(1);
    let target_h = ((h as f64 / w as f64) * STAGED_SHOT_WIDTH as f64)
        .round()
        .max(1.0) as u32;
    (STAGED_SHOT_WIDTH, target_h)
}

/// JPEG-encodes an ALREADY-DOWNSCALED frame and stages it on disk.
/// Callers must downscale full-resolution captures BEFORE converting to RGB so the
/// full-res buffer never coexists with both an RGB copy and a resized copy in RAM.
fn stage_downscaled_jpeg(
    screenshots_dir: &Path,
    shot_id: u64,
    resized: RgbImage,
) -> Result<StagedScreenshot, String> {
    let mut jpeg_bytes = Vec::with_capacity(96 * 1024);
    resized
        .write_to(&mut Cursor::new(&mut jpeg_bytes), ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG encode error: {e}"))?;

    let ts = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ");
    let filename = format!("screenshot_{ts}.jpg");
    let file_path = screenshots_dir.join(&filename);
    let _ = std::fs::create_dir_all(screenshots_dir);
    let _ = std::fs::write(&file_path, &jpeg_bytes);
    prune_old_screenshots(screenshots_dir, 120);

    let data_uri = format!("data:image/jpeg;base64,{}", B64.encode(&jpeg_bytes));
    Ok(StagedScreenshot {
        id: shot_id,
        filename,
        file_path: file_path.to_string_lossy().to_string(),
        data_uri,
    })
}

pub fn capture_screen_to_jpeg(screenshots_dir: &Path, shot_id: u64) -> Result<StagedScreenshot, String> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
            GetDIBits, GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
            SRCCOPY,
        };
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let (x, y, w, h, bgra) = unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            let _ = GetCursorPos(&mut pt);
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return Err("Failed to query active monitor rect".to_string());
            }
            let r = mi.rcMonitor;
            let mw = (r.right - r.left).max(1);
            let mh = (r.bottom - r.top).max(1);

            let hdc_screen = GetDC(None);
            if hdc_screen.is_invalid() {
                return Err("GetDC failed".to_string());
            }
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_invalid() {
                let _ = ReleaseDC(None, hdc_screen);
                return Err("CreateCompatibleDC failed".to_string());
            }
            let hbmp = CreateCompatibleBitmap(hdc_screen, mw, mh);
            if hbmp.is_invalid() {
                let _ = DeleteDC(hdc_mem);
                let _ = ReleaseDC(None, hdc_screen);
                return Err("CreateCompatibleBitmap failed".to_string());
            }
            let old_obj = SelectObject(hdc_mem, hbmp);
            let blt_ok = BitBlt(hdc_mem, 0, 0, mw, mh, hdc_screen, r.left, r.top, SRCCOPY);
            if blt_ok.is_err() {
                SelectObject(hdc_mem, old_obj);
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(hdc_mem);
                let _ = ReleaseDC(None, hdc_screen);
                return Err("BitBlt screen capture failed".to_string());
            }

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: mw,
                    biHeight: -mh, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; (mw as usize) * (mh as usize) * 4];
            let lines = GetDIBits(
                hdc_mem,
                hbmp,
                0,
                mh as u32,
                Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            SelectObject(hdc_mem, old_obj);
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc_mem);
            let _ = ReleaseDC(None, hdc_screen);
            if lines == 0 {
                return Err("GetDIBits returned 0 lines".to_string());
            }
            (r.left, r.top, mw as u32, mh as u32, buf)
        };
        let _ = (x, y);

        // Downscale FIRST (on the BGRA frame as RGBA), then convert to RGB: peak
        // capture RAM stays ~4 bytes/px (BGRA) + a ~2 MB resized frame instead of
        // holding BGRA + full-res RGB + resized (~9 bytes/px) simultaneously,
        // e.g. ~35 MB instead of ~60 MB transient on a 4K monitor.
        let src = image::RgbaImage::from_raw(w, h, bgra)
            .ok_or_else(|| "Failed to build RGBA image buffer".to_string())?;
        let (target_w, target_h) = staged_target_dims(w, h);
        let small = image::imageops::resize(&src, target_w, target_h, FilterType::Triangle);
        drop(src);
        let mut rgb = Vec::with_capacity((target_w as usize) * (target_h as usize) * 3);
        for px in small.pixels() {
            let [b, g, r, _a] = px.0;
            rgb.push(r);
            rgb.push(g);
            rgb.push(b);
        }
        let img = RgbImage::from_raw(target_w, target_h, rgb)
            .ok_or_else(|| "Failed to build RGB image buffer".to_string())?;
        stage_downscaled_jpeg(screenshots_dir, shot_id, img)
    }
    #[cfg(target_os = "macos")]
    {
        let tmp_png = std::env::temp_dir().join(format!(
            "ia_mac_capture_{}_{}.png",
            std::process::id(),
            shot_id
        ));
        let status = std::process::Command::new("/usr/sbin/screencapture")
            .args(["-x", "-t", "png", &tmp_png.to_string_lossy()])
            .status()
            .map_err(|e| format!("macOS screencapture launch failed: {e}"))?;
        if !status.success() || !tmp_png.exists() {
            let _ = std::fs::remove_file(&tmp_png);
            return Err("macOS Screen Recording permission needed: allow Talently AI under System Settings -> Privacy & Security -> Screen Recording.".to_string());
        }
        let dyn_img = match image::open(&tmp_png) {
            Ok(d) => d,
            Err(e) => return Err(format!("Failed reading macOS screenshot: {e}")),
        };
        let _ = std::fs::remove_file(&tmp_png);
        // Downscale the decoded frame BEFORE to_rgb8() so the full-resolution
        // decode coexists only with the small resized image in RAM.
        let (target_w, target_h) = staged_target_dims(dyn_img.width(), dyn_img.height());
        let resized_rgb = dyn_img
            .resize(target_w, target_h, FilterType::Triangle)
            .to_rgb8();
        stage_downscaled_jpeg(screenshots_dir, shot_id, resized_rgb)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (screenshots_dir, shot_id);
        Err("Screen capture is supported on Windows and macOS".to_string())
    }
}

pub fn prune_old_screenshots(dir: &Path, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("screenshot_") && name.ends_with(".jpg") {
                Some((name, e.path()))
            } else {
                None
            }
        })
        .collect();
    if names.len() <= max_files {
        return;
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    let remove = names.len() - max_files;
    for (_, path) in names.into_iter().take(remove) {
        let _ = std::fs::remove_file(path);
    }
}
