use std::{path::PathBuf, sync::Mutex};

use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect, MonitorFromWindow},
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{GetFocus, SetFocus},
        WindowsAndMessaging::*,
    },
};

use crate::{log, vp::letterbox};

use super::{WM_APP_FULLSCREEN, hwnd, install_hook, picture, pinned_display, refresh_cursor, set_focused};

/// Per-device viewer window placement kept in `%APPDATA%\remote-control\window.txt`:
/// `<device_id>\t<left>\t<top>\t<right>\t<bottom>\t<maximized 0|1>\t<fullscreen 0|1>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowPref {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    maximized: bool,
    fullscreen: bool,
}

const MIN_SAVED_WIN_W: i32 = 320;
const MIN_SAVED_WIN_H: i32 = 240;

pub(super) struct PlacementState {
    pref_device: Mutex<Option<String>>,
    /// Where the window was before it filled its display.
    full_wp: Mutex<Option<WINDOWPLACEMENT>>,
    /// Tracks whether the window is currently laid out in single-window frameless mode.
    in_single_window: std::sync::atomic::AtomicBool,
    /// Cached base/overlay HICON handles for cleanup on mode switch or close.
    overlay_icons: Mutex<(isize, isize)>,
    /// Last HWND value applied to `PKEY_AppUserModel_ID` (avoids redundant shell updates).
    aumid_hwnd: std::sync::atomic::AtomicU64,
}

