#![windows_subsystem = "windows"]

use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_VISIBLE_DEVICES: usize = 6;
const LOGICAL_H: f32 = 34.0;
const WIRELESS_CONTENT_W: f32 = 77.0;
const WIRED_CONTENT_W: f32 = 37.0;
const WIRED_BADGE_W: f32 = 46.0;
const SEP_GAP: f32 = 10.0;
const PAD_X: f32 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum DeviceKind {
    Mouse,
    Keyboard,
    Headset,
}

#[derive(Clone, Debug, PartialEq)]
struct BatteryReading {
    percent: u8,
    charging: bool,
}

#[derive(Clone, Debug)]
struct DeviceEntry {
    id: String,
    kind: DeviceKind,
    name: String,
    /// None = проводное устройство (проценты и полоска не рисуются)
    reading: Option<BatteryReading>,
    container_id: Option<String>,
    vid_pid: Option<String>,
    missed_polls: u8,
}

#[derive(Default)]
struct SharedState {
    hid_devices: HashMap<String, DeviceEntry>,
    bt_devices: HashMap<String, DeviceEntry>,
    wired_devices: HashMap<String, DeviceEntry>,
    hid_debug: String,
    pnp_debug: String,
    last_written_debug: String,
}

impl SharedState {
    fn update_bucket(bucket: &mut HashMap<String, DeviceEntry>, fresh: Vec<DeviceEntry>) {
        let mut seen_ids = HashSet::new();
        for mut entry in fresh {
            entry.missed_polls = 0;
            seen_ids.insert(entry.id.clone());
            bucket.insert(entry.id.clone(), entry);
        }

        bucket.retain(|id, entry| {
            if seen_ids.contains(id) {
                true
            } else {
                entry.missed_polls = entry.missed_polls.saturating_add(1);
                entry.missed_polls < 2
            }
        });
    }

    fn replace_wired(&mut self, fresh: Vec<DeviceEntry>) {
        self.wired_devices.clear();
        for mut entry in fresh {
            entry.missed_polls = 0;
            self.wired_devices.insert(entry.id.clone(), entry);
        }
    }

    fn merged_devices(&self) -> Vec<DeviceEntry> {
        let mut list: Vec<DeviceEntry> = self.hid_devices.values().cloned().collect();

        // Добавляем Bluetooth-устройства без дублирования с HID++
        for bt in self.bt_devices.values() {
            let bt_norm = bt.name.trim().to_lowercase();
            let dup = !bt_norm.is_empty()
                && list
                    .iter()
                    .any(|h| h.kind == bt.kind && h.name.trim().to_lowercase() == bt_norm);
            if !dup {
                list.push(bt.clone());
            }
        }

        // Отсеиваем дубли для донглов и устройств, которые уже видны как беспроводные
        let mut wireless_cids: HashSet<String> = HashSet::new();
        let mut wireless_vp_budget: HashMap<(DeviceKind, String), usize> = HashMap::new();
        for d in &list {
            if let Some(cid) = &d.container_id {
                if !cid.is_empty() {
                    wireless_cids.insert(cid.clone());
                }
            }
            if let Some(vp) = &d.vid_pid {
                *wireless_vp_budget.entry((d.kind, vp.clone())).or_insert(0) += 1;
            }
        }

        let mut wired_sorted: Vec<DeviceEntry> = self.wired_devices.values().cloned().collect();
        wired_sorted.sort_by(|a, b| a.id.cmp(&b.id));

        for w in wired_sorted {
            if let Some(cid) = &w.container_id {
                if wireless_cids.contains(cid) {
                    continue;
                }
            }
            if let Some(vp) = &w.vid_pid {
                if let Some(rem) = wireless_vp_budget.get_mut(&(w.kind, vp.clone())) {
                    if *rem > 0 {
                        *rem -= 1;
                        continue;
                    }
                }
            }
            list.push(w);
        }

        // Порядок: тип (мышь, клавиатура, наушники) -> сначала беспроводные с %, потом проводные
        list.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .then_with(|| a.reading.is_none().cmp(&b.reading.is_none()))
                .then_with(|| a.id.cmp(&b.id))
        });
        list.truncate(MAX_VISIBLE_DEVICES);
        list
    }

    fn maybe_write_debug_log(&mut self) {
        let mut report = String::new();
        report.push_str("=== Logitech / VXE / USB HID Scan ===\n");
        report.push_str(&self.hid_debug);
        report.push_str("\n=== Windows Bluetooth / Wired PnP Scan ===\n");
        report.push_str(&self.pnp_debug);
        report.push_str("\n=== Displayed Devices ===\n");
        for d in self.merged_devices() {
            match &d.reading {
                Some(r) => report.push_str(&format!(
                    "- {:?} | {} | {}% | charging={} | vp={:?} | cid={:?} | id={}\n",
                    d.kind, d.name, r.percent, r.charging, d.vid_pid, d.container_id, d.id
                )),
                None => report.push_str(&format!(
                    "- {:?} | {} | WIRED (no %) | vp={:?} | cid={:?} | id={}\n",
                    d.kind, d.name, d.vid_pid, d.container_id, d.id
                )),
            }
        }

        if report == self.last_written_debug {
            return;
        }
        self.last_written_debug = report.clone();

        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let _ = std::fs::write(dir.join("battery_debug.txt"), report);
            }
        }
    }
}

fn calc_device_layout(devices: &[DeviceEntry]) -> (Vec<(f32, f32, Option<usize>)>, f32) {
    if devices.is_empty() {
        return (Vec::new(), PAD_X * 2.0 + WIRELESS_CONTENT_W);
    }

    let mut totals: HashMap<DeviceKind, usize> = HashMap::new();
    for d in devices {
        *totals.entry(d.kind).or_insert(0) += 1;
    }

    let mut seen_kind: HashMap<DeviceKind, usize> = HashMap::new();
    let mut slots = Vec::with_capacity(devices.len());
    let mut cursor_x = PAD_X;

    for (i, d) in devices.iter().enumerate() {
        let idx_num = seen_kind.entry(d.kind).or_insert(0);
        *idx_num += 1;
        let badge = if totals.get(&d.kind).copied().unwrap_or(0) > 1 {
            Some(*idx_num)
        } else {
            None
        };
        let is_wired = d.reading.is_none();
        let w = if is_wired {
            if badge.is_some() {
                WIRED_BADGE_W
            } else {
                WIRED_CONTENT_W
            }
        } else {
            WIRELESS_CONTENT_W
        };
        slots.push((cursor_x, w, badge));
        cursor_x += w;
        if i + 1 < devices.len() {
            cursor_x += SEP_GAP;
        }
    }

    (slots, cursor_x + PAD_X)
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    enable_autostart();

    let state = Arc::new(Mutex::new(SharedState::default()));
    let active_count = Arc::new(AtomicUsize::new(0));
    let target_w_bits = Arc::new(AtomicU32::new((PAD_X * 2.0 + WIRELESS_CONTENT_W).to_bits()));
    let ppp_bits = Arc::new(AtomicU32::new(1.0_f32.to_bits()));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LogiBatteryWidget")
            .with_inner_size([PAD_X * 2.0 + WIRELESS_CONTENT_W, LOGICAL_H])
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false),
        ..Default::default()
    };

    eframe::run_native(
        "LogiBatteryWidget",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            ppp_bits.store(ctx.pixels_per_point().max(1.0).to_bits(), Ordering::Relaxed);

            // Поток 1: Logitech HID++ и VXE / Compx 2.4 ГГц — каждые 5 секунд
            {
                let st = Arc::clone(&state);
                let cnt = Arc::clone(&active_count);
                let tw = Arc::clone(&target_w_bits);
                let ctx_hid = ctx.clone();
                thread::spawn(move || loop {
                    let (fresh, debug_text) = poll_hid_devices();
                    let (count, logical_w) = {
                        let mut guard = st.lock().unwrap();
                        SharedState::update_bucket(&mut guard.hid_devices, fresh);
                        guard.hid_debug = debug_text;
                        guard.maybe_write_debug_log();
                        let merged = guard.merged_devices();
                        let (_, w) = calc_device_layout(&merged);
                        (merged.len(), w)
                    };
                    tw.store(logical_w.to_bits(), Ordering::Relaxed);
                    cnt.store(count, Ordering::Relaxed);
                    ctx_hid.request_repaint();
                    thread::sleep(Duration::from_secs(5));
                });
            }

            // Поток 2: Универсальный опрос Bluetooth + проводных мышек и наушников — каждые 6 секунд
            {
                let st = Arc::clone(&state);
                let cnt = Arc::clone(&active_count);
                let tw = Arc::clone(&target_w_bits);
                let ctx_bt = ctx.clone();
                thread::spawn(move || loop {
                    let (bt_fresh, wired_fresh, debug_text) = poll_windows_pnp_devices();
                    let (count, logical_w) = {
                        let mut guard = st.lock().unwrap();
                        SharedState::update_bucket(&mut guard.bt_devices, bt_fresh);
                        guard.replace_wired(wired_fresh);
                        guard.pnp_debug = debug_text;
                        guard.maybe_write_debug_log();
                        let merged = guard.merged_devices();
                        let (_, w) = calc_device_layout(&merged);
                        (merged.len(), w)
                    };
                    tw.store(logical_w.to_bits(), Ordering::Relaxed);
                    cnt.store(count, Ordering::Relaxed);
                    ctx_bt.request_repaint();
                    thread::sleep(Duration::from_secs(6));
                });
            }

            // Поток 3: Сторож окна Win32 — удерживает виджет поверх панели задач и скрывает с демки
            #[cfg(windows)]
            {
                let cnt = Arc::clone(&active_count);
                let tw = Arc::clone(&target_w_bits);
                let ppp = Arc::clone(&ppp_bits);
                thread::spawn(move || {
                    win32_overlay_watchdog(cnt, tw, ppp);
                });
            }

            Ok(Box::new(WidgetApp {
                state,
                active_count,
                target_w_bits,
                ppp_bits,
            }))
        }),
    )
}

