//! `LEONIDA_DESCRIPTOR_AUDIT=1`: which image each written binding of each slot views, so that destroying an image a
//! slot still names can be noted. Off, nothing is recorded.

use crate::descriptor::fasthash::FastMap;

pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LEONIDA_DESCRIPTOR_AUDIT").is_ok_and(|v| v == "1"))
}

/// Notes made, at most, so a bad run does not flood the notes.
const NOTE_LIMIT: u32 = 64;

#[derive(Default)]
pub struct Audit {
    /// The raw image handle and the bindings of each slot that hold a view of it.
    slots: FastMap<u32, (u64, Vec<u32>)>,
    noted: u32,
}

impl Audit {
    pub fn record(&mut self, slot: u32, image: u64, bindings: &[u32]) {
        self.slots.insert(slot, (image, bindings.to_vec()));
    }

    pub fn clear(&mut self, slot: u32) {
        self.slots.remove(&slot);
    }

    /// The `(slot, binding)` pairs that still name `image`, which are forgotten: the image is being destroyed.
    pub fn naming(&mut self, image: u64) -> Vec<(u32, u32)> {
        let slots: Vec<u32> = self
            .slots
            .iter()
            .filter(|(_, (named, _))| *named == image)
            .map(|(slot, _)| *slot)
            .collect();
        let mut found = Vec::new();
        for slot in slots {
            if let Some((_, bindings)) = self.slots.remove(&slot) {
                found.extend(bindings.into_iter().map(|b| (slot, b)));
            }
        }
        found
    }

    /// Whether another note may be made; counts it.
    pub fn may_note(&mut self) -> bool {
        self.noted += 1;
        self.noted <= NOTE_LIMIT
    }
}
