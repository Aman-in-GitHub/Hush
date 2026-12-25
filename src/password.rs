use std::{
    ffi::OsString,
    fs,
    os::unix::ffi::OsStringExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use gpui_kit::{
    assets::IconName,
    component::{
        Disableable as _, Icon,
        input::{InputEvent, InputState},
    },
    prelude::*,
    *,
};
use zeroize::Zeroizing;

use crate::{
    style::{self, CONTROL, FORM, GAP, LARGE_ICON, PADDING, SPACE, accent_button, detail, title},
    vault::{Access, Vault},
};

const APP: &str = "hush";
const MIN_CHARS: usize = 8;
const TOO_SHORT: &str = "Use at least 8 characters";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Create,
    Unlock,
    Change,
}

enum Done {
    Opened(Vault),
    Changed(Access),
}

type OnDone = Box<dyn Fn(Done, &mut Window, &mut App)>;

pub struct PasswordForm {
    mode: Mode,
    path: PathBuf,
    current: Entity<InputState>,
    new: Entity<InputState>,
    repeated: Entity<InputState>,
    is_missing: bool,
    is_busy: bool,
    error: Option<SharedString>,
    on_done: OnDone,
    _subscriptions: [Subscription; 3],
}

impl PasswordForm {
    pub fn open(
        on_open: impl Fn(Vault, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let remembered = remembered_path();
        let path = remembered.clone().unwrap_or_else(default_path);
        let mode = if Vault::exists(&path) || remembered.is_some() {
            Mode::Unlock
        } else {
            Mode::Create
        };
        let on_done: OnDone = Box::new(move |done, window, cx| {
            if let Done::Opened(vault) = done {
                on_open(vault, window, cx);
            }
        });
        Self::new(mode, path, on_done, window, cx)
    }

    pub fn change(
        path: PathBuf,
        on_change: impl Fn(Access, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let on_done: OnDone = Box::new(move |done, window, cx| {
            if let Done::Changed(access) = done {
                on_change(access, window, cx);
            }
        });
        Self::new(Mode::Change, path, on_done, window, cx)
    }

    fn new(
        mode: Mode,
        path: PathBuf,
        on_done: OnDone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |placeholder: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(placeholder)
            })
        };
        let current = input(match mode {
            Mode::Change => "Current password",
            Mode::Create | Mode::Unlock => "Password",
        });
        let new = input(match mode {
            Mode::Change => "New password",
            Mode::Create | Mode::Unlock => "Password",
        });
        let repeated = input("Repeat password");
        let subscriptions = [&current, &new, &repeated]
            .map(|input| cx.subscribe_in(input, window, Self::on_input_event));