struct WidgetApp {
    state: Arc<Mutex<SharedState>>,
    active_count: Arc<AtomicUsize>,
    target_w_bits: Arc<AtomicU32>,
    ppp_bits: Arc<AtomicU32>,
}

#[cfg(windows)]
fn enable_autostart() {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY_CURRENT_USER,
        KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let path_str = format!("\"{}\"", exe_path.to_string_lossy());
    let wide_path: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = "LogiBatteryWidget"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut hkey = std::ptr::null_mut();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &mut hkey,
        ) == 0
        {
            let target_len = wide_path.len() * 2;
            let mut existing = vec![0u8; target_len + 16];
            let mut existing_len = existing.len() as u32;
            let mut val_type: u32 = 0;

            let target_bytes =
                std::slice::from_raw_parts(wide_path.as_ptr() as *const u8, target_len);

            let already_set = RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut val_type,
                existing.as_mut_ptr(),
                &mut existing_len,
            ) == 0
                && val_type == REG_SZ
                && existing_len as usize == target_len
                && &existing[..target_len] == target_bytes;

            if !already_set {
                RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    target_bytes.as_ptr(),
                    target_len as u32,
                );
            }
            RegCloseKey(hkey);
        }
    }
}

#[cfg(windows)]
fn set_window_owner(
    hwnd: windows_sys::Win32::Foundation::HWND,
    owner: windows_sys::Win32::Foundation::HWND,
) {
    #[cfg(target_pointer_width = "64")]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_HWNDPARENT};
        SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner as isize);
    }
    #[cfg(target_pointer_width = "32")]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongW, GWLP_HWNDPARENT};
        SetWindowLongW(hwnd, GWLP_HWNDPARENT, owner as i32);
    }
}

#[cfg(windows)]
#[repr(C)]
struct TrayScan {
    notify_left: i32,
    tray_right: i32,
    tray_mid_x: i32,
    min_left: i32,
    max_btn_w: i32,
}

#[cfg(windows)]
unsafe extern "system" fn enum_tray_children(
    child: windows_sys::Win32::Foundation::HWND,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::BOOL {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetWindowRect, IsWindowVisible,
    };

    if lparam == 0 || IsWindowVisible(child) == 0 {
        return 1;
    }

    let scan = &mut *(lparam as *mut TrayScan);
    let mut class_buf = [0u16; 64];
    let len = GetClassNameW(child, class_buf.as_mut_ptr(), class_buf.len() as i32);
    if len <= 0 {
        return 1;
    }
    let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);

    let is_tray_part = matches!(
        class_name.as_str(),
        "TrayNotifyWnd"
            | "TrayInputIndicatorWClass"
            | "TrayClockWClass"
            | "SysPager"
            | "TrayShowDesktopButtonWClass"
    );
    let is_chevron_btn = class_name == "Button";
    if !is_tray_part && !is_chevron_btn {
        return 1;
    }

    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(child, &mut r) == 0 || r.right <= r.left || r.bottom <= r.top {
        return 1;
    }
    let w = r.right - r.left;
    if r.left <= scan.tray_mid_x || r.right > scan.tray_right + 4 {
        return 1;
    }
    if is_chevron_btn && (w > scan.max_btn_w || r.right < scan.notify_left - 8) {
        return 1;
    }
    if is_tray_part && r.left < scan.notify_left - 140 {
        return 1;
    }
    if r.left < scan.min_left {
        scan.min_left = r.left;
    }
    1
}

#[cfg(windows)]
fn is_window_above_tray(
    hwnd: windows_sys::Win32::Foundation::HWND,
    tray: windows_sys::Win32::Foundation::HWND,
) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindow, GW_HWNDPREV};

    unsafe {
        let mut cur = GetWindow(tray, GW_HWNDPREV);
        let mut steps = 0;
        while !cur.is_null() && steps < 600 {
            if cur == hwnd {
                return true;
            }
            cur = GetWindow(cur, GW_HWNDPREV);
            steps += 1;
        }
        false
    }
}

