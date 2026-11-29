//! Textures whose memory changed without the change being seen (the title wrote it through the CPU where no write
//! watch reaches, as in memory copied whole at every submission) are read again: the memory of every texture of at
//! most `SMALL` bytes is hashed again at every submission (the gradient ramps the title's UI writes are 4 KiB),
//! and with `LEONIDA_STALE_CHECK=<seconds>` that of every texture of at most 16 MiB every `seconds`, the first few
//! being noted: a way to find memory the write watch does not cover.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::store::ResourceId;

const LARGEST: u64 = 16 << 20;
/// Textures this small are checked at every submission.
pub const SMALL: u64 = 8 << 10;

struct State {
    hashes: HashMap<ResourceId, u64>,
    /// Small textures: the hash of their texels, how many checks in a row found them changed, and how many
    /// checks to leave them out of: one that changes at every check is the title's per-frame data, checked
    /// rarely, as reading it again at every submission costs a GPU round trip each time.
    small: std::collections::BTreeMap<ResourceId, Small>,
    /// Where the next round of small checks starts.
    cursor: ResourceId,
    checked: Option<Instant>,
    noted: u32,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The check interval, when the check is on.
pub fn interval() -> Option<Duration> {
    static INTERVAL: OnceLock<Option<Duration>> = OnceLock::new();
    *INTERVAL.get_or_init(|| {
        std::env::var("LEONIDA_STALE_CHECK")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|s| *s > 0.0)
            .map(Duration::from_secs_f64)
    })
}

pub fn hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut words = bytes.chunks_exact(8);
    for w in &mut words {
        h = (h ^ u64::from_le_bytes(w.try_into().expect("eight bytes")))
            .wrapping_mul(0x100_0000_01b3);
    }
    for &b in words.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Remembers what the texels of `id` were read from.
pub fn read(id: ResourceId, memory: &[u8]) {
    if interval().is_none() || memory.len() as u64 > LARGEST {
        return;
    }
    let h = hash(memory);
    with_state(|s| s.hashes.insert(id, h));
}

/// Remembers the texel bytes a small texture's image was made from (`Resources::small_texels`).
pub fn read_small(id: ResourceId, texels: &[u8]) {
    let h = hash(texels);
    with_state(|s| s.small.entry(id).or_default().hash = h);
}

#[derive(Default)]
struct Small {
    hash: u64,
    busy: u8,
    skip: u8,
}

/// After this many checks in a row find a small texture changed, it is checked once every `BUSY_SKIP`.
const BUSY_AFTER: u8 = 4;
const BUSY_SKIP: u8 = 30;

/// Counts a check of a small texture `small_due` handed out.
pub fn checked_small(id: ResourceId, changed: bool) {
    with_state(|s| {
        if let Some(e) = s.small.get_mut(&id) {
            if changed {
                e.busy = e.busy.saturating_add(1);
                if e.busy >= BUSY_AFTER {
                    e.skip = BUSY_SKIP;
                }
            } else {
                e.busy = 0;
            }
        }
    });
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(|| State {
        hashes: HashMap::new(),
        small: std::collections::BTreeMap::new(),
        cursor: 0,
        checked: None,
        noted: 0,
    }))
}

/// Every small texture, with the hash its texels were read from.
/// Small textures checked in one submission at most, taken in turn.
const SMALL_ROUND: usize = 256;

pub fn small() -> Vec<(ResourceId, u64)> {
    with_state(|s| {
        let mut out = Vec::new();
        let mut last;
        let start = s.cursor;
        for (&id, e) in s.small.range_mut(start..) {
            last = id + 1;
            if e.skip > 0 {
                e.skip -= 1;
            } else {
                out.push((id, e.hash));
            }
            if out.len() >= SMALL_ROUND {
                s.cursor = last;
                return out;
            }
        }
        for (&id, e) in s.small.range_mut(..start) {
            last = id + 1;
            if e.skip > 0 {
                e.skip -= 1;
            } else {
                out.push((id, e.hash));
            }
            if out.len() >= SMALL_ROUND {
                s.cursor = last;
                return out;
            }
        }
        s.cursor = 0;
        out
    })
}

/// The textures due to be checked again, with the hashes their texels were read from; none until the interval
/// has passed since the last check.
pub fn due() -> Vec<(ResourceId, u64)> {
    let Some(every) = interval() else {
        return Vec::new();
    };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = state.as_mut() else {
        return Vec::new();
    };
    if state.checked.is_some_and(|at| at.elapsed() < every) {
        return Vec::new();
    }
    state.checked = Some(Instant::now());
    state.hashes.iter().map(|(&id, &h)| (id, h)).collect()
}

pub fn forget(id: ResourceId) {
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        state.hashes.remove(&id);
        state.small.remove(&id);
    }
}

/// Notes the outcome of a check (a few times).
pub fn report(checked: usize, changed: &[String]) {
    if changed.is_empty() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = state.as_mut() else {
        return;
    };
    state.noted += 1;
    if state.noted > 12 {
        return;
    }
    crate::com::note(format!(
        "LEONIDA_STALE_CHECK: {} of {checked} textures' memory changed after their texels were read, and they were read again: {}",
        changed.len(),
        changed
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ")
    ));
}
