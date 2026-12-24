#![windows_subsystem = "windows"]

use eframe::egui;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Default, Clone, Debug, PartialEq)]
struct DeviceInfo {
    percent: u8,
    charging: bool,
}

#[derive(Default, Clone, Debug)]
struct BatteryState {
    mouse: Option<DeviceInfo>,
    headset: Option<DeviceInfo>,
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    enable_autostart();

    let state = Arc::new(Mutex::new(BatteryState::default()));

    let state_clone = Arc::clone(&state);
    thread::spawn(move || loop {
        let mut new_state = BatteryState::default();

        // 1. Универсальный опрос любых Bluetooth-устройств через Windows
        poll_bluetooth_devices(&mut new_state);

        // 2. Универсальный опрос любых Logitech 2.4 ГГц (Lightspeed / Unifying / Bolt)
        poll_logitech_hid(&mut new_state);

        *state_clone.lock().unwrap() = new_state;
        thread::sleep(Duration::from_secs(12));
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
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
        Box::new(|_cc| {
            Ok(Box::new(WidgetApp {
                state,
                win32_configured: false,
                last_count: 2,
            }))
        }),
    )
}

struct WidgetApp {
    state: Arc<Mutex<BatteryState>>,
    win32_configured: bool,
    last_count: usize,
}

#[cfg(windows)]
fn enable_autostart() {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ,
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
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) == 0 {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                wide_path.as_ptr() as *const u8,
                (wide_path.len() * 2) as u32,
            );
            RegCloseKey(hkey);
        }
    }
}

#[cfg(windows)]
fn update_overlay_position(widget_w: i32, widget_h: i32, visible: bool) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowA, FindWindowExA, GetWindowLongW, GetWindowRect, SetWindowDisplayAffinity,
        SetWindowLongW, SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_TOPMOST, SWP_NOACTIVATE,
        SW_HIDE, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };

    unsafe {
        let hwnd = FindWindowA(std::ptr::null(), b"LogiBatteryWidget\0".as_ptr());
        if hwnd.is_null() {
            return;
        }

        // Не берёт фокус, пропускает клики сквозь себя, всегда поверх (как MouseX / Wallpaper Engine)
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        SetWindowLongW(
            hwnd,
            GWL_EXSTYLE,
            ex_style
                | WS_EX_TOOLWINDOW as i32
                | WS_EX_NOACTIVATE as i32
                | WS_EX_TOPMOST as i32
                | WS_EX_TRANSPARENT as i32,
        );

        // Полностью скрыт на демонстрации экрана (Discord / OBS / Zoom)
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        if !visible {
            ShowWindow(hwnd, SW_HIDE);
            return;
        }

        ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let tray = FindWindowA(b"Shell_TrayWnd\0".as_ptr(), std::ptr::null());
        let notify = if !tray.is_null() {
            FindWindowExA(tray, std::ptr::null_mut(), b"TrayNotifyWnd\0".as_ptr(), std::ptr::null())
        } else {
            std::ptr::null_mut()
        };

        if !notify.is_null() {
            let mut tray_rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(notify, &mut tray_rect) != 0 {
                let x = tray_rect.left - widget_w - 10;
                let y = tray_rect.top + ((tray_rect.bottom - tray_rect.top) - widget_h) / 2;
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, widget_w, widget_h, SWP_NOACTIVATE);
            }
        }
    }
}

fn bar_color(pct: u8) -> egui::Color32 {
    if pct <= 20 {
        egui::Color32::from_rgb(239, 68, 68) // красный при низком заряде
    } else {
        egui::Color32::from_rgb(245, 245, 245) // чистый белый
    }
}

fn draw_lightning(painter: &egui::Painter, pos: egui::Pos2, color: egui::Color32) {
    let pts = vec![
        egui::pos2(pos.x + 2.0, pos.y - 5.0),
        egui::pos2(pos.x - 2.5, pos.y + 0.5),
        egui::pos2(pos.x + 0.5, pos.y + 0.5),
        egui::pos2(pos.x - 1.5, pos.y + 5.0),
        egui::pos2(pos.x + 3.0, pos.y - 0.5),
        egui::pos2(pos.x, pos.y - 0.5),
    ];
    painter.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
}