#[cfg(windows)]
fn win32_overlay_watchdog(
    active_count: Arc<AtomicUsize>,
    target_w_bits: Arc<AtomicU32>,
    ppp_bits: Arc<AtomicU32>,
) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumChildWindows, FindWindowExW, FindWindowW, GetSystemMetrics,
        GetWindowLongW, GetWindowRect, IsWindow, IsWindowVisible, SetWindowDisplayAffinity,
        SetWindowLongW, SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST,
        SM_CXSCREEN, SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };

    let title_w: Vec<u16> = "LogiBatteryWidget\0".encode_utf16().collect();
    let tray_class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    let notify_class: Vec<u16> = "TrayNotifyWnd\0".encode_utf16().collect();

    let saved_hwnd = AtomicIsize::new(0);
    let mut configured_for: isize = 0;
    let mut attached_tray: isize = 0;
    let mut behind_streak: u32 = 0;

    loop {
        thread::sleep(Duration::from_millis(40));

        let mut hwnd = saved_hwnd.load(Ordering::Relaxed) as HWND;
        unsafe {
            if hwnd.is_null() || IsWindow(hwnd) == 0 {
                hwnd = FindWindowW(std::ptr::null(), title_w.as_ptr());
                saved_hwnd.store(hwnd as isize, Ordering::Relaxed);
                configured_for = 0;
                attached_tray = 0;
                behind_streak = 0;
            }
            if hwnd.is_null() {
                continue;
            }

            let tray = FindWindowW(tray_class.as_ptr(), std::ptr::null());

            if configured_for != hwnd as isize {
                let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
                let desired = ex_style
                    | WS_EX_TOOLWINDOW as i32
                    | WS_EX_NOACTIVATE as i32
                    | WS_EX_TOPMOST as i32
                    | WS_EX_TRANSPARENT as i32;
                SetWindowLongW(hwnd, GWL_EXSTYLE, desired);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                configured_for = hwnd as isize;
            }

            if !tray.is_null() && IsWindow(tray) != 0 && attached_tray != tray as isize {
                set_window_owner(hwnd, tray);
                attached_tray = tray as isize;
            }

            let count = active_count.load(Ordering::Relaxed);
            if count == 0 {
                if IsWindowVisible(hwnd) != 0 {
                    ShowWindow(hwnd, SW_HIDE);
                }
                behind_streak = 0;
                continue;
            }

            let ppp = f32::from_bits(ppp_bits.load(Ordering::Relaxed)).clamp(1.0, 3.0);
            let logical_w = f32::from_bits(target_w_bits.load(Ordering::Relaxed)).clamp(48.0, 700.0);
            let w = (logical_w * ppp).round() as i32;
            let h = (LOGICAL_H * ppp).round() as i32;
            let gap = (8.0_f32 * ppp).round() as i32;

            let mut target_x = GetSystemMetrics(SM_CXSCREEN) - w - gap;
            let mut target_y = GetSystemMetrics(SM_CYSCREEN) - h - (7.0_f32 * ppp).round() as i32;

            if !tray.is_null() && IsWindow(tray) != 0 {
                let mut tray_r = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                let has_tray_r = GetWindowRect(tray, &mut tray_r) != 0
                    && tray_r.right > tray_r.left
                    && (tray_r.bottom - tray_r.top) >= 20
                    && (tray_r.bottom - tray_r.top) <= 140;

                let notify = FindWindowExW(
                    tray,
                    std::ptr::null_mut(),
                    notify_class.as_ptr(),
                    std::ptr::null(),
                );
                if !notify.is_null() {
                    let mut nr = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    if GetWindowRect(notify, &mut nr) != 0
                        && nr.right > nr.left
                        && nr.bottom > nr.top
                    {
                        let tray_right = if has_tray_r { tray_r.right } else { nr.right };
                        let tray_mid_x = if has_tray_r {
                            tray_r.left + (tray_r.right - tray_r.left) / 2
                        } else {
                            nr.left - 200
                        };
                        let mut scan = TrayScan {
                            notify_left: nr.left,
                            tray_right,
                            tray_mid_x,
                            min_left: nr.left,
                            max_btn_w: (64.0_f32 * ppp).round() as i32,
                        };
                        EnumChildWindows(
                            tray,
                            Some(enum_tray_children),
                            &mut scan as *mut TrayScan as LPARAM,
                        );
                        target_x = (scan.min_left - w - gap).max(if has_tray_r {
                            tray_r.left + 4
                        } else {
                            4
                        });
                        let row_top = if has_tray_r { tray_r.top } else { nr.top };
                        let row_h = if has_tray_r {
                            tray_r.bottom - tray_r.top
                        } else {
                            nr.bottom - nr.top
                        };
                        target_y = row_top + (row_h - h) / 2;
                    }
                }
            }

            let mut cur_r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let pos_changed = GetWindowRect(hwnd, &mut cur_r) == 0
                || cur_r.left != target_x
                || cur_r.top != target_y
                || (cur_r.right - cur_r.left) != w
                || (cur_r.bottom - cur_r.top) != h;

            let hidden = IsWindowVisible(hwnd) == 0;
            let behind_tray = !tray.is_null() && !is_window_above_tray(hwnd, tray);

            if hidden {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }

            if behind_tray {
                behind_streak = behind_streak.saturating_add(1);
                if behind_streak == 5 && !tray.is_null() {
                    set_window_owner(hwnd, tray);
                }
                if behind_streak >= 3 {
                    SetWindowPos(
                        hwnd,
                        HWND_NOTOPMOST,
                        target_x,
                        target_y,
                        w,
                        h,
                        SWP_NOACTIVATE,
                    );
                }
                BringWindowToTop(hwnd);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    target_x,
                    target_y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            } else {
                behind_streak = 0;
                if hidden || pos_changed {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        target_x,
                        target_y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
        }
    }
}

fn bar_color(pct: u8) -> egui::Color32 {
    if pct <= 20 {
        egui::Color32::from_rgb(239, 68, 68)
    } else {
        egui::Color32::from_rgb(245, 245, 245)
    }
}

fn draw_lightning(painter: &egui::Painter, pos: egui::Pos2, color: egui::Color32) {
    let top_tri = vec![
        egui::pos2(pos.x + 1.4, pos.y - 5.0),
        egui::pos2(pos.x - 2.4, pos.y + 0.6),
        egui::pos2(pos.x + 0.8, pos.y + 0.6),
    ];
    let bot_tri = vec![
        egui::pos2(pos.x - 0.6, pos.y - 0.6),
        egui::pos2(pos.x + 2.4, pos.y - 0.6),
        egui::pos2(pos.x - 1.4, pos.y + 5.0),
    ];
    painter.add(egui::Shape::convex_polygon(top_tri, color, egui::Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(bot_tri, color, egui::Stroke::NONE));
}

fn draw_wired_plug_icon(painter: &egui::Painter, px: f32, cy: f32, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.2_f32, color);
    // Короткий провод слева
    painter.line_segment([egui::pos2(px, cy), egui::pos2(px + 3.8, cy)], stroke);
    // Корпус штекера
    painter.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(px + 7.2, cy), egui::vec2(6.8, 6.2)),
        1.4_f32,
        stroke,
    );
    // Два контакта штекера
    painter.line_segment(
        [egui::pos2(px + 10.6, cy - 1.5), egui::pos2(px + 13.6, cy - 1.5)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(px + 10.6, cy + 1.5), egui::pos2(px + 13.6, cy + 1.5)],
        stroke,
    );
}

fn draw_mouse_icon(painter: &egui::Painter, ix: f32, cy: f32, stroke: egui::Stroke) {
    painter.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(ix, cy), egui::vec2(10.5, 16.0)),
        5.2_f32,
        stroke,
    );
    painter.line_segment(
        [egui::pos2(ix, cy - 4.4), egui::pos2(ix, cy - 1.4)],
        egui::Stroke::new(1.5_f32, stroke.color),
    );
}

fn draw_keyboard_icon(painter: &egui::Painter, ix: f32, cy: f32, stroke: egui::Stroke) {
    painter.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(ix, cy), egui::vec2(16.0, 10.6)),
        2.0_f32,
        stroke,
    );
    let key_stroke = egui::Stroke::new(1.1_f32, stroke.color);
    for row_y in [cy - 2.2, cy + 0.1] {
        for dx in [-4.8_f32, -1.6, 1.6, 4.8] {
            painter.line_segment(
                [egui::pos2(ix + dx - 0.8, row_y), egui::pos2(ix + dx + 0.8, row_y)],
                key_stroke,
            );
        }
    }
    painter.line_segment(
        [egui::pos2(ix - 3.6, cy + 2.6), egui::pos2(ix + 3.6, cy + 2.6)],
        key_stroke,
    );
}

