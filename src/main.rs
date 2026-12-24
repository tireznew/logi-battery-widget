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
    let state = Arc::new(Mutex::new(BatteryState {
        mouse: Some(85),
        headset: Some(62),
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
            .with_inner_size([190.0, 40.0])
            .with_position([20.0, 1030.0])
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false),
        ..Default::default()
    };

    eframe::run_native(
        "LogiBatteryWidget",
        options,
        Box::new(|_cc| Ok(Box::new(WidgetApp { state }))),
    )
}

struct WidgetApp {
    state: Arc<Mutex<BatteryState>>,
}

impl eframe::App for WidgetApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let data = self.state.lock().unwrap().clone();

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let resp = ui.interact(rect, ui.id(), egui::Sense::drag());
                if resp.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }

                let painter = ui.painter();
                let stroke = egui::Stroke::new(1.6_f32, egui::Color32::from_rgb(235, 235, 235));
                let text_color = egui::Color32::from_rgb(240, 240, 240);

                // Мышка
                let mx = 16.0;
                let my = 20.0;
                painter.rect_stroke(
                    egui::Rect::from_center_size(egui::pos2(mx, my), egui::vec2(14.0, 22.0)),
                    7.0,
                    stroke,
                );
                painter.line_segment(
                    [egui::pos2(mx, my - 6.0), egui::pos2(mx, my - 2.0)],
                    stroke,
                );

                let mouse_text = match data.mouse {
                    Some(pct) => format!("{}%", pct),
                    None => "--%".to_string(),
                };
                painter.text(
                    egui::pos2(mx + 14.0, my),
                    egui::Align2::LEFT_CENTER,
                    mouse_text,
                    egui::FontId::proportional(14.0),
                    text_color,
                );

                // Наушники
                let hx = 102.0;
                let hy = 20.0;
                let arc_points: Vec<egui::Pos2> = (0..=12)
                    .map(|i| {
                        let angle = std::f32::consts::PI + (i as f32 / 12.0) * std::f32::consts::PI;
                        egui::pos2(hx + angle.cos() * 8.5, hy + 1.0 + angle.sin() * 9.0)
                    })
                    .collect();
                painter.add(egui::Shape::line(arc_points, stroke));
                painter.rect_stroke(
                    egui::Rect::from_center_size(egui::pos2(hx - 8.5, hy + 4.0), egui::vec2(5.0, 10.0)),
                    2.0,
                    stroke,
                );
                painter.rect_stroke(
                    egui::Rect::from_center_size(egui::pos2(hx + 8.5, hy + 4.0), egui::vec2(5.0, 10.0)),
                    2.0,
                    stroke,
                );

                let headset_text = match data.headset {
                    Some(pct) => format!("{}%", pct),
                    None => "--%".to_string(),
                };
                painter.text(
                    egui::pos2(hx + 18.0, hy),
                    egui::Align2::LEFT_CENTER,
                    headset_text,
                    egui::FontId::proportional(14.0),
                    text_color,
                );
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