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
    /// None = проводное устройство (без процентов и без полоски)
    reading: Option<BatteryReading>,
    container_id: Option<String>,
    vid_pid: Option<String>,
    missed_polls: u8,
}

fn model_tokens_with_digits(name: &str) -> HashSet<String> {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| {
            tok.len() >= 3
                && tok.chars().any(|c| c.is_ascii_digit())
                && tok.chars().any(|c| c.is_ascii_alphabetic())
        })
        .map(|s| s.to_string())
        .collect()
}

fn is_duplicate_device(hid: &DeviceEntry, bt: &DeviceEntry) -> bool {
    if hid.kind != bt.kind {
        return false;
    }
    let h = hid.name.trim().to_lowercase();
    let b = bt.name.trim().to_lowercase();
    if !b.is_empty() && h == b {
        return true;
    }
    if hid.kind == DeviceKind::Headset {
        let h_toks = model_tokens_with_digits(&h);
        let b_toks = model_tokens_with_digits(&b);
        return h_toks.iter().any(|t| b_toks.contains(t));
    }
    false
}

#[derive(Default)]
struct SharedState {
    hid_devices: HashMap<String, DeviceEntry>,
    bt_devices: HashMap<String, DeviceEntry>,
    wired_devices: HashMap<String, DeviceEntry>,
    known_wireless_vps: HashSet<String>,
    hid_debug: String,
    pnp_debug: String,
    last_written_debug: String,
}