fn draw_headset_icon(painter: &egui::Painter, ix: f32, cy: f32, stroke: egui::Stroke) {
    let arc_points: Vec<egui::Pos2> = (0..=16)
        .map(|i| {
            let angle = std::f32::consts::PI + (i as f32 / 16.0) * std::f32::consts::PI;
            egui::pos2(ix + angle.cos() * 6.0, cy + 0.4 + angle.sin() * 6.4)
        })
        .collect();
    painter.add(egui::Shape::line(arc_points, stroke));
    painter.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(ix - 5.8, cy + 2.5), egui::vec2(3.4, 7.0)),
        1.4_f32,
        stroke,
    );
    painter.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(ix + 5.8, cy + 2.5), egui::vec2(3.4, 7.0)),
        1.4_f32,
        stroke,
    );
    painter.line_segment(
        [egui::pos2(ix + 5.6, cy + 5.8), egui::pos2(ix + 1.8, cy + 7.6)],
        egui::Stroke::new(1.1_f32, egui::Color32::from_rgb(225, 225, 225)),
    );
}

fn draw_device_slot(
    painter: &egui::Painter,
    slot_x: f32,
    cy: f32,
    entry: &DeviceEntry,
    kind_index: Option<usize>,
) {
    let icon_stroke = egui::Stroke::new(1.35_f32, egui::Color32::from_rgb(240, 240, 240));
    match entry.kind {
        DeviceKind::Mouse => draw_mouse_icon(painter, slot_x + 7.5, cy, icon_stroke),
        DeviceKind::Keyboard => draw_keyboard_icon(painter, slot_x + 9.0, cy, icon_stroke),
        DeviceKind::Headset => draw_headset_icon(painter, slot_x + 8.5, cy, icon_stroke),
    }

    if let Some(reading) = &entry.reading {
        let text_x = slot_x + 22.0;
        let text_color = egui::Color32::from_rgb(245, 245, 245);
        let galley = painter.layout_no_wrap(
            format!("{}%", reading.percent),
            egui::FontId::proportional(13.0),
            text_color,
        );
        let text_w = galley.size().x;
        let text_h = galley.size().y;
        painter.galley(egui::pos2(text_x, cy - 4.0 - text_h / 2.0), galley, text_color);

        if reading.charging {
            draw_lightning(
                painter,
                egui::pos2(text_x + text_w + 5.5, cy - 4.0),
                egui::Color32::from_rgb(255, 255, 255),
            );
        }

        if let Some(idx) = kind_index {
            let badge = painter.layout_no_wrap(
                idx.to_string(),
                egui::FontId::proportional(9.5),
                egui::Color32::from_rgb(175, 175, 180),
            );
            let bh = badge.size().y;
            painter.galley(
                egui::pos2(slot_x + 71.0, cy - 4.5 - bh / 2.0),
                badge,
                egui::Color32::from_rgb(175, 175, 180),
            );
        }

        let bar_w = 48.0_f32;
        let bar_bg = egui::Rect::from_min_size(egui::pos2(text_x, cy + 5.5), egui::vec2(bar_w, 2.8));
        painter.rect_filled(
            bar_bg,
            1.4_f32,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 42),
        );
        let fill_w = (bar_w * (reading.percent.min(100) as f32 / 100.0)).max(
            if reading.percent > 0 { 2.5 } else { 0.0 },
        );
        if fill_w > 0.0 {
            painter.rect_filled(
                egui::Rect::from_min_size(bar_bg.min, egui::vec2(fill_w, 2.8)),
                1.4_f32,
                bar_color(reading.percent),
            );
        }
    } else {
        // Проводное устройство: иконка штекера кабеля без процентов и без полоски
        draw_wired_plug_icon(painter, slot_x + 20.5, cy, egui::Color32::from_rgb(210, 210, 215));

        if let Some(idx) = kind_index {
            let badge = painter.layout_no_wrap(
                idx.to_string(),
                egui::FontId::proportional(9.5),
                egui::Color32::from_rgb(175, 175, 180),
            );
            let bh = badge.size().y;
            painter.galley(
                egui::pos2(slot_x + 37.5, cy - 4.5 - bh / 2.0),
                badge,
                egui::Color32::from_rgb(175, 175, 180),
            );
        }
    }
}

impl eframe::App for WidgetApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ppp_bits
            .store(ctx.pixels_per_point().max(1.0).to_bits(), Ordering::Relaxed);

        let devices = self.state.lock().unwrap().merged_devices();
        let (slots, logical_w) = calc_device_layout(&devices);
        self.target_w_bits.store(logical_w.to_bits(), Ordering::Relaxed);
        self.active_count.store(devices.len(), Ordering::Relaxed);

        if devices.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter();

                // Вариант 2: тёмное матовое стекло с белой акцентной линией сверху
                let pill_rect = rect.shrink2(egui::vec2(1.0, 1.0));
                painter.rect(
                    pill_rect,
                    7.0_f32,
                    egui::Color32::from_rgba_unmultiplied(20, 20, 22, 232),
                    egui::Stroke::new(
                        1.0_f32,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                    ),
                );

                let top_y = pill_rect.top() + 0.8;
                let left = pill_rect.left() + 6.0;
                let right = pill_rect.right() - 6.0;
                let span = (right - left).max(1.0);
                painter.line_segment(
                    [egui::pos2(left, top_y), egui::pos2(left + span * 0.2, top_y)],
                    egui::Stroke::new(
                        1.6_f32,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 115),
                    ),
                );
                painter.line_segment(
                    [
                        egui::pos2(left + span * 0.2, top_y),
                        egui::pos2(right - span * 0.2, top_y),
                    ],
                    egui::Stroke::new(
                        1.8_f32,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                    ),
                );
                painter.line_segment(
                    [egui::pos2(right - span * 0.2, top_y), egui::pos2(right, top_y)],
                    egui::Stroke::new(
                        1.6_f32,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 115),
                    ),
                );

                let cy = pill_rect.center().y + 0.5;
                for (i, (entry, &(slot_x, slot_w, badge))) in
                    devices.iter().zip(slots.iter()).enumerate()
                {
                    draw_device_slot(painter, slot_x, cy, entry, badge);

                    if i + 1 < devices.len() {
                        let sep_x = slot_x + slot_w + SEP_GAP / 2.0;
                        painter.line_segment(
                            [egui::pos2(sep_x, cy - 8.5), egui::pos2(sep_x, cy + 8.5)],
                            egui::Stroke::new(
                                1.0_f32,
                                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 38),
                            ),
                        );
                    }
                }
            });

        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

