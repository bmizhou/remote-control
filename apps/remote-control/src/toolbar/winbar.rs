//! Single-window floating top toolbar matching `top_bar_design.html`:
//! - `260 × 28 px` (DPI-scaled), flush at `y = 0 px`, flat top corners, `10 px` bottom radius, no top border.
//! - Translucent dark gray (`rgba(45, 48, 54, 0.88)`) with subtle light rim (`rgba(255, 255, 255, 0.18)`).
//! - Left: Pin button (blue solid upright when pinned / white hollow rotated 38° when unpinned) + mode dot
//!   (amber `#f59e0b` for Plan A crop, emerald `#34d399` for Plan B direct window).
//! - Center: concise mode text (`方案 A` / `方案 B`); left-drag moves owner window, middle-drag adjusts horizontal
//!   ratio (persisted), double-click toggles maximize/restore, right-click opens context menu.
//! - Right: Minimize (`—`) and Close (`×`, red hover, exits single-window back to full desktop without disconnecting).
//! - Auto-hides 3 s after pointer leaves / menu closes when unpinned into a slim white top-edge reveal lip.

use std::cell::RefCell;
use std::path::PathBuf;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, w},
};

use crate::{
    gdi::{Canvas, rect, rgb},
    i18n::tr,
    proto::{WIN_CAP_AUTO, WIN_CAP_CROP, WIN_CAP_DIRECT},
    window,
};

const BAR_W: i32 = 260;
const BAR_H: i32 = 28;
const LIP_HIT_H: i32 = 10;
const LIP_VIS_W: i32 = 64;
const LIP_VIS_H: i32 = 4;
const BTN_SIZE: i32 = 24;
const PAD_X: i32 = 6;
const TIMER_HIDE: usize = 1;
const AUTO_HIDE_MS: u32 = 3000;
const WM_MOUSELEAVE: u32 = 0x02A3;

const CMD_AUTO: u32 = 101;
const CMD_DIRECT: u32 = 102;
const CMD_CROP: u32 = 103;
const CMD_LOCAL_IME: u32 = 104;
const CMD_EXIT: u32 = 105;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Zone {
    None,
    Pin,
    Drag,
    Min,
    Close,
}

struct BarState {
    owner: HWND,
    bar: HWND,
    lip: HWND,
    pinned: bool,
    hidden: bool,
    ratio: f64,
    hover: Zone,
    pressed: Zone,
    menu_open: bool,
    tracking: bool,
    mid_dragging: bool,
    mid_start_x: i32,
    mid_start_ratio: f64,
}

