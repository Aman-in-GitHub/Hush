use std::{
    collections::HashMap,
    ffi::OsStr,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use async_channel::Receiver;
use gpui_kit::{
    assets::IconName,
    component::{
        WindowExt as _,
        dialog::{DialogAction, DialogClose},
        input::{Input, InputEvent, InputState},
        menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
        notification::Notification,
        window_paddings,
    },
    prelude::*,
    *,
};

use crate::{
    app::Lock,
    crypto::Id,
    import::{self, Added, Imported, Original, Progress},
    media::{self, Kind},
    password::PasswordForm,
    style::{
        self, CONTROL, DIALOG, GAP, HEADER, LARGE_ICON, PADDING, SIDEBAR, SPACE, TITLE, detail,
        icon, icon_button, title,
    },
    vault::{self, Entry, FolderId, Preview, Stored, Vault},
    viewer::{Viewer, ViewerEvent},
};

const TILE_WIDTH: f32 = 200.;
const TILE_RATIO: f32 = 0.75;
const THUMBNAILS_KEPT: usize = 240;

pub struct Library {
    vault: Vault,
    folder: Option<FolderId>,
    visible: Vec<Id>,
    selection: Vec<Id>,
    thumbnails: HashMap<Stored, Option<Arc<RenderImage>>>,
    search: Entity<InputState>,
    is_searching: bool,
    has_sidebar: bool,
    import: Option<Import>,
    viewer: Option<Entity<Viewer>>,
    password: Option<Entity<PasswordForm>>,
    columns: usize,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

struct Import {
    progress: Progress,
    results: Receiver<Imported>,
    started: u64,
    folder: Option<FolderId>,
    roots: Vec<PathBuf>,
    originals: Vec<Original>,
    failed: usize,
    _task: Task<()>,
}

impl Library {
    pub fn new(vault: Vault, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let subscriptions = [
            cx.subscribe(&search, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh(cx);
                }
            }),
            cx.on_focus_lost(window, |this, window, cx| {
                if !window.has_active_dialog(cx) {
                    this.restore_focus(window, cx);
                }
            }),
        ];
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        if vault.was_recovered() {
            window.push_notification(
                Notification::warning(
                    "The list of your files was damaged, so Hush used its backup",
                ),
                cx,
            );
        }
        let mut library = Self {
            vault,
            folder: None,
            visible: Vec::new(),
            selection: Vec::new(),
            thumbnails: HashMap::new(),
            search,
            is_searching: false,
            has_sidebar: true,
            import: None,
            viewer: None,
            password: None,
            columns: 1,
            scroll: UniformListScrollHandle::new(),
            focus,
            _subscriptions: subscriptions,
        };
        library.refresh(cx);
        library
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_viewer(window, cx);
        if let Some(import) = &self.import {
            import.progress.cancel();
            import.results.close();
            self.take_results(Vec::new(), window, cx);
        }
        self.import = None;
        for image in self.thumbnails.drain().filter_map(|(_, image)| image) {
            cx.drop_image(image, Some(window));
        }
    }

    fn restore_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = &self.viewer {
            viewer.update(cx, |viewer, cx| viewer.focus(window, cx));
        } else if let Some(password) = &self.password {
            password.update(cx, |password, cx| password.focus(window, cx));
        } else if self.is_searching {
            self.search
                .update(cx, |search, cx| search.focus(window, cx));
        } else {
            self.focus.focus(window, cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_lowercase();
        let mut entries: Vec<_> = self
            .vault
            .entries()
            .iter()
            .filter(|entry| self.folder.is_none() || entry.folder == self.folder)
            .map(|entry| (entry.name.to_lowercase(), entry))
            .filter(|(name, _)| name.contains(&query))
            .collect();
        entries.sort_by(|(a_name, a), (b_name, b)| {
            b.added.cmp(&a.added).then_with(|| a_name.cmp(b_name))
        });
        self.visible = entries.iter().map(|(_, entry)| entry.file.id).collect();
        self.selection.retain(|id| self.visible.contains(id));
        cx.notify();
    }

    fn show_folder(
        &mut self,
        folder: Option<FolderId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder = folder;
        self.selection.clear();
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.password = None;
        self.close_viewer(window, cx);
        self.close_search(window, cx);
    }

    fn folder_name(&self) -> SharedString {
        self.vault
            .folders()
            .iter()
            .find(|folder| Some(folder.id) == self.folder)
            .map_or("All files".into(), |folder| folder.name.clone().into())
    }

    fn open_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.is_searching = true;
        self.search.update(cx, |search, cx| {
            search.set_value(text.to_owned(), window, cx);
            search.focus(window, cx);
        });
        self.refresh(cx);
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_searching = false;
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
        self.focus.focus(window, cx);
        self.refresh(cx);
    }

    fn open(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.vault.entry(id).cloned() else {
            return;
        };
        self.close_viewer(window, cx);
        self.selection = vec![id];
        let store = self.vault.store().clone();
        let viewer = cx.new(|cx| Viewer::new(store, entry, window, cx));
        cx.subscribe_in(&viewer, window, |this, _, event, window, cx| match event {
            ViewerEvent::Edited => {
                this.save_text(window, cx);
            }
        })
        .detach();
        self.viewer = Some(viewer);
        cx.notify();
    }

    fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_text(window, cx);
        if let Some(viewer) = self.viewer.take() {
            viewer.update(cx, |viewer, cx| viewer.close(cx));
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    fn save_text(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(viewer) = self.viewer.clone() else {
            return true;
        };
        let Some(text) = viewer.update(cx, |viewer, cx| viewer.unsaved_text(cx)) else {
            return true;
        };
        let old = viewer.read(cx).entry().clone();
        let save = || -> Result<Entry> {
            let file = self.vault.store().write(text.as_bytes())?;
            let mut entry = Entry::new(file, old.name, Kind::Text, media::text_preview(&text));
            entry.folder = old.folder;
            self.vault.replace(old.file.id, entry.clone())?;
            Ok(entry)
        };
        let saved = report(save().context("Could not save the file"), window, cx);
        let is_saved = saved.is_some();
        viewer.update(cx, |viewer, cx| match saved {
            Some(entry) => {
                self.selection = vec![entry.file.id];
                viewer.set_entry(entry, cx);
            }
            None => viewer.keep_unsaved(),
        });
        self.refresh(cx);
        is_saved
    }

    fn step(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .viewer
            .as_ref()
            .map(|viewer| viewer.read(cx).entry().file.id);
        let next = self
            .visible
            .iter()
            .position(|id| Some(*id) == current)
            .and_then(|index| index.checked_add_signed(by))
            .and_then(|index| self.visible.get(index).copied());
        if let Some(next) = next {
            self.open(next, window, cx);
        }
    }

    fn targets(&self, cx: &App) -> Vec<Id> {
        match &self.viewer {
            Some(viewer) => vec![viewer.read(cx).entry().file.id],
            None => self.selection.clone(),
        }
    }

    fn select(&mut self, id: Id, modifiers: Modifiers, cx: &mut Context<Self>) {
        let position = |id: &Id| self.visible.iter().position(|other| other == id);
        if modifiers.control {
            if let Some(index) = self.selection.iter().position(|other| *other == id) {
                self.selection.remove(index);
            } else {
                self.selection.push(id);
            }
        } else if modifiers.shift
            && let Some(start) = self.selection.first().and_then(position)
            && let Some(end) = position(&id)
        {
            let range = &self.visible[start.min(end)..=start.max(end)];
            let first = self.visible[start];
            self.selection = vec![first];
            self.selection
                .extend(range.iter().filter(|other| **other != first));
        } else {
            self.selection = vec![id];
        }
        cx.notify();
    }

    fn move_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(last) = self.visible.len().checked_sub(1) else {
            return;
        };
        let current = self
            .selection
            .last()
            .and_then(|id| self.visible.iter().position(|other| other == id));
        let next = current.map_or(0, |index| index.saturating_add_signed(by).min(last));
        self.selection = vec![self.visible[next]];
        self.scroll
            .scroll_to_item(next / self.columns, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn choose_files(&mut self, folders: bool, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                this.update_in(cx, |this, window, cx| this.add_files(paths, window, cx))?;
            }
            anyhow::Ok(())
        })
        .detach();
    }

    fn add_files(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.import.is_some() {
            window.push_notification(
                Notification::info("Wait until the current files are added"),
                cx,
            );
            return;
        }
        let roots: Vec<_> = paths
            .into_iter()
            .map(|path| path.canonicalize().unwrap_or(path))
            .collect();
        let (sender, results) = async_channel::bounded(16);
        let progress = Progress::default();
        cx.background_spawn({
            let (roots, vault) = (roots.clone(), self.vault.path().to_owned());
            let (store, progress) = (self.vault.store().clone(), progress.clone());
            async move { import::run(&roots, &vault, &store, &progress, &sender) }
        })
        .detach();

        let task = cx.spawn_in(window, {
            let results = results.clone();
            async move |this, cx| {
                while let Ok(first) = results.recv().await {
                    let taken = this.update_in(cx, |this, window, cx| {
                        this.take_results(vec![first], window, cx);
                    });
                    if taken.is_err() {
                        return;
                    }
                }
                let _ = this.update_in(cx, Self::finish_import);
            }
        });
        self.import = Some(Import {
            progress,
            results,
            started: vault::now(),
            folder: self.folder,
            roots,
            originals: Vec::new(),
            failed: 0,
            _task: task,
        });
        cx.notify();
    }

    fn take_results(
        &mut self,
        mut results: Vec<Imported>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(import) = &mut self.import else {
            return;
        };
        while let Ok(result) = import.results.try_recv() {
            results.push(result);
        }
        let mut entries = Vec::new();
        for result in results {
            let Imported::Added(added) = result else {
                import.failed += 1;
                continue;
            };
            let Added {
                mut entry,
                folder,
                original,
            } = *added;
            entry.added = import.started;
            entry.folder = match folder {
                Some(name) => self.vault.folder_named(&name).ok(),
                None => import.folder,
            };
            entries.push(entry);
            import.originals.push(original);
        }
        let count = entries.len();
        if report(self.vault.add(entries), window, cx).is_none() {
            import.progress.cancel();
            import.originals.truncate(import.originals.len() - count);
        }
        self.refresh(cx);
    }

    fn finish_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(import) = self.import.take() else {
            return;
        };
        cx.notify();
        if import.failed > 0 {
            window.push_notification(
                Notification::error(format!("{} could not be added", files(import.failed))),
                cx,
            );
        }
        let count = import.originals.len();
        if count == 0 {
            return;
        }
        let work = Arc::new((import.originals, import.roots));
        confirm(
            Question {
                title: format!("{} added", files(count)),
                description: "Delete the originals from this computer? Only the copies in your \
                              vault will stay.",
                yes: "Delete originals",
                no: "Keep",
            },
            move |window, cx| {
                let work = work.clone();
                let delete =
                    cx.background_spawn(async move { import::delete_originals(&work.0, &work.1) });
                window
                    .spawn(cx, async move |cx| {
                        let kept = delete.await;
                        if kept > 0 {
                            cx.update(|window, cx| {
                                let message = format!("{} could not be deleted", files(kept));
                                window.push_notification(Notification::error(message), cx);
                            })?;
                        }
                        anyhow::Ok(())
                    })
                    .detach();
            },
            window,
            cx,
        );
    }

    fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for item in cx
            .read_from_clipboard()
            .into_iter()
            .flat_map(ClipboardItem::into_entries)
        {
            match item {
                ClipboardEntry::ExternalPaths(paths) => {
                    self.add_files(paths.paths().to_vec(), window, cx);
                    return;
                }
                ClipboardEntry::Image(image) => {
                    self.add_image(image, window, cx);
                    return;
                }
                ClipboardEntry::String(_) => {}
            }
        }
    }

    fn add_image(&mut self, image: Image, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.vault.store().clone();
        let folder = self.folder;
        let work = cx.background_spawn(async move {
            let file = store.write(image.bytes())?;
            let preview = media::preview(&store, file, Kind::Image).unwrap_or_default();
            let name = format!("Pasted image.{}", image.format.extension());
            let mut entry = Entry::new(file, name, Kind::Image, preview);
            entry.folder = folder;
            anyhow::Ok(entry)
        });
        cx.spawn_in(window, async move |this, cx| {
            let entry = work.await;
            this.update_in(cx, |this, window, cx| {
                let added = entry
                    .and_then(|entry| this.vault.add(vec![entry]))
                    .context("Could not add the image");
                report(added, window, cx);
                this.refresh(cx);
            })
        })
        .detach();
    }

    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_text(window, cx);
        let Some(entry) = self
            .targets(cx)
            .last()
            .and_then(|id| self.vault.entry(*id).cloned())
        else {
            return;
        };
        let id = entry.file.id;
        self.ask_name(
            "Rename",
            &entry.name,
            window,
            cx,
            move |this, name, _, cx| {
                this.vault.rename(id, name)?;
                if let Some(viewer) = &this.viewer
                    && let Some(entry) = this.vault.entry(id).cloned()
                {
                    viewer.update(cx, |viewer, cx| {
                        viewer.set_entry(entry, cx);
                    });
                }
                Ok(())
            },
        );
    }

    fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_name("New folder", "", window, cx, |this, name, _, _| {
            this.vault.folder_named(name).map(drop)
        });
    }

    fn move_to_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_name("New folder", "", window, cx, |this, name, window, cx| {
            let folder = this.vault.folder_named(name)?;
            this.move_files(Some(folder), window, cx);
            Ok(())
        });
    }

    fn rename_folder(&mut self, id: FolderId, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .vault
            .folders()
            .iter()
            .find(|folder| folder.id == id)
            .map(|folder| folder.name.clone())
            .unwrap_or_default();
        self.ask_name(
            "Rename folder",
            &name,
            window,
            cx,
            move |this, name, _, _| this.vault.rename_folder(id, name),
        );
    }

    fn ask_name(
        &self,
        heading: &'static str,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        save: impl Fn(&mut Self, &str, &mut Window, &mut Context<Self>) -> Result<()> + 'static,
    ) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Name")
                .default_value(name.to_owned())
        });
        let this = cx.weak_entity();
        let save = std::rc::Rc::new(save);
        window.open_dialog(cx, {
            let input = input.clone();
            move |dialog, _, cx| {
                let (this, input, save) = (this.clone(), input.clone(), save.clone());
                let field = style::field(&input);
                dialog
                    .w(DIALOG)
                    .close_button(false)
                    .centered()
                    .title(heading)
                    .child(field)
                    .footer(answers(
                        DialogAction::new().child(style::accent_button("yes", "Save")),
                        "Cancel",
                        cx,
                    ))
                    .on_ok(move |_, window, cx| {
                        let name = input.read(cx).value();
                        this.update(cx, |this, cx| {
                            let saved = save(this, &name, window, cx);
                            let saved = report(saved, window, cx);
                            this.refresh(cx);
                            saved.is_some()
                        })
                        .unwrap_or(true)
                    })
            }
        });
        let stem = Path::new(name).file_stem().map_or(0, OsStr::len);
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.set_selected_range(0..stem, cx);
        });
    }

    fn move_files(
        &mut self,
        folder: Option<FolderId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = self.targets(cx);
        report(self.vault.move_to(&ids, folder), window, cx);
        if let Some(viewer) = &self.viewer
            && let Some(entry) = self.vault.entry(viewer.read(cx).entry().file.id).cloned()
        {
            viewer.update(cx, |viewer, cx| viewer.set_entry(entry, cx));
        }
        self.refresh(cx);
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_text(window, cx);
        let ids = self.targets(cx);
        let title = match &ids[..] {
            [] => return,
            [id] => match self.vault.entry(*id) {
                Some(entry) => format!("Delete {}?", entry.name),
                None => return,
            },
            _ => format!("Delete {}?", files(ids.len())),
        };
        let this = cx.weak_entity();
        confirm(
            Question {
                title,
                description: "This can't be undone.",
                yes: "Delete",
                no: "Cancel",
            },
            move |window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.close_viewer(window, cx);
                    report(this.vault.remove(&ids), window, cx);
                    this.refresh(cx);
                });
            },
            window,
            cx,
        );
    }

    fn delete_folder(&mut self, id: FolderId, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        confirm(
            Question {
                title: "Delete this folder?".into(),
                description: "Its files stay in your vault, under All files.",
                yes: "Delete",
                no: "Cancel",
            },
            move |window, cx| {
                let _ = this.update(cx, |this, cx| {
                    report(this.vault.remove_folder(id), window, cx);
                    if this.folder == Some(id) {
                        this.folder = None;
                    }
                    this.refresh(cx);
                });
            },
            window,
            cx,
        );
    }

    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_text(window, cx);
        let ids = self.targets(cx);
        let entries: Vec<_> = ids
            .iter()
            .filter_map(|id| self.vault.entry(*id))
            .map(|entry| (entry.file, entry.name.clone()))
            .collect();
        if entries.is_empty() {
            return;
        }
        let this = cx.weak_entity();
        confirm(
            Question {
                title: format!("Export {}?", files(entries.len())),
                description: "The exported copy is not protected. Anyone who can use this \
                              computer can open it.",
                yes: "Export",
                no: "Cancel",
            },
            move |window, cx| {
                let entries = entries.clone();
                let _ = this.update(cx, |this, cx| this.write_exports(entries, window, cx));
            },
            window,
            cx,
        );
    }

    fn write_exports(
        &mut self,
        entries: Vec<(Stored, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_default();
        let destination = match &entries[..] {
            [(_, name)] => {
                let path = cx.prompt_for_new_path(&start, Some(name));
                cx.background_spawn(async move { path.await.ok()?.ok()? })
            }
            _ => {
                let paths = cx.prompt_for_paths(PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Export".into()),
                });
                cx.background_spawn(async move { paths.await.ok()?.ok()??.into_iter().next() })
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(destination) = destination.await else {
                return Ok(());
            };
            let store = this.read_with(cx, |this, _| this.vault.store().clone())?;
            let work = cx.background_spawn(async move {
                for (file, name) in &entries {
                    let path = if entries.len() == 1 {
                        destination.clone()
                    } else {
                        unused_path(&destination, name)
                    };
                    store.export(*file, &path)?;
                }
                anyhow::Ok(entries.len())
            });
            let exported = work.await;
            cx.update(|window, cx| {
                if let Some(count) = report(exported, window, cx) {
                    let message = format!("{} exported", files(count));
                    window.push_notification(Notification::success(message), cx);
                }
            })
        })
        .detach();
    }

    fn change_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_viewer(window, cx);
        let this = cx.weak_entity();
        let path = self.vault.path().to_owned();
        let changed = move |access, window: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| {
                let changed = this
                    .vault
                    .change_access(access)
                    .context("Could not change the password");
                if report(changed, window, cx).is_some() {
                    window.push_notification(Notification::success("Password changed"), cx);
                }
                this.close_password(window, cx);
            });
        };
        self.password = Some(cx.new(|cx| PasswordForm::change(path, changed, window, cx)));
        cx.notify();
    }

    fn close_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        } else if self.viewer.is_some() {
            if self.save_text(window, cx) {
                self.close_viewer(window, cx);
            }
        } else if self.password.is_some() {
            self.close_password(window, cx);
        } else if self.is_searching {
            self.close_search(window, cx);
        } else {
            self.selection.clear();
            cx.notify();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Keystroke {
            key,
            key_char,
            modifiers,
            ..
        } = &event.keystroke;
        if window.default_prevented() || window.has_active_dialog(cx) {
            return;
        }
        if key == "escape" {
            self.go_back(window, cx);
            return;
        }
        if self.password.is_some() {
            return;
        }
        if let Some(viewer) = self.viewer.clone() {
            let is_image = viewer.read(cx).is_image();
            match key.as_str() {
                "left" if is_image => self.step(-1, window, cx),
                "right" if is_image => self.step(1, window, cx),
                _ => {}
            }
            return;
        }
        if modifiers.control {
            match key.as_str() {
                "a" if !self.is_searching => self.selection.clone_from(&self.visible),
                "v" if !self.is_searching => self.paste(window, cx),
                "f" => self.open_search("", window, cx),
                _ => return,
            }
            cx.notify();
            return;
        }
        let columns = self.columns.cast_signed();
        match key.as_str() {
            "enter" => {
                let first = self.selection.last().or(self.visible.first()).copied();
                if let Some(id) = first {
                    self.open(id, window, cx);
                }
            }
            "down" => self.move_selection(columns, cx),
            "up" => self.move_selection(-columns, cx),
            _ if self.is_searching => {}
            "left" => self.move_selection(-1, cx),
            "right" => self.move_selection(1, cx),
            "delete" => self.delete(window, cx),
            "f2" => self.rename(window, cx),
            _ => {
                if !modifiers.alt
                    && !modifiers.platform
                    && let Some(text) = key_char
                    && text.chars().all(char::is_alphanumeric)
                {
                    self.open_search(text, window, cx);
                    cx.stop_propagation();
                }
            }
        }
    }

    fn thumbnail(&mut self, file: Stored, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        if let Some(image) = self.thumbnails.get(&file) {
            return image.clone();
        }
        self.thumbnails.insert(file, None);
        let store = self.vault.store().clone();
        let work = cx.background_spawn(async move { media::load_thumbnail(&store, file) });
        cx.spawn(async move |this, cx| {
            let image = work.await.ok();
            this.update(cx, |this, cx| {
                if let Some(slot) = this.thumbnails.get_mut(&file) {
                    *slot = image;
                    cx.notify();
                }
            })
        })
        .detach();
        None
    }

    fn forget_thumbnails(&mut self, rows: &Range<usize>, cx: &mut Context<Self>) {
        if self.thumbnails.len() <= THUMBNAILS_KEPT {
            return;
        }
        let end = (rows.end * self.columns).min(self.visible.len());
        let shown: Vec<_> = self.visible[rows.start * self.columns..end]
            .iter()
            .filter_map(|id| self.vault.entry(*id)?.thumbnail())
            .collect();
        for (_, image) in self.thumbnails.extract_if(|file, _| !shown.contains(file)) {
            if let Some(image) = image {
                cx.drop_image(image, None);
            }
        }
    }
}