/// Универсальный опрос Windows: Bluetooth (с %) + все проводные мышки и наушники (без %)
fn poll_windows_pnp_devices() -> (Vec<DeviceEntry>, Vec<DeviceEntry>, String) {
    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$batKey = '{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2'
$cidKey = '{8C7ED206-3F8A-4827-B3AB-AE9E1FAEFC6C} 2'
$busDescKey = '{540B947E-8B40-45BC-A8A2-6A0B894CBDA2} 4'

$all = Get-PnpDevice -PresentOnly -Status OK -ErrorAction SilentlyContinue
if (-not $all) { exit 0 }

$cidCache = @{}
function Get-Cid($instId) {
    if ($cidCache.ContainsKey($instId)) { return $cidCache[$instId] }
    $p = Get-PnpDeviceProperty -InstanceId $instId -KeyName $cidKey -ErrorAction SilentlyContinue
    $res = ''
    if ($p -and $p.Data) {
        $s = "$($p.Data)".Trim('{}').ToLower()
        if ($s -and $s -ne '00000000-0000-0000-0000-000000000000') { $res = $s }
    }
    $cidCache[$instId] = $res
    return $res
}

function Get-VidPid($s) {
    if ($s -match '(?i)VID_([0-9A-F]{4})&PID_([0-9A-F]{4})') {
        return "$($Matches[1].ToUpper()):$($Matches[2].ToUpper())"
    }
    return ''
}

$btCids = @{}
$batCids = @{}
$mouseCids = @{}
$audioCids = @{}
$kbdCids = @{}
$usbMediaCids = @{}
$candidates = @()

foreach ($d in $all) {
    $id = $d.InstanceId
    $cls = $d.Class

    if ($id -match '^(BTHENUM|BTHLE)') {
        $c = Get-Cid $id
        if ($c) { $btCids[$c] = $true }
    }

    if ($cls -eq 'Mouse') {
        $c = Get-Cid $id
        if ($c) { $mouseCids[$c] = $true }
    } elseif ($cls -eq 'MEDIA') {
        $c = Get-Cid $id
        if ($c) {
            $audioCids[$c] = $true
            if ($id -match '^USB\\') {
                $usbMediaCids[$c] = Get-VidPid $id
            }
        }
    } elseif ($cls -eq 'AudioEndpoint') {
        $c = Get-Cid $id
        if ($c) { $audioCids[$c] = $true }
    } elseif ($cls -eq 'Keyboard') {
        $c = Get-Cid $id
        if ($c) { $kbdCids[$c] = $true }
    }

    if ($id -match '^(BTHENUM|BTHLE|HID\\)') {
        $p = Get-PnpDeviceProperty -InstanceId $id -KeyName $batKey -ErrorAction SilentlyContinue
        if ($p -and $null -ne $p.Data) {
            $pct = [int]$p.Data
            if ($pct -ge 0 -and $pct -le 100) {
                $cid = Get-Cid $id
                if ($cid) { $batCids[$cid] = $true }
                $candidates += [PSCustomObject]@{
                    Name = ("$($d.FriendlyName)") -replace '\|', ' '
                    Pct = $pct
                    Id = $id
                    Cid = $cid
                    Vp = Get-VidPid $id
                }
            }
        }
    }
}

# 1. Беспроводные устройства с батареей (Bluetooth / Windows PnP)
$seenBat = @{}
foreach ($c in $candidates) {
    $hasCid = [bool]$c.Cid
    $isBt = $c.Id -match '^(BTHENUM|BTHLE)'
    if ($isBt -and $hasCid) {
        $hasActivePeer = $audioCids.ContainsKey($c.Cid) -or $mouseCids.ContainsKey($c.Cid) -or $kbdCids.ContainsKey($c.Cid)
        if (-not $hasActivePeer) { continue }
    }

    $name = $c.Name
    $kind = 'unknown'
    if ($hasCid -and $audioCids.ContainsKey($c.Cid)) {
        $kind = 'headset'
    } elseif ($c.Id -match '(?i)0000111e|0000110b|00001108') {
        $kind = 'headset'
    } elseif ($hasCid -and $mouseCids.ContainsKey($c.Cid) -and $name -notmatch '(?i)keyboard|клав|k380|k400|k780|mx keys|g915|g715') {
        $kind = 'mouse'
    } elseif ($hasCid -and $kbdCids.ContainsKey($c.Cid)) {
        $kind = 'keyboard'
    } elseif ($name -match '(?i)headset|headphone|earphone|airpods|buds|науш|гарнит|hands-free|wh-|wf-|cloud|arctis|barracuda|g435|g535|g733|g935|jbl|sony|beats|bose|sennheiser|marshall|fifine|hyperx|kraken') {
        $kind = 'headset'
    } elseif ($name -match '(?i)keyboard|клав|k380|k400|k780|mx keys|g915|g715|keychron|akko|epomaker|wooting|apex') {
        $kind = 'keyboard'
    } elseif ($name -match '(?i)mouse|мыш|superlight|viper|deathadder|basilisk|orochi|g305|g304|g309|g502|g703|g903|master|anywhere|lamzu|pulsar|vxe|vgn|atk|dragonfly|r1 se|zaopin|ajazz|attack shark|darmoshark|wlmouse') {
        $kind = 'mouse'
    }

    if ($kind -eq 'unknown') { continue }
    $key = if ($hasCid) { "bt:$($c.Cid):$kind" } else { "bt:$($c.Id)" }
    if ($seenBat.ContainsKey($key)) { continue }
    $seenBat[$key] = $true
    Write-Output "BAT|$key|$kind|$($c.Pct)|$name|$($c.Cid)|$($c.Vp)"
}

# 2. Проводные мышки (без процентов)
$seenWired = @{}
foreach ($d in $all) {
    if ($d.Class -ne 'Mouse') { continue }
    $id = $d.InstanceId
    if ($id -notmatch '^HID\\') { continue }
    $cid = Get-Cid $id
    if ($cid -and ($btCids.ContainsKey($cid) -or $batCids.ContainsKey($cid))) { continue }

    $name = ("$($d.FriendlyName)") -replace '\|', ' '
    $bdProp = Get-PnpDeviceProperty -InstanceId $id -KeyName $busDescKey -ErrorAction SilentlyContinue
    $desc = if ($bdProp -and $bdProp.Data) { ("$($bdProp.Data)") -replace '\|', ' ' } else { '' }
    $combined = "$name $desc"

    if ($combined -match '(?i)touchpad|trackpad|synaptics|elan|alps|virtual|виртуальн|remote desktop|\brdp\b') { continue }
    if ($combined -match '(?i)receiver|dongle|unifying|\bbolt\b|lightspeed|slipstream|hyperpolling|nano receiver') { continue }
    if ($combined -match '(?i)keyboard|клав|keychron|wooting|akko|epomaker' -and $combined -notmatch '(?i)mouse|мыш') { continue }

    $vp = Get-VidPid $id
    $display = if ($desc) { $desc } else { $name }
    $key = if ($cid) { "wired:$cid:mouse" } else { "wired:$id" }
    if ($seenWired.ContainsKey($key)) { continue }
    $seenWired[$key] = $true
    Write-Output "WIRED|$key|mouse|$display|$cid|$vp"
}

# 3. Проводные наушники и гарнитуры (USB и 3.5 мм, без процентов)
foreach ($d in $all) {
    if ($d.Class -ne 'AudioEndpoint') { continue }
    $id = $d.InstanceId
    if ($id -notmatch '^SWD\\MMDEVAPI\\\{0\.0\.0\.') { continue }
    $cid = Get-Cid $id
    if ($cid -and ($btCids.ContainsKey($cid) -or $batCids.ContainsKey($cid))) { continue }

    $name = ("$($d.FriendlyName)") -replace '\|', ' '
    if ($name -match '(?i)bluetooth|hands-free|airpods|buds|hdmi|displayport|\bdp\b|nvidia|amd\b|radeon|intel\(r\) display|digital|optical|spdif|s/pdif|monitor|монитор|\btv\b|телевизор|steam streaming|voicemeeter|vb-audio|cable|virtual|виртуальн|oculus|meta quest|stereo mix|стерео') { continue }

    $isUsbAudio = ($cid -and $usbMediaCids.ContainsKey($cid))
    $vp = if ($isUsbAudio) { $usbMediaCids[$cid] } else { '' }
    $looksLikeHeadset = $name -match '(?i)headphone|headset|earphone|earbud|науш|гарнит|cloud|arctis|kraken|blackshark|barracuda|g pro x|g432|g332|g335|g435|g533|g535|g733|g935|dt \d+|hd \d+|ath-|fifine|hyperx|razer|steelseries|corsair|sennheiser|beyerdynamic'
    $looksLikeSpeakerOrMic = $name -match '(?i)speaker|динамик|колонк|soundbar|саундбар|microphone|микрофон|yeti|quadcast|solocast|seiren|wave:|sm7b|podmic|snowball'

    if (-not $looksLikeHeadset -and -not ($isUsbAudio -and -not $looksLikeSpeakerOrMic)) { continue }

    $key = if ($isUsbAudio) { "wired:$cid:headset" } else { "wired:$id" }
    if ($seenWired.ContainsKey($key)) { continue }
    $seenWired[$key] = $true
    Write-Output "WIRED|$key|headset|$name|$cid|$vp"
}
"#;

    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    let mut bt_results = Vec::new();
    let mut wired_results = Vec::new();
    let mut debug = String::new();

    match cmd.output() {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            if text.trim().is_empty() {
                debug.push_str("(no active Bluetooth or wired mouse/headset entries)\n");
            }
            for line in text.lines() {
                debug.push_str(line);
                debug.push('\n');

                let mut parts = line.split('|');
                let Some(tag) = parts.next() else { continue };
                match tag.trim() {
                    "BAT" => {
                        let Some(key) = parts.next() else { continue };
                        let Some(kind_str) = parts.next() else { continue };
                        let Some(pct_str) = parts.next() else { continue };
                        let name = parts.next().unwrap_or("").trim().to_string();
                        let cid = parts.next().unwrap_or("").trim().to_string();
                        let vp = parts.next().unwrap_or("").trim().to_string();
                        let Ok(pct) = pct_str.trim().parse::<u8>() else {
                            continue;
                        };
                        let Some(kind) = parse_kind(kind_str) else {
                            continue;
                        };
                        bt_results.push(DeviceEntry {
                            id: key.trim().to_string(),
                            kind,
                            name,
                            reading: Some(BatteryReading {
                                percent: pct.min(100),
                                charging: false,
                            }),
                            container_id: if cid.is_empty() { None } else { Some(cid) },
                            vid_pid: if vp.is_empty() { None } else { Some(vp) },
                            missed_polls: 0,
                        });
                    }
                    "WIRED" => {
                        let Some(key) = parts.next() else { continue };
                        let Some(kind_str) = parts.next() else { continue };
                        let name = parts.next().unwrap_or("").trim().to_string();
                        let cid = parts.next().unwrap_or("").trim().to_string();
                        let vp = parts.next().unwrap_or("").trim().to_string();
                        let Some(kind) = parse_kind(kind_str) else {
                            continue;
                        };
                        wired_results.push(DeviceEntry {
                            id: key.trim().to_string(),
                            kind,
                            name,
                            reading: None,
                            container_id: if cid.is_empty() { None } else { Some(cid) },
                            vid_pid: if vp.is_empty() { None } else { Some(vp) },
                            missed_polls: 0,
                        });
                    }
                    _ => {}
                }
            }
        }
        Err(e) => {
            debug.push_str(&format!("PowerShell error: {}\n", e));
        }
    }

    (bt_results, wired_results, debug)
}