impl BarState {
    fn new(owner: HWND, bar: HWND, lip: HWND) -> Self {
        let (pinned, ratio) = load_prefs();
        Self {
            owner,
            bar,
            lip,
            pinned,
            hidden: false,
            ratio,
            hover: Zone::None,
            pressed: Zone::None,
            menu_open: false,
            tracking: false,
            mid_dragging: false,
            mid_start_x: 0,
            mid_start_ratio: ratio,
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<BarState>> = const { RefCell::new(None) };
}

fn prefs_path() -> PathBuf {
    crate::quality::current().prefs.with_file_name("winbar.txt")
}

fn load_prefs() -> (bool, f64) {
    let Ok(text) = std::fs::read_to_string(prefs_path()) else {
        return (true, 0.5);
    };
    let mut pinned = true;
    let mut ratio = 0.5f64;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("pinned=") {
            pinned = v.trim() != "0";
        } else if let Some(v) = line.strip_prefix("ratio=")
            && let Ok(r) = v.trim().parse::<f64>()
            && r.is_finite()
        {
            ratio = r.clamp(0.0, 1.0);
        }
    }
    (pinned, ratio)
}

fn save_prefs(pinned: bool, ratio: f64) {
    let body = format!("pinned={}\nratio={:.4}\n", pinned as u8, ratio.clamp(0.0, 1.0));
    let _ = crate::store::write_atomic(&prefs_path(), body.as_bytes());
}

fn scale_of(hwnd: HWND) -> i32 {
    unsafe { GetDpiForWindow(hwnd) }.max(96) as i32
}

fn px_for(dpi: i32, v: i32) -> i32 {
    (v * dpi + if v >= 0 { 48 } else { -48 }) / 96
}

fn bar_rect_screen(st: &BarState) -> (i32, i32, i32, i32, i32) {
    let dpi = scale_of(st.owner);
    let bw = px_for(dpi, BAR_W);
    let bh = px_for(dpi, BAR_H);
    let mut rc = RECT::default();
    unsafe { let _ = GetClientRect(st.owner, &mut rc); }
    let mut origin = POINT { x: 0, y: 0 };
    unsafe { let _ = windows::Win32::Graphics::Gdi::ClientToScreen(st.owner, &mut origin); }
    let cw = (rc.right - rc.left).max(bw);
    let x = origin.x + ((cw - bw) as f64 * st.ratio.clamp(0.0, 1.0)).round() as i32;
    let y = origin.y;
    (x, y, bw, bh, dpi)
}

fn zone_at(x: i32, y: i32, bw: i32, bh: i32, dpi: i32) -> Zone {
    if y < 0 || y >= bh || x < 0 || x >= bw {
        return Zone::None;
    }
    let pad = px_for(dpi, PAD_X);
    let btn = px_for(dpi, BTN_SIZE);
    if x >= pad && x < pad + btn {
        return Zone::Pin;
    }
    let close_l = bw - pad - btn;
    let min_l = close_l - px_for(dpi, 2) - btn;
    if x >= close_l && x < close_l + btn {
        return Zone::Close;
    }
    if x >= min_l && x < min_l + btn {
        return Zone::Min;
    }
    Zone::Drag
}

pub(crate) fn open(owner: HWND) -> windows::core::Result<()> {
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let bar_cls = w!("remote-control-winbar");
        let lip_cls = w!("remote-control-winbar-lip");
        let arrow = LoadCursorW(None, IDC_ARROW)?;
        for (cls, proc, style) in [
            (
                bar_cls,
                Some(bar_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
                CS_DBLCLKS,
            ),
            (
                lip_cls,
                Some(lip_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
                WNDCLASS_STYLES(0),
            ),
        ] {
            let wc = WNDCLASSW {
                style,
                lpfnWndProc: proc,
                hInstance: inst.into(),
                lpszClassName: cls,
                hCursor: arrow,
                ..Default::default()
            };
            RegisterClassW(&wc);
        }
        let ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let bar = CreateWindowExW(
            ex,
            bar_cls,
            &HSTRING::from(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(owner),
            None,
            Some(inst.into()),
            None,
        )?;
        let lip = CreateWindowExW(
            ex,
            lip_cls,
            &HSTRING::from(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(owner),
            None,
            Some(inst.into()),
            None,
        )?;
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(BarState::new(owner, bar, lip));
        });
    }
    sync();
    Ok(())
}

pub fn sync() {
    let params = STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else { return None };
        let st = guard.as_mut()?;
        let active = window::is_single_window()
            && !window::fullscreen()
            && unsafe { IsWindowVisible(st.owner).as_bool() && !IsIconic(st.owner).as_bool() };
        if !active {
            return Some((false, st.bar, st.lip, false, 0, 0, 0, 0, 0));
        }
        if st.pinned {
            st.hidden = false;
        }
        let (x, y, bw, bh, dpi) = bar_rect_screen(st);
        let hidden = st.hidden;
        if hidden {
            paint_lip(st.lip, x, y, bw, px_for(dpi, LIP_HIT_H), dpi);
        } else {
            paint_bar(st, x, y, bw, bh, dpi);
        }
        Some((true, st.bar, st.lip, hidden, x, y, bw, bh, dpi))
    });
    let Some((active, bar, lip, hidden, x, y, bw, bh, dpi)) = params else { return };
    if !active {
        unsafe {
            let _ = KillTimer(Some(bar), TIMER_HIDE);
            let _ = ShowWindow(bar, SW_HIDE);
            let _ = ShowWindow(lip, SW_HIDE);
        }
        return;
    }
    if hidden {
        let lh = px_for(dpi, LIP_HIT_H);
        unsafe {
            let _ = ShowWindow(bar, SW_HIDE);
            let _ = SetWindowPos(lip, Some(HWND_TOP), x, y, bw, lh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    } else {
        let is_pinned = STATE.with(|cell| cell.try_borrow().ok().and_then(|g| g.as_ref().map(|s| s.pinned)).unwrap_or(true));
        unsafe {
            if is_pinned {
                let _ = KillTimer(Some(bar), TIMER_HIDE);
            }
            let _ = ShowWindow(lip, SW_HIDE);
            let _ = SetWindowPos(bar, Some(HWND_TOP), x, y, bw, bh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }
}

pub fn follow() {
    sync();
}

pub fn close() {
    STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().take() {
            unsafe {
                let _ = KillTimer(Some(st.bar), TIMER_HIDE);
                let _ = DestroyWindow(st.lip);
                let _ = DestroyWindow(st.bar);
            }
        }
    });
}

fn schedule_hide(st: &BarState) {
    unsafe {
        if st.pinned || st.hidden || st.hover != Zone::None || st.menu_open || st.mid_dragging {
            let _ = KillTimer(Some(st.bar), TIMER_HIDE);
        } else {
            let _ = SetTimer(Some(st.bar), TIMER_HIDE, AUTO_HIDE_MS, None);
        }
    }
}

fn paint_lip(hwnd: HWND, sx: i32, sy: i32, bw: i32, lh: i32, dpi: i32) {
    let vis_w = px_for(dpi, LIP_VIS_W).min(bw) as f32;
    let vis_h = px_for(dpi, LIP_VIS_H).max(2) as f32;
    let left = (bw as f32 - vis_w) * 0.5;
    let right = left + vis_w;
    let r = vis_h;
    let c = Canvas::offscreen(bw, lh, rgb(0xffffff));
    c.present_layered_with(hwnd, sx, sy, |x, y, _| {
        // Slim white translucent top-edge lip (`rgba(255,255,255,0.55)`); 1/255 alpha keeps hit-box alive.
        if y <= vis_h && x >= left && x <= right {
            let dx = if x < left + r { left + r - x } else if x > right - r { x - (right - r) } else { 0.0 };
            let dy = if y > 0.0 && dx > 0.0 { y } else { 0.0 };
            let inside = if dx > 0.0 {
                (dx * dx + dy * dy).sqrt() <= r
            } else {
                true
            };
            if inside {
                return ([255.0 * 0.55, 255.0 * 0.55, 255.0 * 0.55], 0.55);
            }
        }
        ([0.0, 0.0, 0.0], 1.0 / 255.0)
    });
}

fn sd_rounded_bottom(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    // Signed distance to a rectangle with flat top corners and rounded bottom corners.
    if y <= h - r {
        let dx = (-x).max(x - w);
        let dy = -y;
        return dx.max(dy);
    }
    let cx = if x < r { r } else if x > w - r { w - r } else { x };
    let cy = h - r;
    let dx = x - cx;
    let dy = y - cy;
    (dx * dx + dy * dy).sqrt() - r
}

fn draw_line_alpha(buf: &mut [u32], bw: i32, bh: i32, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, col: (f32, f32, f32), alpha: f32) {
    let half = thickness * 0.5;
    let min_x = (x0.min(x1) - half - 1.5).floor().max(0.0) as i32;
    let max_x = (x0.max(x1) + half + 1.5).ceil().min((bw - 1) as f32) as i32;
    let min_y = (y0.min(y1) - half - 1.5).floor().max(0.0) as i32;
    let max_y = (y0.max(y1) + half + 1.5).ceil().min((bh - 1) as f32) as i32;
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = (vx * vx + vy * vy).max(0.0001);
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let pxf = px as f32 + 0.5;
            let pyf = py as f32 + 0.5;
            let t = (((pxf - x0) * vx + (pyf - y0) * vy) / len2).clamp(0.0, 1.0);
            let cx = x0 + vx * t;
            let cy = y0 + vy * t;
            let d = ((pxf - cx) * (pxf - cx) + (pyf - cy) * (pyf - cy)).sqrt();
            let cov = (half + 0.6 - d).clamp(0.0, 1.0) * alpha;
            if cov <= 0.001 {
                continue;
            }
            let p = &mut buf[(py * bw + px) as usize];
            let br = ((*p >> 16) & 0xff) as f32;
            let bg = ((*p >> 8) & 0xff) as f32;
            let bb = (*p & 0xff) as f32;
            let nr = (col.0 * cov + br * (1.0 - cov)).clamp(0.0, 255.0) as u32;
            let ng = (col.1 * cov + bg * (1.0 - cov)).clamp(0.0, 255.0) as u32;
            let nb = (col.2 * cov + bb * (1.0 - cov)).clamp(0.0, 255.0) as u32;
            *p = (nr << 16) | (ng << 8) | nb;
        }
    }
}

