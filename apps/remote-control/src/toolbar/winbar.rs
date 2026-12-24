//! Single-window floating top toolbar matching `top_bar_design.html`:
//! - Flush at `y = 0 px`, flat top corners, `10 px` bottom radius, no top border.
//! - Translucent dark gray (`rgba(45, 48, 54, 0.88)`) with subtle light rim (`rgba(255, 255, 255, 0.18)`).
//! - Left: Pin button (blue solid upright when pinned / white hollow rotated 38° when unpinned) + mode dot
//!   (amber `#f59e0b` for Plan A crop, emerald `#34d399` for Plan B direct window).
//! - Center: concise mode text (`方案 A` / `方案 B`); left-drag moves owner window, middle-drag adjusts horizontal
//!   ratio (persisted), double-click toggles maximize/restore, right-click opens unified dark rounded menu.
//! - Right: clickable latency pill (`● 10 ms`, opens dark rounded details card), Minimize (`—`), and Close (`×`,
//!   red hover, exits single-window back to full desktop without disconnecting).
//! - Auto-hides 3 s after pointer leaves / popups close when unpinned into a slim white top-edge reveal lip.

use std::cell::RefCell;
use std::path::PathBuf;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BITMAP, ClientToScreen, GdiFlush, GetCurrentObject, GetMonitorInfoW, GetObjectW,
            MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, OBJ_BITMAP,
        },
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

use super::{PAL_DARK, ROW_H, STATS_W, Tone, stats_snapshot};
use crate::{
    gdi::{Canvas, rect, rgb},
    i18n::tr,
    proto::{WIN_CAP_AUTO, WIN_CAP_CROP, WIN_CAP_DIRECT},
    window,
};

const BAR_MIN_W: i32 = 260;
const BAR_MAX_W: i32 = 420;
const BAR_H: i32 = 28;
const LIP_HIT_H: i32 = 10;
const LIP_VIS_W: i32 = 64;
const LIP_VIS_H: i32 = 4;
const BTN_SIZE: i32 = 24;
const PAD_X: i32 = 6;
const BADGE_H: i32 = 20;
const BADGE_PAD_X: i32 = 8;
const SHADOW_PAD: i32 = 18;
const MENU_ITEM_H: i32 = 30;
const MENU_SEP_H: i32 = 9;
const MENU_PAD_X: i32 = 6;
const MENU_PAD_Y: i32 = 6;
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
    Badge,
    Min,
    Close,
}

#[derive(Clone)]
struct MenuItem {
    id: u32,
    text: String,
    checked: bool,
    danger: bool,
    sep_before: bool,
}

struct BarMetrics {
    x: i32,
    y: i32,
    bw: i32,
    bh: i32,
    dpi: i32,
    pin_r: RECT,
    badge_r: RECT,
    min_r: RECT,
    close_r: RECT,
    sep_x: i32,
    dot_cx: i32,
    dot_rad: i32,
    label_r: RECT,
    badge_label: String,
    badge_dot: u32,
}

struct BarState {
    owner: HWND,
    bar: HWND,
    lip: HWND,
    pop: HWND,
    menu: HWND,
    pinned: bool,
    hidden: bool,
    ratio: f64,
    hover: Zone,
    pressed: Zone,
    stats_open: bool,
    menu_open: bool,
    menu_pos: (i32, i32),
    menu_items: Vec<MenuItem>,
    menu_rects: Vec<(u32, RECT)>,
    menu_hover: Option<u32>,
    menu_pressed: Option<u32>,
    menu_tracking: bool,
    tracking: bool,
    mid_dragging: bool,
    mid_start_x: i32,
    mid_start_ratio: f64,
    last_bar_w: i32,
}

