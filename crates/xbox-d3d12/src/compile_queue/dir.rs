//! A [`BytecodeStore`] in a folder: the shaders appended to one pack file, found by the hash of their contents.
//!
//! The pack, `shaders.pack`, is a run of records, each the 32-byte hash, the length as a little-endian `u32` and
//! the bytes. Thousands of shaders are kept in a session, and a file apiece cost a create, a write and a close
//! each (hundreds of microseconds with a virus scanner watching the folder); one appended buffer costs a write
//! per batch. A record torn by a crash ends the pack and is cut off when it is next opened. Shaders an earlier
//! version kept one to a file, named by the hash in hex, are still read.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use super::seen::{BytecodeStore, PsoKey};

const PACK: &str = "shaders.pack";
const HEAD: u64 = 36;
/// Records gather in memory until this much has built up.
const WRITE_BATCH: usize = 1 << 20;

struct Pack {
    file: File,
    /// Where each shader's bytes lie in the pack, and how many.
    index: HashMap<PsoKey, (u64, u32)>,
    /// How much of the pack is in the file; what follows is in `pending`.
    written: u64,
    pending: Vec<u8>,
}

impl Pack {
    fn open(dir: &Path) -> std::io::Result<Pack> {
        std::fs::create_dir_all(dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(PACK))?;
        let size = file.metadata()?.len();
        let mut index = HashMap::new();
        let mut at = 0u64;
        let mut reader = BufReader::new(&file);
        let mut head = [0u8; HEAD as usize];
        while at + HEAD <= size && reader.read_exact(&mut head).is_ok() {
            let length = u32::from_le_bytes(head[32..].try_into().expect("4 bytes"));
            if at + HEAD + u64::from(length) > size {
                break;
            }
            index.insert(
                head[..32].try_into().expect("32 bytes"),
                (at + HEAD, length),
            );
            if reader.seek_relative(i64::from(length)).is_err() {
                break;
            }
            at += HEAD + u64::from(length);
        }
        drop(reader);
        if at < size {
            file.set_len(at)?;
        }
        Ok(Pack {
            file,
            index,
            written: at,
            pending: Vec::new(),
        })
    }

    fn write_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let result = self
            .file
            .seek(SeekFrom::Start(self.written))
            .and_then(|_| self.file.write_all(&self.pending));
        if result.is_ok() {
            self.written += self.pending.len() as u64;
            self.pending.clear();
        } else {
            let _ = self.file.set_len(self.written);
        }
    }

    fn read(&mut self, at: u64, length: u32) -> Option<Vec<u8>> {
        if at >= self.written {
            let from = (at - self.written) as usize;
            return self
                .pending
                .get(from..from + length as usize)
                .map(<[u8]>::to_vec);
        }
        let mut bytes = vec![0; length as usize];
        self.file.seek(SeekFrom::Start(at)).ok()?;
        self.file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }
}

pub struct DirBytecode {
    dir: PathBuf,
    /// Opened with the first shader kept or asked for; `Err` once opening failed, and files take over.
    pack: Mutex<Option<Result<Pack, ()>>>,
}

