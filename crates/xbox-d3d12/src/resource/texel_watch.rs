//! The first bytes of the first small textures as they were when their texels were read, compared
//! every timing note with what their memory holds then: a texture whose memory changed afterwards and was not
//! read again shows its stale texels (default textures the title fills after making their views, say).

use std::sync::Mutex;

const WATCHED: usize = 64;
const BYTES: usize = 16;

static READ: Mutex<Vec<(u64, [u8; BYTES])>> = Mutex::new(Vec::new());

fn first_bytes(memory: u64) -> Option<[u8; BYTES]> {
    if !crate::resource::host::backed(memory, BYTES as u64, false) {
        return None;
    }
    // SAFETY: checked to be committed, readable host memory.
    Some(unsafe { std::ptr::read_unaligned(memory as *const [u8; BYTES]) })
}

pub fn read(memory: u64, size: u64) {
    if size > 64 * 1024 {
        return;
    }
    let mut watched = READ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = watched.iter().position(|(m, _)| *m == memory) {
        if let Some(bytes) = first_bytes(memory) {
            watched[i].1 = bytes;
        }
        return;
    }
    if watched.len() < WATCHED
        && let Some(bytes) = first_bytes(memory)
    {
        watched.push((memory, bytes));
    }
}

pub fn report() {
    let watched = READ.lock().unwrap_or_else(|e| e.into_inner());
    let changed: Vec<String> = watched
        .iter()
        .filter_map(|&(memory, then)| {
            let now = first_bytes(memory)?;
            (now != then).then(|| format!("{memory:#x} {:02x?} -> {:02x?}", &then[..4], &now[..4]))
        })
        .collect();
    if !changed.is_empty() {
        crate::com::note(format!(
            "small textures viewed from addresses whose memory changed after their texels were read: {} of {}: {}",
            changed.len(),
            watched.len(),
            changed
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
}
