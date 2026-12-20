// no console window behind the app on Windows
#![cfg_attr(windows, windows_subsystem = "windows")]

//! CoramMeet: video meetings straight between computers. The host's app is the meeting room;
//! guests connect to it directly over encrypted QUIC. No account, no third-party server.

mod app;
mod funnel;
mod media;
mod net;
#[allow(dead_code)]
mod theme;
#[allow(dead_code)]
mod video;
mod widgets;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("CoramMeet").with_inner_size([1280.0, 800.0]).with_min_inner_size([900.0, 600.0]).with_icon(eframe::icon_data::from_png_bytes(widgets::APP_ICON).expect("icon")),
        ..Default::default()
    };
    eframe::run_native("CoramMeet", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