        let mut form = Self {
            mode,
            path,
            current,
            new,
            repeated,
            is_missing: false,
            is_busy: false,
            error: None,
            on_done,
            _subscriptions: subscriptions,
        };
        form.check_vault();
        form.focus(window, cx);
        form
    }

    fn check_vault(&mut self) {
        self.is_missing = self.mode == Mode::Unlock && !Vault::exists(&self.path);
        self.error = self
            .is_missing
            .then(|| format!("There is no vault in {}", short_path(&self.path)).into());
    }

    fn inputs(&self) -> Vec<&Entity<InputState>> {
        match self.mode {
            Mode::Create => vec![&self.new, &self.repeated],
            Mode::Unlock => vec![&self.current],
            Mode::Change => vec![&self.current, &self.new, &self.repeated],
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.inputs()[0].update(cx, |input, cx| input.focus(window, cx));
    }

    fn on_input_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                if !self.is_missing {
                    self.error = None;
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                let next = self
                    .inputs()
                    .into_iter()
                    .skip_while(|other| *other != input)
                    .nth(1)
                    .cloned();
                match next {
                    Some(next) => next.update(cx, |input, cx| input.focus(window, cx)),
                    None => self.submit(window, cx),
                }
            }
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy || self.is_missing {
            return;
        }
        let read = |input: &Entity<InputState>| Zeroizing::new(input.read(cx).value().to_string());
        let (current, new, repeated) = (read(&self.current), read(&self.new), read(&self.repeated));
        let problem = match self.mode {
            Mode::Create | Mode::Change if is_too_short(&new) => Some(TOO_SHORT),
            Mode::Create | Mode::Change if new != repeated => Some("The passwords are different"),
            _ => None,
        };
        if let Some(problem) = problem {
            self.error = Some(problem.into());
            cx.notify();
            return;
        }

        self.is_busy = true;
        self.error = None;
        cx.notify();
        let (mode, path) = (self.mode, self.path.clone());
        let work = cx.background_spawn(async move {
            let done = match mode {
                Mode::Create => Done::Opened(Vault::create(&path, &new)?),
                Mode::Unlock => Done::Opened(Vault::open(&path, &current)?),
                Mode::Change => Done::Changed(Vault::new_access(&path, &current, &new)?),
            };
            remember_path(&path)?;
            anyhow::Ok(done)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            this.update_in(cx, |this, window, cx| {
                this.is_busy = false;
                match result {
                    Ok(done) => (this.on_done)(done, window, cx),
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                        let first = this.inputs()[0].clone();
                        first.update(cx, |input, cx| {
                            input.set_value("", window, cx);
                            input.focus(window, cx);
                        });
                    }
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(folder) = paths.into_iter().next()
            {
                this.update_in(cx, |this, window, cx| {
                    let is_empty =
                        fs::read_dir(&folder).is_ok_and(|mut items| items.next().is_none());
                    let nested = folder.join("Hush");
                    this.path = if Vault::exists(&folder) || is_empty {
                        folder
                    } else {
                        nested
                    };
                    this.mode = if Vault::exists(&this.path) {
                        Mode::Unlock
                    } else {
                        Mode::Create
                    };
                    this.check_vault();
                    this.focus(window, cx);
                    cx.notify();
                })?;
            }
            anyhow::Ok(())
        })
        .detach();
    }

    fn hint(&self, cx: &App) -> &'static str {
        if self.mode == Mode::Unlock {
            ""
        } else if is_too_short(&self.new.read(cx).value()) {
            TOO_SHORT
        } else {
            "This password can't be reset"
        }
    }
}

impl Render for PasswordForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (heading, action) = match self.mode {
            Mode::Create => ("Create your vault", "Create"),
            Mode::Unlock => ("Unlock vault", "Unlock"),
            Mode::Change => ("Change password", "Change"),
        };
        let action = if self.is_busy { "One moment" } else { action };
        let hint = self.hint(cx);
        let can_choose_folder = self.mode == Mode::Create || self.is_missing;

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(GAP)
            .child(
                Icon::new(IconName::Lock)
                    .size(LARGE_ICON)
                    .text_color(style::muted()),
            )
            .child(title(heading))
            .child(
                div()
                    .w(FORM)
                    .flex()
                    .flex_col()
                    .gap(SPACE)
                    .mt(SPACE)
                    .children(
                        self.inputs()
                            .into_iter()
                            .map(|input| style::field(input).disabled(self.is_busy)),
                    )
                    .child(
                        accent_button("submit", action)
                            .w_full()
                            .disabled(self.is_busy || self.is_missing)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
            .child(
                div()
                    .h(CONTROL)
                    .px(PADDING)
                    .text_center()
                    .child(match &self.error {
                        Some(error) => detail(error.clone()).text_color(style::danger()),
                        None => detail(hint),
                    }),
            )
            .when(can_choose_folder, |form| {
                form.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(
                            style::quiet_button("folder", "Use another folder", cx).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.choose_folder(window, cx);
                                }),
                            ),
                        )
                        .when(!self.is_missing, |column| {
                            column.child(detail(short_path(&self.path)))
                        }),
                )
            })
    }
}

fn is_too_short(password: &str) -> bool {
    password.chars().count() < MIN_CHARS
}

fn short_path(path: &Path) -> String {
    dirs::home_dir()
        .and_then(|home| Some(Path::new("~").join(path.strip_prefix(home).ok()?)))
        .unwrap_or_else(|| path.to_owned())
        .display()
        .to_string()
}

fn default_path() -> PathBuf {
    dirs::data_local_dir().unwrap_or_default().join(APP)
}

fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_default()
        .join(APP)
        .join("vault")
}

fn remembered_path() -> Option<PathBuf> {
    let path = fs::read(config_path()).ok()?;
    (!path.is_empty()).then(|| OsString::from_vec(path).into())
}

fn remember_path(path: &Path) -> Result<()> {
    let config = config_path();
    let save = || {
        fs::create_dir_all(config.parent().unwrap_or(&config))?;
        fs::write(&config, path.as_os_str().as_encoded_bytes())
    };
    save().context("Could not save the location of the vault")
}
