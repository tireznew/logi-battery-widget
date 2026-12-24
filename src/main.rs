#![windows_subsystem = "windows"]

use eframe::egui;
use std::process::Command;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Default, Clone, Debug, PartialEq)]
struct DeviceInfo {
    percent: u8,
    charging: bool,
}

#[derive(Default, Clone, Debug)]
struct TrackedDevice {
    info: Option<DeviceInfo>,
    missed_polls: u8,
}

impl TrackedDevice {
    fn update(&mut self, reading: Option<DeviceInfo>) {
        match reading {
            Some(info) => {
                self.info = Some(info);
                self.missed_polls = 0;
            }
            None => {
                if self.info.is_some() {
                    self.missed_polls = self.missed_polls.saturating_add(1);
                    if self.missed_polls >= 2 {
                        self.info = None;
                        self.missed_polls = 0;
                    }
                }
            }
        }
    }
}

#[derive(Default, Clone, Debug)]
struct SharedState {
    hid_mouse: TrackedDevice,
    hid_headset: TrackedDevice,
    bt_mouse: TrackedDevice,
    bt_headset: TrackedDevice,
}

impl SharedState {
    fn merged(&self) -> (Option<DeviceInfo>, Option<DeviceInfo>) {
        let mouse = self.hid_mouse.info.clone().or_else(|| self.bt_mouse.info.clone());
        let headset = self.hid_headset.info.clone().or_else(|| self.bt_headset.info.clone());
        (mouse, headset)
    }
}

fn device_count(state: &SharedState) -> usize {
    let (m, h) = state.merged();
    usize::from(m.is_some()) + usize::from(h.is_some())
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    enable_autostart();

    let state = Arc::new(Mutex::new(SharedState::default()));
    let active_count = Arc::new(AtomicUsize::new(0));
    let ppp_bits = Arc::new(AtomicU32::new(1.0_f32.to_bits()));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LogiBatteryWidget")
            .with_inner_size([176.0, 34.0])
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

            // Поток 1: Logitech 2.4 ГГц (Lightspeed / Unifying / Bolt) — каждые 10 сек
            {
                let st = Arc::clone(&state);
                let cnt = Arc::clone(&active_count);
                let ctx_hid = ctx.clone();
                thread::spawn(move || loop {
                    let (m, h) = poll_logitech_hid();
                    let count = {
                        let mut guard = st.lock().unwrap();
                        guard.hid_mouse.update(m);
                        guard.hid_headset.update(h);
                        device_count(&guard)
                    };
                    cnt.store(count, Ordering::Relaxed);
                    ctx_hid.request_repaint();
                    thread::sleep(Duration::from_secs(10));
                });
            }

            // Поток 2: Любые Bluetooth / Windows Battery устройства — каждые 15 сек
            {
                let st = Arc::clone(&state);
                let cnt = Arc::clone(&active_count);
                let ctx_bt = ctx.clone();
                thread::spawn(move || loop {
                    let (m, h) = poll_windows_battery_devices();
                    let count = {
                        let mut guard = st.lock().unwrap();
                        guard.bt_mouse.update(m);
                        guard.bt_headset.update(h);
                        device_count(&guard)
                    };
                    cnt.store(count, Ordering::Relaxed);
                    ctx_bt.request_repaint();
                    thread::sleep(Duration::from_secs(15));
                });
            }

            // Поток 3: Сторож окна Win32 — не даёт панели задач перекрыть виджет при клике
            #[cfg(windows)]
            {
                let cnt = Arc::clone(&active_count);
                let ppp = Arc::clone(&ppp_bits);
                thread::spawn(move || {
                    win32_overlay_watchdog(cnt, ppp);
                });
            }

            Ok(Box::new(WidgetApp {
                state,
                active_count,
                ppp_bits,
                last_count: usize::MAX,
            }))
        }),
    )
}

