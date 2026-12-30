mod app;
mod assets;
mod progress;
mod releases;
mod runner;
mod settings;
mod sources;
mod theme;
mod ui;

use gpui::prelude::*;
use gpui::{
    App, Bounds, QuitMode, WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size,
};
use gpui_platform::application;

use crate::app::AppView;
use crate::assets::{Assets, load_icon, window_titlebar};
use crate::theme::refresh_theme;

fn main() {
    if std::env::args().skip(1).any(|arg| arg == "--check") {
        std::process::exit(crate::settings::run_check());
    }
    application()
        .with_assets(Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(|cx: &mut App| {
            refresh_theme();
            let bounds = Bounds::centered(None, size(px(760.0), px(640.0)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(620.0), px(520.0))),
                    titlebar: Some(window_titlebar("Alyss Updater")),
                    app_id: Some("alyss-updater".into()),
                    icon: load_icon(),
                    window_background: WindowBackgroundAppearance::Blurred,
                    ..Default::default()
                },
                |_window, cx| {
                    let view = cx.new(|_| AppView::new());
                    view.update(cx, |view, cx| {
                        view.load_settings(cx);
                        view.load_releases(cx);
                        view.watch_theme(cx);
                        view.load_containers(cx);
                    });
                    view
                },
            )
            .detach_and_log_err(cx);
        });
}
