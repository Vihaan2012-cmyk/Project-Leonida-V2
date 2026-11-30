//! What the bindless set holds, slot by slot, kept so that every question about it costs what it names: the
//! slots of a resource, and the bindings a slot has to give back.

use crate::descriptor::fasthash::{FastMap, FastSet};
use crate::resource::ResourceId;

/// The most bindings one texture slot writes: sampled, storage and atomic.
const MAX_BINDINGS: usize = 4;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Bindings {
    ids: [u32; MAX_BINDINGS],
    len: u8,
}

impl Bindings {
    pub fn push(&mut self, binding: u32) {
        if !self.contains(binding) && usize::from(self.len) < MAX_BINDINGS {
            self.ids[usize::from(self.len)] = binding;
            self.len += 1;
        }
    }

    pub fn contains(&self, binding: u32) -> bool {
        self.as_slice().contains(&binding)
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.ids[..usize::from(self.len)]
    }
}

#[derive(Default)]
pub struct Ledger {
    /// The resource whose image each written slot holds. Feedback marks it, and eviction resets exactly its slots:
    /// the title places textures again over the same memory, so the resource an address finds now is not always the
    /// one a slot was written with.
    owners: FastMap<u32, ResourceId>,
    by_owner: FastMap<ResourceId, FastSet<u32>>,
    /// The bindings of each slot that hold a real view; every other binding of a slot holds the fallback already.
    written: FastMap<u32, Bindings>,
}

impl Ledger {
    pub fn owner(&self, slot: u32) -> Option<ResourceId> {
        self.owners.get(&slot).copied()
    }

    pub fn owners_of(&self, slots: &[u32]) -> Vec<ResourceId> {
        slots.iter().filter_map(|s| self.owner(*s)).collect()
    }

    /// The slots that hold the image of one of `ids`.
    pub fn slots_of<'a>(&self, ids: impl IntoIterator<Item = &'a ResourceId>) -> Vec<u32> {
        ids.into_iter()
            .filter_map(|id| self.by_owner.get(id))
            .flat_map(|slots| slots.iter().copied())
            .collect()
    }

    /// `slot` now holds views of `owner` in `bindings`. Returns the bindings it held before that it no longer does:
    /// they are to be set back to the fallbacks.
    pub fn write(&mut self, slot: u32, owner: ResourceId, bindings: Bindings) -> Bindings {
        if let Some(before) = self.owners.insert(slot, owner)
            && before != owner
        {
            self.leave(before, slot);
        }
        self.by_owner.entry(owner).or_default().insert(slot);
        let before = self.written.insert(slot, bindings).unwrap_or_default();
        let mut stale = Bindings::default();
        for &binding in before.as_slice() {
            if !bindings.contains(binding) {
                stale.push(binding);
            }
        }
        stale
    }

    /// `slot` is given back. Returns the bindings to set to the fallbacks.
    pub fn clear(&mut self, slot: u32) -> Bindings {
        if let Some(owner) = self.owners.remove(&slot) {
            self.leave(owner, slot);
        }
        self.written.remove(&slot).unwrap_or_default()
    }

    fn leave(&mut self, owner: ResourceId, slot: u32) {
        if let Some(slots) = self.by_owner.get_mut(&owner) {
            slots.remove(&slot);
            if slots.is_empty() {
                self.by_owner.remove(&owner);
            }
        }
    }
}