fn paint_bar(st: &BarState, sx: i32, sy: i32, bw: i32, bh: i32, dpi: i32) {
    let sw = window::single_window_state();
    let is_crop = sw.active_mode == WIN_CAP_CROP;
    let label = if is_crop { tr("方案 A", "Plan A") } else { tr("方案 B", "Plan B") };
    let dot_col = if is_crop { 0xf59e0bu32 } else { 0x34d399u32 };

    let pad = px_for(dpi, PAD_X);
    let btn = px_for(dpi, BTN_SIZE);
    let bt = (bh - btn) / 2;
    let pin_r = rect(pad, bt, pad + btn, bt + btn);
    let close_r = rect(bw - pad - btn, bt, bw - pad, bt + btn);
    let min_r = rect(close_r.left - px_for(dpi, 2) - btn, bt, close_r.left - px_for(dpi, 2), bt + btn);
    let dot_cx = pin_r.right + px_for(dpi, 9);
    let dot_cy = bh / 2;
    let dot_rad = px_for(dpi, 4).max(3);
    let text_r = rect(dot_cx + px_for(dpi, 8), 0, min_r.left - px_for(dpi, 4), bh);

    let mut c = Canvas::offscreen(bw, bh, rgb(0x2d3036));
    let f = c.font(px_for(dpi, 12), false);

    // Subtle hover pill backgrounds for left/right buttons.
    if st.hover == Zone::Pin {
        c.round(&pin_r, px_for(dpi, 5), Some(rgb(0x464a54)), None);
    }
    if st.hover == Zone::Min {
        c.round(&min_r, px_for(dpi, 5), Some(rgb(0x464a54)), None);
    }
    if st.hover == Zone::Close {
        c.round(&close_r, px_for(dpi, 5), Some(rgb(0xef4444)), None);
    }

    // Status dot.
    c.circle_alpha(dot_cx, dot_cy, dot_rad, Some((rgb(dot_col), 1.0)), None);

    // Centered mode label.
    c.text(&text_r, label, f, rgb(0xeef0f4), true);

    // Vector icons drawn directly on DIB for crispness at all DPIs.
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::GdiFlush();
        let raw_dc_bmp = windows::Win32::Graphics::Gdi::GetCurrentObject(
            c.dc,
            windows::Win32::Graphics::Gdi::OBJ_BITMAP,
        );
        let mut bm = windows::Win32::Graphics::Gdi::BITMAP::default();
        if windows::Win32::Graphics::Gdi::GetObjectW(
            raw_dc_bmp,
            size_of::<windows::Win32::Graphics::Gdi::BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        ) > 0
            && !bm.bmBits.is_null()
        {
            let buf = std::slice::from_raw_parts_mut(bm.bmBits as *mut u32, (bw * bh) as usize);
            let s = dpi as f32 / 96.0;
            // Pin icon (upright blue filled when pinned, rotated 38° white hollow when unpinned).
            let pcx = (pin_r.left + pin_r.right) as f32 * 0.5;
            let pcy = (pin_r.top + pin_r.bottom) as f32 * 0.5;
            let angle = if st.pinned { 0.0f32 } else { 38.0f32.to_radians() };
            let (sa, ca) = angle.sin_cos();
            let rot = |x: f32, y: f32| -> (f32, f32) {
                let rx = x * s;
                let ry = y * s;
                (pcx + rx * ca - ry * sa, pcy + rx * sa + ry * ca)
            };
            let pcol = if st.pinned { (96.0, 165.0, 250.0) } else { (255.0, 255.0, 255.0) };
            let pa = if st.pinned { 1.0 } else { 0.85 };
            let lw = (1.5 * s).max(1.2);
            let pts = [
                (-3.0, -5.0), (3.0, -5.0), (2.2, -1.0), (4.2, 1.2), (-4.2, 1.2), (-2.2, -1.0),
            ];
            for i in 0..pts.len() {
                let (x0, y0) = rot(pts[i].0, pts[i].1);
                let (x1, y1) = rot(pts[(i + 1) % pts.len()].0, pts[(i + 1) % pts.len()].1);
                draw_line_alpha(buf, bw, bh, x0, y0, x1, y1, lw, pcol, pa);
            }
            if st.pinned {
                // Fill inner pin head.
                for dy in -4..=1 {
                    let (x0, y0) = rot(-2.2, dy as f32);
                    let (x1, y1) = rot(2.2, dy as f32);
                    draw_line_alpha(buf, bw, bh, x0, y0, x1, y1, (1.6 * s).max(1.2), pcol, 0.95);
                }
            }
            let (nx0, ny0) = rot(0.0, 1.2);
            let (nx1, ny1) = rot(0.0, 5.5);
            draw_line_alpha(buf, bw, bh, nx0, ny0, nx1, ny1, lw, pcol, pa);

            // Minimize dash (`—`).
            let mcx = (min_r.left + min_r.right) as f32 * 0.5;
            let mcy = (min_r.top + min_r.bottom) as f32 * 0.5;
            draw_line_alpha(buf, bw, bh, mcx - 4.5 * s, mcy, mcx + 4.5 * s, mcy, (1.5 * s).max(1.2), (243.0, 244.0, 246.0), 0.92);

            // Close cross (`×`).
            let ccx = (close_r.left + close_r.right) as f32 * 0.5;
            let ccy = (close_r.top + close_r.bottom) as f32 * 0.5;
            let cr = 4.2 * s;
            let c_alpha = if st.hover == Zone::Close { 1.0 } else { 0.92 };
            draw_line_alpha(buf, bw, bh, ccx - cr, ccy - cr, ccx + cr, ccy + cr, (1.5 * s).max(1.2), (255.0, 255.0, 255.0), c_alpha);
            draw_line_alpha(buf, bw, bh, ccx + cr, ccy - cr, ccx - cr, ccy + cr, (1.5 * s).max(1.2), (255.0, 255.0, 255.0), c_alpha);
        }
    }

    let rad = px_for(dpi, 10) as f32;
    let wf = bw as f32;
    let hf = bh as f32;
    c.present_layered_with(st.bar, sx, sy, |x, y, col| {
        let d = sd_rounded_bottom(x, y, wf, hf, rad);
        let cov = (0.5 - d).clamp(0.0, 1.0);
        if cov <= 0.0 {
            return ([0.0, 0.0, 0.0], 0.0);
        }
        // Subtle 1px light border on left, right, and bottom (no top border).
        let on_rim = y > 1.0 && d > -1.25 && d <= 0.0;
        let alpha = (0.88 * cov).clamp(0.0, 1.0);
        let (r, g, b) = if on_rim {
            (
                col[0] * 0.82 + 255.0 * 0.18,
                col[1] * 0.82 + 255.0 * 0.18,
                col[2] * 0.82 + 255.0 * 0.18,
            )
        } else {
            (col[0], col[1], col[2])
        };
        ([r * alpha, g * alpha, b * alpha], alpha)
    });
}