fn parse_kind(s: &str) -> Option<DeviceKind> {
    match s.trim() {
        "mouse" => Some(DeviceKind::Mouse),
        "keyboard" => Some(DeviceKind::Keyboard),
        "headset" => Some(DeviceKind::Headset),
        _ => None,
    }
}

fn dongle_instance_key(path: &str) -> String {
    let lower = path.to_lowercase();
    let parts: Vec<&str> = lower.split('#').collect();
    if parts.len() >= 3 {
        let dev_part = parts[1].split("&col").next().unwrap_or(parts[1]);
        let inst_segments: Vec<&str> = parts[2].split('&').collect();
        let inst_part = if inst_segments.len() >= 3 {
            inst_segments[..3].join("&")
        } else {
            parts[2].to_string()
        };
        format!("{}#{}", dev_part, inst_part)
    } else {
        lower
            .split("&col")
            .next()
            .unwrap_or(lower.as_str())
            .to_string()
    }
}

fn voltage_to_percent(mv: u16) -> u8 {
    const TABLE: &[(u16, u8)] = &[
        (4186, 100),
        (4067, 90),
        (3989, 80),
        (3922, 70),
        (3859, 60),
        (3811, 50),
        (3778, 40),
        (3751, 30),
        (3717, 20),
        (3671, 10),
        (3500, 5),
        (3300, 0),
    ];
    if mv >= TABLE[0].0 {
        return 100;
    }
    if mv <= TABLE[TABLE.len() - 1].0 {
        return 0;
    }
    for w in TABLE.windows(2) {
        let (v_hi, p_hi) = w[0];
        let (v_lo, p_lo) = w[1];
        if mv <= v_hi && mv >= v_lo {
            let frac = (mv - v_lo) as f32 / (v_hi - v_lo) as f32;
            return (p_lo as f32 + frac * (p_hi - p_lo) as f32).round() as u8;
        }
    }
    0
}

fn drain_input(device: &hidapi::HidDevice) {
    let mut drain = [0u8; 64];
    for _ in 0..16 {
        match device.read_timeout(&mut drain, 0) {
            Ok(n) if n > 0 => continue,
            _ => break,
        }
    }
}

fn hex_slice_n(data: &[u8], max_len: usize) -> String {
    data.iter()
        .take(max_len)
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

fn compx_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0x55u8.wrapping_sub(sum)
}

fn parse_compx_battery(buf: &[u8]) -> Option<BatteryReading> {
    if buf.len() < 17 || buf[0] != 0x08 || buf[1] != 0x04 {
        return None;
    }
    let chk_ok = buf[16] == compx_checksum(&buf[..16]);
    let valid_len = buf[5] == 0x02 || buf[5] == 0x04;
    let pct = buf[6];
    let chg_raw = buf[7];
    if chk_ok && buf[2] == 0x00 && valid_len && pct <= 100 && chg_raw <= 1 && (pct > 0 || chg_raw == 1)
    {
        Some(BatteryReading {
            percent: pct,
            charging: chg_raw == 1,
        })
    } else {
        None
    }
}

fn is_vxe_name(lower: &str) -> bool {
    ["vxe", "vgn", "atk", "dragonfly", "r1 se"]
        .iter()
        .any(|kw| lower.contains(kw))
}

