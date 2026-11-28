//! `LEONIDA_STALE_CHECK=<seconds>`: remembers a hash of the memory of every texture of at most 16 MiB as its texels
//! are read, and every `seconds` reads that memory again: a texture whose memory changed without the change being
//! seen (the title wrote it through the CPU, where no write watch reaches) is read again, and the first few are
//! noted. A fallback for memory the write watch does not cover, and a way to find it.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::store::ResourceId;

const LARGEST: u64 = 16 << 20;

struct State {
    hashes: HashMap<ResourceId, u64>,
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
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(|| State {
            hashes: HashMap::new(),
            checked: None,
            noted: 0,
        })
        .hashes
        .insert(id, h);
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