fn show_context_menu(hwnd: HWND, sx: i32, sy: i32) {
    let sw = window::single_window_state();
    STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.menu_open = true;
            unsafe { let _ = KillTimer(Some(st.bar), TIMER_HIDE); }
        }
    });
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let add = |id: u32, text: &str, checked: bool| {
            let mut flags = MF_STRING;
            if checked {
                flags |= MF_CHECKED;
            }
            let _ = AppendMenuW(menu, flags, id as usize, &HSTRING::from(text));
        };
        add(CMD_AUTO, tr("智能模式（自动降级）", "Auto (Plan B → A)"), sw.requested_mode == WIN_CAP_AUTO);
        add(CMD_DIRECT, tr("方案 B（窗口直捕）", "Plan B (Window Direct)"), sw.requested_mode == WIN_CAP_DIRECT);
        add(CMD_CROP, tr("方案 A（屏幕裁剪）", "Plan A (Monitor Crop)"), sw.requested_mode == WIN_CAP_CROP);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(CMD_LOCAL_IME, tr("本地输入法候选框", "Local IME candidate"), sw.local_ime);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(CMD_EXIT, tr("退出单窗口（切回整桌面）", "Exit single-window (full desktop)"), false);
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, sx, sy, None, hwnd, None).0 as u32;
        let _ = DestroyMenu(menu);
        picked
    };
    STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.menu_open = false;
            schedule_hide(st);
        }
    });
    match cmd {
        CMD_AUTO => window::set_single_window_mode(WIN_CAP_AUTO),
        CMD_DIRECT => window::set_single_window_mode(WIN_CAP_DIRECT),
        CMD_CROP => window::set_single_window_mode(WIN_CAP_CROP),
        CMD_LOCAL_IME => window::set_local_ime(!sw.local_ime),
        CMD_EXIT => window::exit_single_window(),
        _ => {}
    }
}