struct Question {
    title: String,
    description: &'static str,
    yes: &'static str,
    no: &'static str,
}

fn confirm(
    question: Question,
    on_yes: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let on_yes = std::rc::Rc::new(on_yes);
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_yes = on_yes.clone();
        dialog
            .w(DIALOG)
            .close_button(false)
            .centered()
            .title(question.title.clone())
            .child(div().text_color(style::muted()).child(question.description))
            .footer(answers(
                style::text_button("yes", question.yes)
                    .w_full()
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        on_yes(window, cx);
                    }),
                question.no,
                cx,
            ))
    });
}

fn answers(yes: impl IntoElement, no: &'static str, cx: &App) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .justify_end()
        .gap(SPACE)
        .child(
            div()
                .flex_1()
                .child(DialogClose::new().child(style::quiet_button("no", no, cx))),
        )
        .child(div().flex_1().child(yes))
}

fn files(count: usize) -> String {
    match count {
        1 => "1 file".into(),
        _ => format!("{count} files"),
    }
}

fn unused_path(folder: &Path, name: &str) -> PathBuf {
    let path = folder.join(name);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    std::iter::once(path.clone())
        .chain((2..).map(|number| folder.join(format!("{stem} {number}{extension}"))))
        .find(|path| !path.exists())
        .unwrap_or(path)
}