impl BarState {
    fn new(owner: HWND, bar: HWND, lip: HWND, pop: HWND, menu: HWND) -> Self {
        let (pinned, ratio) = load_prefs();
        Self {
            owner,
            bar,
            lip,
            pop,
            menu,
            pinned,
            hidden: false,
            ratio,
            hover: Zone::None,
            pressed: Zone::None,
            stats_open: false,
            menu_open: false,
            menu_pos: (0, 0),
            menu_items: Vec::new(),
            menu_rects: Vec::new(),
            menu_hover: None,
            menu_pressed: None,
            menu_tracking: false,
            tracking: false,
            mid_dragging: false,
            mid_start_x: 0,
            mid_start_ratio: ratio,
            last_bar_w: BAR_MIN_W,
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

fn tone_col(t: Tone) -> u32 {
    match t {
        Tone::Good => PAL_DARK.green,
        Tone::Fair => PAL_DARK.amber,
        Tone::Bad => PAL_DARK.red,
    }
}

fn compact_badge(_tone: Tone, badge: &str, _hold: bool) -> String {
    badge.to_string()
}

fn stable_badge_w(c: &Canvas, font: windows::Win32::Graphics::Gdi::HFONT, text: &str) -> i32 {
    let w = c.text_width(text, font);
    if let Some(before_ms) = text.strip_suffix(" ms") {
        let prefix = before_ms.trim_end_matches(|ch: char| ch.is_ascii_digit());
        if prefix.len() < before_ms.len() {
            return w.max(c.text_width(&format!("{prefix}888 ms"), font));
        }
    }
    w
}

fn clamp_rect_to_work(owner: HWND, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        GetMonitorInfoW(MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool()
    };
    if !ok {
        return (x, y);
    }
    let wa = mi.rcWork;
    let cx = x.min((wa.right - w).max(wa.left)).max(wa.left);
    let cy = y.min((wa.bottom - h).max(wa.top)).max(wa.top);
    (cx, cy)
}

fn compute_metrics(st: &BarState) -> BarMetrics {
    let dpi = scale_of(st.owner);
    let px = |v: i32| px_for(dpi, v);
    let sw = window::single_window_state();
    let mode_label = if sw.active_mode == WIN_CAP_CROP {
        tr("方案 A", "Plan A")
    } else {
        tr("方案 B", "Plan B")
    };
    let (tone, full_badge, _, hold) = stats_snapshot();
    let badge_label = compact_badge(tone, &full_badge, hold);
    let badge_dot = tone_col(tone);

    let mut measure = Canvas::offscreen(1, 1, rgb(0x2d3036));
    let f = measure.font(px(12), false);
    let fb = measure.font(px(11), false);
    let mode_w = measure.text_width(mode_label, f);
    let badge_txt_w = stable_badge_w(&measure, fb, &badge_label).min(px(160));

    let pad = px(PAD_X);
    let btn = px(BTN_SIZE);
    let bh = px(BAR_H);
    let dot_rad = px(3).max(3);
    let badge_dot_rad = px(3).max(3);
    let badge_w = px(BADGE_PAD_X) + badge_dot_rad * 2 + px(5) + badge_txt_w + px(BADGE_PAD_X);
    let left_content = pad + btn + px(5) + dot_rad * 2 + px(5) + mode_w + px(10);
    let right_content = px(6) + badge_w + px(4) + btn + px(2) + btn + pad;
    let min_bw = px(BAR_MIN_W);
    let max_bw = px(BAR_MAX_W);
    let bw = (left_content + 1 + right_content).clamp(min_bw, max_bw);

    let mut rc = RECT::default();
    unsafe { let _ = GetClientRect(st.owner, &mut rc); }
    let mut origin = POINT { x: 0, y: 0 };
    unsafe { let _ = ClientToScreen(st.owner, &mut origin); }
    let cw = (rc.right - rc.left).max(bw);
    let x = origin.x + ((cw - bw) as f64 * st.ratio.clamp(0.0, 1.0)).round() as i32;
    let y = origin.y;

    let bt = (bh - btn) / 2;
    let pin_r = rect(pad, bt, pad + btn, bt + btn);
    let close_r = rect(bw - pad - btn, bt, bw - pad, bt + btn);
    let min_r = rect(close_r.left - px(2) - btn, bt, close_r.left - px(2), bt + btn);
    let badge_h = px(BADGE_H);
    let badge_t = (bh - badge_h) / 2;
    let badge_r = rect(min_r.left - px(4) - badge_w, badge_t, min_r.left - px(4), badge_t + badge_h);
    let sep_x = badge_r.left - px(6);
    let dot_cx = pin_r.right + px(6) + dot_rad;
    let label_r = rect(dot_cx + dot_rad + px(5), 0, sep_x - px(4), bh);

    BarMetrics {
        x,
        y,
        bw,
        bh,
        dpi,
        pin_r,
        badge_r,
        min_r,
        close_r,
        sep_x,
        dot_cx,
        dot_rad,
        label_r,
        badge_label,
        badge_dot,
    }
}

fn zone_at(m: &BarMetrics, x: i32, y: i32) -> Zone {
    if y < 0 || y >= m.bh || x < 0 || x >= m.bw {
        return Zone::None;
    }
    let hit = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    if hit(&m.pin_r) {
        return Zone::Pin;
    }
    if hit(&m.badge_r) {
        return Zone::Badge;
    }
    if hit(&m.close_r) {
        return Zone::Close;
    }
    if hit(&m.min_r) {
        return Zone::Min;
    }
    Zone::Drag
}

pub(crate) fn open(owner: HWND) -> windows::core::Result<()> {
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let bar_cls = w!("remote-control-winbar");
        let lip_cls = w!("remote-control-winbar-lip");
        let pop_cls = w!("remote-control-winbar-pop");
        let menu_cls = w!("remote-control-winbar-menu");
        let arrow = LoadCursorW(None, IDC_ARROW)?;
        for (cls, proc, style) in [
            (bar_cls, Some(bar_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), CS_DBLCLKS),
            (lip_cls, Some(lip_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), WNDCLASS_STYLES(0)),
            (pop_cls, Some(pop_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), WNDCLASS_STYLES(0)),
            (menu_cls, Some(menu_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), WNDCLASS_STYLES(0)),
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
        let mk = |cls| {
            CreateWindowExW(ex, cls, &HSTRING::from(""), WS_POPUP, 0, 0, 1, 1, Some(owner), None, Some(inst.into()), None)
        };
        let bar = mk(bar_cls)?;
        let lip = mk(lip_cls)?;
        let pop = mk(pop_cls)?;
        let menu = mk(menu_cls)?;
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(BarState::new(owner, bar, lip, pop, menu));
        });
    }
    sync();
    Ok(())
}

pub fn has_popup() -> bool {
    STATE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.stats_open || s.menu_open))
            .unwrap_or(false)
    })
}