impl DirBytecode {
    /// The folder is made when the first shader is kept.
    pub fn new(dir: impl Into<PathBuf>) -> DirBytecode {
        DirBytecode {
            dir: dir.into(),
            pack: Mutex::new(None),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, hash: &PsoKey) -> PathBuf {
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(name)
    }

    /// Runs `with` on the pack, opening it first; `None` if it cannot be opened.
    fn with_pack<T>(&self, with: impl FnOnce(&mut Pack) -> T) -> Option<T> {
        let mut slot = self.pack.lock().ok()?;
        let pack = slot.get_or_insert_with(|| Pack::open(&self.dir).map_err(|_| ()));
        pack.as_mut().ok().map(with)
    }

    fn put_file(&self, hash: &PsoKey, bytes: &[u8]) {
        let path = self.file(hash);
        if std::fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64) {
            return;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        if std::fs::write(&path, bytes).is_err() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

impl BytecodeStore for DirBytecode {
    fn put(&self, hash: &PsoKey, bytes: &[u8]) {
        let kept = self.with_pack(|pack| {
            if pack.index.contains_key(hash) {
                return;
            }
            let at = pack.written + pack.pending.len() as u64 + HEAD;
            pack.pending.extend_from_slice(hash);
            pack.pending
                .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            pack.pending.extend_from_slice(bytes);
            pack.index.insert(*hash, (at, bytes.len() as u32));
            if pack.pending.len() >= WRITE_BATCH {
                pack.write_pending();
            }
        });
        if kept.is_none() {
            self.put_file(hash, bytes);
        }
    }

    /// The bytes, unless they are missing or no longer hash to the name.
    fn get(&self, hash: &PsoKey) -> Option<Vec<u8>> {
        let packed = self
            .with_pack(|pack| {
                let (at, length) = *pack.index.get(hash)?;
                pack.read(at, length)
            })
            .flatten();
        let bytes = match packed {
            Some(bytes) => bytes,
            None => std::fs::read(self.file(hash)).ok()?,
        };
        let found: PsoKey = Sha256::digest(&bytes).into();
        (found == *hash).then_some(bytes)
    }

    fn flush(&self) {
        self.with_pack(Pack::write_pending);
    }
}

impl Drop for DirBytecode {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_of(bytes: &[u8]) -> PsoKey {
        Sha256::digest(bytes).into()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp/dir-bytecode")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn shaders_come_back_by_their_hash_and_a_damaged_pack_reads_as_missing() {
        let dir = scratch("round-trip");
        let store = DirBytecode::new(&dir);
        let bytes = vec![7u8; 300];
        let hash = hash_of(&bytes);
        assert!(store.get(&hash).is_none());
        store.put(&hash, &bytes);
        store.put(&hash, &bytes);
        assert_eq!(store.get(&hash).unwrap(), bytes, "before it is written");
        store.flush();
        assert_eq!(store.get(&hash).unwrap(), bytes, "after");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(DirBytecode::new(&dir).get(&hash).unwrap(), bytes);
        let mut pack = std::fs::read(dir.join(PACK)).unwrap();
        assert_eq!(pack.len(), 36 + 300);
        *pack.last_mut().unwrap() ^= 1;
        std::fs::write(dir.join(PACK), pack).unwrap();
        assert!(DirBytecode::new(&dir).get(&hash).is_none());
    }

    #[test]
    fn a_torn_record_is_cut_off_and_later_shaders_follow_the_whole_ones() {
        let dir = scratch("torn");
        let (a, b, c) = (vec![1u8; 100], vec![2u8; 200], vec![3u8; 50]);
        {
            let store = DirBytecode::new(&dir);
            store.put(&hash_of(&a), &a);
            store.put(&hash_of(&b), &b);
        }
        let pack = std::fs::read(dir.join(PACK)).unwrap();
        std::fs::write(dir.join(PACK), &pack[..pack.len() - 7]).unwrap();
        {
            let store = DirBytecode::new(&dir);
            assert_eq!(store.get(&hash_of(&a)).unwrap(), a);
            assert!(store.get(&hash_of(&b)).is_none());
            store.put(&hash_of(&c), &c);
            store.put(&hash_of(&b), &b);
        }
        let store = DirBytecode::new(&dir);
        for bytes in [&a, &b, &c] {
            assert_eq!(&store.get(&hash_of(bytes)).unwrap(), bytes);
        }
    }

    #[test]
    fn shaders_kept_one_to_a_file_by_an_earlier_version_are_still_read() {
        let dir = scratch("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = vec![9u8; 80];
        let hash = hash_of(&bytes);
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(dir.join(name), &bytes).unwrap();
        assert_eq!(DirBytecode::new(&dir).get(&hash).unwrap(), bytes);
    }

    #[test]
    fn many_shaders_are_written_in_few_calls_and_all_read_back() {
        let dir = scratch("many");
        let shaders: Vec<Vec<u8>> = (0..3000u32)
            .map(|i| (0..2000).map(|k| (i.wrapping_mul(31) + k) as u8).collect())
            .collect();
        let store = DirBytecode::new(&dir);
        let started = std::time::Instant::now();
        for bytes in &shaders {
            store.put(&hash_of(bytes), bytes);
        }
        store.flush();
        println!(
            "{} shaders kept in {:?}, in {} files",
            shaders.len(),
            started.elapsed(),
            std::fs::read_dir(&dir).unwrap().count()
        );
        let again = DirBytecode::new(&dir);
        for bytes in &shaders {
            assert_eq!(&again.get(&hash_of(bytes)).unwrap(), bytes);
        }
    }
}