impl SharedState {
    fn update_bucket(
        bucket: &mut HashMap<String, DeviceEntry>,
        fresh: Vec<DeviceEntry>,
        max_missed: u8,
    ) {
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
                entry.missed_polls < max_missed
            }
        });
    }

    fn merged_devices(&self) -> Vec<DeviceEntry> {
        let mut list: Vec<DeviceEntry> = self.hid_devices.values().cloned().collect();

        // Добавляем Bluetooth-устройства без дублирования с живыми HID++ (включая G435 Wireless / Bluetooth)
        for bt in self.bt_devices.values() {
            let dup = list.iter().any(|h| is_duplicate_device(h, bt));
            if !dup {
                list.push(bt.clone());
            }
        }

        // Собираем все беспроводные ContainerId и VID:PID (включая спящие донглы!)
        let mut wireless_cids: HashSet<String> = HashSet::new();
        let mut wireless_vps: HashSet<String> = self.known_wireless_vps.clone();
        for d in &list {
            if let Some(cid) = &d.container_id {
                if !cid.is_empty() {
                    wireless_cids.insert(cid.clone());
                }
            }
            if let Some(vp) = &d.vid_pid {
                if !vp.is_empty() {
                    wireless_vps.insert(vp.to_uppercase());
                }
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
                let vp_u = vp.to_uppercase();
                if wireless_vps.contains(&vp_u) {
                    continue;
                }
            }
            // Если уже есть беспроводные наушники с тем же названием/моделью — не дублируем проводными
            if w.kind == DeviceKind::Headset
                && list.iter().any(|d| d.kind == DeviceKind::Headset && is_duplicate_device(d, &w))
            {
                continue;
            }
            list.push(w);
        }

        // Порядок: мышь, клавиатура, наушники -> сначала беспроводные с %, потом проводные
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
        report.push_str("=== Known Wireless Dongle VID:PID ===\n");
        let mut vps: Vec<&String> = self.known_wireless_vps.iter().collect();
        vps.sort();
        for vp in vps {
            report.push_str(&format!("- {}\n", vp));
        }

        report.push_str("\n=== Logitech / VXE / USB HID Scan ===\n");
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
        let w = if d.reading.is_none() {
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

#[cfg(windows)]
fn close_previous_instance() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowThreadProcessId, IsWindow, PostMessageW, WM_CLOSE,
    };

    let title_w: Vec<u16> = "LogiBatteryWidget\0".encode_utf16().collect();
    let my_pid = std::process::id();

    for _ in 0..3 {
        unsafe {
            let old_hwnd = FindWindowW(std::ptr::null(), title_w.as_ptr());
            if old_hwnd.is_null() || IsWindow(old_hwnd) == 0 {
                break;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(old_hwnd, &mut pid);
            if pid == 0 || pid == my_pid {
                break;
            }

            PostMessageW(old_hwnd, WM_CLOSE, 0, 0);
            let mut closed = false;
            for _ in 0..6 {
                thread::sleep(Duration::from_millis(100));
                if IsWindow(old_hwnd) == 0 {
                    closed = true;
                    break;
                }
            }
            if !closed {
                let mut kill = Command::new("taskkill");
                kill.args(["/F", "/PID", &pid.to_string()]);
                kill.creation_flags(0x08000000); // CREATE_NO_WINDOW
                let _ = kill.output();
                thread::sleep(Duration::from_millis(150));
            }
        }
    }
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    {
        close_previous_instance();
        enable_autostart();
    }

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

            // Поток 1: Logitech HID++ и VXE / Compx 2.4 ГГц — каждые 3 секунды
            {
                let st = Arc::clone(&state);
                let cnt = Arc::clone(&active_count);
                let tw = Arc::clone(&target_w_bits);
                let ctx_hid = ctx.clone();
                thread::spawn(move || loop {
                    let (fresh, dongle_vps, debug_text) = poll_hid_devices();
                    let (count, logical_w) = {
                        let mut guard = st.lock().unwrap();
                        guard.known_wireless_vps.extend(dongle_vps);
                        SharedState::update_bucket(&mut guard.hid_devices, fresh, 3);
                        guard.hid_debug = debug_text;
                        guard.maybe_write_debug_log();
                        let merged = guard.merged_devices();
                        let (_, w) = calc_device_layout(&merged);
                        (merged.len(), w)
                    };
                    tw.store(logical_w.to_bits(), Ordering::Relaxed);
                    cnt.store(count, Ordering::Relaxed);
                    ctx_hid.request_repaint();
                    thread::sleep(Duration::from_secs(3));
                });
            }

            // Поток 2: Bluetooth + проводные мышки и наушники — каждые 4 секунды
            {
                let st = Arc::clone(&state);
                let cnt = Arc::clone(&active_count);
                let tw = Arc::clone(&target_w_bits);
                let ctx_bt = ctx.clone();
                thread::spawn(move || loop {
                    if let Some((bt_fresh, wired_fresh, debug_text)) = poll_windows_pnp_devices() {
                        let (count, logical_w) = {
                            let mut guard = st.lock().unwrap();
                            SharedState::update_bucket(&mut guard.bt_devices, bt_fresh, 2);
                            SharedState::update_bucket(&mut guard.wired_devices, wired_fresh, 2);
                            guard.pnp_debug = debug_text;
                            guard.maybe_write_debug_log();
                            let merged = guard.merged_devices();
                            let (_, w) = calc_device_layout(&merged);
                            (merged.len(), w)
                        };
                        tw.store(logical_w.to_bits(), Ordering::Relaxed);
                        cnt.store(count, Ordering::Relaxed);
                        ctx_bt.request_repaint();
                    }
                    thread::sleep(Duration::from_secs(4));
                });
            }

            // Поток 3: Сторож окна Win32 — плавное удержание поверх панели задач без мигания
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
        while !cur.is_null() && steps < 1200 {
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
        EnumChildWindows, FindWindowExW, FindWindowW, GetSystemMetrics, GetWindowLongW,
        GetWindowRect, IsWindow, IsWindowVisible, SetWindowDisplayAffinity, SetWindowLongW,
        SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SM_CXSCREEN,
        SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SW_HIDE, WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    let title_w: Vec<u16> = "LogiBatteryWidget\0".encode_utf16().collect();
    let tray_class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    let notify_class: Vec<u16> = "TrayNotifyWnd\0".encode_utf16().collect();

    let saved_hwnd = AtomicIsize::new(0);
    let mut configured_for: isize = 0;
    let mut attached_tray: isize = 0;
    let mut behind_streak: u32 = 0;
    let mut empty_streak: u32 = 0;
    let mut last_hard_reset: Option<Instant> = None;
    let mut last_good_pos: Option<(i32, i32)> = None;

    loop {
        thread::sleep(Duration::from_millis(100));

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
                empty_streak = empty_streak.saturating_add(1);
                if empty_streak >= 5 && IsWindowVisible(hwnd) != 0 {
                    ShowWindow(hwnd, SW_HIDE);
                }
                behind_streak = 0;
                continue;
            }
            empty_streak = 0;

            let ppp = f32::from_bits(ppp_bits.load(Ordering::Relaxed)).clamp(1.0, 3.0);
            let logical_w = f32::from_bits(target_w_bits.load(Ordering::Relaxed)).clamp(48.0, 700.0);
            let w = (logical_w * ppp).round() as i32;
            let h = (LOGICAL_H * ppp).round() as i32;
            let gap = (8.0_f32 * ppp).round() as i32;

            let mut computed_pos: Option<(i32, i32)> = None;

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
                        let tx = (scan.min_left - w - gap).max(if has_tray_r {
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
                        let ty = row_top + (row_h - h) / 2;
                        if tx >= 0 && ty >= 0 {
                            computed_pos = Some((tx, ty));
                        }
                    }
                }
            }

            let (target_x, target_y) = if let Some(pos) = computed_pos {
                last_good_pos = Some(pos);
                pos
            } else if let Some(pos) = last_good_pos {
                pos
            } else {
                (
                    GetSystemMetrics(SM_CXSCREEN) - w - gap,
                    GetSystemMetrics(SM_CYSCREEN) - h - (7.0_f32 * ppp).round() as i32,
                )
            };

            let mut cur_r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let pos_changed = GetWindowRect(hwnd, &mut cur_r) == 0
                || (cur_r.left - target_x).abs() > 1
                || (cur_r.top - target_y).abs() > 1
                || ((cur_r.right - cur_r.left) - w).abs() > 1
                || ((cur_r.bottom - cur_r.top) - h).abs() > 1;

            let hidden = IsWindowVisible(hwnd) == 0;
            let behind_tray = !tray.is_null() && !is_window_above_tray(hwnd, tray);

            if behind_tray {
                behind_streak = behind_streak.saturating_add(1);
                let cooldown_ok =
                    last_hard_reset.map_or(true, |t| t.elapsed() >= Duration::from_secs(3));
                if behind_streak >= 10 && cooldown_ok {
                    SetWindowPos(
                        hwnd,
                        HWND_NOTOPMOST,
                        target_x,
                        target_y,
                        w,
                        h,
                        SWP_NOACTIVATE,
                    );
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        target_x,
                        target_y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    last_hard_reset = Some(Instant::now());
                    behind_streak = 0;
                } else {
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
    painter.line_segment([egui::pos2(px, cy), egui::pos2(px + 3.8, cy)], stroke);
    painter.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(px + 7.2, cy), egui::vec2(6.8, 6.2)),
        1.4_f32,
        stroke,
    );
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
        draw_wired_plug_icon(
            painter,
            slot_x + 20.5,
            cy,
            egui::Color32::from_rgb(210, 210, 215),
        );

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
        self.target_w_bits
            .store(logical_w.to_bits(), Ordering::Relaxed);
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

/// Возвращает None при ошибке PowerShell, чтобы не затирать текущие устройства и не мигать
fn poll_windows_pnp_devices() -> Option<(Vec<DeviceEntry>, Vec<DeviceEntry>, String)> {
    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$batKey = '{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2'
$cidKey = '{8C7ED206-3F8A-4827-B3AB-AE9E1FAEFC6C} 2'
$busDescKey = '{540B947E-8B40-45BC-A8A2-6A0B894CBDA2} 4'
$parentKey = '{4340A6C5-93FA-4706-972C-7B648008A5A7} 8'
$connGuidKey = '{83DA6326-97A6-4088-9453-A1923F573B29} 15'

$knownDongleVps = @{
    '046D:C52B'=$true; '046D:C52F'=$true; '046D:C531'=$true; '046D:C532'=$true;
    '046D:C534'=$true; '046D:C537'=$true; '046D:C539'=$true; '046D:C53F'=$true;
    '046D:C541'=$true; '046D:C545'=$true; '046D:C547'=$true; '046D:C548'=$true;
    '046D:C54D'=$true; '046D:C54F'=$true;
    '3554:F58E'=$true; '3554:F58A'=$true; '3554:F503'=$true; '3554:F505'=$true;
    '3554:F524'=$true; '3554:F5F7'=$true; '3554:FB3E'=$true;
    '373B:1085'=$true; '373B:104D'=$true; '373B:1040'=$true; '373B:1031'=$true;
    '373B:11D9'=$true; '373B:1216'=$true; '373B:124F'=$true; '373B:1155'=$true;
    '3710:5406'=$true;
}

$all = @(Get-PnpDevice -PresentOnly -Status OK -ErrorAction SilentlyContinue)
if ($all.Count -eq 0) { exit 1 }

$devById = @{}
foreach ($d in $all) {
    if ($d.InstanceId) { $devById[$d.InstanceId.ToUpper()] = $d }
}

$cidCache = @{}
$connCache = @{}
$parentCache = @{}
$descCache = @{}

function Get-Cid($instId) {
    if (-not $instId) { return '' }
    $k = $instId.ToUpper()
    if ($cidCache.ContainsKey($k)) { return $cidCache[$k] }
    $p = Get-PnpDeviceProperty -InstanceId $instId -KeyName $cidKey -ErrorAction SilentlyContinue
    $res = ''
    if ($p -and $p.Data) {
        $s = "$($p.Data)".Trim('{}').ToLower()
        if ($s -and $s -ne '00000000-0000-0000-0000-000000000000') { $res = $s }
    }
    $cidCache[$k] = $res
    return $res
}

function Get-IsConnected($instId) {
    if (-not $instId) { return $null }
    $k = $instId.ToUpper()
    if ($connCache.ContainsKey($k)) { return $connCache[$k] }
    $p = Get-PnpDeviceProperty -InstanceId $instId -KeyName 'DEVPKEY_Device_IsConnected' -ErrorAction SilentlyContinue
    if (-not $p -or $null -eq $p.Data) {
        $p = Get-PnpDeviceProperty -InstanceId $instId -KeyName $connGuidKey -ErrorAction SilentlyContinue
    }
    $val = $null
    if ($p -and $null -ne $p.Data) { $val = [bool]$p.Data }
    $connCache[$k] = $val
    return $val
}

function Get-ParentId($instId) {
    if (-not $instId) { return '' }
    $k = $instId.ToUpper()
    if ($parentCache.ContainsKey($k)) { return $parentCache[$k] }
    $p = Get-PnpDeviceProperty -InstanceId $instId -KeyName $parentKey -ErrorAction SilentlyContinue
    $res = if ($p -and $p.Data) { "$($p.Data)" } else { '' }
    $parentCache[$k] = $res
    return $res
}

function Get-BusDesc($instId) {
    if (-not $instId) { return '' }
    $k = $instId.ToUpper()
    if ($descCache.ContainsKey($k)) { return $descCache[$k] }
    $p = Get-PnpDeviceProperty -InstanceId $instId -KeyName $busDescKey -ErrorAction SilentlyContinue
    $res = if ($p -and $p.Data) { ("$($p.Data)") -replace '\|', ' ' } else { '' }
    $descCache[$k] = $res
    return $res
}

function Get-VidPid($s) {
    if ($s -match '(?i)VID_([0-9A-F]{4})&PID_([0-9A-F]{4})') {
        return "$($Matches[1].ToUpper()):$($Matches[2].ToUpper())"
    }
    return ''
}

function Get-UsbDeviceInfo($instId) {
    $cur = $instId
    $usbKey = ''
    $fallbackUsb = ''
    $names = @()
    $bestDisplay = ''
    for ($i = 0; $i -lt 5; $i++) {
        if (-not $cur) { break }
        $bd = Get-BusDesc $cur
        if ($bd) {
            $names += $bd
            if (-not $bestDisplay) { $bestDisplay = $bd }
        }
        $cu = $cur.ToUpper()
        if ($devById.ContainsKey($cu)) {
            $fn = ("$($devById[$cu].FriendlyName)") -replace '\|', ' '
            if ($fn) { $names += $fn }
        }
        if ($cu -match '^USB\\VID_[0-9A-F]{4}&PID_[0-9A-F]{4}') {
            if ($cu -notmatch '&MI_[0-9A-F]{2}') {
                $usbKey = $cu
                break
            } elseif (-not $fallbackUsb) {
                $fallbackUsb = $cu
            }
        }
        $nxt = Get-ParentId $cur
        if (-not $nxt -or $nxt -match '^(?i)(ACPI\\|PCI\\|USB\\ROOT_HUB|HTREE\\)') { break }
        $cur = $nxt
    }
    if (-not $usbKey) { $usbKey = $fallbackUsb }
    return [PSCustomObject]@{
        UsbKey = $usbKey
        Names = ($names | Select-Object -Unique) -join ' | '
        Display = $bestDisplay
    }
}

$btDevConnCids = @{}
$btDevDisconnCids = @{}
$mouseCids = @{}
$endpointCids = @{}
$kbdCids = @{}
$kbdUsbKeys = @{}
$usbMediaCids = @{}
$candidates = @()

foreach ($d in $all) {
    $id = $d.InstanceId
    if (-not $id) { continue }
    $cls = $d.Class

    if ($id -match '^(?i)(BTHENUM|BTHLE)\\DEV_') {
        $c = Get-Cid $id
        if ($c) {
            $cn = Get-IsConnected $id
            if ($cn -eq $true) { $btDevConnCids[$c] = $true }
            elseif ($cn -eq $false) { $btDevDisconnCids[$c] = $true }
        }
    }

    if ($cls -eq 'Mouse') {
        $c = Get-Cid $id
        if ($c) { $mouseCids[$c] = $true }
    } elseif ($cls -eq 'MEDIA') {
        $c = Get-Cid $id
        if ($c -and $id -match '^USB\\') {
            $usbMediaCids[$c] = Get-VidPid $id
        }
    } elseif ($cls -eq 'AudioEndpoint') {
        $c = Get-Cid $id
        if ($c) { $endpointCids[$c] = $true }
    } elseif ($cls -eq 'Keyboard') {
        $c = Get-Cid $id
        if ($c) { $kbdCids[$c] = $true }
        if ($id -match '^HID\\') {
            $ku = Get-UsbDeviceInfo $id
            if ($ku.UsbKey) { $kbdUsbKeys[$ku.UsbKey] = $true }
        }
    }

    if ($id -match '^(?i)(BTHENUM|BTHLE|HID\\)') {
        $p = Get-PnpDeviceProperty -InstanceId $id -KeyName $batKey -ErrorAction SilentlyContinue
        if ($p -and $null -ne $p.Data) {
            $pct = [int]$p.Data
            if ($pct -ge 0 -and $pct -le 100) {
                $cid = Get-Cid $id
                $conn = Get-IsConnected $id
                $candidates += [PSCustomObject]@{
                    Name = ("$($d.FriendlyName)") -replace '\|', ' '
                    Pct = $pct
                    Id = $id
                    Cid = $cid
                    Vp = Get-VidPid $id
                    Conn = $conn
                }
            }
        }
    }
}

# 1. Беспроводные устройства с батареей (мягкая проверка без отсечения наушников из-за разных ContainerId)
$batCandidates = @()
foreach ($c in $candidates) {
    $hasCid = [bool]$c.Cid
    $isBt = $c.Id -match '^(?i)(BTHENUM|BTHLE)'
    $connText = if ($null -eq $c.Conn) { 'null' } else { "$($c.Conn)" }

    if ($isBt) {
        if ($hasCid -and $btDevDisconnCids.ContainsKey($c.Cid)) {
            Write-Output "SKIP_BAT|dev_disconnected|$($c.Pct)|$($c.Name)|conn=$connText|$($c.Id)"
            continue
        }
        if ($null -ne $c.Conn -and -not $c.Conn -and -not ($hasCid -and $btDevConnCids.ContainsKey($c.Cid))) {
            Write-Output "SKIP_BAT|node_disconnected|$($c.Pct)|$($c.Name)|conn=$connText|$($c.Id)"
            continue
        }
    }

    $name = $c.Name
    $kind = 'unknown'
    if ($hasCid -and $endpointCids.ContainsKey($c.Cid)) {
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

    if ($kind -eq 'unknown') {
        Write-Output "SKIP_BAT|unknown_kind|$($c.Pct)|$($c.Name)|conn=$connText|$($c.Id)"
        continue
    }

    # Приоритет: живое соединение + BTHLE (шаг 1%) выше HID и выше кэширующего BTHENUM Hands-Free (шаг 10%)
    $score = 0
    if ($c.Conn -eq $true) { $score += 100 }
    elseif ($hasCid -and $btDevConnCids.ContainsKey($c.Cid)) { $score += 60 }
    if ($c.Id -match '^(?i)BTHLE') { $score += 30 }
    elseif ($c.Id -match '^(?i)HID\\') { $score += 20 }
    elseif ($c.Id -match '^(?i)BTHENUM') { $score += 10 }

    $key = if ($hasCid) { "bt:$($c.Cid):$kind" } else { "bt:$($c.Id)" }
    Write-Output "BAT_CAND|$key|$kind|$($c.Pct)|score=$score|conn=$connText|$name|$($c.Id)"
    $batCandidates += [PSCustomObject]@{
        Key = $key
        Kind = $kind
        Pct = $c.Pct
        Name = $name
        Cid = $c.Cid
        Vp = $c.Vp
        Score = $score
        ConnText = $connText
        Id = $c.Id
    }
}

$activeBtBatCids = @{}
foreach ($grp in ($batCandidates | Group-Object -Property Key)) {
    $winner = @($grp.Group | Sort-Object -Property @{Expression={$_.Score}; Descending=$true})[0]
    if ($winner.Cid) { $activeBtBatCids[$winner.Cid] = $true }
    Write-Output "BAT|$($winner.Key)|$($winner.Kind)|$($winner.Pct)|$($winner.Name)|$($winner.Cid)|$($winner.Vp)|score=$($winner.Score)|conn=$($winner.ConnText)|$($winner.Id)"
}

# 2. Проводные мышки (без процентов) — с подъёмом к USB-родителю и исключением всех беспроводных
$seenWired = @{}
foreach ($d in $all) {
    if ($d.Class -ne 'Mouse') { continue }
    $id = $d.InstanceId
    if (-not $id -or $id -notmatch '^HID\\') { continue }
    $cid = Get-Cid $id
    $vp = Get-VidPid $id
    $name = ("$($d.FriendlyName)") -replace '\|', ' '
    $u = Get-UsbDeviceInfo $id
    $combined = "$name $($u.Names)"

    Write-Output "MOUSE_RAW|$vp|$($u.UsbKey)|$cid|$($u.Names)|$name"

    if ($id -match '(?i)(00001124|00001812|BTHENUM|BTHLE)') { continue }
    if ($cid -and ($activeBtBatCids.ContainsKey($cid) -or $btDevConnCids.ContainsKey($cid))) { continue }
    if ($vp -and $knownDongleVps.ContainsKey($vp)) { continue }
    if (-not $u.UsbKey -and (-not $cid -or $combined -match '(?i)virtual|logi_g|rzdev')) { continue }

    if ($combined -match '(?i)touchpad|trackpad|synaptics|elan|alps|virtual|виртуальн|remote desktop|\brdp\b') { continue }
    if ($combined -match '(?i)receiver|dongle|unifying|\bbolt\b|lightspeed|slipstream|hyperpolling|nano|2\.4g|2\.4 g|wireless|беспровод|приемник|приёмник|ресивер|base station|nearlink|charging dock') { continue }

    $sharesKeyboard = ($cid -and $kbdCids.ContainsKey($cid)) -or ($u.UsbKey -and $kbdUsbKeys.ContainsKey($u.UsbKey))
    if ($sharesKeyboard -and $combined -notmatch '(?i)\bmouse\b|мыш') { continue }

    $display = if ($u.Display) { $u.Display } else { $name }
    $key = if ($u.UsbKey) { "wired:$($u.UsbKey):mouse" } elseif ($cid) { "wired:$cid:mouse" } elseif ($vp) { "wired:vp:$vp:mouse" } else { "wired:$id" }
    if ($seenWired.ContainsKey($key)) { continue }
    $seenWired[$key] = $true
    Write-Output "WIRED|$key|mouse|$display|$cid|$vp"
}

# 3. Проводные наушники и гарнитуры (USB и 3.5 мм, без процентов)
foreach ($d in $all) {
    if ($d.Class -ne 'AudioEndpoint') { continue }
    $id = $d.InstanceId
    if (-not $id -or $id -notmatch '^SWD\\MMDEVAPI\\\{0\.0\.0\.') { continue }
    $cid = Get-Cid $id
    $isUsbAudio = ($cid -and $usbMediaCids.ContainsKey($cid))
    $vp = if ($isUsbAudio) { $usbMediaCids[$cid] } else { '' }
    $name = ("$($d.FriendlyName)") -replace '\|', ' '

    Write-Output "AUDIO_RAW|$vp|$cid|$name"

    if ($cid -and ($activeBtBatCids.ContainsKey($cid) -or $btDevConnCids.ContainsKey($cid))) { continue }
    if ($name -match '(?i)bluetooth|hands-free|airpods|buds|hdmi|displayport|\bdp\b|nvidia|amd\b|radeon|intel\(r\) display|digital|optical|spdif|s/pdif|monitor|монитор|\btv\b|телевизор|steam streaming|voicemeeter|vb-audio|cable|virtual|виртуальн|oculus|meta quest|stereo mix|стерео') { continue }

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

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut bt_results = Vec::new();
    let mut wired_results = Vec::new();
    let mut debug = String::new();

    if text.trim().is_empty() {
        debug.push_str("(no active Bluetooth or wired entries)\n");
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
                let vp = parts.next().unwrap_or("").trim().to_uppercase();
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
                let vp = parts.next().unwrap_or("").trim().to_uppercase();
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

    Some((bt_results, wired_results, debug))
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
    if buf.len() < 17 || buf[0] != 0x08 || buf[1] != 0x04 || buf[2] != 0x00 {
        return None;
    }
    if buf[16] != compx_checksum(&buf[..16]) || buf[7] > 1 {
        return None;
    }
    let raw_pct = buf[6];
    let mv = u16::from_be_bytes([buf[8], buf[9]]);
    let pct = if raw_pct > 0 && raw_pct <= 100 {
        raw_pct
    } else if (2500..=5000).contains(&mv) {
        voltage_to_percent(mv)
    } else if buf[7] == 1 && raw_pct == 0 {
        0
    } else {
        return None;
    };
    Some(BatteryReading {
        percent: pct,
        charging: buf[7] == 1,
    })
}

fn is_vxe_name(lower: &str) -> bool {
    ["vxe", "vgn", "atk", "dragonfly", "r1 se", "mad r", "scyrox", "zaopin"]
        .iter()
        .any(|kw| lower.contains(kw))
}

fn is_vxe_dongle_pid(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (0x3554, 0xF58E | 0xF58A | 0xF503 | 0xF505 | 0xF524 | 0xF5F7 | 0xFB3E)
            | (0x373B, 0x1085 | 0x104D | 0x1040 | 0x1031 | 0x11D9 | 0x1216 | 0x124F | 0x1155)
            | (0x3710, 0x5406)
    )
}

fn is_vxe_wired_pid(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (0x3554, 0xF58F | 0xF58C | 0xF502 | 0xF526 | 0xF5F6 | 0xFB3D)
            | (0x373B, 0x103F | 0x104C | 0x102E | 0x11B6 | 0x1154)
    )
}

fn is_logitech_receiver_pid(pid: u16) -> bool {
    matches!(
        pid,
        0xC52B | 0xC52F | 0xC531 | 0xC532 | 0xC534 | 0xC537 | 0xC539 | 0xC53F | 0xC541 | 0xC545
            | 0xC547 | 0xC548 | 0xC54D | 0xC54F
    )
}

fn poll_vxe_hid(api: &hidapi::HidApi) -> (Vec<DeviceEntry>, HashSet<String>, String) {
    let mut results = Vec::new();
    let mut dongle_vps = HashSet::new();
    let mut seen_ids = HashSet::new();
    let mut logged_candidates = HashSet::new();
    let mut debug = String::new();

    let mut candidates: Vec<(u8, &hidapi::DeviceInfo)> = Vec::new();
    for dev_info in api.device_list() {
        let vid = dev_info.vendor_id();
        let pid = dev_info.product_id();
        let up = dev_info.usage_page();
        let usage = dev_info.usage();
        if vid == 0x046D || up < 0xFF00 {
            continue;
        }

        let prod = dev_info.product_string().unwrap_or("").trim().to_string();
        let prod_lower = prod.to_lowercase();
        let is_known_vid = matches!(vid, 0x3554 | 0x373B | 0x3710 | 0x260D);
        if !is_known_vid && !is_vxe_name(&prod_lower) {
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

        let looks_like_dongle = is_vxe_dongle_pid(vid, pid)
            || (!is_vxe_wired_pid(vid, pid)
                && (prod_lower.contains("receiver")
                    || prod_lower.contains("dongle")
                    || prod_lower.contains("2.4g")
                    || prod_lower.contains("wireless")));
        if looks_like_dongle {
            dongle_vps.insert(format!("{:04X}:{:04X}", vid, pid));
        }

        let rank = if up == 0xFF02 && usage == 0x0002 {
            0
        } else if up == 0xFF02 {
            1
        } else if up == 0xFF05 {
            2
        } else {
            3
        };
        candidates.push((rank, dev_info));
    }
    candidates.sort_by_key(|(rank, _)| *rank);

    let mut req = [0u8; 17];
    req[0] = 0x08;
    req[1] = 0x04;
    req[16] = compx_checksum(&req[..16]);

    for (_, dev_info) in candidates {
        let vid = dev_info.vendor_id();
        let pid = dev_info.product_id();
        let up = dev_info.usage_page();
        let usage = dev_info.usage();
        let prod = dev_info.product_string().unwrap_or("").trim().to_string();

        let raw_path = dev_info.path().to_string_lossy().to_string();
        let unique_id = format!("vxe:{:04X}:{:04X}:{}", vid, pid, dongle_instance_key(&raw_path));
        if seen_ids.contains(&unique_id) {
            continue;
        }

        let Ok(device) = dev_info.open_device(api) else {
            continue;
        };
        let _ = device.set_blocking_mode(false);

        let mut found_reading: Option<BatteryReading> = None;

        for attempt in 0..2 {
            drain_input(&device);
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
                            "VXE reply try={} {:04X}:{:04X} up=0x{:04X}:0x{:02X} len={} chk={} raw=[{}]\n",
                            attempt + 1,
                            vid,
                            pid,
                            up,
                            usage,
                            len,
                            chk_ok,
                            hex_slice_n(&buf[..len], 17)
                        ));
                        found_reading = parse_compx_battery(&buf[..len]);
                        break;
                    }
                }
            }
            if found_reading.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        if found_reading.is_none() && device.send_feature_report(&req).is_ok() {
            thread::sleep(Duration::from_millis(25));
            let mut fbuf = [0u8; 17];
            fbuf[0] = 0x08;
            if let Ok(len) = device.get_feature_report(&mut fbuf) {
                if len >= 8 && fbuf[0] == 0x08 && fbuf[1] == 0x04 {
                    let chk_ok = len >= 17 && fbuf[16] == compx_checksum(&fbuf[..16]);
                    debug.push_str(&format!(
                        "VXE feature {:04X}:{:04X} up=0x{:04X}:0x{:02X} len={} chk={} raw=[{}]\n",
                        vid,
                        pid,
                        up,
                        usage,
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
            let vp = format!("{:04X}:{:04X}", vid, pid);
            dongle_vps.insert(vp.clone());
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
                vid_pid: Some(vp),
                missed_polls: 0,
            });
        } else {
            let tag = format!("{:04X}:{:04X} up=0x{:04X}:0x{:02X} \"{}\"", vid, pid, up, usage, prod);
            if logged_candidates.insert(tag.clone()) {
                debug.push_str(&format!("VXE candidate (no valid 08/04 reply): {}\n", tag));
            }
        }
    }

    if debug.is_empty() {
        debug.push_str("(no VXE/Compx 2.4G or USB candidates found)\n");
    }

    (results, dongle_vps, debug)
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
    let mut coarse_fallback: Option<BatteryReading> = None;
    let mut notes = Vec::new();

    // 1. Unified Battery (0x1004)
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1004) {
        let caps_resp = hidpp_call(device, dev_idx, fidx, 0, &[], 180);
        let caps_has_pct = caps_resp
            .as_ref()
            .map(|c| c.len() < 6 || (c[5] & 0x02) != 0)
            .unwrap_or(true);
        if let Some(c) = &caps_resp {
            notes.push(format!("0x1004_caps=[{}]", hex_slice_n(c, 8)));
        }

        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 1, &[], 180) {
            notes.push(format!(
                "0x1004_st=[{}] pct_cap={}",
                hex_slice_n(&resp, 10),
                caps_has_pct
            ));
            if resp.len() >= 7 {
                let raw_pct = resp[4];
                let level_mask = resp[5];
                let status = resp[6];
                if status <= 3 {
                    let charging = matches!(status, 1..=3);
                    if caps_has_pct {
                        let pct = if raw_pct == 0 && status == 3 {
                            100
                        } else {
                            raw_pct.min(100)
                        };
                        if pct > 0 || charging {
                            chosen = Some(BatteryReading { percent: pct, charging });
                        }
                    } else {
                        let est = match level_mask {
                            m if (m & 0x08) != 0 => 100,
                            m if (m & 0x04) != 0 => 65,
                            m if (m & 0x02) != 0 => 25,
                            m if (m & 0x01) != 0 => 10,
                            _ => 0,
                        };
                        if est > 0 {
                            coarse_fallback = Some(BatteryReading {
                                percent: est,
                                charging,
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Battery Status (0x1000)
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1000) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 0, &[], 180) {
            notes.push(format!("0x1000=[{}]", hex_slice_n(&resp, 10)));
            if chosen.is_none() && resp.len() >= 7 {
                let raw_pct = resp[4];
                let status = resp[6];
                if status <= 4 {
                    let pct = if raw_pct == 0 && status == 3 {
                        100
                    } else {
                        raw_pct.min(100)
                    };
                    if pct > 0 || matches!(status, 1..=4) {
                        chosen = Some(BatteryReading {
                            percent: pct,
                            charging: matches!(status, 1..=4),
                        });
                    }
                }
            }
        }
    }

    // 3. Battery Voltage (0x1001)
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
                let chg_state = flags & 0x07;
                if chosen.is_none() && (2500..=5000).contains(&mv) && chg_state <= 4 {
                    let ext_pwr = (flags & 0x80) != 0;
                    chosen = Some(BatteryReading {
                        percent: voltage_to_percent(mv),
                        charging: ext_pwr && chg_state != 2,
                    });
                }
            }
        }
    }

    if chosen.is_none() {
        chosen = coarse_fallback;
        if chosen.is_some() {
            notes.push("used_coarse_0x1004".to_string());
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

fn poll_logitech_hid(api: &hidapi::HidApi) -> (Vec<DeviceEntry>, HashSet<String>, String) {
    let mut results = Vec::new();
    let mut dongle_vps = HashSet::new();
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
            if !matches!(vid, 0x3554 | 0x373B | 0x3710 | 0x260D)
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

        if is_logitech_receiver_pid(pid) {
            dongle_vps.insert(format!("{:04X}:{:04X}", vid, pid));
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

            let vp = format!("{:04X}:{:04X}", vid, pid);
            dongle_vps.insert(vp.clone());

            debug.push_str(&format!(
                "Logitech {:?}: {} up=0x{:04X} idx={} \"{}\" -> {}% chg={} id={} [{}]\n",
                kind, vp, up, dev_idx, dev_name, bat.percent, bat.charging, unique_id, note
            ));

            results.push(DeviceEntry {
                id: unique_id,
                kind,
                name: dev_name,
                reading: Some(bat),
                container_id: None,
                vid_pid: Some(vp),
                missed_polls: 0,
            });
        }
    }

    if debug.is_empty() {
        debug.push_str("(no HID++ battery devices answered)\n");
    }

    (results, dongle_vps, debug)
}

fn poll_hid_devices() -> (Vec<DeviceEntry>, HashSet<String>, String) {
    let Ok(api) = hidapi::HidApi::new() else {
        return (
            Vec::new(),
            HashSet::new(),
            "HidApi::new() failed\n".to_string(),
        );
    };

    let (mut logi_res, mut dongle_vps, logi_dbg) = poll_logitech_hid(&api);
    let (vxe_res, vxe_vps, vxe_dbg) = poll_vxe_hid(&api);

    logi_res.extend(vxe_res);
    dongle_vps.extend(vxe_vps);

    let mut debug = String::new();
    debug.push_str("--- Logitech HID++ ---\n");
    debug.push_str(&logi_dbg);
    debug.push_str("--- VXE / Compx HID ---\n");
    debug.push_str(&vxe_dbg);

    (logi_res, dongle_vps, debug)
}