fn ensure_track_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe { let _ = TrackMouseEvent(&mut tme); }
}

unsafe extern "system" fn lip_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    if st.hidden {
                        st.hidden = false;
                        unsafe { let _ = KillTimer(Some(st.bar), TIMER_HIDE); }
                    }
                }
            });
            sync();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let mut need_sync = false;
            STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                let Some(st) = guard.as_mut() else { return };
                if !st.tracking {
                    ensure_track_leave(hwnd);
                    st.tracking = true;
                }
                if st.mid_dragging {
                    let mut pt = POINT::default();
                    unsafe { let _ = GetCursorPos(&mut pt); }
                    let mut rc = RECT::default();
                    unsafe { let _ = GetClientRect(st.owner, &mut rc); }
                    let dpi = scale_of(st.owner);
                    let bw = px_for(dpi, BAR_W);
                    let span = (rc.right - rc.left - bw).max(1) as f64;
                    let delta = (pt.x - st.mid_start_x) as f64 / span;
                    st.ratio = (st.mid_start_ratio + delta).clamp(0.0, 1.0);
                    need_sync = true;
                    return;
                }
                let (_, _, bw, bh, dpi) = bar_rect_screen(st);
                let z = zone_at(x, y, bw, bh, dpi);
                if z != st.hover {
                    st.hover = z;
                    need_sync = true;
                }
                schedule_hide(st);
            });
            if need_sync {
                sync();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut need_sync = false;
            STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.tracking = false;
                    if st.hover != Zone::None {
                        st.hover = Zone::None;
                        need_sync = true;
                    }
                    schedule_hide(st);
                }
            });
            if need_sync {
                sync();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let mut drag_owner: Option<HWND> = None;
            STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    let (_, _, bw, bh, dpi) = bar_rect_screen(st);
                    let z = zone_at(x, y, bw, bh, dpi);
                    st.pressed = z;
                    if z == Zone::Drag {
                        drag_owner = Some(st.owner);
                    }
                }
            });
            if let Some(owner) = drag_owner {
                unsafe {
                    let _ = ReleaseCapture();
                    let _ = SetForegroundWindow(owner);
                    SendMessageW(owner, WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(0)));
                }
                sync();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let mut act = Zone::None;
            let mut owner = HWND::default();
            let mut save = None;
            STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    let (_, _, bw, bh, dpi) = bar_rect_screen(st);
                    let z = zone_at(x, y, bw, bh, dpi);
                    if z == st.pressed && matches!(z, Zone::Pin | Zone::Min | Zone::Close) {
                        act = z;
                        owner = st.owner;
                        if z == Zone::Pin {
                            st.pinned = !st.pinned;
                            st.hidden = false;
                            save = Some((st.pinned, st.ratio));
                            schedule_hide(st);
                        }
                    }
                    st.pressed = Zone::None;
                }
            });
            if let Some((pinned, ratio)) = save {
                save_prefs(pinned, ratio);
            }
            match act {
                Zone::Pin => sync(),
                Zone::Min => unsafe { let _ = ShowWindow(owner, SW_MINIMIZE); },
                Zone::Close => window::exit_single_window(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let mut toggle_owner = None;
            STATE.with(|cell| {
                if let Some(st) = cell.borrow().as_ref() {
                    let (_, _, bw, bh, dpi) = bar_rect_screen(st);
                    if zone_at(x, y, bw, bh, dpi) == Zone::Drag {
                        toggle_owner = Some(st.owner);
                    }
                }
            });
            if let Some(owner) = toggle_owner {
                unsafe {
                    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                    let _ = GetMonitorInfoW(MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST), &mut mi);
                    let cmd = if IsZoomed(owner).as_bool() { SW_RESTORE } else { SW_MAXIMIZE };
                    let _ = ShowWindow(owner, cmd);
                }
                sync();
            }
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            let mut pt = POINT::default();
            unsafe { let _ = GetCursorPos(&mut pt); }
            let bar_hwnd = STATE.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let st = g.as_mut()?;
                st.mid_dragging = true;
                st.mid_start_x = pt.x;
                st.mid_start_ratio = st.ratio;
                Some(st.bar)
            });
            if let Some(bar) = bar_hwnd {
                unsafe {
                    let _ = KillTimer(Some(bar), TIMER_HIDE);
                    let _ = SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let released = STATE.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let st = g.as_mut()?;
                if !st.mid_dragging {
                    return None;
                }
                st.mid_dragging = false;
                Some((st.pinned, st.ratio))
            });
            if let Some((pinned, ratio)) = released {
                // ReleaseCapture synchronously fires WM_CAPTURECHANGED, which also borrows STATE.
                unsafe { let _ = ReleaseCapture(); }
                STATE.with(|cell| {
                    if let Ok(g) = cell.try_borrow()
                        && let Some(st) = g.as_ref()
                    {
                        schedule_hide(st);
                    }
                });
                save_prefs(pinned, ratio);
            }
            sync();
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let mut pt = POINT::default();
            unsafe { let _ = GetCursorPos(&mut pt); }
            show_context_menu(hwnd, pt.x, pt.y);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            let mut need_sync = false;
            STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    unsafe { let _ = KillTimer(Some(st.bar), TIMER_HIDE); }
                    if !st.pinned && st.hover == Zone::None && !st.menu_open && !st.mid_dragging {
                        st.hidden = true;
                        need_sync = true;
                    }
                }
            });
            if need_sync {
                sync();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    st.mid_dragging = false;
                    schedule_hide(st);
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
