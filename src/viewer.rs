use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use gpui_kit::{
    assets::IconName,
    component::{
        Icon, InteractiveElementExt as _,
        input::{InputEvent, Textarea, TextareaState},
        slider::{Slider, SliderEvent, SliderState},
    },
    prelude::*,
    *,
};
use hayro::hayro_syntax::Pdf;

use crate::{
    media::{self, Kind},
    player::{Playback, Player, Update},
    session,
    style::{self, HEADER, LARGE_ICON, PADDING, SPACE, detail, icon_button},
    vault::{Entry, Store, Stored},
};

const UNSUPPORTED: &str = "Hush can't show this file. Export it to open it.";
const MAX_IMAGE_SIDE: u32 = 4096;
const TEXT_WIDTH: Pixels = px(760.);
const PAGE_WIDTH: Pixels = px(860.);
const PAGES_KEPT: usize = 4;
const PLAYER: &str = "Player";
const SKIP: f64 = 5.;
const SAVE_DELAY: Duration = Duration::from_millis(500);
const CONTROLS_DELAY: Duration = Duration::from_secs(2);

pub enum ViewerEvent {
    Edited,
}

pub struct Viewer {
    store: Store,
    entry: Entry,
    content: Content,
    focus: FocusHandle,
    _task: Task<()>,
}

enum Content {
    Loading,
    Failed(SharedString),
    Image(Arc<RenderImage>),
    Pdf(Pages),
    Text(Editor),
    Media(Box<Media>),
}

struct Pages {
    pdf: Arc<Pdf>,
    list: ListState,
    images: HashMap<usize, Option<Arc<RenderImage>>>,
}

struct Editor {
    input: Entity<TextareaState>,
    is_edited: bool,
    save: Option<Task<()>>,
    _subscription: Subscription,
}

struct Media {
    player: Player,
    is_video: bool,
    frame: Option<Arc<RenderImage>>,
    position: Entity<SliderState>,
    is_seeking: bool,
    awake: Option<Task<()>>,
    shows_controls: bool,
    hide_controls: Option<Task<()>>,
    _subscription: Subscription,
}

actions!(
    viewer,
    [
        TogglePlay,
        ToggleMute,
        SkipBack,
        SkipForward,
        ToggleFullscreen
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("space", TogglePlay, Some("Player && !Button")),
        KeyBinding::new("m", ToggleMute, Some(PLAYER)),
        KeyBinding::new("left", SkipBack, Some(PLAYER)),
        KeyBinding::new("right", SkipForward, Some(PLAYER)),
        KeyBinding::new("f", ToggleFullscreen, Some(PLAYER)),
    ]);
}

impl EventEmitter<ViewerEvent> for Viewer {}

impl Viewer {
    pub fn new(store: Store, entry: Entry, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (file, kind) = (entry.file, entry.kind);
        let mut viewer = Self {
            store,
            entry,
            content: Content::Loading,
            focus: cx.focus_handle(),
            _task: Task::ready(()),
        };
        viewer.focus.focus(window, cx);
        match kind {
            Kind::Image => viewer.load(
                move |store| media::load_image(&store, file, MAX_IMAGE_SIDE),
                |_, image, _, _| Content::Image(image),
                window,
                cx,
            ),
            Kind::Pdf => viewer.load(
                move |store| media::open_pdf(&store, file),
                |_, pdf, _, _| {
                    let count = pdf.pages().len();
                    Content::Pdf(Pages {
                        pdf: Arc::new(pdf),
                        list: ListState::new(count, ListAlignment::Top, PAGE_WIDTH),
                        images: HashMap::new(),
                    })
                },
                window,
                cx,
            ),
            Kind::Text => viewer.load(
                move |store| {
                    let text = str::from_utf8(&store.read(file)?).map(str::to_owned);
                    text.map_err(|_| anyhow!(UNSUPPORTED))
                },
                |_, text, window, cx| Content::Text(Editor::new(text, window, cx)),
                window,
                cx,
            ),
            Kind::Video | Kind::Audio => {
                viewer.content = viewer
                    .play(file, kind == Kind::Video, window, cx)
                    .unwrap_or_else(failed);
            }
            Kind::Other => {
                viewer.content = Content::Failed(UNSUPPORTED.into());
            }
        }
        viewer
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.content {
            Content::Text(editor) => editor.input.update(cx, |input, cx| input.focus(window, cx)),
            _ => self.focus.focus(window, cx),
        }
    }