impl eframe::App for WidgetApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let data = self.state.lock().unwrap().clone();
        let count = usize::from(data.mouse.is_some()) + usize::from(data.headset.is_some());

        let target_w = if count == 2 { 176.0 } else { 92.0 };
        let target_h = 34.0;

        #[cfg(windows)]
        if !self.win32_configured || self.last_count != count {
            update_overlay_position(target_w as i32, target_h as i32, count > 0);
            self.win32_configured = true;
            self.last_count = count;
        }

        if count == 0 {
            ctx.request_repaint_after(Duration::from_secs(3));
            return;
        }

        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(target_w, target_h)));

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter();

                // Вариант 2: тёмное матовое стекло без полной яркой рамки
                let pill_rect = rect.shrink2(egui::vec2(1.0, 1.0));
                painter.rect(
                    pill_rect,
                    7.0,
                    egui::Color32::from_rgba_unmultiplied(22, 22, 24, 225),
                    egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 28)),
                );

                // Тонкая белая акцентная линия сверху
                painter.line_segment(
                    [
                        egui::pos2(pill_rect.left() + 8.0, pill_rect.top() + 0.8),
                        egui::pos2(pill_rect.right() - 8.0, pill_rect.top() + 0.8),
                    ],
                    egui::Stroke::new(1.8_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 230)),
                );

                let cy = pill_rect.center().y + 0.5;
                let mut cursor_x = 18.0;
                let icon_stroke = egui::Stroke::new(1.4_f32, egui::Color32::from_rgb(240, 240, 240));

                // Мышка (только если подключена)
                if let Some(info) = &data.mouse {
                    painter.rect_stroke(
                        egui::Rect::from_center_size(egui::pos2(cursor_x, cy), egui::vec2(10.5, 16.0)),
                        5.2,
                        icon_stroke,
                    );
                    painter.line_segment(
                        [egui::pos2(cursor_x, cy - 4.0), egui::pos2(cursor_x, cy - 1.5)],
                        icon_stroke,
                    );

                    painter.text(
                        egui::pos2(cursor_x + 11.0, cy - 3.5),
                        egui::Align2::LEFT_CENTER,
                        format!("{}%", info.percent),
                        egui::FontId::proportional(13.0),
                        egui::Color32::from_rgb(245, 245, 245),
                    );

                    if info.charging {
                        draw_lightning(
                            painter,
                            egui::pos2(cursor_x + 48.0, cy - 3.5),
                            egui::Color32::from_rgb(255, 255, 255),
                        );
                    }

                    let bar_bg = egui::Rect::from_min_size(
                        egui::pos2(cursor_x + 11.0, cy + 5.5),
                        egui::vec2(38.0, 2.8),
                    );
                    painter.rect_filled(bar_bg, 1.4, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 45));
                    let fill_w = 38.0 * (info.percent.min(100) as f32 / 100.0);
                    painter.rect_filled(
                        egui::Rect::from_min_size(bar_bg.min, egui::vec2(fill_w, 2.8)),
                        1.4,
                        bar_color(info.percent),
                    );

                    cursor_x += 80.0;
                }

                // Наушники (только если подключены)
                if let Some(info) = &data.headset {
                    if data.mouse.is_some() {
                        painter.line_segment(
                            [egui::pos2(cursor_x - 16.0, cy - 8.0), egui::pos2(cursor_x - 16.0, cy + 8.0)],
                            egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 40)),
                        );
                    }

                    let arc_points: Vec<egui::Pos2> = (0..=12)
                        .map(|i| {
                            let angle = std::f32::consts::PI + (i as f32 / 12.0) * std::f32::consts::PI;
                            egui::pos2(cursor_x + angle.cos() * 6.0, cy + 1.0 + angle.sin() * 6.5)
                        })
                        .collect();
                    painter.add(egui::Shape::line(arc_points, icon_stroke));
                    painter.rect_stroke(
                        egui::Rect::from_center_size(egui::pos2(cursor_x - 6.0, cy + 3.0), egui::vec2(3.6, 7.5)),
                        1.5,
                        icon_stroke,
                    );
                    painter.rect_stroke(
                        egui::Rect::from_center_size(egui::pos2(cursor_x + 6.0, cy + 3.0), egui::vec2(3.6, 7.5)),
                        1.5,
                        icon_stroke,
                    );

                    painter.text(
                        egui::pos2(cursor_x + 13.0, cy - 3.5),
                        egui::Align2::LEFT_CENTER,
                        format!("{}%", info.percent),
                        egui::FontId::proportional(13.0),
                        egui::Color32::from_rgb(245, 245, 245),
                    );

                    if info.charging {
                        draw_lightning(
                            painter,
                            egui::pos2(cursor_x + 50.0, cy - 3.5),
                            egui::Color32::from_rgb(255, 255, 255),
                        );
                    }

                    let bar_bg = egui::Rect::from_min_size(
                        egui::pos2(cursor_x + 13.0, cy + 5.5),
                        egui::vec2(38.0, 2.8),
                    );
                    painter.rect_filled(bar_bg, 1.4, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 45));
                    let fill_w = 38.0 * (info.percent.min(100) as f32 / 100.0);
                    painter.rect_filled(
                        egui::Rect::from_min_size(bar_bg.min, egui::vec2(fill_w, 2.8)),
                        1.4,
                        bar_color(info.percent),
                    );
                }
            });

        ctx.request_repaint_after(Duration::from_secs(3));
    }
}