struct WidgetApp {
    state: Arc<Mutex<SharedState>>,
    active_count: Arc<AtomicUsize>,
    ppp_bits: Arc<AtomicU32>,
    last_count: usize,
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
fn is_window_above_tray(
    hwnd: windows_sys::Win32::Foundation::HWND,
    tray: windows_sys::Win32::Foundation::HWND,
) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindow, GW_HWNDPREV};

    unsafe {
        let mut cur = GetWindow(tray, GW_HWNDPREV);
        let mut steps = 0;
        while !cur.is_null() && steps < 500 {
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
fn win32_overlay_watchdog(active_count: Arc<AtomicUsize>, ppp_bits: Arc<AtomicU32>) {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, FindWindowW, GetSystemMetrics, GetWindowLongW, GetWindowRect, IsWindow,
        IsWindowVisible, SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos, ShowWindow,
        GWL_EXSTYLE, HWND_TOPMOST, SM_CXSCREEN, SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
        WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    let title_w: Vec<u16> = "LogiBatteryWidget\0".encode_utf16().collect();
    let tray_class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    let notify_class: Vec<u16> = "TrayNotifyWnd\0".encode_utf16().collect();

    let saved_hwnd = AtomicIsize::new(0);
    let mut configured_for: isize = 0;

    loop {
        thread::sleep(Duration::from_millis(40));

        let mut hwnd = saved_hwnd.load(Ordering::Relaxed) as HWND;
        unsafe {
            if hwnd.is_null() || IsWindow(hwnd) == 0 {
                hwnd = FindWindowW(std::ptr::null(), title_w.as_ptr());
                saved_hwnd.store(hwnd as isize, Ordering::Relaxed);
                configured_for = 0;
            }
            if hwnd.is_null() {
                continue;
            }

            // Однократная настройка стилей окна и скрытия с демонстрации экрана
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

            let count = active_count.load(Ordering::Relaxed);
            if count == 0 {
                if IsWindowVisible(hwnd) != 0 {
                    ShowWindow(hwnd, SW_HIDE);
                }
                continue;
            }

            let ppp = f32::from_bits(ppp_bits.load(Ordering::Relaxed)).clamp(1.0, 3.0);
            let logical_w = if count >= 2 { 176.0_f32 } else { 90.0_f32 };
            let logical_h = 34.0_f32;
            let w = (logical_w * ppp).round() as i32;
            let h = (logical_h * ppp).round() as i32;
            let gap = (10.0_f32 * ppp).round() as i32;

            let tray = FindWindowW(tray_class.as_ptr(), std::ptr::null());
            let notify = if !tray.is_null() {
                FindWindowExW(tray, std::ptr::null_mut(), notify_class.as_ptr(), std::ptr::null())
            } else {
                std::ptr::null_mut()
            };

            let mut target_x = GetSystemMetrics(SM_CXSCREEN) - w - gap;
            let mut target_y = GetSystemMetrics(SM_CYSCREEN) - h - (7.0_f32 * ppp).round() as i32;

            if !notify.is_null() {
                let mut r = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(notify, &mut r) != 0 && r.right > r.left && r.bottom > r.top {
                    target_x = r.left - w - gap;
                    target_y = r.top + ((r.bottom - r.top) - h) / 2;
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
            if hidden || pos_changed || behind_tray {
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

fn bar_color(pct: u8) -> egui::Color32 {
    if pct <= 20 {
        egui::Color32::from_rgb(239, 68, 68)
    } else {
        egui::Color32::from_rgb(245, 245, 245)
    }
}

fn draw_lightning(painter: &egui::Painter, pos: egui::Pos2, color: egui::Color32) {
    // Два выпуклых треугольника — без артефактов заливки
    let top_tri = vec![
        egui::pos2(pos.x + 1.4, pos.y - 5.2),
        egui::pos2(pos.x - 2.6, pos.y + 0.6),
        egui::pos2(pos.x + 0.8, pos.y + 0.6),
    ];
    let bot_tri = vec![
        egui::pos2(pos.x - 0.6, pos.y - 0.6),
        egui::pos2(pos.x + 2.6, pos.y - 0.6),
        egui::pos2(pos.x - 1.4, pos.y + 5.2),
    ];
    painter.add(egui::Shape::convex_polygon(top_tri, color, egui::Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(bot_tri, color, egui::Stroke::NONE));
}

fn draw_device_slot(
    painter: &egui::Painter,
    slot_x: f32,
    cy: f32,
    is_mouse: bool,
    info: &DeviceInfo,
) {
    let icon_stroke = egui::Stroke::new(1.35_f32, egui::Color32::from_rgb(240, 240, 240));

    if is_mouse {
        let ix = slot_x + 6.5;
        painter.rect_stroke(
            egui::Rect::from_center_size(egui::pos2(ix, cy), egui::vec2(10.5, 16.0)),
            5.2,
            icon_stroke,
        );
        painter.line_segment(
            [egui::pos2(ix, cy - 4.4), egui::pos2(ix, cy - 1.4)],
            egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(240, 240, 240)),
        );
    } else {
        let ix = slot_x + 7.5;
        let arc_points: Vec<egui::Pos2> = (0..=16)
            .map(|i| {
                let angle = std::f32::consts::PI + (i as f32 / 16.0) * std::f32::consts::PI;
                egui::pos2(ix + angle.cos() * 6.2, cy + 0.5 + angle.sin() * 6.6)
            })
            .collect();
        painter.add(egui::Shape::line(arc_points, icon_stroke));
        painter.rect_stroke(
            egui::Rect::from_center_size(egui::pos2(ix - 6.0, cy + 2.6), egui::vec2(3.4, 7.2)),
            1.4,
            icon_stroke,
        );
        painter.rect_stroke(
            egui::Rect::from_center_size(egui::pos2(ix + 6.0, cy + 2.6), egui::vec2(3.4, 7.2)),
            1.4,
            icon_stroke,
        );
        // Небольшой микрофон как во 2-м варианте
        painter.line_segment(
            [egui::pos2(ix + 5.8, cy + 6.0), egui::pos2(ix + 2.0, cy + 7.8)],
            egui::Stroke::new(1.1_f32, egui::Color32::from_rgb(225, 225, 225)),
        );
    }

    let text_x = slot_x + 21.0;
    let text_color = egui::Color32::from_rgb(245, 245, 245);
    let galley = painter.layout_no_wrap(
        format!("{}%", info.percent),
        egui::FontId::proportional(13.0),
        text_color,
    );
    let text_w = galley.size().x;
    let text_h = galley.size().y;
    painter.galley(egui::pos2(text_x, cy - 4.0 - text_h / 2.0), galley, text_color);

    if info.charging {
        draw_lightning(
            painter,
            egui::pos2(text_x + text_w + 5.5, cy - 4.0),
            egui::Color32::from_rgb(255, 255, 255),
        );
    }

    let bar_w = 42.0_f32;
    let bar_bg = egui::Rect::from_min_size(
        egui::pos2(text_x, cy + 5.5),
        egui::vec2(bar_w, 2.8),
    );
    painter.rect_filled(
        bar_bg,
        1.4,
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 42),
    );
    let fill_w = (bar_w * (info.percent.min(100) as f32 / 100.0)).max(if info.percent > 0 { 2.5 } else { 0.0 });
    if fill_w > 0.0 {
        painter.rect_filled(
            egui::Rect::from_min_size(bar_bg.min, egui::vec2(fill_w, 2.8)),
            1.4,
            bar_color(info.percent),
        );
    }
}

impl eframe::App for WidgetApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ppp_bits.store(ctx.pixels_per_point().max(1.0).to_bits(), Ordering::Relaxed);

        let (mouse, headset) = self.state.lock().unwrap().merged();
        let count = usize::from(mouse.is_some()) + usize::from(headset.is_some());
        self.active_count.store(count, Ordering::Relaxed);

        if count != self.last_count && count > 0 {
            let logical_w = if count >= 2 { 176.0_f32 } else { 90.0_f32 };
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(logical_w, 34.0)));
            self.last_count = count;
        } else if count == 0 {
            self.last_count = 0;
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter();

                // Вариант 2: тёмное матовое стекло + тонкая белая акцентная линия сверху
                let pill_rect = rect.shrink2(egui::vec2(1.0, 1.0));
                painter.rect(
                    pill_rect,
                    7.0,
                    egui::Color32::from_rgba_unmultiplied(20, 20, 22, 232),
                    egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
                );

                // Плавный блик верхней линии (края чуть мягче, центр ярко-белый)
                let top_y = pill_rect.top() + 0.8;
                let left = pill_rect.left() + 6.0;
                let right = pill_rect.right() - 6.0;
                let span = (right - left).max(1.0);
                painter.line_segment(
                    [egui::pos2(left, top_y), egui::pos2(left + span * 0.2, top_y)],
                    egui::Stroke::new(1.6_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 115)),
                );
                painter.line_segment(
                    [egui::pos2(left + span * 0.2, top_y), egui::pos2(right - span * 0.2, top_y)],
                    egui::Stroke::new(1.8_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 235)),
                );
                painter.line_segment(
                    [egui::pos2(right - span * 0.2, top_y), egui::pos2(right, top_y)],
                    egui::Stroke::new(1.6_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 115)),
                );

                let cy = pill_rect.center().y + 0.5;
                let mut slot_x = 12.0_f32;

                if let Some(info) = &mouse {
                    draw_device_slot(painter, slot_x, cy, true, info);
                    slot_x += 86.0;
                }

                if mouse.is_some() && headset.is_some() {
                    painter.line_segment(
                        [egui::pos2(slot_x - 10.0, cy - 8.5), egui::pos2(slot_x - 10.0, cy + 8.5)],
                        egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 38)),
                    );
                }

                if let Some(info) = &headset {
                    draw_device_slot(painter, slot_x, cy, false, info);
                }
            });

        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

