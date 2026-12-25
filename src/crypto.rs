use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

use aead_stream::{NewStream as _, StreamBE32, StreamPrimitive as _};
use anyhow::{Result, anyhow, ensure};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    KeyInit as _, XChaCha20Poly1305, XNonce,
    aead::{Aead as _, Payload},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use zeroize::{Zeroize as _, Zeroizing};

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const STREAM_NONCE_LEN: usize = 19;
const TAG_LEN: usize = 16;
const CHUNK_LEN: usize = 64 * 1024;
const MIN_PADDED_LEN: u64 = 4096;

const MAGIC: &[u8; 8] = b"HUSHVLT1";
const SALT_LEN: usize = 32;
const PREFIX_LEN: usize = MAGIC.len() + 3 * size_of::<u32>() + SALT_LEN;
pub const HEADER_LEN: usize = PREFIX_LEN + NONCE_LEN + KEY_LEN + TAG_LEN;

const MEMORY_KIB: u32 = 512 * 1024;
const PASSES: u32 = 4;
const LANES: u32 = 4;
const MAX_MEMORY_KIB: u32 = 4 * 1024 * 1024;
const MAX_PASSES: u32 = 64;
const MAX_LANES: u32 = 64;

pub type Hash = [u8; 32];

pub struct Key(Box<[u8; KEY_LEN]>);

impl Key {
    fn zeroed() -> Self {
        let mut bytes = Box::new([0; KEY_LEN]);
        // SAFETY: the pointer and length describe a live heap allocation.
        let _ = unsafe { rustix::mm::mlock(bytes.as_mut_ptr().cast(), KEY_LEN) };
        Self(bytes)
    }

    pub fn random() -> Result<Self> {
        let mut key = Self::zeroed();
        getrandom::fill(key.0.as_mut_slice())?;
        Ok(key)
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&*self.0).into())
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Id([u8; 16]);

impl Id {
    pub fn random() -> Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileKey([u8; KEY_LEN]);

impl FileKey {
    pub fn random() -> Result<Self> {
        let mut bytes = [0; KEY_LEN];
        getrandom::fill(&mut bytes)?;
        Ok(Self(bytes))
    }

    fn stream(&self) -> StreamBE32<XChaCha20Poly1305> {
        StreamBE32::new(&self.0.into(), &[0; STREAM_NONCE_LEN].into())
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

pub fn wrap_key(master: &Key, password: &str) -> Result<Vec<u8>> {
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend(MAGIC);
    for cost in [MEMORY_KIB, PASSES, LANES] {
        header.extend(cost.to_le_bytes());
    }
    let mut salt = [0; SALT_LEN];
    getrandom::fill(&mut salt)?;
    header.extend(salt);

    let key = password_key(password, &header)?;
    let sealed = seal(&key, &header, master.0.as_slice())?;
    header.extend(sealed);
    Ok(header)
}

pub fn unwrap_key(header: &[u8], password: &str) -> Result<Key> {
    ensure!(
        header.len() == HEADER_LEN && header.starts_with(MAGIC),
        "This is not a Hush vault"
    );
    let (prefix, sealed) = header.split_at(PREFIX_LEN);
    let key = password_key(password, prefix)?;
    let bytes = open(&key, prefix, sealed).map_err(|_| anyhow!("Wrong password"))?;
    let mut master = Key::zeroed();
    master.0.copy_from_slice(&bytes);
    Ok(master)
}

fn password_key(password: &str, prefix: &[u8]) -> Result<Key> {
    let (costs, salt) = prefix[MAGIC.len()..].split_at(3 * size_of::<u32>());
    let (costs, _) = costs.as_chunks::<4>();
    let [memory, passes, lanes] = [0, 1, 2].map(|index| u32::from_le_bytes(costs[index]));
    ensure!(
        memory <= MAX_MEMORY_KIB && passes <= MAX_PASSES && lanes <= MAX_LANES,
        "The vault header is damaged"
    );
    let params = Params::new(memory, passes, lanes, Some(KEY_LEN))
        .map_err(|_| anyhow!("The vault header is damaged"))?;
    let mut key = Key::zeroed();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, key.0.as_mut_slice())
        .map_err(|error| anyhow!("Could not process the password: {error}"))?;
    Ok(key)
}

pub fn seal(key: &Key, context: &[u8], message: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0; NONCE_LEN];
    getrandom::fill(&mut nonce)?;
    let payload = Payload {
        msg: message,
        aad: context,
    };
    let encrypted = key
        .cipher()
        .encrypt(&XNonce::from(nonce), payload)
        .map_err(|_| anyhow!("Encryption failed"))?;
    Ok([nonce.as_slice(), &encrypted].concat())
}

pub fn open(key: &Key, context: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let (nonce, encrypted) = sealed
        .split_first_chunk::<NONCE_LEN>()
        .ok_or_else(damaged)?;
    let payload = Payload {
        msg: encrypted,
        aad: context,
    };
    key.cipher()
        .decrypt(&XNonce::from(*nonce), payload)
        .map(Zeroizing::new)
        .map_err(|_| damaged())
}

pub fn padded_len(len: u64) -> u64 {
    let len = len.max(MIN_PADDED_LEN);
    let exponent = len.ilog2();
    let mask = (1 << (exponent - exponent.ilog2() - 1)) - 1;
    (len + mask) & !mask
}

fn encrypted_len(len: u64) -> u64 {
    let padded = padded_len(len);
    padded + padded.div_ceil(CHUNK_LEN as u64) * TAG_LEN as u64
}

pub fn encrypt_file(
    key: &FileKey,
    source: impl Read,
    mut output: impl Write,
) -> Result<(u64, Hash)> {
    let stream = key.stream();
    let mut source = PaddedReader {
        source,
        hasher: Sha256::new(),
        len: 0,
        padding: None,
    };
    let mut chunk = read_chunk(&mut source)?;
    for position in 0..=u32::MAX {
        let next = read_chunk(&mut source)?;
        let is_last = next.is_empty();
        stream
            .encrypt_in_place(position, is_last, &[], &mut *chunk)
            .map_err(|_| anyhow!("Encryption failed"))?;
        output.write_all(&chunk)?;
        if is_last {
            return Ok((source.len, source.hasher.finalize().into()));
        }
        chunk = next;
    }
    Err(anyhow!("This file is too large"))
}

fn read_chunk(source: &mut impl Read) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut chunk = Zeroizing::new(Vec::with_capacity(CHUNK_LEN + TAG_LEN));
    source.take(CHUNK_LEN as u64).read_to_end(&mut chunk)?;
    Ok(chunk)
}