impl PlacementState {
    pub(super) const fn new() -> Self {
        Self {
            pref_device: Mutex::new(None),
            full_wp: Mutex::new(None),
            in_single_window: std::sync::atomic::AtomicBool::new(false),
            overlay_icons: Mutex::new((0, 0)),
            aumid_hwnd: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

fn window_pref_path() -> PathBuf {
    crate::quality::current().prefs.with_file_name("window.txt")
}

fn active_window_pref_device() -> Option<String> {
    if cfg!(feature = "preview") {
        return None;
    }
    let device = crate::quality::current_device_id().filter(|d| !d.is_empty() && d != "preview-device")?;
    // A popped-out window remembers its own place, per display it shows.
    Some(match pinned_display() {
        Some(display) => format!("{device}#{display}"),
        None => device,
    })
}

fn parse_window_pref_line(line: &str) -> Option<(&str, WindowPref)> {
    let f: Vec<&str> = line.trim_end().split('\t').collect();
    if (f.len() != 6 && f.len() != 7) || f[0].is_empty() {
        return None;
    }
    let left: i32 = f[1].parse().ok()?;
    let top: i32 = f[2].parse().ok()?;
    let right: i32 = f[3].parse().ok()?;
    let bottom: i32 = f[4].parse().ok()?;
    let maximized = match f[5] {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let fullscreen = match f.get(6).copied() {
        None | Some("0") => false,
        Some("1") => true,
        _ => return None,
    };
    if right - left < MIN_SAVED_WIN_W || bottom - top < MIN_SAVED_WIN_H {
        return None;
    }
    Some((f[0], WindowPref { left, top, right, bottom, maximized, fullscreen }))
}

fn format_window_pref_line(device: &str, p: WindowPref) -> String {
    format!(
        "{device}\t{}\t{}\t{}\t{}\t{}\t{}",
        p.left, p.top, p.right, p.bottom, p.maximized as u8, p.fullscreen as u8
    )
}

fn load_window_pref_from(path: &std::path::Path, device: &str) -> Option<WindowPref> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().filter_map(parse_window_pref_line).find(|(d, _)| *d == device).map(|(_, p)| p)
}

fn load_window_pref(device: &str) -> Option<WindowPref> {
    load_window_pref_from(&window_pref_path(), device)
}

fn save_window_pref_to(path: &std::path::Path, device: &str, pref: WindowPref) {
    if device.is_empty() || pref.right - pref.left < MIN_SAVED_WIN_W || pref.bottom - pref.top < MIN_SAVED_WIN_H {
        return;
    }
    let res = crate::store::update_locked(path, |current| {
        let mut entries: Vec<(String, WindowPref)> = current
            .map(|text| {
                text.lines()
                    .filter_map(parse_window_pref_line)
                    .map(|(d, p)| (d.to_string(), p))
                    .collect()
            })
            .unwrap_or_default();
        if let Some((_, existing)) = entries.iter_mut().find(|(d, _)| d == device) {
            if *existing == pref {
                return None;
            }
            *existing = pref;
        } else {
            entries.push((device.to_string(), pref));
        }
        let mut out = String::new();
        for (d, p) in entries {
            out.push_str(&format_window_pref_line(&d, p));
            out.push('\n');
        }
        Some(out.into_bytes())
    });
    if let Err(e) = res {
        log!("window pref save: {e:#}");
    }
}

/// Clamps a saved window rectangle into `work` (the active monitor's work area)
/// so unplugging an external monitor never spawns an off-screen window.
fn clamp_rect_to_work_area(rc: RECT, work: RECT) -> RECT {
    let work_w = (work.right - work.left).max(1);
    let work_h = (work.bottom - work.top).max(1);
    let min_w = MIN_SAVED_WIN_W.min(work_w);
    let min_h = MIN_SAVED_WIN_H.min(work_h);
    let w = (rc.right - rc.left).clamp(min_w, work_w);
    let h = (rc.bottom - rc.top).clamp(min_h, work_h);
    let max_left = (work.right - w).max(work.left);
    let max_top = (work.bottom - h).max(work.top);
    let left = rc.left.clamp(work.left, max_left);
    let top = rc.top.clamp(work.top, max_top);
    RECT { left, top, right: left + w, bottom: top + h }
}

fn clamp_pref_to_nearest_monitor(pref: WindowPref) -> RECT {
    let saved = RECT { left: pref.left, top: pref.top, right: pref.right, bottom: pref.bottom };
    unsafe {
        let mon = MonitorFromRect(&saved, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            return clamp_rect_to_work_area(saved, mi.rcWork);
        }
    }
    saved
}

pub(super) fn resolve_initial_placement(default_w: i32, default_h: i32) -> (i32, i32, i32, i32, bool, bool) {
    let win = crate::window::current_instance();
    let pref_device = active_window_pref_device();
    *win.placement.pref_device.lock().unwrap_or_else(|e| e.into_inner()) = pref_device.clone();
    let saved_pref = pref_device.as_deref().and_then(load_window_pref);
    if let Some(pref) = saved_pref {
        let clamped = clamp_pref_to_nearest_monitor(pref);
        (
            clamped.left,
            clamped.top,
            clamped.right - clamped.left,
            clamped.bottom - clamped.top,
            pref.maximized,
            pref.fullscreen,
        )
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT, default_w, default_h, false, false)
    }
}

fn save_current_window_pref_key(hwnd: HWND, device: &str) {
    let win = crate::window::current_instance();
    let full_wp = win.placement.full_wp.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let is_fullscreen = full_wp.is_some();
    let wp = if let Some(saved_wp) = full_wp {
        saved_wp
    } else {
        let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_err() {
            return;
        }
        wp
    };
    // `rcNormalPosition` is in workspace coordinates; convert to screen coordinates
    // so top/left taskbars do not cause drift across sessions.
    let mut rc = wp.rcNormalPosition;
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let dx = mi.rcWork.left - mi.rcMonitor.left;
            let dy = mi.rcWork.top - mi.rcMonitor.top;
            rc.left += dx;
            rc.right += dx;
            rc.top += dy;
            rc.bottom += dy;
        }
    }
    let maximized = wp.showCmd == SW_SHOWMAXIMIZED.0 as u32
        || (wp.showCmd == SW_SHOWMINIMIZED.0 as u32 && (wp.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0);
    let pref = WindowPref {
        left: rc.left,
        top: rc.top,
        right: rc.right,
        bottom: rc.bottom,
        maximized,
        fullscreen: is_fullscreen,
    };
    save_window_pref_to(&window_pref_path(), device, pref);
}

pub(super) fn save_current_window_pref(hwnd: HWND) {
    let win = crate::window::current_instance();
    let in_sw = win.placement.in_single_window.load(std::sync::atomic::Ordering::Acquire);
    let _full = win.placement.full_wp.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(device) = win.placement.pref_device.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let key = if in_sw { format!("{device}#win") } else { device };
    save_current_window_pref_key(hwnd, &key);
}

/// Switches window chrome, dimensions (separated between desktop and single-window
/// modes), Win11 corners, and picture placement on the UI thread.
pub(super) fn apply_single_window_layout_on_ui(hwnd: HWND, mode_changed: bool) {
    let win = crate::window::current_instance();
    let sw = super::single_window_state();
    let now_sw = sw.hwnd != 0;
    let prev_sw = win.placement.in_single_window.swap(now_sw, std::sync::atomic::Ordering::AcqRel);
    if mode_changed && prev_sw != now_sw {
        let base_key = win.placement.pref_device.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(ref base) = base_key {
            let save_key = if prev_sw { format!("{base}#win") } else { base.clone() };
            save_current_window_pref_key(hwnd, &save_key);
        }
        if !fullscreen() {
            if now_sw {
                // Enter frameless single-window mode: prefer remote window initial size scaled
                // to local work area, falling back to last saved single-window size.
                unsafe {
                    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let work = if GetMonitorInfoW(mon, &mut mi).as_bool() {
                        mi.rcWork
                    } else {
                        RECT { left: 0, top: 0, right: 1280, bottom: 720 }
                    };
                    let target = if sw.src_w >= 64 && sw.src_h >= 64 {
                        let max_w = ((work.right - work.left) as f64 * 0.92) as u32;
                        let max_h = ((work.bottom - work.top) as f64 * 0.92) as u32;
                        let fitted = letterbox((sw.src_w, sw.src_h), (max_w.max(320), max_h.max(240)));
                        let w = (fitted.right - fitted.left).max(MIN_SAVED_WIN_W);
                        let h = (fitted.bottom - fitted.top).max(MIN_SAVED_WIN_H);
                        let x = work.left + ((work.right - work.left) - w) / 2;
                        let y = work.top + ((work.bottom - work.top) - h) / 2;
                        Some((x, y, w, h, false))
                    } else if let Some(ref base) = base_key {
                        load_window_pref(&format!("{base}#win")).map(|pref| {
                            let c = clamp_pref_to_nearest_monitor(pref);
                            (c.left, c.top, c.right - c.left, c.bottom - c.top, pref.maximized)
                        })
                    } else {
                        None
                    };
                    if IsZoomed(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    if let Some((x, y, w, h, max)) = target {
                        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
                        if max {
                            let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
                        }
                    } else {
                        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                    }
                }
                crate::theme::viewer_frame(hwnd, crate::toolbar::caption_bg());
            } else {
                // Exit single-window mode: restore full desktop size & caption bar without disconnecting.
                let base_pref = base_key.as_deref().and_then(load_window_pref);
                unsafe {
                    if let Some(pref) = base_pref {
                        let c = clamp_pref_to_nearest_monitor(pref);
                        if IsZoomed(hwnd).as_bool() && !pref.maximized {
                            let _ = ShowWindow(hwnd, SW_RESTORE);
                        }
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            c.left,
                            c.top,
                            c.right - c.left,
                            c.bottom - c.top,
                            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                        );
                        if pref.maximized {
                            let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
                        }
                    } else {
                        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                    }
                }
                crate::theme::viewer_frame(hwnd, crate::toolbar::caption_bg());
            }
        }
    }
    update_window_aumid(hwnd, sw.hwnd);
    update_single_window_icon(hwnd);
    place_picture(hwnd);
    super::invalidate_caption(hwnd);
    crate::toolbar::winbar::sync();
}

pub(super) fn reset_window_aumid_cache() {
    crate::window::current_instance()
        .placement
        .aumid_hwnd
        .store(0, std::sync::atomic::Ordering::Release);
}

/// Assigns an independent taskbar group ID (`PKEY_AppUserModel_ID`) while in
/// single-window mode (`App.Win.<peerId>.<hwndHex>`) so Windows never merges
/// the remote window button under the lobby window's icon. Clears it on exit.
fn update_window_aumid(hwnd: HWND, sw_hwnd: u64) {
    use windows::{
        Win32::System::{
            Com::{CoTaskMemAlloc, CoTaskMemFree},
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
        },
        core::{GUID, HRESULT, s, w},
    };

    #[repr(C)]
    struct PropKey {
        fmtid: GUID,
        pid: u32,
    }
    #[repr(C)]
    struct RawPropVariant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        ptr: *mut u16,
        pad: u64,
    }
    type ShGetPropStoreFn = unsafe extern "system" fn(
        HWND,
        *const GUID,
        *mut *mut *const usize,
    ) -> HRESULT;
    type ReleaseFn = unsafe extern "system" fn(*mut *const usize) -> u32;
    type SetValueFn = unsafe extern "system" fn(*mut *const usize, *const PropKey, *const RawPropVariant) -> HRESULT;
    type CommitFn = unsafe extern "system" fn(*mut *const usize) -> HRESULT;

