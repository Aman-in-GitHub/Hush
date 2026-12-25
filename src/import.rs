use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata},
    io::{self, Read, Seek as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::SystemTime,
};

use anyhow::{Result, anyhow};
use async_channel::Sender;
use walkdir::WalkDir;

use crate::{
    media::{self, Kind},
    vault::{Entry, Store},
};

const START_LEN: u64 = 8 * 1024;

#[derive(Clone, Default)]
pub struct Progress {
    total: Arc<AtomicUsize>,
    is_cancelled: Arc<AtomicBool>,
}

impl Progress {
    pub fn total(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::Relaxed)
    }
}

pub struct Original {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

impl Original {
    fn new(path: PathBuf, metadata: &Metadata) -> Self {
        Self {
            path,
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }

    fn is_unchanged(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.is_file()
                && metadata.len() == self.len
                && metadata.modified().ok() == self.modified
        })
    }
}

pub enum Imported {
    Added(Box<Added>),
    Failed,
}

pub struct Added {
    pub entry: Entry,
    pub folder: Option<String>,
    pub original: Original,
}

struct Candidate {
    path: PathBuf,
    folder: Option<String>,
}

pub fn run(
    roots: &[PathBuf],
    vault: &Path,
    store: &Store,
    progress: &Progress,
    imported: &Sender<Imported>,
) {
    let candidates = find_files(roots, vault);
    progress.total.store(candidates.len(), Ordering::Relaxed);
    for candidate in candidates {
        if progress.is_cancelled() {
            return;
        }
        let result = candidate
            .and_then(|candidate| import(store, candidate, progress))
            .unwrap_or(Imported::Failed);
        if progress.is_cancelled() && matches!(result, Imported::Failed) {
            return;
        }
        if let Err(unsent) = imported.send_blocking(result) {
            if let Imported::Added(added) = unsent.into_inner() {
                store.discard(&added.entry);
            }
            return;
        }
    }
}

pub fn delete_originals(originals: &[Original], roots: &[PathBuf]) -> usize {
    let mut kept = 0;
    let mut directories = BTreeSet::new();
    for original in originals {
        if original.is_unchanged() && fs::remove_file(&original.path).is_ok() {
            directories.extend(
                original
                    .path
                    .ancestors()
                    .skip(1)
                    .filter(|directory| roots.iter().any(|root| directory.starts_with(root)))
                    .map(Path::to_owned),
            );
        } else {
            kept += 1;
        }
    }
    for directory in directories.iter().rev() {
        let _ = fs::remove_dir(directory);
    }
    kept
}

fn find_files(roots: &[PathBuf], vault: &Path) -> Vec<Result<Candidate>> {
    let vault = vault.canonicalize().unwrap_or_else(|_| vault.to_owned());
    let mut files = Vec::new();
    for root in roots {
        if root.starts_with(&vault) {
            files.push(Err(anyhow!("This file belongs to the vault")));
            continue;
        }
        if !root.is_dir() {
            files.push(Ok(Candidate {
                path: root.clone(),
                folder: None,
            }));
            continue;
        }
        let parent = root.parent().unwrap_or(root);
        let found = WalkDir::new(root)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|item| item.path() != vault)
            .filter(|item| !matches!(item, Ok(item) if !item.file_type().is_file()));
        files.extend(found.map(|item| {
            let item = item?;
            Ok(Candidate {
                folder: item
                    .path()
                    .parent()
                    .map(|folder| folder_name(parent, folder)),
                path: item.into_path(),
            })
        }));
    }
    files
}

fn folder_name(parent: &Path, folder: &Path) -> String {
    folder
        .strip_prefix(parent)
        .unwrap_or(folder)
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" - ")
}

fn import(store: &Store, candidate: Candidate, progress: &Progress) -> Result<Imported> {
    let Candidate { path, folder } = candidate;
    let mut file = File::open(&path)?;
    let original = Original::new(path, &file.metadata()?);
    let name = original
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut start = Vec::new();
    (&mut file).take(START_LEN).read_to_end(&mut start)?;
    file.rewind()?;
    let kind = Kind::detect(&name, &start, original.len);

    let stored = store.write(Cancellable { file, progress })?;
    let preview = media::preview(store, stored, kind).unwrap_or_default();
    Ok(Imported::Added(Box::new(Added {
        entry: Entry::new(stored, name, kind, preview),
        folder,
        original,
    })))
}

struct Cancellable<'a> {
    file: File,
    progress: &'a Progress,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.progress.is_cancelled() {
            return Err(io::Error::other("Cancelled"));
        }
        self.file.read(buffer)
    }
}
