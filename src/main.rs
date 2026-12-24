#![windows_subsystem = "windows"]

use eframe::egui;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Default, Clone)]
struct BatteryState {
    mouse: Option<u8>,
    headset: Option<u8>,
}

fn main() -> eframe::Result<()> {
    // Пока здесь тестовые значения.
    // Если поставить None, например `headset: None`, наушники скроются.
    let state = Arc::new(Mutex::new(BatteryState {
        mouse: Some(85),
        headset: Some(42),
    }));

    let state_clone = Arc::clone(&state);
    thread::spawn(move || {
        loop {
            poll_logitech_devices(&state_clone);
            thread::sleep(Duration::from_secs(30));
        }
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([160.0, 34.0])
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false),
        ..Default::default()
    };

    eframe::run_native(
        "LogiBatteryWidget",
        options,
        Box::new(|_cc| Ok(Box::new(WidgetApp { state, positioned: false }))),
    )
}

struct WidgetApp {
    state: Arc<Mutex<BatteryState>>,
    positioned: bool,
}

fn battery_color(pct: u8) -> egui::Color32 {
    if pct > 50 {
        egui::Color32::from_rgb(110, 231, 135) // мягкий зелёный
    } else if pct > 20 {
        egui::Color32::from_rgb(250, 204, 21) // жёлтый
    } else {
        egui::Color32::from_rgb(248, 113, 113) // красный
    }
}

impl eframe::App for WidgetApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // При первом кадре ставим виджет в правый нижний угол, рядом с треем
        if !self.positioned {
            if let Some(monitor_size) = ctx.input(|i| i.viewport().monitor_size) {
                let x = monitor_size.x - 360.0; // отступ от правого края (где часы/язык/громкость)
                let y = monitor_size.y - 40.0;  // опустили ниже, ровно в панель задач
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
                self.positioned = true;
            }
        }

        let data = self.state.lock().unwrap().clone();

        // Считаем, сколько устройств сейчас подключено
        let count = usize::from(data.mouse.is_some()) + usize::from(data.headset.is_some());
        if count == 0 {
            ctx.request_repaint_after(Duration::from_secs(5));
            return;
        }

        let target_width = if count == 2 { 154.0 } else { 78.0 };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(target_width, 32.0)));

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let resp = ui.interact(rect, ui.id(), egui::Sense::drag());
                if resp.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }

                let painter = ui.painter();

                // Красивая полупрозрачная «капсула» в стиле Windows 11
                let pill_rect = rect.shrink2(egui::vec2(1.0, 1.0));
                painter.rect(
                    pill_rect,
                    8.0,
                    egui::Color32::from_rgba_unmultiplied(28, 28, 30, 210),
                    egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 28)),
                );

                let cy = pill_rect.center().y;
                let mut cursor_x = 18.0;

                // Мышка (рисуется только если подключена)
                if let Some(pct) = data.mouse {
                    let color = battery_color(pct);
                    let stroke = egui::Stroke::new(1.5_f32, color);

                    painter.rect_stroke(
                        egui::Rect::from_center_size(egui::pos2(cursor_x, cy), egui::vec2(11.0, 17.0)),
                        5.5,
                        stroke,
                    );
                    painter.line_segment(
                        [egui::pos2(cursor_x, cy - 4.5), egui::pos2(cursor_x, cy - 1.5)],
                        stroke,
                    );

                    painter.text(
                        egui::pos2(cursor_x + 11.0, cy),
                        egui::Align2::LEFT_CENTER,
                        format!("{}%", pct),
                        egui::FontId::proportional(13.0),
                        egui::Color32::from_rgb(245, 245, 245),
                    );
                    cursor_x += 72.0;
                }

                // Наушники (рисуются только если подключены)
                if let Some(pct) = data.headset {
                    let color = battery_color(pct);
                    let stroke = egui::Stroke::new(1.5_f32, color);

                    let arc_points: Vec<egui::Pos2> = (0..=12)
                        .map(|i| {
                            let angle = std::f32::consts::PI + (i as f32 / 12.0) * std::f32::consts::PI;
                            egui::pos2(cursor_x + angle.cos() * 6.5, cy + 1.0 + angle.sin() * 7.0)
                        })
                        .collect();
                    painter.add(egui::Shape::line(arc_points, stroke));
                    painter.rect_stroke(
                        egui::Rect::from_center_size(egui::pos2(cursor_x - 6.5, cy + 3.0), egui::vec2(4.0, 8.0)),
                        1.5,
                        stroke,
                    );
                    painter.rect_stroke(
                        egui::Rect::from_center_size(egui::pos2(cursor_x + 6.5, cy + 3.0), egui::vec2(4.0, 8.0)),
                        1.5,
                        stroke,
                    );

                    painter.text(
                        egui::pos2(cursor_x + 14.0, cy),
                        egui::Align2::LEFT_CENTER,
                        format!("{}%", pct),
                        egui::FontId::proportional(13.0),
                        egui::Color32::from_rgb(245, 245, 245),
                    );
                }
            });

        ctx.request_repaint_after(Duration::from_secs(5));
    }
}

fn poll_logitech_devices(state: &Arc<Mutex<BatteryState>>) {
    let Ok(api) = hidapi::HidApi::new() else { return };

    for dev_info in api.device_list() {
        if dev_info.vendor_id() != 0x046d {
            continue;
        }

        if dev_info.usage_page() == 0xff00 {
            if let Ok(device) = dev_info.open_device(&api) {
                let _ = device.set_blocking_mode(false);
                let mut buf = [0u8; 20];
                if let Ok(len) = device.read_timeout(&mut buf, 50) {
                    if len > 4 && buf[0] == 0x11 {
                        drop(state.lock().unwrap());
                    }
                }
            }
        }
    }
}