    const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
    const PKEY_APP_USER_MODEL_ID: PropKey = PropKey {
        fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };
    const VT_EMPTY: u16 = 0;
    const VT_LPWSTR: u16 = 31;

    let win = crate::window::current_instance();
    if win.placement.aumid_hwnd.load(std::sync::atomic::Ordering::Acquire) == sw_hwnd {
        return;
    }

    unsafe {
        let Ok(shell32) = GetModuleHandleW(w!("shell32.dll")) else { return };
        let Some(proc_addr) = GetProcAddress(shell32, s!("SHGetPropertyStoreForWindow")) else { return };
        let get_store: ShGetPropStoreFn = std::mem::transmute(proc_addr);
        let mut store: *mut *const usize = std::ptr::null_mut();
        if get_store(hwnd, &IID_IPROPERTY_STORE, &mut store).is_err() || store.is_null() {
            return;
        }
        let vtbl = *store;
        let release: ReleaseFn = std::mem::transmute(*vtbl.add(2));
        let set_value: SetValueFn = std::mem::transmute(*vtbl.add(6));
        let commit: CommitFn = std::mem::transmute(*vtbl.add(7));

        let applied = if sw_hwnd == 0 {
            let empty = RawPropVariant { vt: VT_EMPTY, reserved1: 0, reserved2: 0, reserved3: 0, ptr: std::ptr::null_mut(), pad: 0 };
            set_value(store, &PKEY_APP_USER_MODEL_ID, &empty).is_ok() && commit(store).is_ok()
        } else {
            let peer = crate::quality::current_device_id()
                .map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect::<String>())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "peer".to_string());
            let aumid = format!("App.Win.{peer}.{sw_hwnd:x}");
            let mut wide: Vec<u16> = aumid.encode_utf16().collect();
            wide.push(0);
            let byte_len = wide.len() * size_of::<u16>();
            let mem = CoTaskMemAlloc(byte_len) as *mut u16;
            if mem.is_null() {
                false
            } else {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
                let pv = RawPropVariant { vt: VT_LPWSTR, reserved1: 0, reserved2: 0, reserved3: 0, ptr: mem, pad: 0 };
                let ok = set_value(store, &PKEY_APP_USER_MODEL_ID, &pv).is_ok() && commit(store).is_ok();
                CoTaskMemFree(Some(mem.cast()));
                ok
            }
        };
        let _ = release(store);
        if applied {
            win.placement.aumid_hwnd.store(sw_hwnd, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Locks local window aspect ratio (`src_w:src_h`) during `WM_SIZING` in
/// single-window mode without ever touching the remote window's size.
pub(super) fn lock_aspect_sizing(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    if fullscreen() || unsafe { IsZoomed(hwnd) }.as_bool() {
        return;
    }
    let sw = super::single_window_state();
    if sw.hwnd == 0 || sw.src_w < 16 || sw.src_h < 16 {
        return;
    }
    let ratio = sw.src_w as f64 / sw.src_h as f64;
    let r = unsafe { &mut *(lparam.0 as *mut RECT) };
    let w = (r.right - r.left).max(MIN_SAVED_WIN_W);
    let h = (r.bottom - r.top).max(MIN_SAVED_WIN_H);
    let edge = wparam.0 as u32;
    let (new_w, new_h) = match edge {
        WMSZ_LEFT | WMSZ_RIGHT => (w, ((w as f64 / ratio).round() as i32).max(MIN_SAVED_WIN_H)),
        WMSZ_TOP | WMSZ_BOTTOM => (((h as f64 * ratio).round() as i32).max(MIN_SAVED_WIN_W), h),
        _ => {
            let h_from_w = ((w as f64 / ratio).round() as i32).max(MIN_SAVED_WIN_H);
            let w_from_h = ((h as f64 * ratio).round() as i32).max(MIN_SAVED_WIN_W);
            if (h_from_w - h).abs() <= (w_from_h - w).abs() {
                (w, h_from_w)
            } else {
                (w_from_h, h)
            }
        }
    };
    match edge {
        WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT => r.left = r.right - new_w,
        _ => r.right = r.left + new_w,
    }
    match edge {
        WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT => r.top = r.bottom - new_h,
        _ => r.bottom = r.top + new_h,
    }
}

/// Overlays the remote app icon PNG onto the bottom-right corner of the base
/// app taskbar icon while in single-window mode; restores the base icon on exit.
pub(super) fn update_single_window_icon(hwnd: HWND) {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, HGDIOBJ, SelectObject,
    };
    let win = crate::window::current_instance();
    let sw = super::single_window_state();
    let mut prev = win.placement.overlay_icons.lock().unwrap_or_else(|e| e.into_inner());
    if prev.0 != 0 {
        unsafe { let _ = DestroyIcon(HICON(prev.0 as *mut _)); }
        prev.0 = 0;
    }
    if prev.1 != 0 {
        unsafe { let _ = DestroyIcon(HICON(prev.1 as *mut _)); }
        prev.1 = 0;
    }
    if sw.hwnd == 0 || sw.app_key.is_empty() {
        crate::theme::set_icon(hwnd);
        return;
    }
    let Some(png_bytes) = super::app_icon(&sw.app_key) else {
        crate::theme::set_icon(hwnd);
        return;
    };
    let Some((badge_rgba, bw, bh)) = decode_png_rgba(&png_bytes) else {
        crate::theme::set_icon(hwnd);
        return;
    };
    let make_badged = |size: i32| -> HICON {
        unsafe {
            let base = crate::theme::icon();
            let dc = CreateCompatibleDC(None);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size,
                    biHeight: -size,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let Ok(color_bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return HICON::default();
            };
            if bits.is_null() {
                let _ = DeleteObject(HGDIOBJ(color_bmp.0));
                let _ = DeleteDC(dc);
                return HICON::default();
            }
            let old = SelectObject(dc, HGDIOBJ(color_bmp.0));
            let _ = DrawIconEx(dc, 0, 0, base, size, size, 0, None, DI_NORMAL);
            // Alpha-blend remote app icon at 70% size anchored to bottom-right corner
            // with a subtle dark backing disc/rounded pad so it stands out on any taskbar.
            let bsz = ((size as f32 * 0.70).round() as i32).clamp(10, size);
            let ox = size - bsz;
            let oy = size - bsz;
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
            let pad = (size / 16).max(1);
            let bl = (ox - pad).max(0);
            let bt = (oy - pad).max(0);
            for dy in bt..size {
                for dx in bl..size {
                    let di = ((dy * size + dx) * 4) as usize;
                    let sa = 0.55f32;
                    let da = dst[di + 3] as f32 / 255.0;
                    let out_a = sa + da * (1.0 - sa);
                    if out_a > 0.001 {
                        let blend = |sc: u8, dc_v: u8| -> u8 {
                            ((sc as f32 * sa + dc_v as f32 * da * (1.0 - sa)) / out_a)
                                .round()
                                .clamp(0.0, 255.0) as u8
                        };
                        dst[di] = blend(28, dst[di]);
                        dst[di + 1] = blend(24, dst[di + 1]);
                        dst[di + 2] = blend(22, dst[di + 2]);
                        dst[di + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            for dy in 0..bsz {
                for dx in 0..bsz {
                    let sx = (dx as u32 * bw / bsz as u32).min(bw - 1);
                    let sy = (dy as u32 * bh / bsz as u32).min(bh - 1);
                    let si = ((sy * bw + sx) * 4) as usize;
                    let sa = badge_rgba[si + 3] as f32 / 255.0;
                    if sa <= 0.01 {
                        continue;
                    }
                    let di = (((oy + dy) * size + (ox + dx)) * 4) as usize;
                    let da = dst[di + 3] as f32 / 255.0;
                    let out_a = sa + da * (1.0 - sa);
                    if out_a > 0.001 {
                        // BGRA destination from RGBA source.
                        let blend = |sc: u8, dc_v: u8| -> u8 {
                            ((sc as f32 * sa + dc_v as f32 * da * (1.0 - sa)) / out_a)
                                .round()
                                .clamp(0.0, 255.0) as u8
                        };
                        dst[di] = blend(badge_rgba[si + 2], dst[di]);
                        dst[di + 1] = blend(badge_rgba[si + 1], dst[di + 1]);
                        dst[di + 2] = blend(badge_rgba[si], dst[di + 2]);
                        dst[di + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            SelectObject(dc, old);
            let mask_bmp = windows::Win32::Graphics::Gdi::CreateBitmap(size, size, 1, 1, None);
            let ii = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let icon = CreateIconIndirect(&ii).unwrap_or_default();
            let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            let _ = DeleteDC(dc);
            icon
        }
    };
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let big_sz = unsafe { windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXICON, dpi) }.clamp(32, 64);
    let small_sz = unsafe { windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.clamp(16, 32);
    let big = make_badged(big_sz);
    let small = make_badged(small_sz);
    if !big.is_invalid() {
        prev.0 = big.0 as isize;
        unsafe { SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big.0 as isize))); }
    }
    if !small.is_invalid() {
        prev.1 = small.0 as isize;
        unsafe { SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small.0 as isize))); }
    }
}

fn decode_png_rgba(data: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut dec = png::Decoder::new_with_limits(
        std::io::Cursor::new(data),
        png::Limits { bytes: 2 * 1024 * 1024 },
    );
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let (w, h) = (reader.info().width, reader.info().height);
    if w == 0 || h == 0 || w > 512 || h > 512 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for p in raw.chunks_exact(3) {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for p in raw.chunks_exact(2) {
                out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    Some((rgba, w, h))
}

/// Shows the newly created session window in front: passes through `STARTUPINFO`,
/// asks Windows for foreground focus, and if Windows' foreground lock blocks it
/// (e.g. user switched apps while waiting for remote consent), briefly attaches
/// to the foreground thread or bounces topmost Z-order so it never opens behind.
pub(super) fn bring_to_foreground(hwnd: HWND, maximized: bool) {
    unsafe {
        let show_cmd = if maximized { SW_SHOWMAXIMIZED } else { SW_SHOW };
        let _ = ShowWindow(hwnd, show_cmd);
        let _ = ShowWindow(hwnd, show_cmd);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() == hwnd {
            return;
        }
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.is_invalid() { GetWindowThreadProcessId(fg, None) } else { 0 };
        if fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool() {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
        if GetForegroundWindow() != hwnd {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

/// Shows a window that must not take the front: it appears where it is and
/// flashes in the taskbar, so it is noticed without interrupting the user.
pub(super) fn show_quietly(hwnd: HWND, maximized: bool) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if maximized {
            // Every show command that maximizes the window also activates it.
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                let mon = MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                if GetMonitorInfoW(mon, &mut mi).as_bool() {
                    let a = mi.rcWork;
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        a.left,
                        a.top,
                        a.right - a.left,
                        a.bottom - a.top,
                        SWP_NOACTIVATE,
                    );
                }
            }
        }
        // A window shown this way is never activated, so it sees no WM_ACTIVATE
        // and would keep believing it has the front: the gamepad thread takes
        // that as a reason to poll the same pad from two windows at once.
        set_focused(false);
        // Flashing once is gone before the eye is on it; a few flashes in the
        // taskbar catch the eye, and stop on their own if nobody looks. The
        // count is only read when FLASHW_TIMER is set: without it the window is
        // reversed once and left that way.
        let fi = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_ALL | FLASHW_TIMER,
            uCount: 3,
            dwTimeout: 0,
        };
        let _ = FlashWindowEx(&fi);
    }
}

/// The picture fills the window below the title bar, or all of it in full screen.
pub(super) fn place_picture(hwnd: HWND) {
    let pic = picture();
    if pic.is_invalid() {
        return;
    }
    let mut c = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut c);
        let top = if fullscreen() { 0 } else { caption_px(hwnd) };
        let _ = MoveWindow(pic, 0, top, c.right, (c.bottom - top).max(1), true);
    }
    refresh_cursor(pic);
}

pub(super) fn caption_px(hwnd: HWND) -> i32 {
    if super::is_single_window() {
        return 0;
    }
    crate::toolbar::CAPTION * unsafe { GetDpiForWindow(hwnd) }.max(96) as i32 / 96
}

/// A client size that fits 85% of the screen's work area with the stream's aspect.
pub fn initial_client_size(stream: (u32, u32)) -> (u32, u32) {
    let mut work = RECT::default();
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut work as *mut RECT as *mut _), Default::default());
    }
    let avail = (((work.right - work.left) as f64 * 0.85) as u32, ((work.bottom - work.top) as f64 * 0.85) as u32);
    let r = letterbox(stream, avail);
    ((r.right - r.left).max(320) as u32, (r.bottom - r.top).max(180) as u32)
}