struct PaddedReader<R> {
    source: R,
    hasher: Sha256,
    len: u64,
    padding: Option<u64>,
}

impl<R: Read> Read for PaddedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.padding.is_none() {
            let count = self.source.read(buffer)?;
            if count > 0 {
                self.hasher.update(&buffer[..count]);
                self.len += count as u64;
                return Ok(count);
            }
        }
        let remaining = self
            .padding
            .get_or_insert_with(|| padded_len(self.len) - self.len);
        let count = buffer
            .len()
            .min(usize::try_from(*remaining).unwrap_or(usize::MAX));
        buffer[..count].fill(0);
        *remaining -= count as u64;
        Ok(count)
    }
}

pub struct FileReader {
    file: File,
    stream: StreamBE32<XChaCha20Poly1305>,
    len: u64,
    position: u64,
    chunk: Zeroizing<Vec<u8>>,
    chunk_index: Option<u64>,
}

impl FileReader {
    pub fn new(key: &FileKey, file: File, len: u64) -> Result<Self> {
        ensure!(file.metadata()?.len() == encrypted_len(len), damaged());
        Ok(Self {
            file,
            stream: key.stream(),
            len,
            position: 0,
            chunk: Zeroizing::default(),
            chunk_index: None,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn verify(mut self, expected: &Hash) -> Result<()> {
        let mut hasher = Sha256::new();
        for index in 0..self.len.div_ceil(CHUNK_LEN as u64) {
            self.load_chunk(index)?;
            let remaining = self.len - index * CHUNK_LEN as u64;
            let count = self
                .chunk
                .len()
                .min(usize::try_from(remaining).unwrap_or(usize::MAX));
            hasher.update(&self.chunk[..count]);
        }
        for index in self.len.div_ceil(CHUNK_LEN as u64)..self.chunk_count() {
            self.load_chunk(index)?;
        }
        ensure!(hasher.finalize().as_slice() == expected, damaged());
        Ok(())
    }

    fn chunk_count(&self) -> u64 {
        padded_len(self.len).div_ceil(CHUNK_LEN as u64)
    }

    fn load_chunk(&mut self, index: u64) -> io::Result<()> {
        if self.chunk_index == Some(index) {
            return Ok(());
        }
        self.chunk_index = None;
        let encrypted_chunk = (CHUNK_LEN + TAG_LEN) as u64;
        self.file.seek(SeekFrom::Start(index * encrypted_chunk))?;
        self.chunk.zeroize();
        (&self.file)
            .take(encrypted_chunk)
            .read_to_end(&mut self.chunk)?;
        let position = u32::try_from(index).map_err(io::Error::other)?;
        let is_last = index + 1 == self.chunk_count();
        self.stream
            .decrypt_in_place(position, is_last, &[], &mut *self.chunk)
            .map_err(|_| io::Error::other(damaged()))?;
        self.chunk_index = Some(index);
        Ok(())
    }
}

impl Read for FileReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.len || buffer.is_empty() {
            return Ok(0);
        }
        self.load_chunk(self.position / CHUNK_LEN as u64)?;
        let start = (self.position % CHUNK_LEN as u64) as usize;
        let available = (self.len - self.position).min((self.chunk.len() - start) as u64) as usize;
        let count = buffer.len().min(available);
        buffer[..count].copy_from_slice(&self.chunk[start..start + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for FileReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

fn damaged() -> anyhow::Error {
    anyhow!("This file is damaged or has been changed")
}