/// Читает реальный заряд любых Bluetooth-мышек и наушников из Windows
fn poll_bluetooth_devices(state: &mut BatteryState) {
    let script = r#"
        Get-PnpDevice -Class Bluetooth -Status OK -ErrorAction SilentlyContinue | ForEach-Object {
            $p = Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName '{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2' -ErrorAction SilentlyContinue
            if ($p -and $p.Data -ne $null) {
                $_.FriendlyName + '|' + $p.Data
            }
        }
    "#;

    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", script]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    if let Ok(output) = cmd.output() {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let mut parts = line.split('|');
            let Some(name) = parts.next() else { continue };
            let Some(val_str) = parts.next() else { continue };
            let Ok(pct) = val_str.trim().parse::<u8>() else { continue };

            let lower = name.to_lowercase();
            let info = DeviceInfo {
                percent: pct.min(100),
                charging: false,
            };

            if lower.contains("mouse") || lower.contains("мыш") {
                state.mouse = Some(info);
            } else if lower.contains("headset")
                || lower.contains("headphone")
                || lower.contains("audio")
                || lower.contains("buds")
                || lower.contains("airpods")
                || lower.contains("науш")
            {
                state.headset = Some(info);
            }
        }
    }
}

/// Универсальный опрос Logitech 2.4 ГГц (Lightspeed / Unifying / Bolt) через HID++ 2.0
fn poll_logitech_hid(state: &mut BatteryState) {
    let Ok(api) = hidapi::HidApi::new() else {
        return;
    };

    for dev_info in api.device_list() {
        if dev_info.vendor_id() != 0x046d || dev_info.usage_page() != 0xff00 {
            continue;
        }
        let Ok(device) = dev_info.open_device(&api) else {
            continue;
        };
        let _ = device.set_blocking_mode(false);

        let product = dev_info.product_string().unwrap_or("").to_lowercase();

        for dev_idx in 1u8..=6u8 {
            // Запрос индекса фичи батареи (Unified Battery 0x1004)
            let req = [
                0x11, dev_idx, 0x00, 0x08, 0x10, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ];
            let _ = device.write(&req);
            let mut buf = [0u8; 20];
            if let Ok(len) = device.read_timeout(&mut buf, 40) {
                if len >= 7 && buf[0] == 0x11 && buf[4] > 0 {
                    let feature_idx = buf[4];
                    let bat_req = [
                        0x11, dev_idx, feature_idx, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                    ];
                    let _ = device.write(&bat_req);
                    if let Ok(blen) = device.read_timeout(&mut buf, 40) {
                        if blen >= 7 && buf[0] == 0x11 {
                            let pct = buf[4].min(100);
                            // Статус 1, 2 или 3 в HID++ 0x1004 обычно означает зарядку
                            let charging = matches!(buf[6], 1..=3);
                            let info = DeviceInfo {
                                percent: pct,
                                charging,
                            };

                            if product.contains("headset")
                                || product.contains("pro x")
                                || product.contains("g733")
                                || product.contains("g535")
                            {
                                state.headset = Some(info);
                            } else {
                                state.mouse = Some(info);
                            }
                        }
                    }
                }
            }
        }
    }
}