pub fn fullscreen() -> bool {
    let win = crate::window::current_instance();
    win.placement.full_wp.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// The window fills its display without a frame, or gets its frame back.
pub fn toggle_fullscreen() {
    let hwnd = hwnd();
    if hwnd.is_invalid() {
        return;
    }
    let ui_tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if ui_tid != 0 && unsafe { GetCurrentThreadId() } != ui_tid {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_FULLSCREEN, WPARAM(0), LPARAM(0));
        }
        return;
    }
    toggle_fullscreen_on_ui(hwnd);
}

pub(super) fn toggle_fullscreen_on_ui(hwnd: HWND) {
    let win = crate::window::current_instance();
    let before = win.placement.full_wp.lock().unwrap_or_else(|e| e.into_inner()).take();
    let visible = if super::boss_hidden() { WINDOW_STYLE(0) } else { WS_VISIBLE };
    unsafe {
        match before {
            Some(wp) => {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | visible).0 as isize);
                let _ = SetWindowPlacement(hwnd, &wp);
                let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                log!("full screen off");
            }
            None => {
                let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(hwnd, &mut wp);
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
                let r = mi.rcMonitor;
                *win.placement.full_wp.lock().unwrap_or_else(|e| e.into_inner()) = Some(wp);
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_CLIPCHILDREN | visible).0 as isize);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_FRAMECHANGED,
                );
                if GetForegroundWindow() == hwnd {
                    let pic = picture();
                    if !pic.is_invalid() && GetFocus() != pic {
                        let _ = SetFocus(Some(pic));
                    }
                    install_hook();
                }
                log!("full screen on");
            }
        }
    }
    place_picture(hwnd);
    crate::toolbar::refresh();
}