fn poll_vxe_hid(api: &hidapi::HidApi) -> (Vec<DeviceEntry>, String) {
    let mut results = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut logged_candidates = HashSet::new();
    let mut debug = String::new();

    let mut req = [0u8; 17];
    req[0] = 0x08;
    req[1] = 0x04;
    req[16] = compx_checksum(&req[..16]);

    for dev_info in api.device_list() {
        let vid = dev_info.vendor_id();
        let pid = dev_info.product_id();
        let up = dev_info.usage_page();
        if vid == 0x046D || up < 0xFF00 {
            continue;
        }

        let prod = dev_info.product_string().unwrap_or("").trim().to_string();
        let prod_lower = prod.to_lowercase();

        let is_candidate = matches!(vid, 0x3554 | 0x373B) || is_vxe_name(&prod_lower);
        if !is_candidate {
            continue;
        }

        let is_not_mouse = [
            "keyboard", "клав", "headset", "headphone", "науш", "v75", "n75", "s99", "a75",
            "rs7", "v98",
        ]
        .iter()
        .any(|kw| prod_lower.contains(kw));
        if is_not_mouse {
            continue;
        }

        let raw_path = dev_info.path().to_string_lossy().to_string();
        let unique_id = format!("vxe:{:04X}:{:04X}:{}", vid, pid, dongle_instance_key(&raw_path));
        if seen_ids.contains(&unique_id) {
            continue;
        }

        let Ok(device) = dev_info.open_device(api) else {
            continue;
        };
        let _ = device.set_blocking_mode(false);
        drain_input(&device);

        let mut found_reading: Option<BatteryReading> = None;

        if device.write(&req).is_ok() {
            let deadline = Instant::now() + Duration::from_millis(160);
            let mut buf = [0u8; 64];
            while Instant::now() < deadline {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .max(1) as i32;
                let Ok(len) = device.read_timeout(&mut buf, rem) else {
                    break;
                };
                if len == 0 {
                    break;
                }
                if len >= 8 && buf[0] == 0x08 && buf[1] == 0x04 {
                    let chk_ok = len >= 17 && buf[16] == compx_checksum(&buf[..16]);
                    debug.push_str(&format!(
                        "VXE/Compx reply {:04X}:{:04X} up=0x{:04X} len={} chk_ok={} raw=[{}]\n",
                        vid,
                        pid,
                        up,
                        len,
                        chk_ok,
                        hex_slice_n(&buf[..len], 17)
                    ));
                    found_reading = parse_compx_battery(&buf[..len]);
                    break;
                }
            }
        }

        if found_reading.is_none() && device.send_feature_report(&req).is_ok() {
            thread::sleep(Duration::from_millis(25));
            let mut fbuf = [0u8; 17];
            fbuf[0] = 0x08;
            if let Ok(len) = device.get_feature_report(&mut fbuf) {
                if len >= 8 && fbuf[0] == 0x08 && fbuf[1] == 0x04 {
                    let chk_ok = len >= 17 && fbuf[16] == compx_checksum(&fbuf[..16]);
                    debug.push_str(&format!(
                        "VXE/Compx feature {:04X}:{:04X} up=0x{:04X} len={} chk_ok={} raw=[{}]\n",
                        vid,
                        pid,
                        up,
                        len,
                        chk_ok,
                        hex_slice_n(&fbuf[..len], 17)
                    ));
                    found_reading = parse_compx_battery(&fbuf[..len]);
                }
            }
        }

        if let Some(reading) = found_reading {
            seen_ids.insert(unique_id.clone());
            let display_name = if prod.is_empty() {
                "VXE R1 SE".to_string()
            } else {
                prod
            };
            debug.push_str(&format!(
                "VXE Mouse OK: {} -> {}% chg={} id={}\n",
                display_name, reading.percent, reading.charging, unique_id
            ));
            results.push(DeviceEntry {
                id: unique_id,
                kind: DeviceKind::Mouse,
                name: display_name,
                reading: Some(reading),
                container_id: None,
                vid_pid: Some(format!("{:04X}:{:04X}", vid, pid)),
                missed_polls: 0,
            });
        } else {
            let tag = format!("{:04X}:{:04X}:up=0x{:04X}:{}", vid, pid, up, prod);
            if logged_candidates.insert(tag.clone()) {
                debug.push_str(&format!("VXE/Compx candidate (no valid 08/04 reply): {}\n", tag));
            }
        }
    }

    if debug.is_empty() {
        debug.push_str("(no VXE/Compx 2.4G or USB candidates found)\n");
    }

    (results, debug)
}

fn hidpp_call(
    device: &hidapi::HidDevice,
    dev_idx: u8,
    feat_idx: u8,
    func: u8,
    params: &[u8],
    timeout_ms: u64,
) -> Option<Vec<u8>> {
    let sw_id: u8 = 0x0A;
    let func_sw = (func << 4) | sw_id;

    drain_input(device);

    let mut long_req = [0u8; 20];
    long_req[0] = 0x11;
    long_req[1] = dev_idx;
    long_req[2] = feat_idx;
    long_req[3] = func_sw;
    for (i, &b) in params.iter().take(16).enumerate() {
        long_req[4 + i] = b;
    }

    if device.write(&long_req).is_err() {
        if params.len() > 3 {
            return None;
        }
        let mut short_req = [0u8; 7];
        short_req[0] = 0x10;
        short_req[1] = dev_idx;
        short_req[2] = feat_idx;
        short_req[3] = func_sw;
        for (i, &b) in params.iter().enumerate() {
            short_req[4 + i] = b;
        }
        if device.write(&short_req).is_err() {
            return None;
        }
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = [0u8; 64];
    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1) as i32;
        let Ok(len) = device.read_timeout(&mut buf, rem) else {
            return None;
        };
        if len == 0 {
            break;
        }
        if len < 5 || (buf[0] != 0x10 && buf[0] != 0x11) {
            continue;
        }
        if buf[1] != dev_idx {
            continue;
        }
        if (buf[2] == 0xFF && buf[3] == feat_idx) || buf[2] == 0x8F {
            return None;
        }
        if buf[2] == feat_idx && buf[3] == func_sw {
            return Some(buf[..len].to_vec());
        }
    }
    None
}

fn hidpp_feature_index(device: &hidapi::HidDevice, dev_idx: u8, feature_id: u16) -> Option<u8> {
    let hi = (feature_id >> 8) as u8;
    let lo = (feature_id & 0xFF) as u8;
    let resp = hidpp_call(device, dev_idx, 0x00, 0, &[hi, lo], 140)?;
    if resp.len() >= 5 && resp[4] > 0 {
        Some(resp[4])
    } else {
        None
    }
}

fn read_hidpp_unit_id(device: &hidapi::HidDevice, dev_idx: u8) -> u32 {
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x0003) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 0, &[], 140) {
            if resp.len() >= 9 {
                return u32::from_be_bytes([resp[5], resp[6], resp[7], resp[8]]);
            }
        }
    }
    0
}

fn read_hidpp_name(device: &hidapi::HidDevice, dev_idx: u8) -> Option<String> {
    let fidx = hidpp_feature_index(device, dev_idx, 0x0005)?;
    let len_resp = hidpp_call(device, dev_idx, fidx, 0, &[], 140)?;
    if len_resp.len() < 5 {
        return None;
    }
    let total_len = len_resp[4] as usize;
    if total_len == 0 || total_len > 64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(total_len);
    while bytes.len() < total_len {
        let offset = bytes.len() as u8;
        let Some(chunk) = hidpp_call(device, dev_idx, fidx, 1, &[offset], 140) else {
            break;
        };
        if chunk.len() <= 4 {
            break;
        }
        let remain = total_len - bytes.len();
        let slice = &chunk[4..chunk.len().min(4 + remain)];
        if slice.is_empty() {
            break;
        }
        bytes.extend_from_slice(slice);
    }
    let name = String::from_utf8_lossy(&bytes)
        .trim_matches('\0')
        .trim()
        .to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn read_hidpp_battery(device: &hidapi::HidDevice, dev_idx: u8) -> (Option<BatteryReading>, String) {
    let mut chosen: Option<BatteryReading> = None;
    let mut notes = Vec::new();

    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1004) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 1, &[], 180) {
            notes.push(format!("0x1004=[{}]", hex_slice_n(&resp, 10)));
            if resp.len() >= 7 {
                let raw_pct = resp[4];
                let status = resp[6];
                let pct = if raw_pct == 0 && status == 3 {
                    100
                } else {
                    raw_pct.min(100)
                };
                if pct > 0 || status != 0 {
                    chosen = Some(BatteryReading {
                        percent: pct,
                        charging: matches!(status, 1..=4),
                    });
                }
            }
        }
    }

    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1000) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 0, &[], 180) {
            notes.push(format!("0x1000=[{}]", hex_slice_n(&resp, 10)));
            if chosen.is_none() && resp.len() >= 7 {
                let raw_pct = resp[4];
                let status = resp[6];
                let pct = if raw_pct == 0 && status == 3 {
                    100
                } else {
                    raw_pct.min(100)
                };
                if pct > 0 || status != 0 {
                    chosen = Some(BatteryReading {
                        percent: pct,
                        charging: matches!(status, 1..=4),
                    });
                }
            }
        }
    }

    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1001) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 0, &[], 180) {
            if resp.len() >= 7 {
                let mv = u16::from_be_bytes([resp[4], resp[5]]);
                let flags = resp[6];
                notes.push(format!(
                    "0x1001=mv:{} flags:0x{:02X} raw=[{}]",
                    mv,
                    flags,
                    hex_slice_n(&resp, 10)
                ));
                if chosen.is_none() && (2500..=5000).contains(&mv) {
                    chosen = Some(BatteryReading {
                        percent: voltage_to_percent(mv),
                        charging: (flags & 0x80) != 0,
                    });
                }
            }
        }
    }

    (chosen, notes.join("; "))
}