/// Универсальный опрос Bluetooth (Classic HFP/A2DP + BLE) и системных HID-батарей Windows
fn poll_windows_battery_devices() -> (Option<DeviceInfo>, Option<DeviceInfo>) {
    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$batKey = '{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2'
$cidKey = '{8C7ED206-3F8A-4827-B3AB-AE9E1FAEFC6C} 2'
$all = Get-PnpDevice -PresentOnly -Status OK -ErrorAction SilentlyContinue
if (-not $all) { exit 0 }

$candidates = @()
foreach ($d in $all) {
    $id = $d.InstanceId
    if ($id -notmatch '^(BTHENUM|BTHLE|HID\\)') { continue }
    $p = Get-PnpDeviceProperty -InstanceId $id -KeyName $batKey -ErrorAction SilentlyContinue
    if ($p -and $null -ne $p.Data) {
        $cid = (Get-PnpDeviceProperty -InstanceId $id -KeyName $cidKey -ErrorAction SilentlyContinue).Data
        $candidates += [PSCustomObject]@{ Name = $d.FriendlyName; Pct = [int]$p.Data; Id = $id; Cid = "$cid" }
    }
}

if ($candidates.Count -eq 0) { exit 0 }

$neededCids = @{}
foreach ($c in $candidates) { if ($c.Cid) { $neededCids[$c.Cid] = $true } }

$mouseCids = @{}
$audioCids = @{}
$kbdCids = @{}

foreach ($d in $all) {
    if ($d.Class -notin @('Mouse', 'MEDIA', 'AudioEndpoint', 'Keyboard')) { continue }
    $cid = (Get-PnpDeviceProperty -InstanceId $d.InstanceId -KeyName $cidKey -ErrorAction SilentlyContinue).Data
    $cs = "$cid"
    if (-not $cs -or -not $neededCids.ContainsKey($cs)) { continue }
    if ($d.Class -eq 'Mouse') { $mouseCids[$cs] = $true }
    elseif ($d.Class -eq 'MEDIA' -or $d.Class -eq 'AudioEndpoint') { $audioCids[$cs] = $true }
    elseif ($d.Class -eq 'Keyboard') { $kbdCids[$cs] = $true }
}

foreach ($c in $candidates) {
    $name = if ($c.Name) { $c.Name } else { '' }
    $kind = 'unknown'
    if ($c.Cid -and $audioCids.ContainsKey($c.Cid)) {
        $kind = 'headset'
    } elseif ($c.Id -match '(?i)0000111e|0000110b|00001108') {
        $kind = 'headset'
    } elseif ($c.Cid -and $mouseCids.ContainsKey($c.Cid) -and $name -notmatch '(?i)keyboard|клав|k380|k400|k780|mx keys|g915|g715') {
        $kind = 'mouse'
    } elseif ($c.Cid -and $kbdCids.ContainsKey($c.Cid)) {
        $kind = 'keyboard'
    } elseif ($name -match '(?i)headset|headphone|earphone|airpods|buds|науш|гарнит|hands-free|wh-|wf-|cloud|arctis|barracuda|g435|g535|g733|g935|jbl|sony|beats|bose|sennheiser|marshall|fifine') {
        $kind = 'headset'
    } elseif ($name -match '(?i)mouse|мыш|superlight|viper|deathadder|basilisk|orochi|g305|g304|g309|g502|g703|g903|master|anywhere|lamzu|pulsar|vxe|zaopin|ajazz|attack shark') {
        $kind = 'mouse'
    }
    Write-Output "$kind|$($c.Pct)|$name"
}
"#;

    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    let mut mouse: Option<DeviceInfo> = None;
    let mut headset: Option<DeviceInfo> = None;

    if let Ok(output) = cmd.output() {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let mut parts = line.split('|');
            let Some(kind) = parts.next() else { continue };
            let Some(val_str) = parts.next() else { continue };
            let Ok(pct) = val_str.trim().parse::<u8>() else { continue };
            let clamped = pct.min(100);
            let info = DeviceInfo {
                percent: clamped,
                charging: false,
            };

            match kind.trim() {
                "mouse" => {
                    if mouse.as_ref().is_none_or(|cur| cur.percent == 0 && clamped > 0) {
                        mouse = Some(info);
                    }
                }
                "headset" => {
                    if headset.as_ref().is_none_or(|cur| cur.percent == 0 && clamped > 0) {
                        headset = Some(info);
                    }
                }
                _ => {}
            }
        }
    }

    (mouse, headset)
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

    // Сбрасываем старые пакеты, чтобы не поймать чужой ответ
    let mut drain = [0u8; 64];
    for _ in 0..16 {
        match device.read_timeout(&mut drain, 0) {
            Ok(n) if n > 0 => continue,
            _ => break,
        }
    }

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
    let resp = hidpp_call(device, dev_idx, 0x00, 0, &[hi, lo], 100)?;
    if resp.len() >= 5 && resp[4] > 0 {
        Some(resp[4])
    } else {
        None
    }
}