#[cfg(test)]
mod tests {
    use super::{
        WindowPref, clamp_rect_to_work_area, load_window_pref_from, parse_window_pref_line, save_window_pref_to,
    };
    use windows::Win32::Foundation::RECT;

    #[test]
    fn window_pref_round_trip_and_isolation() {
        let dir = std::env::temp_dir().join(format!("rc-winpref-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("window.txt");
        let _ = std::fs::remove_file(&path);

        let p1 = WindowPref { left: 100, top: 80, right: 1380, bottom: 800, maximized: false, fullscreen: false };
        let p2 = WindowPref { left: 2000, top: 40, right: 3280, bottom: 900, maximized: true, fullscreen: true };
        save_window_pref_to(&path, "host-a", p1);
        save_window_pref_to(&path, "host-b", p2);

        assert_eq!(load_window_pref_from(&path, "host-a"), Some(p1));
        assert_eq!(load_window_pref_from(&path, "host-b"), Some(p2));
        assert_eq!(load_window_pref_from(&path, "host-c"), None);

        // Updating host-a keeps host-b untouched.
        let p1_new = WindowPref { left: 200, top: 120, right: 1400, bottom: 840, maximized: true, fullscreen: false };
        save_window_pref_to(&path, "host-a", p1_new);
        assert_eq!(load_window_pref_from(&path, "host-a"), Some(p1_new));
        assert_eq!(load_window_pref_from(&path, "host-b"), Some(p2));

        // Legacy 6-column format (without fullscreen flag) still parses with fullscreen=false.
        assert_eq!(
            parse_window_pref_line("legacy-host\t10\t20\t1290\t740\t1"),
            Some(("legacy-host", WindowPref { left: 10, top: 20, right: 1290, bottom: 740, maximized: true, fullscreen: false }))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clamp_rect_keeps_disconnected_and_oversized_windows_visible() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

        // Window previously on an unplugged right-hand external monitor.
        let offscreen = RECT { left: 2560, top: 100, right: 3840, bottom: 900 };
        let clamped = clamp_rect_to_work_area(offscreen, work);
        assert_eq!(clamped.right - clamped.left, 1280);
        assert_eq!(clamped.bottom - clamped.top, 800);
        assert!(clamped.left >= work.left && clamped.right <= work.right);
        assert!(clamped.top >= work.top && clamped.bottom <= work.bottom);

        // Window larger than current laptop screen shrinks to fit work area.
        let huge = RECT { left: -500, top: -200, right: 3000, bottom: 2000 };
        let shrunk = clamp_rect_to_work_area(huge, work);
        assert_eq!(shrunk.left, 0);
        assert_eq!(shrunk.top, 0);
        assert_eq!(shrunk.right, 1920);
        assert_eq!(shrunk.bottom, 1040);
    }

    #[test]
    fn window_pref_concurrent_saves_preserve_all_displays() {
        let dir = std::env::temp_dir().join(format!("rc-winpref-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("window.txt");

        let handles: Vec<_> = (0..6)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let pref = WindowPref {
                        left: 100 + i * 50,
                        top: 80 + i * 30,
                        right: 1100 + i * 50,
                        bottom: 780 + i * 30,
                        maximized: i % 2 == 1,
                        fullscreen: i % 3 == 0,
                    };
                    save_window_pref_to(&path, &format!("host-a#disp-{i}"), pref);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        for i in 0..6 {
            let expected = WindowPref {
                left: 100 + i * 50,
                top: 80 + i * 30,
                right: 1100 + i * 50,
                bottom: 780 + i * 30,
                maximized: i % 2 == 1,
                fullscreen: i % 3 == 0,
            };
            assert_eq!(load_window_pref_from(&path, &format!("host-a#disp-{i}")), Some(expected));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
