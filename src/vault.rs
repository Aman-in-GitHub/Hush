use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    mem,
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use crate::{
    crypto::{self, FileKey, FileReader, HEADER_LEN, Hash, Id, Key},
    media::Kind,
};

const INDEX: &str = "index";
const OLD_INDEX: &str = "index.old";
const DATA: &str = "data";
const UNFINISHED: &str = "part";
const INDEX_CONTEXT: &[u8] = b"hush index 1";

pub type FolderId = u32;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Index {
    pub folders: Vec<Folder>,
    pub entries: Vec<Entry>,
    next_folder: FolderId,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub name: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    pub file: Stored,
    pub name: String,
    pub kind: Kind,
    pub folder: Option<FolderId>,
    pub added: u64,
    pub preview: Preview,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub enum Preview {
    #[default]
    None,
    Text(String),
    Image(Stored),
    Media {
        poster: Option<Stored>,
        seconds: u32,
    },
}

impl Entry {
    pub fn new(file: Stored, name: String, kind: Kind, preview: Preview) -> Self {
        Self {
            file,
            name,
            kind,
            folder: None,
            added: now(),
            preview,
        }
    }

    pub fn thumbnail(&self) -> Option<Stored> {
        match &self.preview {
            Preview::Image(image) => Some(*image),
            Preview::Media { poster, .. } => *poster,
            Preview::None | Preview::Text(_) => None,
        }
    }

    fn stored(&self) -> impl Iterator<Item = Stored> {
        [Some(self.file), self.thumbnail()].into_iter().flatten()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Stored {
    pub id: Id,
    pub len: u64,
    key: FileKey,
}

#[derive(Clone)]
pub struct Store {
    directory: Arc<Path>,
}

impl Store {
    fn new(vault: &Path) -> Self {
        Self {
            directory: vault.join(DATA).into(),
        }
    }

    fn path(&self, id: Id) -> PathBuf {
        self.directory.join(id.to_string())
    }

    pub fn write(&self, source: impl Read) -> Result<Stored> {
        let id = Id::random()?;
        let path = self.path(id);
        let unfinished = path.with_extension(UNFINISHED);
        let result = self.write_to(&unfinished, id, source);
        match result {
            Ok(stored) => {
                fs::rename(&unfinished, &path)?;
                sync_directory(&self.directory)?;
                Ok(stored)
            }
            Err(error) => {
                let _ = fs::remove_file(&unfinished);
                Err(error)
            }
        }
    }

    fn write_to(&self, path: &Path, id: Id, source: impl Read) -> Result<Stored> {
        let mut file = create_private(path)?;
        let key = FileKey::random()?;
        let (len, hash): (u64, Hash) = crypto::encrypt_file(&key, source, &mut file)?;
        file.sync_all()?;
        FileReader::new(&key, File::open(path)?, len)?.verify(&hash)?;
        Ok(Stored { id, len, key })
    }

    pub fn open(&self, stored: Stored) -> Result<FileReader> {
        let file = File::open(self.path(stored.id)).context("This file is missing")?;
        FileReader::new(&stored.key, file, stored.len)
    }

    pub fn read(&self, stored: Stored) -> Result<Zeroizing<Vec<u8>>> {
        let mut contents = Zeroizing::new(Vec::with_capacity(usize::try_from(stored.len)?));
        self.open(stored)?.read_to_end(&mut contents)?;
        Ok(contents)
    }

    pub fn export(&self, stored: Stored, destination: &Path) -> Result<()> {
        let name = destination.file_name().context("Choose a file name")?;
        let folder = destination.parent().context("Choose a folder")?;
        let write = || -> Result<()> {
            let mut file = NamedTempFile::new_in(folder)?;
            io::copy(&mut self.open(stored)?, &mut file)?;
            file.as_file().sync_all()?;
            file.persist(destination)?;
            Ok(())
        };
        write().with_context(|| format!("Could not export {}", name.to_string_lossy()))
    }

    pub fn discard(&self, entry: &Entry) {
        for stored in entry.stored() {
            let _ = fs::remove_file(self.path(stored.id));
        }
    }

    fn remove_unfinished(&self) -> Result<()> {
        for file in fs::read_dir(&self.directory)? {
            let path = file?.path();
            if path.extension() == Some(OsStr::new(UNFINISHED)) {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}

pub struct Access {
    header: Vec<u8>,
    key: Key,
}

impl Access {
    fn create(password: &str) -> Result<Self> {
        let key = Key::random()?;
        let header = crypto::wrap_key(&key, password)?;
        Ok(Self { header, key })
    }

    fn open(contents: &[u8], password: &str) -> Result<(Self, Index)> {
        let (header, sealed) = contents
            .split_at_checked(HEADER_LEN)
            .context("This is not a Hush vault")?;
        let key = crypto::unwrap_key(header, password)?;
        let index = crypto::open(&key, INDEX_CONTEXT, sealed)?;
        let (index, _) = postcard::take_from_bytes(&index)?;
        let header = header.to_vec();
        Ok((Self { header, key }, index))
    }
}

pub struct Vault {
    path: PathBuf,
    index: Index,
    access: Access,
    store: Store,
    was_recovered: bool,
    _lock: File,
}

impl Vault {
    pub fn exists(path: &Path) -> bool {
        [INDEX, OLD_INDEX]
            .iter()
            .any(|name| path.join(name).is_file())
    }

    pub fn create(path: &Path, password: &str) -> Result<Self> {
        if path.exists() {
            ensure!(
                fs::read_dir(path)?.next().is_none(),
                "Choose an empty folder for the new vault"
            );
        }
        let access = Access::create(password)?;
        create_private_directory(path)?;
        create_private_directory(&path.join(DATA))?;
        let vault = Self {
            path: path.to_owned(),
            index: Index::default(),
            access,
            store: Store::new(path),
            was_recovered: false,
            _lock: lock(path)?,
        };
        vault.save()?;
        Ok(vault)
    }

    pub fn open(path: &Path, password: &str) -> Result<Self> {
        ensure!(Self::exists(path), "There is no vault in this folder");
        let lock = lock(path)?;
        let (access, index, was_recovered) = Self::unlock(path, password)?;
        let store = Store::new(path);
        store.remove_unfinished()?;
        Ok(Self {
            path: path.to_owned(),
            index,
            access,
            store,
            was_recovered,
            _lock: lock,
        })
    }

    fn unlock(path: &Path, password: &str) -> Result<(Access, Index, bool)> {
        let [current, backup] =
            [INDEX, OLD_INDEX].map(|name| fs::read(path.join(name)).unwrap_or_default());
        match Access::open(&current, password) {
            Ok((access, index)) => Ok((access, index, false)),
            Err(error) if backup == current => Err(error),
            Err(error) => {
                let (access, index) = Access::open(&backup, password).map_err(|_| error)?;
                Ok((access, index, true))
            }
        }
    }

    pub fn new_access(path: &Path, current: &str, new: &str) -> Result<Access> {
        Self::unlock(path, current)?;
        Access::create(new)
    }

    pub fn change_access(&mut self, access: Access) -> Result<()> {
        self.save()?;
        fs::remove_file(self.path.join(OLD_INDEX))?;
        let before = mem::replace(&mut self.access, access);
        self.save().inspect_err(|_| self.access = before)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn was_recovered(&self) -> bool {
        self.was_recovered
    }

    pub fn folders(&self) -> &[Folder] {
        &self.index.folders
    }

    pub fn entries(&self) -> &[Entry] {
        &self.index.entries
    }

    pub fn entry(&self, id: Id) -> Option<&Entry> {
        self.index.entries.iter().find(|entry| entry.file.id == id)
    }

    pub fn folder_named(&mut self, name: &str) -> Result<FolderId> {
        let name = clean_name(name)?;
        if let Some(folder) = self.index.folders.iter().find(|folder| folder.name == name) {
            return Ok(folder.id);
        }
        self.edit(|index| {
            let id = index.next_folder;
            index.next_folder += 1;
            index.folders.push(Folder { id, name });
            index
                .folders
                .sort_by_key(|folder| folder.name.to_lowercase());
            id
        })
    }

    pub fn rename_folder(&mut self, id: FolderId, name: &str) -> Result<()> {
        let name = clean_name(name)?;
        ensure!(
            !self
                .index
                .folders
                .iter()
                .any(|folder| folder.name == name && folder.id != id),
            "There is already a folder with this name"
        );
        self.edit(|index| {
            if let Some(folder) = index.folders.iter_mut().find(|folder| folder.id == id) {
                folder.name = name;
            }
            index
                .folders
                .sort_by_key(|folder| folder.name.to_lowercase());
        })
    }

    pub fn remove_folder(&mut self, id: FolderId) -> Result<()> {
        self.edit(|index| {
            index.folders.retain(|folder| folder.id != id);
            for entry in &mut index.entries {
                entry.folder = entry.folder.filter(|folder| *folder != id);
            }
        })
    }

    pub fn add(&mut self, entries: Vec<Entry>) -> Result<()> {
        self.edit(|index| index.entries.extend(entries))
    }

    pub fn rename(&mut self, id: Id, name: &str) -> Result<()> {
        let name = clean_name(name)?;
        self.edit_entry(id, |entry| entry.name = name)
    }

    pub fn move_to(&mut self, ids: &[Id], folder: Option<FolderId>) -> Result<()> {
        self.edit(|index| {
            for entry in &mut index.entries {
                if ids.contains(&entry.file.id) {
                    entry.folder = folder;
                }
            }
        })
    }

    pub fn replace(&mut self, id: Id, new: Entry) -> Result<()> {
        let old = self.entry(id).cloned();
        self.edit_entry(id, |entry| *entry = new)?;
        old.iter().for_each(|entry| self.store.discard(entry));
        Ok(())
    }

    pub fn remove(&mut self, ids: &[Id]) -> Result<()> {
        let old: Vec<_> = ids
            .iter()
            .filter_map(|id| self.entry(*id).cloned())
            .collect();
        self.edit(|index| {
            index.entries.retain(|entry| !ids.contains(&entry.file.id));
        })?;
        old.iter().for_each(|entry| self.store.discard(entry));
        Ok(())
    }

    fn edit_entry(&mut self, id: Id, change: impl FnOnce(&mut Entry)) -> Result<()> {
        self.edit(|index| {
            if let Some(entry) = index.entries.iter_mut().find(|entry| entry.file.id == id) {
                change(entry);
            }
        })
    }

    fn edit<T>(&mut self, change: impl FnOnce(&mut Index) -> T) -> Result<T> {
        let before = self.index.clone();
        let result = change(&mut self.index);
        if let Err(error) = self.save() {
            self.index = before;
            return Err(error.context("Could not save the vault"));
        }
        Ok(result)
    }

    fn save(&self) -> Result<()> {
        let mut contents = Zeroizing::new(postcard::to_stdvec(&self.index)?);
        let padded = crypto::padded_len(contents.len() as u64);
        contents.resize(usize::try_from(padded)?, 0);
        let sealed = crypto::seal(&self.access.key, INDEX_CONTEXT, &contents)?;
        let contents = [self.access.header.as_slice(), &sealed].concat();
        write_atomically(&self.path.join(INDEX), &contents)?;
        let _ = write_atomically(&self.path.join(OLD_INDEX), &contents);
        Ok(())
    }
}

fn clean_name(name: &str) -> Result<String> {
    let name: String = name
        .chars()
        .map(|c| if c == '/' || c.is_control() { ' ' } else { c })
        .collect();
    let name = name.trim();
    ensure!(
        !name.is_empty() && name != "." && name != "..",
        "Enter a name"
    );
    Ok(name.to_owned())
}

fn lock(path: &Path) -> Result<File> {
    let directory = File::open(path)?;
    match directory.try_lock() {
        Ok(()) => Ok(directory),
        Err(TryLockError::WouldBlock) => bail!("This vault is already open"),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn create_private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let unfinished = path.with_extension(UNFINISHED);
    let mut file = create_private(&unfinished)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&unfinished, path)?;
    sync_directory(path.parent().context("The vault has no folder")?)?;
    Ok(())
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}