fn read_hidpp10_battery(
    device: &hidapi::HidDevice,
    dev_idx: u8,
) -> (Option<BatteryReading>, String) {
    for (reg, is_mileage) in [(0x0Du8, true), (0x07u8, false)] {
        drain_input(device);
        let req = [0x10, dev_idx, 0x81, reg, 0x00, 0x00, 0x00];
        if device.write(&req).is_err() {
            continue;
        }
        let deadline = Instant::now() + Duration::from_millis(120);
        let mut buf = [0u8; 32];
        while Instant::now() < deadline {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .max(1) as i32;
            let Ok(len) = device.read_timeout(&mut buf, rem) else {
                break;
            };
            if len == 0 {
                break;
            }
            if len >= 7 && buf[0] == 0x10 && buf[1] == dev_idx && buf[2] == 0x8F {
                break;
            }
            if len >= 7 && buf[0] == 0x10 && buf[1] == dev_idx && buf[2] == 0x81 && buf[3] == reg {
                if is_mileage {
                    let pct = buf[4].min(100);
                    if pct > 0 {
                        return (
                            Some(BatteryReading {
                                percent: pct,
                                charging: matches!(buf[6], 1..=3),
                            }),
                            format!("hidpp10_0x0D=[{}]", hex_slice_n(&buf[..len], 10)),
                        );
                    }
                } else {
                    let pct = match buf[4] {
                        1 => 5,
                        3 => 20,
                        5 => 50,
                        7 => 90,
                        _ => continue,
                    };
                    return (
                        Some(BatteryReading {
                            percent: pct,
                            charging: matches!(buf[5], 0x21..=0x25),
                        }),
                        format!("hidpp10_0x07=[{}]", hex_slice_n(&buf[..len], 10)),
                    );
                }
            }
        }
    }
    (None, String::new())
}

fn classify_hidpp_device(
    device: &hidapi::HidDevice,
    dev_idx: u8,
    usage_page: u16,
    name_lower: &str,
) -> Option<DeviceKind> {
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x0005) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 2, &[], 140) {
            if resp.len() >= 5 {
                return match resp[4] {
                    0 | 2 => Some(DeviceKind::Keyboard),
                    3 | 5 => Some(DeviceKind::Mouse),
                    8 => Some(DeviceKind::Headset),
                    _ => None,
                };
            }
        }
    }

    if usage_page == 0xFF43 {
        return Some(DeviceKind::Headset);
    }

    let is_headset = [
        "headset", "headphone", "earphone", "audio", "g435", "g533", "g535", "g733", "g933",
        "g935", "astro", "a50", "a30", "a20", "zone", "h600", "h800", "h820", "pro x wireless",
        "pro x 2",
    ]
    .iter()
    .any(|kw| name_lower.contains(kw));
    if is_headset {
        return Some(DeviceKind::Headset);
    }

    let is_keyboard = [
        "keyboard", "клав", "g915", "g715", "g613", "g515", "mx keys", "k380", "k400", "k780",
        "ergo k", "pop keys",
    ]
    .iter()
    .any(|kw| name_lower.contains(kw));
    if is_keyboard {
        return Some(DeviceKind::Keyboard);
    }

    Some(DeviceKind::Mouse)
}

fn poll_logitech_hid(api: &hidapi::HidApi) -> (Vec<DeviceEntry>, String) {
    let mut results = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_other_vendors = HashSet::new();
    let mut debug = String::new();

    for dev_info in api.device_list() {
        let vid = dev_info.vendor_id();
        let pid = dev_info.product_id();
        let up = dev_info.usage_page();
        let prod = dev_info.product_string().unwrap_or("").trim().to_string();
        let prod_lower = prod.to_lowercase();

        if vid != 0x046D {
            if !matches!(vid, 0x3554 | 0x373B)
                && !is_vxe_name(&prod_lower)
                && up >= 0xFF00
                && !prod.is_empty()
            {
                let tag = format!("Other HID: {:04X}:{:04X} up=0x{:04X} \"{}\"", vid, pid, up, prod);
                if seen_other_vendors.insert(tag.clone()) {
                    debug.push_str(&tag);
                    debug.push('\n');
                }
            }
            continue;
        }

        if !matches!(up, 0xFF00 | 0xFF43 | 0xFF01 | 0xFF02) {
            continue;
        }
        let Ok(device) = dev_info.open_device(api) else {
            continue;
        };
        let _ = device.set_blocking_mode(false);

        let raw_path = dev_info.path().to_string_lossy().to_string();
        let receiver_tag = dongle_instance_key(&raw_path);

        let mut found_on_receiver = false;
        let slots: [u8; 7] = [1, 2, 3, 4, 5, 6, 0xFF];
        for dev_idx in slots {
            if dev_idx == 0xFF && found_on_receiver {
                break;
            }

            let is_hidpp2 = hidpp_call(&device, dev_idx, 0x00, 1, &[0x00, 0x00, 0xAA], 100).is_some();
            let (bat_opt, note) = if is_hidpp2 {
                read_hidpp_battery(&device, dev_idx)
            } else {
                read_hidpp10_battery(&device, dev_idx)
            };

            let Some(bat) = bat_opt else {
                continue;
            };
            found_on_receiver = true;

            let unit_id = if is_hidpp2 {
                read_hidpp_unit_id(&device, dev_idx)
            } else {
                0
            };
            let unique_id = if unit_id != 0 {
                format!("logi_uid:{:08X}", unit_id)
            } else {
                format!("logi:{:04X}:{:04X}:{}:{}", vid, pid, receiver_tag, dev_idx)
            };

            if !seen_ids.insert(unique_id.clone()) {
                continue;
            }

            let dev_name = if is_hidpp2 {
                read_hidpp_name(&device, dev_idx).unwrap_or_else(|| prod.clone())
            } else {
                prod.clone()
            };
            let name_lower = dev_name.to_lowercase();

            let Some(kind) = classify_hidpp_device(&device, dev_idx, up, &name_lower) else {
                debug.push_str(&format!(
                    "Ignored Logitech: {:04X}:{:04X} idx={} \"{}\" {} ({})\n",
                    vid, pid, dev_idx, dev_name, unique_id, note
                ));
                continue;
            };

            debug.push_str(&format!(
                "Logitech {:?}: {:04X}:{:04X} up=0x{:04X} idx={} \"{}\" -> {}% chg={} id={} [{}]\n",
                kind, vid, pid, up, dev_idx, dev_name, bat.percent, bat.charging, unique_id, note
            ));

            results.push(DeviceEntry {
                id: unique_id,
                kind,
                name: dev_name,
                reading: Some(bat),
                container_id: None,
                vid_pid: Some(format!("{:04X}:{:04X}", vid, pid)),
                missed_polls: 0,
            });
        }
    }

    if debug.is_empty() {
        debug.push_str("(no HID++ battery devices answered)\n");
    }

    (results, debug)
}

fn poll_hid_devices() -> (Vec<DeviceEntry>, String) {
    let Ok(api) = hidapi::HidApi::new() else {
        return (Vec::new(), "HidApi::new() failed\n".to_string());
    };

    let (mut logi_res, logi_dbg) = poll_logitech_hid(&api);
    let (vxe_res, vxe_dbg) = poll_vxe_hid(&api);

    logi_res.extend(vxe_res);

    let mut debug = String::new();
    debug.push_str("--- Logitech HID++ ---\n");
    debug.push_str(&logi_dbg);
    debug.push_str("--- VXE / Compx HID ---\n");
    debug.push_str(&vxe_dbg);

    (logi_res, debug)
}