fn read_hidpp_battery(device: &hidapi::HidDevice, dev_idx: u8) -> Option<DeviceInfo> {
    // 1. Unified Battery (0x1004)
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1004) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 1, &[], 120) {
            if resp.len() >= 7 {
                return Some(DeviceInfo {
                    percent: resp[4].min(100),
                    charging: matches!(resp[6], 1..=4),
                });
            }
        }
    }

    // 2. Battery Status (0x1000)
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1000) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 0, &[], 120) {
            if resp.len() >= 7 {
                return Some(DeviceInfo {
                    percent: resp[4].min(100),
                    charging: matches!(resp[6], 1..=4),
                });
            }
        }
    }

    // 3. Battery Voltage (0x1001) — G533, G933, G935, G733, PRO X Wireless и др.
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x1001) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 0, &[], 120) {
            if resp.len() >= 7 {
                let mv = u16::from_be_bytes([resp[4], resp[5]]);
                if (2500..=5000).contains(&mv) {
                    return Some(DeviceInfo {
                        percent: voltage_to_percent(mv),
                        charging: (resp[6] & 0x80) != 0,
                    });
                }
            }
        }
    }

    None
}

enum HidKind {
    Mouse,
    Headset,
    Ignore,
}

fn classify_hidpp_device(
    device: &hidapi::HidDevice,
    dev_idx: u8,
    usage_page: u16,
    product_lower: &str,
) -> HidKind {
    // Точный тип через HID++ 2.0 feature 0x0005 (getDeviceType)
    if let Some(fidx) = hidpp_feature_index(device, dev_idx, 0x0005) {
        if let Some(resp) = hidpp_call(device, dev_idx, fidx, 2, &[], 100) {
            if resp.len() >= 5 {
                return match resp[4] {
                    3 | 5 => HidKind::Mouse,
                    8 => HidKind::Headset,
                    _ => HidKind::Ignore,
                };
            }
        }
    }

    if usage_page == 0xFF43 {
        return HidKind::Headset;
    }

    let is_headset = [
        "headset", "headphone", "earphone", "audio", "g435", "g533", "g535", "g733", "g933",
        "g935", "astro", "a50", "a30", "a20", "zone", "h600", "h800", "h820", "pro x wireless",
        "pro x 2",
    ]
    .iter()
    .any(|kw| product_lower.contains(kw));
    if is_headset {
        return HidKind::Headset;
    }

    let is_keyboard = ["keyboard", "g915", "g715", "g613", "mx keys", "k380", "k400", "k780"]
        .iter()
        .any(|kw| product_lower.contains(kw));
    if is_keyboard {
        return HidKind::Ignore;
    }

    HidKind::Mouse
}

