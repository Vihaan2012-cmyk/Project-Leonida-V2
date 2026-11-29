//! `Output/pipelines-used`: the keys of the pipelines draws and dispatches waited for, kept between sessions. The
//! game creates tens of thousands of descriptions at start and uses a few hundred; building those few as soon as
//! the game creates them, while it is still loading, keeps the world's first frames from waiting a second or more
//! for each one. The file is 32-byte keys back to back; a torn last key is ignored.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use super::seen::PsoKey;

pub struct UsedLog {
    earlier: HashSet<PsoKey>,
    recorded: Mutex<(HashSet<PsoKey>, Option<File>)>,
}

impl UsedLog {
    /// The keys earlier sessions used, and the file this one appends to. Without a readable file it starts empty;
    /// without a writable one it records nothing.
    pub fn open(path: &Path) -> UsedLog {
        let log = UsedLog::read(path);
        if prebuild() {
            log
        } else {
            UsedLog {
                earlier: HashSet::new(),
                ..log
            }
        }
    }

    fn read(path: &Path) -> UsedLog {
        let earlier: HashSet<PsoKey> = std::fs::read(path)
            .map(|bytes| {
                bytes
                    .chunks_exact(32)
                    .map(|k| k.try_into().expect("32 bytes"))
                    .collect()
            })
            .unwrap_or_default();
        let file = OpenOptions::new().create(true).append(true).open(path).ok();
        UsedLog {
            recorded: Mutex::new((earlier.clone(), file)),
            earlier,
        }
    }

    /// Whether an earlier session used this pipeline.
    pub fn used_before(&self, key: &PsoKey) -> bool {
        self.earlier.contains(key)
    }

    pub fn earlier_count(&self) -> usize {
        self.earlier.len()
    }

    /// Notes that a draw or dispatch asked for this pipeline.
    pub fn record(&self, key: &PsoKey) {
        let mut guard = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
        let (seen, file) = &mut *guard;
        if seen.insert(*key)
            && let Some(file) = file
        {
            let _ = file.write_all(key);
        }
    }
}

/// `LEONIDA_PIPELINE_PREBUILD=1` builds what earlier sessions drew with at start. Off by default: built, a
/// translated pipeline keeps tens of megabytes of driver memory, and building the 974 of one session at start took
/// a boot past 26 GB within a minute.
fn prebuild() -> bool {
    std::env::var("LEONIDA_PIPELINE_PREBUILD").is_ok_and(|v| v == "1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_a_session_records_are_used_before_in_the_next() {
        let folder =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp/compile-queue/used");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("pipelines-used");
        let _ = std::fs::remove_file(&path);
        let first = UsedLog::open(&path);
        assert_eq!(first.earlier_count(), 0);
        first.record(&[1; 32]);
        first.record(&[1; 32]);
        first.record(&[2; 32]);
        drop(first);
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 64);
        bytes.extend_from_slice(&[9; 5]);
        std::fs::write(&path, &bytes).unwrap();
        let second = UsedLog::read(&path);
        assert!(second.used_before(&[1; 32]) && second.used_before(&[2; 32]));
        assert!(!second.used_before(&[3; 32]));
        assert_eq!(second.earlier_count(), 2);
    }
}
