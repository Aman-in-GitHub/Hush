mod app;
mod crypto;
mod harden;
mod import;
mod library;
mod media;
mod password;
mod player;
mod session;
mod style;
mod vault;
mod viewer;

use std::borrow::Cow;

use gpui_kit::{
    AppContext as _, Application, TaskExt as _, WindowBounds, WindowDecorations, WindowOptions,
    component::TitleBar, platform::current_platform, px, size,
};
use zeroizing_alloc::ZeroAlloc;

use crate::app::Hush;

#[global_allocator]
static ALLOCATOR: ZeroAlloc<std::alloc::System> = ZeroAlloc(std::alloc::System);

const FONTS: [&[u8]; 2] = [
    include_bytes!("../fonts/IBMPlexSans-Regular.ttf"),
    include_bytes!("../fonts/IBMPlexSans-Medium.ttf"),
];

fn main() {
    if let Err(error) = harden::apply() {
        eprintln!("Hush could not fully protect itself: {error}");
    }
    Application::new_inaccessible(current_platform(false))
        .with_assets(style::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            cx.text_system()
                .add_fonts(FONTS.map(Cow::Borrowed).to_vec())
                .expect("bundled fonts are valid");
            style::apply_theme(cx);
            app::bind_keys(cx);
            viewer::bind_keys(cx);

            let options = WindowOptions {
                app_id: Some("hush".into()),
                window_bounds: Some(WindowBounds::centered(None, size(px(1200.), px(780.)), cx)),
                window_min_size: Some(size(px(560.), px(440.))),
                window_decorations: Some(WindowDecorations::Client),
                ..TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Hush::new(window, cx)))
                .detach_and_log_err(cx);
        });
}