fn report<T>(result: Result<T>, window: &mut Window, cx: &mut App) -> Option<T> {
    result
        .map_err(|error| window.push_notification(Notification::error(format!("{error:#}")), cx))
        .ok()
}

impl Library {
    fn render_header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_browsing = self.viewer.is_none() && self.password.is_none();
        let start = if is_browsing {
            icon_button("sidebar", "Show or hide folders", IconName::PanelLeft, cx).on_click(
                cx.listener(|this, _, _, cx| {
                    this.has_sidebar = !this.has_sidebar;
                    cx.notify();
                }),
            )
        } else {
            icon_button("back", "Back", IconName::ArrowLeft, cx)
                .on_click(cx.listener(|this, _, window, cx| this.go_back(window, cx)))
        };
        let heading = match &self.viewer {
            Some(viewer) => title(viewer.read(cx).entry().name.clone())
                .truncate()
                .into_any_element(),
            None if self.password.is_some() => div().into_any_element(),
            None if self.is_searching => div()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    Input::new(&self.search)
                        .appearance(false)
                        .px_0()
                        .h(CONTROL)
                        .text_size(TITLE)
                        .line_height(CONTROL)
                        .font_weight(FontWeight::MEDIUM),
                )
                .into_any_element(),
            None => title(self.folder_name()).truncate().into_any_element(),
        };
        style::header()
            .child(start.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()))
            .child(div().flex_1().min_w_0().child(heading))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(SPACE)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(self.import.as_ref().map(|import| {
                        let done = import.originals.len() + import.failed;
                        let progress = import.progress.clone();
                        div()
                            .flex()
                            .items_center()
                            .child(detail(format!(
                                "Adding {done} of {}",
                                import.progress.total()
                            )))
                            .child(
                                style::quiet_button("stop", "Stop", cx)
                                    .on_click(move |_, _, _| progress.cancel()),
                            )
                    }))
                    .when(is_browsing, |bar| {
                        bar.child(
                            icon_button("search", "Search", IconName::Search, cx).on_click(
                                cx.listener(|this, _, window, cx| {
                                    if this.is_searching {
                                        this.close_search(window, cx);
                                    } else {
                                        this.open_search("", window, cx);
                                    }
                                }),
                            ),
                        )
                        .child(self.render_add(cx))
                    })
                    .when(self.viewer.is_some(), |bar| {
                        let library = cx.weak_entity();
                        bar.child(
                            icon_button("more", "More", IconName::Ellipsis, cx).dropdown_menu(
                                move |menu, window, cx| file_menu(menu, &library, window, cx),
                            ),
                        )
                    })
                    .when(
                        matches!(window.window_decorations(), Decorations::Client { .. }),
                        |bar| bar.child(style::close_button(cx)),
                    ),
            )
    }

    fn render_add(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let library = cx.weak_entity();
        style::accent_button("add", "Add").dropdown_menu(move |menu, _, _| {
            let item = |label: &'static str, folders: bool| {
                let library = library.clone();
                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    let _ = library.update(cx, |this, cx| this.choose_files(folders, window, cx));
                })
            };
            menu.item(item("Files", false)).item(item("Folder", true))
        })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entries = self.vault.entries();
        let library = cx.weak_entity();
        let folders = self.vault.folders().iter().map(|folder| {
            let id = folder.id;
            let count = entries
                .iter()
                .filter(|entry| entry.folder == Some(id))
                .count();
            let library = library.clone();
            sidebar_row(
                ("folder", u64::from(id)),
                IconName::Folder,
                folder.name.clone(),
                self.folder == Some(id),
            )
            .child(div().text_size(style::DETAIL).child(count.to_string()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.show_folder(Some(id), window, cx);
            }))
            .context_menu(move |menu, _, _| {
                let (rename, delete) = (library.clone(), library.clone());
                menu.item(PopupMenuItem::new("Rename").on_click(move |_, window, cx| {
                    let _ = rename.update(cx, |this, cx| this.rename_folder(id, window, cx));
                }))
                .item(PopupMenuItem::new("Delete").on_click(move |_, window, cx| {
                    let _ = delete.update(cx, |this, cx| this.delete_folder(id, window, cx));
                }))
            })
        });
        div()
            .w(SIDEBAR)
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .px(PADDING - SPACE)
            .pb(PADDING - SPACE)
            .child(
                sidebar_row(
                    "all",
                    IconName::LayoutGrid,
                    "All files",
                    self.folder.is_none(),
                )
                .child(
                    div()
                        .text_size(style::DETAIL)
                        .child(entries.len().to_string()),
                )
                .on_click(cx.listener(|this, _, window, cx| this.show_folder(None, window, cx))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl(SPACE)
                    .pt(GAP)
                    .child(detail("Folders"))
                    .child(
                        icon_button("new-folder", "New folder", IconName::Plus, cx).on_click(
                            cx.listener(|this, _, window, cx| {
                                this.new_folder(window, cx);
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .id("folders")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(folders),
            )
            .child(
                sidebar_row("password", IconName::KeyRound, "Change password", false)
                    .on_click(cx.listener(|this, _, window, cx| this.change_password(window, cx))),
            )
            .child(
                sidebar_row("lock", IconName::Lock, "Lock vault", false)
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(Lock), cx)),
            )
    }

    fn render_grid(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        if self.visible.is_empty() {
            let message = if self.is_searching {
                "Nothing found"
            } else {
                "Drop files here"
            };
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .pb(HEADER)
                .text_color(style::muted())
                .child(message)
                .into_any_element();
        }
        let paddings = window_paddings(window);
        let sidebar = if self.has_sidebar { SIDEBAR } else { PADDING };
        let width = f32::from(
            window.viewport_size().width - paddings.left - paddings.right - sidebar - PADDING,
        );
        let gap = f32::from(GAP);
        self.columns = (((width + gap) / (TILE_WIDTH + gap)) as usize).max(1);
        let columns = self.columns as f32;
        let tile_width = px((width - gap * (columns - 1.)) / columns);

        uniform_list(
            "grid",
            self.visible.len().div_ceil(self.columns),
            cx.processor(move |this, rows: Range<usize>, _, cx| {
                this.forget_thumbnails(&rows, cx);
                rows.map(|row| {
                    let start = row * this.columns;
                    let end = (start + this.columns).min(this.visible.len());
                    let ids = this.visible[start..end].to_vec();
                    div().flex().gap(GAP).pb(GAP).children(
                        ids.into_iter()
                            .filter_map(|id| this.render_tile(id, tile_width, cx)),
                    )
                })
                .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .size_full()
        .when(!self.has_sidebar, |grid| grid.pl(PADDING))
        .pr(PADDING)
        .into_any_element()
    }

    fn render_tile(
        &mut self,
        id: Id,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let entry = self.vault.entry(id)?.clone();
        let is_selected = self.selection.contains(&id);
        let image = entry.thumbnail().and_then(|file| self.thumbnail(file, cx));
        let library = cx.weak_entity();

        let tile = div()
            .id(SharedString::from(id.to_string()))
            .w(width)
            .flex_none()
            .flex()
            .flex_col()
            .gap(SPACE)
            .role(Role::Button)
            .aria_label(entry.name.clone())
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(width * TILE_RATIO)
                    .overflow_hidden()
                    .bg(style::surface())
                    .hover(|tile| tile.bg(style::raised()))
                    .child(render_preview(&entry, image))
                    .when(is_selected, |tile| {
                        tile.child(
                            div()
                                .absolute()
                                .inset_0()
                                .border_2()
                                .border_color(style::accent()),
                        )
                    }),
            )
            .child(
                div()
                    .px(SPACE)
                    .truncate()
                    .text_color(style::muted())
                    .when(is_selected, style::selected)
                    .child(entry.name),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    this.open(id, window, cx);
                } else {
                    this.select(id, event.modifiers(), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    if !this.selection.contains(&id) {
                        this.select(id, Modifiers::default(), cx);
                    }
                }),
            )
            .context_menu(move |menu, window, cx| file_menu(menu, &library, window, cx));
        Some(tile)
    }
}

fn render_preview(entry: &Entry, image: Option<Arc<RenderImage>>) -> AnyElement {
    let picture = |image| img(ImageSource::Render(image)).size_full();
    let symbol = |name| {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(icon(name).size(LARGE_ICON).text_color(style::muted()))
    };
    let content = match (&entry.preview, image) {
        (Preview::Text(text), _) => div()
            .size_full()
            .overflow_hidden()
            .p(GAP)
            .text_size(style::DETAIL)
            .text_color(style::muted())
            .child(text.clone()),
        (_, Some(image)) if entry.kind == Kind::Pdf => div()
            .size_full()
            .pt(GAP)
            .flex()
            .justify_center()
            .child(picture(image).w(relative(0.6)).h(relative(1.6))),
        (_, Some(image)) => div()
            .size_full()
            .child(picture(image).object_fit(ObjectFit::Cover)),
        (
            Preview::Image(_)
            | Preview::Media {
                poster: Some(_), ..
            },
            None,
        ) => div(),
        (_, None) => symbol(match entry.kind {
            Kind::Image => IconName::Image,
            Kind::Video => IconName::Film,
            Kind::Audio => IconName::AudioLines,
            Kind::Pdf | Kind::Text => IconName::FileText,
            Kind::Other => IconName::File,
        }),
    };
    let length = match entry.preview {
        Preview::Media { seconds, .. } if seconds > 0 => Some(media::format_seconds(seconds)),
        _ => None,
    };
    content
        .children(length.map(|length| {
            div()
                .absolute()
                .right(SPACE)
                .bottom(SPACE)
                .px(SPACE)
                .bg(style::background().opacity(0.8))
                .text_size(style::DETAIL)
                .child(length)
        }))
        .into_any_element()
}

fn sidebar_row(
    id: impl Into<ElementId>,
    name: IconName,
    label: impl Into<SharedString>,
    is_selected: bool,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .h(CONTROL)
        .flex_none()
        .flex()
        .items_center()
        .gap(SPACE)
        .px(SPACE)
        .text_color(style::muted())
        .map(|row| {
            if is_selected {
                style::selected(row)
            } else {
                row.hover(|row| row.bg(style::raised()))
            }
        })
        .child(icon(name))
        .child(div().flex_1().truncate().child(label))
}

fn file_menu(
    menu: PopupMenu,
    library: &WeakEntity<Library>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let Some(this) = library.upgrade() else {
        return menu;
    };
    let action = |label: &'static str, action: Action| {
        let library = library.clone();
        PopupMenuItem::new(label).on_click(move |_, window, cx| {
            let _ = library.update(cx, |this, cx| action(this, window, cx));
        })
    };
    let state = this.read(cx);
    let is_single = state.targets(cx).len() == 1;
    let folders: Vec<_> = std::iter::once((None, "No folder".into()))
        .chain(
            state
                .vault
                .folders()
                .iter()
                .map(|folder| (Some(folder.id), SharedString::from(folder.name.clone()))),
        )
        .collect();
    let move_to = {
        let library = library.clone();
        move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            for (id, name) in folders.clone() {
                let library = library.clone();
                menu = menu.item(PopupMenuItem::new(name).on_click(move |_, window, cx| {
                    let _ = library.update(cx, |this, cx| this.move_files(id, window, cx));
                }));
            }
            let library = library.clone();
            menu.separator()
                .item(
                    PopupMenuItem::new("New folder").on_click(move |_, window, cx| {
                        let _ = library.update(cx, |this, cx| this.move_to_new_folder(window, cx));
                    }),
                )
        }
    };
    menu.when(is_single, |menu| {
        menu.item(action("Rename", Library::rename))
    })
    .submenu("Move to", window, cx, move_to)
    .item(action("Export", Library::export))
    .separator()
    .item(action("Delete", Library::delete))
}

type Action = fn(&mut Library, &mut Window, &mut Context<Library>);

impl Render for Library {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_covered = self.viewer.is_some() || self.password.is_some();
        let content = if let Some(viewer) = &self.viewer {
            viewer.clone().into_any_element()
        } else if let Some(password) = &self.password {
            password.clone().into_any_element()
        } else {
            self.render_grid(window, cx)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(style::accent().opacity(0.2)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.add_files(paths.paths().to_vec(), window, cx);
            }))
            .when(!window.is_fullscreen(), |view| {
                view.child(self.render_header(window, cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(self.has_sidebar && !is_covered, |row| {
                        row.child(self.render_sidebar(cx))
                    })
                    .child(div().flex_1().min_w_0().h_full().child(content)),
            )
    }
}