/// Универсальный опрос Logitech 2.4 ГГц (Lightspeed / Unifying / Bolt / прямые донглы гарнитур)
fn poll_logitech_hid() -> (Option<DeviceInfo>, Option<DeviceInfo>) {
    let Ok(api) = hidapi::HidApi::new() else {
        return (None, None);
    };

    let mut mouse: Option<DeviceInfo> = None;
    let mut headset: Option<DeviceInfo> = None;

    for dev_info in api.device_list() {
        let up = dev_info.usage_page();
        if dev_info.vendor_id() != 0x046D || !matches!(up, 0xFF00 | 0xFF43 | 0xFF01 | 0xFF02) {
            continue;
        }
        let Ok(device) = dev_info.open_device(&api) else {
            continue;
        };
        let _ = device.set_blocking_mode(false);
        let product_lower = dev_info.product_string().unwrap_or("").to_lowercase();

        for dev_idx in [0xFFu8, 1, 2, 3, 4, 5, 6] {
            // Быстрый ping: пустые слоты отсеиваются сразу
            if hidpp_call(&device, dev_idx, 0x00, 1, &[0x00, 0x00, 0xAA], 60).is_none() {
                continue;
            }
            let Some(bat) = read_hidpp_battery(&device, dev_idx) else {
                continue;
            };
            match classify_hidpp_device(&device, dev_idx, up, &product_lower) {
                HidKind::Mouse => mouse = Some(bat),
                HidKind::Headset => headset = Some(bat),
                HidKind::Ignore => {}
            }
        }
    }

    (mouse, headset)
}