    pub fn entry(&self) -> &Entry {
        &self.entry
    }

    pub fn set_entry(&mut self, entry: Entry, cx: &mut Context<Self>) {
        self.entry = entry;
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        let images = match std::mem::replace(&mut self.content, Content::Loading) {
            Content::Image(image) => vec![image],
            Content::Pdf(pages) => pages.images.into_values().flatten().collect(),
            Content::Media(media) => media.frame.into_iter().collect(),
            _ => Vec::new(),
        };
        for image in images {
            cx.drop_image(image, None);
        }
    }

    fn load<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(Store) -> Result<T> + Send + 'static,
        show: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) -> Content + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let work = cx.background_spawn(async move { work(store) });
        self._task = cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.content = match result {
                    Ok(value) => show(this, value, window, cx),
                    Err(error) => failed(error),
                };
                cx.notify();
            });
        });
    }

    fn play(
        &mut self,
        file: Stored,
        is_video: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Content> {
        let (sender, updates) = async_channel::bounded(2);
        let player = Player::open(self.store.clone(), file, sender)?;
        let position = cx.new(|_| SliderState::new().step(0.1));
        let subscription = cx.subscribe(&position, |this, _, event, _| {
            let Content::Media(media) = &mut this.content else {
                return;
            };
            match event {
                SliderEvent::Change(value) => {
                    media.is_seeking = true;
                    media.player.seek(f64::from(value.start()));
                }
                SliderEvent::Release(_) => media.is_seeking = false,
            }
        });
        self._task = cx.spawn_in(window, async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                let shown =
                    this.update_in(cx, |this, window, cx| this.on_update(update, window, cx));
                if shown.is_err() {
                    return;
                }
            }
        });
        Ok(Content::Media(Box::new(Media {
            player,
            is_video,
            frame: None,
            position,
            is_seeking: false,
            awake: None,
            shows_controls: true,
            hide_controls: None,
            _subscription: subscription,
        })))
    }

    fn on_update(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        let Content::Media(media) = &mut self.content else {
            return;
        };
        match update {
            Update::Frame(frame) => {
                if let Some(old) = media.frame.replace(frame) {
                    cx.drop_image(old, Some(window));
                }
            }
            Update::Playback => {
                let playback = media.player.playback();
                if playback.has_failed {
                    self.content = Content::Failed("This file could not be played".into());
                    cx.notify();
                    return;
                }
                if !media.is_seeking {
                    media.position.update(cx, |slider, cx| {
                        slider.set_max(playback.duration.max(0.1) as f32, window, cx);
                        slider.set_value(playback.position as f32, window, cx);
                    });
                }
                let is_playing = !playback.is_paused && !playback.has_ended;
                if !(media.is_video && is_playing) {
                    media.awake = None;
                } else if media.awake.is_none() {
                    media.awake = Some(cx.background_spawn(async {
                        let _ = session::keep_awake().await;
                    }));
                }
            }
        }
        cx.notify();
    }

    pub fn unsaved_text(&mut self, cx: &App) -> Option<String> {
        let Content::Text(editor) = &mut self.content else {
            return None;
        };
        editor.save = None;
        std::mem::take(&mut editor.is_edited).then(|| editor.input.read(cx).value().to_string())
    }

    pub fn keep_unsaved(&mut self) {
        if let Content::Text(editor) = &mut self.content {
            editor.is_edited = true;
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(self.content, Content::Image(_))
    }

    fn with_player(&self, action: impl FnOnce(&Player)) {
        if let Content::Media(media) = &self.content {
            action(&media.player);
        }
    }

    fn show_controls(&mut self, cx: &mut Context<Self>) {
        let Content::Media(media) = &mut self.content else {
            return;
        };
        media.shows_controls = true;
        media.hide_controls = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CONTROLS_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if let Content::Media(media) = &mut this.content {
                    media.shows_controls = false;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn render_page(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Content::Pdf(pages) = &mut self.content else {
            return div().into_any_element();
        };
        let (width, height) = pages.pdf.pages()[index].render_dimensions();
        let image = pages.images.get(&index).cloned();
        if image.is_none() {
            pages.images.insert(index, None);
            let far = |other: &usize| other.abs_diff(index) > PAGES_KEPT;
            let old: Vec<_> = pages.images.keys().copied().filter(far).collect();
            for image in old
                .iter()
                .filter_map(|old| pages.images.remove(old).flatten())
            {
                cx.drop_image(image, None);
            }
            let pdf = pages.pdf.clone();
            let pixels = (f32::from(PAGE_WIDTH) * window.scale_factor()) as u32;
            let work = cx.background_spawn(async move { media::load_page(&pdf, index, pixels) });
            cx.spawn(async move |this, cx| {
                let image = work.await.ok();
                let _ = this.update(cx, |this, cx| {
                    if let Content::Pdf(pages) = &mut this.content
                        && let Some(page) = pages.images.get_mut(&index)
                    {
                        *page = image;
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        let page = div()
            .w(PAGE_WIDTH)
            .max_w_full()
            .overflow_hidden()
            .bg(style::surface())
            .aspect_ratio(width / height)
            .relative()
            .children(image.flatten().map(|image| fill(image, ObjectFit::Contain)));
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(PADDING)
            .pb(PADDING)
            .child(page)
            .into_any_element()
    }

    fn render_media(&self, media: &Media, window: &Window, cx: &mut Context<Self>) -> Div {
        let playback = media.player.playback();
        let is_fullscreen = window.is_fullscreen();
        let screen = div()
            .id("screen")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .when(media.is_video, |screen| {
                screen.on_double_click(|_, window, _| window.toggle_fullscreen())
            });
        let screen = if media.is_video {
            let viewer = cx.weak_entity();
            let measure = move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
                let scale = window.scale_factor();
                let _ = viewer.update(cx, |this, _| {
                    if let Content::Media(media) = &this.content {
                        media.player.resize(
                            (f32::from(bounds.size.width) * scale) as u32,
                            (f32::from(bounds.size.height) * scale) as u32,
                        );
                    }
                });
            };
            screen
                .children(
                    media
                        .frame
                        .clone()
                        .map(|frame| fill(frame, ObjectFit::Contain)),
                )
                .child(canvas(measure, |_, _, _, _| {}).absolute().inset_0())
        } else {
            screen.flex().items_center().justify_center().child(
                Icon::new(IconName::AudioLines)
                    .size(LARGE_ICON * 3.)
                    .text_color(style::muted()),
            )
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .when(is_fullscreen, |media| {
                media
                    .bg(black())
                    .on_mouse_move(cx.listener(|this, _, _, cx| this.show_controls(cx)))
            })
            .child(screen)
            .when(!is_fullscreen || media.shows_controls, |column| {
                column.child(render_controls(media, playback, is_fullscreen, cx))
            })
    }
}

fn render_controls(
    media: &Media,
    playback: Playback,
    is_fullscreen: bool,
    cx: &mut Context<Viewer>,
) -> Div {
    let on_player = |action: fn(&Player)| {
        cx.listener(move |this: &mut Viewer, _: &ClickEvent, _, _| this.with_player(action))
    };
    let play = if playback.is_paused || playback.has_ended {
        icon_button("play", "Play", IconName::Play, cx)
    } else {
        icon_button("play", "Pause", IconName::Pause, cx)
    };
    let sound = if playback.is_muted {
        icon_button("sound", "Turn sound on", IconName::VolumeX, cx)
    } else {
        icon_button("sound", "Turn sound off", IconName::Volume2, cx)
    };
    let time = |seconds: f64| detail(media::format_seconds(seconds as u32)).flex_none();
    div()
        .w_full()
        .h(HEADER)
        .flex_none()
        .flex()
        .items_center()
        .gap(SPACE)
        .px(PADDING)
        .bg(style::background())
        .when(is_fullscreen, |controls| {
            controls.absolute().bottom_0().left_0().occlude()
        })
        .child(play.on_click(on_player(Player::toggle)))
        .child(time(playback.position))
        .child(Slider::new(&media.position).flex_1().mx(SPACE))
        .child(time(playback.duration))
        .child(sound.on_click(on_player(Player::toggle_mute)))
        .when(media.is_video, |controls| {
            let name = if is_fullscreen {
                IconName::Minimize
            } else {
                IconName::Maximize
            };
            controls.child(
                icon_button("fullscreen", "Full screen", name, cx)
                    .on_click(|_, window, _| window.toggle_fullscreen()),
            )
        })
}

impl Editor {
    fn new(text: String, window: &mut Window, cx: &mut Context<Viewer>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .default_value(text)
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscription = cx.subscribe(&input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change)
                && let Content::Text(editor) = &mut this.content
            {
                editor.is_edited = true;
                editor.save = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SAVE_DELAY).await;
                    let _ = this.update(cx, |_, cx| cx.emit(ViewerEvent::Edited));
                }));
            }
        });
        Self {
            input,
            is_edited: false,
            save: None,
            _subscription: subscription,
        }
    }
}

fn fill(image: Arc<RenderImage>, fit: ObjectFit) -> impl IntoElement {
    img(ImageSource::Render(image))
        .id("image")
        .absolute()
        .size_full()
        .object_fit(fit)
}

fn failed(error: anyhow::Error) -> Content {
    Content::Failed(error.to_string().into())
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.content {
            Content::Loading => div().into_any_element(),
            Content::Failed(message) => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .pb(HEADER)
                .text_color(style::muted())
                .child(message.clone())
                .into_any_element(),
            Content::Image(image) => div()
                .size_full()
                .px(PADDING)
                .pb(PADDING)
                .child(
                    div()
                        .relative()
                        .size_full()
                        .child(fill(image.clone(), ObjectFit::ScaleDown)),
                )
                .into_any_element(),
            Content::Pdf(pages) => list(
                pages.list.clone(),
                cx.processor(|this, index, window, cx| this.render_page(index, window, cx)),
            )
            .size_full()
            .into_any_element(),
            Content::Text(editor) => div()
                .size_full()
                .pl(style::TITLE_START)
                .pr(PADDING)
                .child(
                    div().h_full().w_full().max_w(TEXT_WIDTH).child(
                        Textarea::new(&editor.input)
                            .appearance(false)
                            .h(relative(1.))
                            .text_size(style::BODY)
                            .line_height(relative(1.6)),
                    ),
                )
                .into_any_element(),
            Content::Media(media) => self.render_media(media, window, cx).into_any_element(),
        };
        let media_kind = match &self.content {
            Content::Media(media) => Some(media.is_video),
            _ => None,
        };
        div()
            .size_full()
            .track_focus(&self.focus)
            .when(media_kind.is_some(), |view| {
                view.key_context(PLAYER)
                    .on_action(cx.listener(|this, _: &TogglePlay, _, _| {
                        this.with_player(Player::toggle);
                    }))
                    .on_action(cx.listener(|this, _: &ToggleMute, _, _| {
                        this.with_player(Player::toggle_mute);
                    }))
                    .on_action(cx.listener(|this, _: &SkipBack, _, _| {
                        this.with_player(|player| player.skip(-SKIP));
                    }))
                    .on_action(cx.listener(|this, _: &SkipForward, _, _| {
                        this.with_player(|player| player.skip(SKIP));
                    }))
            })
            .when(media_kind == Some(true), |view| {
                view.on_action(|_: &ToggleFullscreen, window, _| window.toggle_fullscreen())
            })
            .child(content)
    }
}
