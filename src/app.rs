use gpui_kit::{component::WindowExt as _, prelude::*, *};

use crate::{library::Library, password::PasswordForm, session, style, vault::Vault};

pub struct Hush {
    screen: Screen,
    _session: Task<()>,
}

enum Screen {
    Password(Entity<PasswordForm>),
    Library(Entity<Library>),
}

impl Hush {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = this.update(cx, |this, cx| this.lock(window, cx));
            true
        });
        let (this, handle) = (cx.weak_entity(), window.window_handle());
        App::on_action(cx, move |_: &Lock, cx| {
            let this = this.clone();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| this.lock(window, cx))
                });
            });
        });
        let session = cx.spawn_in(window, async move |this, cx| {
            let lock = || {
                let _ = this.update_in(cx, Self::lock);
            };
            if let Err(error) = session::watch(lock).await {
                eprintln!("Hush can't tell when the computer locks: {error}");
            }
        });
        Self {
            screen: Self::password_screen(window, cx),
            _session: session,
        }
    }

    fn password_screen(window: &mut Window, cx: &mut Context<Self>) -> Screen {
        let this = cx.weak_entity();
        let open = move |vault: Vault, window: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| this.show_library(vault, window, cx));
        };
        Screen::Password(cx.new(|cx| PasswordForm::open(open, window, cx)))
    }

    fn show_library(&mut self, vault: Vault, window: &mut Window, cx: &mut Context<Self>) {
        let library = cx.new(|cx| Library::new(vault, window, cx));
        self.screen = Screen::Library(library);
        cx.notify();
    }

    fn lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Screen::Library(library) = &self.screen {
            library.update(cx, |library, cx| library.close(window, cx));
        }
        window.close_all_dialogs(cx);
        window.clear_notifications(cx);
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        self.screen = Self::password_screen(window, cx);
        cx.notify();
    }
}

impl Render for Hush {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::background())
            .text_color(style::text())
            .text_size(style::BODY)
            .on_action(cx.listener(|this, _: &Close, window, cx| {
                this.lock(window, cx);
                window.remove_window();
            }))
            .map(|root| match &self.screen {
                Screen::Password(form) => root
                    .child(
                        style::header()
                            .child(div().flex_1())
                            .child(style::close_button(cx)),
                    )
                    .child(div().flex_1().pb(style::HEADER).child(form.clone())),
                Screen::Library(library) => root.child(library.clone()),
            })
    }
}

actions!(hush, [Lock, Close]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("ctrl-l", Lock, None)]);
}