pub fn dismiss() -> bool {
    let to_hide = STATE.with(|cell| {
        let Ok(mut g) = cell.try_borrow_mut() else { return None };
        let st = g.as_mut()?;
        if !st.stats_open && !st.menu_open {
            return None;
        }
        let was_stats = st.stats_open;
        let was_menu = st.menu_open;
        st.stats_open = false;
        st.menu_open = false;
        st.menu_hover = None;
        st.menu_pressed = None;
        Some((st.pop, st.menu, was_stats, was_menu, st.pinned, st.hidden, st.hover, st.mid_dragging, st.bar))
    });
    let Some((pop, menu, was_stats, was_menu, pinned, hidden, hover, mid_dragging, bar)) = to_hide else {
        return false;
    };
    unsafe {
        if was_stats { let _ = ShowWindow(pop, SW_HIDE); }
        if was_menu { let _ = ShowWindow(menu, SW_HIDE); }
    }
    schedule_hide_raw(bar, pinned, hidden, hover, false, false, mid_dragging);
    sync();
    true
}

pub fn on_stats() {
    let active = STATE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|_| window::is_single_window()))
            .unwrap_or(false)
    });
    if active {
        sync();
    }
}

pub fn sync() {
    let plan = STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else { return None };
        let st = guard.as_mut()?;
        let active = window::is_single_window()
            && !window::fullscreen()
            && unsafe { IsWindowVisible(st.owner).as_bool() && !IsIconic(st.owner).as_bool() };
        if !active {
            st.stats_open = false;
            st.menu_open = false;
            st.menu_hover = None;
            st.menu_pressed = None;
            return Some((false, st.bar, st.lip, st.pop, st.menu, false, false, false, 0, 0, 0, 0, 0, 0, 0, 0, 0));
        }
        if st.pinned {
            st.hidden = false;
        }
        let m = compute_metrics(st);
        st.last_bar_w = m.bw;
        let hidden = st.hidden && !st.stats_open && !st.menu_open;
        if hidden {
            paint_lip(st.lip, m.x, m.y, m.bw, px_for(m.dpi, LIP_HIT_H), m.dpi);
        } else {
            paint_bar(st, &m);
        }
        let (mut px_out, mut py_out, mut pw_out, mut ph_out) = (0, 0, 0, 0);
        let show_pop = !hidden && st.stats_open;
        if show_pop {
            let (rows_ok, pop_rect) = paint_stats_popup(st, &m);
            if rows_ok {
                px_out = pop_rect.0;
                py_out = pop_rect.1;
                pw_out = pop_rect.2;
                ph_out = pop_rect.3;
            } else {
                st.stats_open = false;
            }
        }
        let show_menu = !hidden && st.menu_open;
        if show_menu {
            paint_menu_popup(st, m.dpi);
        }
        Some((
            true,
            st.bar,
            st.lip,
            st.pop,
            st.menu,
            hidden,
            st.stats_open && pw_out > 0,
            show_menu,
            m.x,
            m.y,
            m.bw,
            m.bh,
            m.dpi,
            px_out,
            py_out,
            pw_out,
            ph_out,
        ))
    });
    let Some((active, bar, lip, pop, menu, hidden, show_pop, show_menu, x, y, bw, bh, dpi, px_out, py_out, pw_out, ph_out)) = plan else {
        return;
    };
    if !active {
        unsafe {
            let _ = KillTimer(Some(bar), TIMER_HIDE);
            let _ = ShowWindow(bar, SW_HIDE);
            let _ = ShowWindow(lip, SW_HIDE);
            let _ = ShowWindow(pop, SW_HIDE);
            let _ = ShowWindow(menu, SW_HIDE);
        }
        return;
    }
    if hidden {
        let lh = px_for(dpi, LIP_HIT_H);
        unsafe {
            let _ = ShowWindow(bar, SW_HIDE);
            let _ = ShowWindow(pop, SW_HIDE);
            let _ = ShowWindow(menu, SW_HIDE);
            let _ = SetWindowPos(lip, Some(HWND_TOP), x, y, bw, lh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        return;
    }
    let keep_open = STATE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.pinned || s.stats_open || s.menu_open || s.hover != Zone::None || s.mid_dragging))
            .unwrap_or(true)
    });
    unsafe {
        if keep_open {
            let _ = KillTimer(Some(bar), TIMER_HIDE);
        }
        let _ = ShowWindow(lip, SW_HIDE);
        let _ = SetWindowPos(bar, Some(HWND_TOP), x, y, bw, bh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        if show_pop {
            let _ = SetWindowPos(pop, Some(HWND_TOP), px_out, py_out, pw_out, ph_out, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        } else {
            let _ = ShowWindow(pop, SW_HIDE);
        }
        if !show_menu {
            let _ = ShowWindow(menu, SW_HIDE);
        }
    }
}

pub fn follow() {
    sync();
}

pub fn close() {
    let handles = STATE.with(|cell| cell.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(st) = handles {
        unsafe {
            let _ = KillTimer(Some(st.bar), TIMER_HIDE);
            let _ = DestroyWindow(st.menu);
            let _ = DestroyWindow(st.pop);
            let _ = DestroyWindow(st.lip);
            let _ = DestroyWindow(st.bar);
        }
    }
}

fn schedule_hide_raw(bar: HWND, pinned: bool, hidden: bool, hover: Zone, stats_open: bool, menu_open: bool, mid_dragging: bool) {
    unsafe {
        if pinned || hidden || hover != Zone::None || stats_open || menu_open || mid_dragging {
            let _ = KillTimer(Some(bar), TIMER_HIDE);
        } else {
            let _ = SetTimer(Some(bar), TIMER_HIDE, AUTO_HIDE_MS, None);
        }
    }
}

fn schedule_hide(st: &BarState) {
    schedule_hide_raw(st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.menu_open, st.mid_dragging);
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

fn with_dib_bits(c: &Canvas, w: i32, h: i32, draw: impl FnOnce(&mut [u32])) {
    unsafe {
        let _ = GdiFlush();
        let raw_dc_bmp = GetCurrentObject(c.dc, OBJ_BITMAP);
        let mut bm = BITMAP::default();
        if GetObjectW(
            raw_dc_bmp,
            size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        ) > 0
            && !bm.bmBits.is_null()
        {
            let buf = std::slice::from_raw_parts_mut(bm.bmBits as *mut u32, (w * h) as usize);
            draw(buf);
        }
    }
}

fn paint_bar(st: &BarState, m: &BarMetrics) {
    let sw = window::single_window_state();
    let is_crop = sw.active_mode == WIN_CAP_CROP;
    let label = if is_crop { tr("方案 A", "Plan A") } else { tr("方案 B", "Plan B") };
    let dot_col = if is_crop { 0xf59e0bu32 } else { 0x34d399u32 };
    let px = |v: i32| px_for(m.dpi, v);

    let mut c = Canvas::offscreen(m.bw, m.bh, rgb(0x2d3036));
    let f = c.font(px(12), false);
    let fb = c.font(px(11), false);

    // Subtle hover/open pill backgrounds.
    if st.hover == Zone::Pin {
        c.round_alpha(&m.pin_r, px(5), Some((rgb(0xffffff), 0.12)), None);
    }
    if st.stats_open {
        c.round_alpha(&m.badge_r, (m.badge_r.bottom - m.badge_r.top) / 2, Some((rgb(0xffffff), 0.16)), None);
    } else if st.hover == Zone::Badge {
        c.round_alpha(&m.badge_r, (m.badge_r.bottom - m.badge_r.top) / 2, Some((rgb(0xffffff), 0.11)), None);
    }
    if st.hover == Zone::Min {
        c.round_alpha(&m.min_r, px(5), Some((rgb(0xffffff), 0.12)), None);
    }
    if st.hover == Zone::Close {
        c.round(&m.close_r, px(5), Some(rgb(0xef4444)), None);
    }

    // Subtle vertical divider between mode label and latency pill.
    c.fill_alpha(&rect(m.sep_x, px(7), m.sep_x + 1, m.bh - px(7)), rgb(0xffffff), 0.16);

    // Mode dot + label.
    c.circle_alpha(m.dot_cx, m.bh / 2, m.dot_rad, Some((rgb(dot_col), 1.0)), None);
    c.text(&m.label_r, label, f, rgb(0xeef0f4), false);

    // Latency dot + compact text (`10 ms` when healthy direct, else full short status).
    let bdot_r = px(3).max(3);
    let bdot_cx = m.badge_r.left + px(BADGE_PAD_X) + bdot_r;
    c.circle_alpha(bdot_cx, m.bh / 2, bdot_r, Some((rgb(m.badge_dot), 1.0)), None);
    let btext_r = rect(bdot_cx + bdot_r + px(5), m.badge_r.top, m.badge_r.right - px(BADGE_PAD_X), m.badge_r.bottom);
    c.text(&btext_r, &m.badge_label, fb, rgb(PAL_DARK.text), false);

    // Vector icons drawn directly on DIB for crispness at all DPIs.
    with_dib_bits(&c, m.bw, m.bh, |buf| {
        let s = m.dpi as f32 / 96.0;
        let pcx = (m.pin_r.left + m.pin_r.right) as f32 * 0.5;
        let pcy = (m.pin_r.top + m.pin_r.bottom) as f32 * 0.5;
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
        let pts = [(-3.0, -5.0), (3.0, -5.0), (2.2, -1.0), (4.2, 1.2), (-4.2, 1.2), (-2.2, -1.0)];
        for i in 0..pts.len() {
            let (x0, y0) = rot(pts[i].0, pts[i].1);
            let (x1, y1) = rot(pts[(i + 1) % pts.len()].0, pts[(i + 1) % pts.len()].1);
            draw_line_alpha(buf, m.bw, m.bh, x0, y0, x1, y1, lw, pcol, pa);
        }
        if st.pinned {
            for dy in -4..=1 {
                let (x0, y0) = rot(-2.2, dy as f32);
                let (x1, y1) = rot(2.2, dy as f32);
                draw_line_alpha(buf, m.bw, m.bh, x0, y0, x1, y1, (1.6 * s).max(1.2), pcol, 0.95);
            }
        }
        let (nx0, ny0) = rot(0.0, 1.2);
        let (nx1, ny1) = rot(0.0, 5.5);
        draw_line_alpha(buf, m.bw, m.bh, nx0, ny0, nx1, ny1, lw, pcol, pa);

        // Minimize dash (`—`).
        let mcx = (m.min_r.left + m.min_r.right) as f32 * 0.5;
        let mcy = (m.min_r.top + m.min_r.bottom) as f32 * 0.5;
        draw_line_alpha(buf, m.bw, m.bh, mcx - 4.5 * s, mcy, mcx + 4.5 * s, mcy, (1.5 * s).max(1.2), (243.0, 244.0, 246.0), 0.92);

        // Close cross (`×`).
        let ccx = (m.close_r.left + m.close_r.right) as f32 * 0.5;
        let ccy = (m.close_r.top + m.close_r.bottom) as f32 * 0.5;
        let cr = 4.2 * s;
        let c_alpha = if st.hover == Zone::Close { 1.0 } else { 0.92 };
        draw_line_alpha(buf, m.bw, m.bh, ccx - cr, ccy - cr, ccx + cr, ccy + cr, (1.5 * s).max(1.2), (255.0, 255.0, 255.0), c_alpha);
        draw_line_alpha(buf, m.bw, m.bh, ccx + cr, ccy - cr, ccx - cr, ccy + cr, (1.5 * s).max(1.2), (255.0, 255.0, 255.0), c_alpha);
    });

    let rad = px(10) as f32;
    let wf = m.bw as f32;
    let hf = m.bh as f32;
    c.present_layered_with(st.bar, m.x, m.y, |x, y, col| {
        let d = sd_rounded_bottom(x, y, wf, hf, rad);
        let cov = (0.5 - d).clamp(0.0, 1.0);
        if cov <= 0.0 {
            return ([0.0, 0.0, 0.0], 0.0);
        }
        let on_rim = y > 1.0 && d > -1.25 && d <= 0.0;
        let alpha = (0.88 * cov).clamp(0.0, 1.0);
        let (r, g, b) = if on_rim {
            (col[0] * 0.82 + 255.0 * 0.18, col[1] * 0.82 + 255.0 * 0.18, col[2] * 0.82 + 255.0 * 0.18)
        } else {
            (col[0], col[1], col[2])
        };
        ([r * alpha, g * alpha, b * alpha], alpha)
    });
}

fn paint_stats_popup(st: &BarState, m: &BarMetrics) -> (bool, (i32, i32, i32, i32)) {
    let (_, _, rows, _) = stats_snapshot();
    if rows.is_empty() {
        return (false, (0, 0, 0, 0));
    }
    let px = |v: i32| px_for(m.dpi, v);
    let k = (m.dpi as f32 / 96.0).max(1.0);
    let pad = px(SHADOW_PAD);

    let mut measure = Canvas::offscreen(1, 1, rgb(PAL_DARK.pop_bg));
    let fm = measure.font(px(12), false);
    let mut key_w = 0;
    let mut val_w = 0;
    for (rk, rv) in &rows {
        key_w = key_w.max(measure.text_width(rk, fm));
        val_w = val_w.max(measure.text_width(rv, fm));
    }
    let card_w = px(STATS_W).max(key_w + val_w + px(32 + 28));
    let card_h = px(14) * 2 + px(ROW_H) * rows.len() as i32;
    let win_w = card_w + pad * 2;
    let win_h = card_h + pad * 2;

    let mut c = Canvas::offscreen(win_w, win_h, rgb(PAL_DARK.pop_bg));
    let f = c.font(px(12), false);
    for (i, (rk, rv)) in rows.iter().enumerate() {
        let y = pad + px(14) + px(ROW_H) * i as i32;
        let row = rect(pad + px(16), y, pad + card_w - px(16), y + px(ROW_H));
        c.text(&row, rk, f, rgb(PAL_DARK.text2), false);
        let vr = rect(row.right - val_w - px(2), y, row.right, y + px(ROW_H));
        c.text(&vr, rv, f, rgb(PAL_DARK.text), false);
    }

    let badge_cx = m.x + (m.badge_r.left + m.badge_r.right) / 2;
    let desired_x = badge_cx - card_w / 2;
    let desired_y = m.y + m.bh + px(6);
    let (card_x, card_y) = clamp_rect_to_work(st.owner, desired_x, desired_y, card_w, card_h);
    let card = [pad as f32, pad as f32, (pad + card_w) as f32, (pad + card_h) as f32];
    c.present_card_layered(
        st.pop,
        (card_x - pad, card_y - pad),
        card,
        12.0,
        k,
        ([255.0, 255.0, 255.0], 0.14),
        (0.38, 4.0, 14.0),
        0.94,
    );
    (true, (card_x - pad, card_y - pad, win_w, win_h))
}

fn build_menu_items() -> Vec<MenuItem> {
    let sw = window::single_window_state();
    vec![
        MenuItem {
            id: CMD_AUTO,
            text: tr("智能模式（自动降级）", "Auto (Plan B → A)").into(),
            checked: sw.requested_mode == WIN_CAP_AUTO,
            danger: false,
            sep_before: false,
        },
        MenuItem {
            id: CMD_DIRECT,
            text: tr("方案 B（窗口直捕）", "Plan B (Window Direct)").into(),
            checked: sw.requested_mode == WIN_CAP_DIRECT,
            danger: false,
            sep_before: false,
        },
        MenuItem {
            id: CMD_CROP,
            text: tr("方案 A（屏幕裁剪）", "Plan A (Monitor Crop)").into(),
            checked: sw.requested_mode == WIN_CAP_CROP,
            danger: false,
            sep_before: false,
        },
        MenuItem {
            id: CMD_LOCAL_IME,
            text: tr("本地输入法候选框", "Local IME candidate").into(),
            checked: sw.local_ime,
            danger: false,
            sep_before: true,
        },
        MenuItem {
            id: CMD_EXIT,
            text: tr("退出单窗口（切回整桌面）", "Exit single-window (full desktop)").into(),
            checked: false,
            danger: true,
            sep_before: true,
        },
    ]
}

fn paint_menu_popup(st: &mut BarState, dpi: i32) {
    let px = |v: i32| px_for(dpi, v);
    let k = (dpi as f32 / 96.0).max(1.0);
    let pad = px(SHADOW_PAD);
    let item_h = px(MENU_ITEM_H);
    let sep_h = px(MENU_SEP_H);
    let mx = px(MENU_PAD_X);
    let my = px(MENU_PAD_Y);
    let check_w = px(22);

    let mut measure = Canvas::offscreen(1, 1, rgb(PAL_DARK.pop_bg));
    let fm = measure.font(px(12), false);
    let mut max_tw = px(150);
    for it in &st.menu_items {
        max_tw = max_tw.max(measure.text_width(&it.text, fm));
    }
    let card_w = mx * 2 + check_w + max_tw + px(22);
    let mut card_h = my * 2;
    for it in &st.menu_items {
        if it.sep_before {
            card_h += sep_h;
        }
        card_h += item_h;
    }
    let win_w = card_w + pad * 2;
    let win_h = card_h + pad * 2;

    let mut c = Canvas::offscreen(win_w, win_h, rgb(PAL_DARK.pop_bg));
    let f = c.font(px(12), false);
    st.menu_rects.clear();
    let mut y = pad + my;
    let mut checks: Vec<(f32, f32, u32)> = Vec::new();
    for it in &st.menu_items {
        if it.sep_before {
            let sy = y + sep_h / 2;
            c.fill_alpha(&rect(pad + mx + px(6), sy, pad + card_w - mx - px(6), sy + 1), rgb(0xffffff), 0.10);
            y += sep_h;
        }
        let r = rect(pad + mx, y, pad + card_w - mx, y + item_h);
        let hot = st.menu_hover == Some(it.id);
        let down = hot && st.menu_pressed == Some(it.id);
        if hot {
            let (col, a) = if it.danger {
                (PAL_DARK.red, if down { 0.28 } else { 0.18 })
            } else {
                (0xffffff, if down { 0.08 } else { 0.12 })
            };
            c.round_alpha(&r, px(6), Some((rgb(col), a)), None);
        }
        let fg = if it.danger && hot { PAL_DARK.red_fg } else { PAL_DARK.text };
        let tr = rect(r.left + check_w + px(4), r.top, r.right - px(10), r.bottom);
        c.text(&tr, &it.text, f, rgb(fg), false);
        if it.checked {
            checks.push(((r.left + px(13)) as f32, (r.top + r.bottom) as f32 * 0.5, 0x60a5fau32));
        }
        st.menu_rects.push((it.id, r));
        y += item_h;
    }

    with_dib_bits(&c, win_w, win_h, |buf| {
        let s = dpi as f32 / 96.0;
        let lw = (1.6 * s).max(1.25);
        for (cx, cy, col) in checks {
            let rgb_col = (((col >> 16) & 0xff) as f32, ((col >> 8) & 0xff) as f32, (col & 0xff) as f32);
            draw_line_alpha(buf, win_w, win_h, cx - 4.0 * s, cy + 0.3 * s, cx - 1.2 * s, cy + 3.2 * s, lw, rgb_col, 1.0);
            draw_line_alpha(buf, win_w, win_h, cx - 1.2 * s, cy + 3.2 * s, cx + 4.4 * s, cy - 3.0 * s, lw, rgb_col, 1.0);
        }
    });

    let (card_x, card_y) = clamp_rect_to_work(st.owner, st.menu_pos.0, st.menu_pos.1, card_w, card_h);
    let card = [pad as f32, pad as f32, (pad + card_w) as f32, (pad + card_h) as f32];
    c.present_card_layered(
        st.menu,
        (card_x - pad, card_y - pad),
        card,
        10.0,
        k,
        ([255.0, 255.0, 255.0], 0.14),
        (0.42, 6.0, 16.0),
        0.95,
    );
    unsafe {
        let _ = SetWindowPos(st.menu, Some(HWND_TOP), card_x - pad, card_y - pad, win_w, win_h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
}

fn open_context_menu(sx: i32, sy: i32) {
    let items = build_menu_items();
    let info = STATE.with(|cell| {
        let Ok(mut g) = cell.try_borrow_mut() else { return None };
        let st = g.as_mut()?;
        st.stats_open = false;
        st.menu_open = true;
        st.menu_pos = (sx, sy);
        st.menu_items = items;
        st.menu_hover = None;
        st.menu_pressed = None;
        let dpi = scale_of(st.owner);
        paint_menu_popup(st, dpi);
        Some((st.bar, st.pop))
    });
    if let Some((bar, pop)) = info {
        unsafe {
            let _ = KillTimer(Some(bar), TIMER_HIDE);
            let _ = ShowWindow(pop, SW_HIDE);
        }
        sync();
    }
}

fn execute_menu_cmd(cmd: u32) {
    let cur_ime = window::single_window_state().local_ime;
    match cmd {
        CMD_AUTO => window::set_single_window_mode(WIN_CAP_AUTO),
        CMD_DIRECT => window::set_single_window_mode(WIN_CAP_DIRECT),
        CMD_CROP => window::set_single_window_mode(WIN_CAP_CROP),
        CMD_LOCAL_IME => window::set_local_ime(!cur_ime),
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
            let bar = STATE.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let st = g.as_mut()?;
                if st.hidden {
                    st.hidden = false;
                    return Some(st.bar);
                }
                None
            });
            if let Some(bar) = bar {
                unsafe { let _ = KillTimer(Some(bar), TIMER_HIDE); }
                sync();
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn pop_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let need_paint = STATE.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let st = g.as_mut()?;
                if !st.menu_tracking {
                    ensure_track_leave(hwnd);
                    st.menu_tracking = true;
                }
                let hit = st.menu_rects.iter().find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(id, _)| *id);
                if hit != st.menu_hover {
                    st.menu_hover = hit;
                    let dpi = scale_of(st.owner);
                    paint_menu_popup(st, dpi);
                    return Some(());
                }
                None
            });
            let _ = need_paint;
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    st.menu_tracking = false;
                    if st.menu_hover.is_some() {
                        st.menu_hover = None;
                        let dpi = scale_of(st.owner);
                        paint_menu_popup(st, dpi);
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    let hit = st.menu_rects.iter().find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(id, _)| *id);
                    st.menu_pressed = hit;
                    if hit.is_some() {
                        let dpi = scale_of(st.owner);
                        paint_menu_popup(st, dpi);
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let picked = STATE.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let st = g.as_mut()?;
                let hit = st.menu_rects.iter().find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(id, _)| *id);
                let cmd = (hit == st.menu_pressed).then_some(hit).flatten();
                st.menu_open = false;
                st.menu_hover = None;
                st.menu_pressed = None;
                Some((cmd, st.menu, st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.mid_dragging))
            });
            if let Some((cmd, menu, bar, pinned, hidden, hover, stats_open, mid_dragging)) = picked {
                unsafe { let _ = ShowWindow(menu, SW_HIDE); }
                if let Some(c) = cmd {
                    execute_menu_cmd(c);
                }
                schedule_hide_raw(bar, pinned, hidden, hover, stats_open, false, mid_dragging);
                sync();
            }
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
            let mut sched = None;
            STATE.with(|cell| {
                let Ok(mut guard) = cell.try_borrow_mut() else { return };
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
                    let bw = st.last_bar_w.max(1);
                    let span = (rc.right - rc.left - bw).max(1) as f64;
                    let delta = (pt.x - st.mid_start_x) as f64 / span;
                    st.ratio = (st.mid_start_ratio + delta).clamp(0.0, 1.0);
                    need_sync = true;
                    return;
                }
                let m = compute_metrics(st);
                let z = zone_at(&m, x, y);
                if z != st.hover {
                    st.hover = z;
                    need_sync = true;
                }
                sched = Some((st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.menu_open, st.mid_dragging));
            });
            if let Some((bar, pinned, hidden, hover, stats_open, menu_open, mid_dragging)) = sched {
                schedule_hide_raw(bar, pinned, hidden, hover, stats_open, menu_open, mid_dragging);
            }
            if need_sync {
                sync();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut need_sync = false;
            let mut sched = None;
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    st.tracking = false;
                    if st.hover != Zone::None {
                        st.hover = Zone::None;
                        need_sync = true;
                    }
                    sched = Some((st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.menu_open, st.mid_dragging));
                }
            });
            if let Some((bar, pinned, hidden, hover, stats_open, menu_open, mid_dragging)) = sched {
                schedule_hide_raw(bar, pinned, hidden, hover, stats_open, menu_open, mid_dragging);
            }
            if need_sync {
                sync();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let mut drag_owner: Option<HWND> = None;
            let mut close_menu = None;
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    let m = compute_metrics(st);
                    let z = zone_at(&m, x, y);
                    st.pressed = z;
                    if st.menu_open {
                        st.menu_open = false;
                        st.menu_hover = None;
                        st.menu_pressed = None;
                        close_menu = Some(st.menu);
                    }
                    if z == Zone::Drag {
                        drag_owner = Some(st.owner);
                    }
                }
            });
            if let Some(menu) = close_menu {
                unsafe { let _ = ShowWindow(menu, SW_HIDE); }
            }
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
            let mut sched = None;
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    let m = compute_metrics(st);
                    let z = zone_at(&m, x, y);
                    if z == st.pressed && matches!(z, Zone::Pin | Zone::Badge | Zone::Min | Zone::Close) {
                        act = z;
                        owner = st.owner;
                        match z {
                            Zone::Pin => {
                                st.pinned = !st.pinned;
                                st.hidden = false;
                                save = Some((st.pinned, st.ratio));
                            }
                            Zone::Badge => {
                                let has_rows = !stats_snapshot().2.is_empty();
                                st.stats_open = if st.stats_open { false } else { has_rows };
                                st.menu_open = false;
                            }
                            _ => {
                                st.stats_open = false;
                                st.menu_open = false;
                            }
                        }
                        sched = Some((st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.menu_open, st.mid_dragging));
                    }
                    st.pressed = Zone::None;
                }
            });
            if let Some((bar, pinned, hidden, hover, stats_open, menu_open, mid_dragging)) = sched {
                schedule_hide_raw(bar, pinned, hidden, hover, stats_open, menu_open, mid_dragging);
            }
            if let Some((pinned, ratio)) = save {
                save_prefs(pinned, ratio);
            }
            match act {
                Zone::Pin | Zone::Badge => sync(),
                Zone::Min => unsafe { let _ = ShowWindow(owner, SW_MINIMIZE); },
                Zone::Close => window::exit_single_window(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let toggle_owner = STATE.with(|cell| {
                let g = cell.try_borrow().ok()?;
                let st = g.as_ref()?;
                let m = compute_metrics(st);
                (zone_at(&m, x, y) == Zone::Drag).then_some(st.owner)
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
                Some((st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.menu_open, st.ratio))
            });
            if let Some((bar, pinned, hidden, hover, stats_open, menu_open, ratio)) = released {
                // ReleaseCapture synchronously fires WM_CAPTURECHANGED, which also borrows STATE.
                unsafe { let _ = ReleaseCapture(); }
                schedule_hide_raw(bar, pinned, hidden, hover, stats_open, menu_open, false);
                save_prefs(pinned, ratio);
            }
            sync();
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let mut pt = POINT::default();
            unsafe { let _ = GetCursorPos(&mut pt); }
            open_context_menu(pt.x, pt.y);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            let mut hide_info = None;
            STATE.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    let should_hide = !st.pinned && st.hover == Zone::None && !st.stats_open && !st.menu_open && !st.mid_dragging;
                    if should_hide {
                        st.hidden = true;
                    }
                    hide_info = Some((st.bar, should_hide));
                }
            });
            if let Some((bar, should_hide)) = hide_info {
                unsafe { let _ = KillTimer(Some(bar), TIMER_HIDE); }
                if should_hide {
                    sync();
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let sched = STATE.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let st = g.as_mut()?;
                st.mid_dragging = false;
                Some((st.bar, st.pinned, st.hidden, st.hover, st.stats_open, st.menu_open))
            });
            if let Some((bar, pinned, hidden, hover, stats_open, menu_open)) = sched {
                schedule_hide_raw(bar, pinned, hidden, hover, stats_open, menu_open, false);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
