use std::borrow::Cow;

use gpui_kit::{
    assets::{Assets as DefaultAssets, IconName, icon_assets},
    component::{
        Icon, Sizable as _, Theme, ThemeMode, TitleBar,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        input::{Input, InputState},
    },
    prelude::*,
    *,
};

use crate::app::Close;

const FONT: &str = "IBM Plex Sans";

pub const SPACE: Pixels = px(8.);
pub const GAP: Pixels = px(16.);
pub const PADDING: Pixels = px(24.);
pub const CONTROL: Pixels = px(40.);
pub const HEADER: Pixels = px(64.);
pub const SIDEBAR: Pixels = px(240.);
pub const FORM: Pixels = px(340.);
pub const DIALOG: Pixels = px(400.);

pub const ICON: Pixels = px(18.);
pub const EDGE: Pixels = px(13.);
pub const TITLE_START: Pixels = px(49.);
pub const LARGE_ICON: Pixels = px(32.);

pub const DETAIL: Pixels = px(13.);
pub const BODY: Pixels = px(15.);
pub const TITLE: Pixels = px(22.);

const BACKGROUND: u32 = 0x0b0a08;
pub const SURFACE: u32 = 0x151310;
const RAISED: u32 = 0x221f19;
const LINE: u32 = 0x2e2a22;
const TEXT: u32 = 0xf6f3ec;
const MUTED: u32 = 0xa39c8e;
const ACCENT: u32 = 0xf5b83d;
const ACCENT_HOVER: u32 = 0xffcb61;
const DANGER: u32 = 0xff6b61;

icon_assets!(
    Icons,
    [
        ArrowLeft, AudioLines, File, FileText, Film, Folder, Image, KeyRound, LayoutGrid, Lock,
        Maximize, Minimize, PanelLeft, Pause, Play, Plus, Search, Volume2, VolumeX,
    ]
);

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match Icons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => DefaultAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        DefaultAssets.list(path)
    }
}

pub fn background() -> Rgba {
    rgb(BACKGROUND)
}

pub fn surface() -> Rgba {
    rgb(SURFACE)
}

pub fn raised() -> Rgba {
    rgb(RAISED)
}

pub fn line() -> Rgba {
    rgb(LINE)
}

pub fn text() -> Rgba {
    rgb(TEXT)
}

pub fn muted() -> Rgba {
    rgb(MUTED)
}

pub fn accent() -> Rgba {
    rgb(ACCENT)
}

pub fn danger() -> Rgba {
    rgb(DANGER)
}

pub fn apply_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        theme.font_family = FONT.into();
        theme.font_size = BODY;
        theme.radius = Pixels::ZERO;
        theme.radius_lg = Pixels::ZERO;
        theme.shadow = false;
        theme.notification.placement = Anchor::BottomRight;
        theme.focus_ring = false;
        theme.background = background().into();
        theme.foreground = text().into();
        theme.muted = surface().into();
        theme.muted_foreground = muted().into();
        theme.popover = surface().into();
        theme.popover_foreground = text().into();
        theme.accent = accent().into();
        theme.accent_foreground = background().into();
        theme.border = line().into();
        theme.input = line().into();
        theme.ring = accent().into();
        theme.caret = text().into();
        theme.selection = accent().opacity(0.4).into();
        theme.button = surface().into();
        theme.button_foreground = text().into();
        theme.button_hover = raised().into();
        theme.button_active = raised().into();
        theme.button_primary = accent().into();
        theme.button_primary_foreground = background().into();
        theme.button_primary_hover = rgb(ACCENT_HOVER).into();
        theme.button_primary_active = rgb(ACCENT_HOVER).into();
        theme.danger = danger().into();
        theme.slider_bar = accent().into();
        theme.slider_thumb = text().into();
        theme.scrollbar_thumb = raised().into();
        theme.scrollbar_thumb_hover = line().into();
        theme.title_bar = background().into();
        theme.overlay = background().opacity(0.7).into();
    });
}

pub fn title(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(TITLE)
        .font_weight(FontWeight::MEDIUM)
        .child(text.into())
}

pub fn detail(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(DETAIL)
        .text_color(muted())
        .child(text.into())
}

pub fn selected<T: Styled>(element: T) -> T {
    element.bg(accent()).text_color(background())
}

pub fn icon(name: IconName) -> Icon {
    Icon::new(name).size(ICON)
}

pub fn text_button(id: &'static str, label: impl Into<SharedString>) -> Button {
    Button::new(id)
        .large()
        .label(label)
        .h(CONTROL)
        .px(GAP)
        .font_weight(FontWeight::MEDIUM)
}

pub fn accent_button(id: &'static str, label: impl Into<SharedString>) -> Button {
    text_button(id, label).primary()
}

pub fn quiet_button(id: &'static str, label: impl Into<SharedString>, cx: &App) -> Button {
    quiet(text_button(id, label), cx)
}

fn quiet(button: Button, cx: &App) -> Button {
    let variant = ButtonCustomVariant::new(cx)
        .hover(raised().into())
        .active(raised().into());
    button.custom(variant).border_1()
}

pub fn icon_button(id: &'static str, label: &'static str, name: IconName, cx: &App) -> Button {
    quiet(Button::new(id), cx)
        .key_context("Button")
        .accessibility_label(label)
        .size(CONTROL)
        .child(icon(name))
}

pub fn field(state: &Entity<InputState>) -> Input {
    Styled::h(Input::new(state).large(), CONTROL)
}

pub fn header() -> TitleBar {
    TitleBar::new()
        .window_controls(false)
        .h(HEADER)
        .px(EDGE)
        .gap(SPACE)
        .border_b_0()
}

pub fn close_button(cx: &App) -> Button {
    icon_button("close", "Close", IconName::Close, cx)
        .on_click(|_, window, cx| window.dispatch_action(Box::new(Close), cx))
}
