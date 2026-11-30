//! The lookup tables translated shaders find their bindless slots in: every image descriptor (T#) and sampler
//! descriptor (S#) the game can hand a shader is registered here under its own words, and gets a slot.
//!
//! The renderer keeps one `VkImageView` and one `VkSampler` for each slot index, built from the decoded
//! descriptor kept here, and uploads the tables (`tables`) to the storage buffers at set 1 bindings 0 and 1
//! (`shader_translate::images`). Slot 0 is the fallback every miss reads.

use shader_translate::images::{self, Number, TableError};

use super::fasthash::{FastMap, FastSet};
use super::gfx10::{self, Image, ImageWords, Sampler, SamplerWords};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RegistryError {
    #[error("{0:08x?} is not an image descriptor")]
    NotAnImage(ImageWords),
    #[error("lookup table: {0}")]
    Table(#[from] TableError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registration {
    pub index: u32,
    /// The descriptor had no slot before; the renderer has a view or sampler to make for it.
    pub new: bool,
}

/// A registered image descriptor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextureEntry {
    pub words: ImageWords,
    pub image: Image,
    pub number: Number,
}

/// A registered sampler descriptor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplerEntry {
    pub words: SamplerWords,
    pub sampler: Sampler,
}

/// The table words to upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tables {
    pub textures: Vec<u32>,
    pub samplers: Vec<u32>,
    pub version: u64,
}

struct Slots<T> {
    by_key: FastMap<[u32; 8], u32>,
    entries: Vec<Option<T>>,
    free: Vec<u32>,
}

impl<T> Default for Slots<T> {
    fn default() -> Slots<T> {
        Slots {
            by_key: FastMap::default(),
            entries: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T> Slots<T> {
    /// Indices start at 1: 0 is the fallback.
    fn insert(&mut self, key: [u32; 8], entry: T) -> Registration {
        if let Some(index) = self.by_key.get(&key) {
            return Registration {
                index: *index,
                new: false,
            };
        }
        let index = self.free.pop().unwrap_or_else(|| {
            self.entries.push(None);
            self.entries.len() as u32
        });
        self.entries[index as usize - 1] = Some(entry);
        self.by_key.insert(key, index);
        Registration { index, new: true }
    }

    fn remove(&mut self, key: &[u32; 8]) -> Option<u32> {
        let index = self.by_key.remove(key)?;
        self.entries[index as usize - 1] = None;
        self.free.push(index);
        Some(index)
    }

    fn get(&self, index: u32) -> Option<&T> {
        self.entries.get(index.checked_sub(1)? as usize)?.as_ref()
    }

    fn len(&self) -> usize {
        self.by_key.len()
    }
}

#[derive(Default)]
pub struct Registry {
    textures: Slots<TextureEntry>,
    samplers: Slots<SamplerEntry>,
    version: u64,
    built: Option<Tables>,
    /// What changed since `built` was made, applied to it in place by `tables`: `(sampler table, key, slot word)`,
    /// slot word 0 for a release. Making the tables again from every registration took milliseconds a submission
    /// while a game loaded thousands of textures.
    changes: Vec<(bool, [u32; 8], u32)>,
    /// Entries the built tables hold, released ones included: they stay until the tables are made again.
    occupied: [usize; 2],
    /// The first words of the entries patched into the texture and sampler tables since `take_dirty`; `None` when
    /// a table was made again and is to be copied whole.
    dirty: [Option<Vec<usize>>; 2],
    /// How many scanned heap slots hold each T#: a texture no slot holds any longer is released, as the title
    /// streams the world in and writes new descriptors over old ones, and its bindless slot is used again. Without
    /// this the world outgrew the bindless arrays.
    holders: FastMap<ImageWords, u32>,
    /// What every scanned slot held when last looked at, in blocks of `BLOCK_SLOTS` slots by block address, for all
    /// heaps and table ranges together: a block that has not changed since is passed over whole, and a slot that
    /// has not changed is not looked up. A block that was never non-zero has none.
    shadows: FastMap<u64, Box<[u32]>>,
    /// Addresses of slots whose T# could not be registered (decoding is a function of the words alone, so they are
    /// not tried again until the slot changes).
    failed: FastSet<u64>,
}

const SLOT_WORDS: usize = 8;
/// Slots compared at once against their shadow: 8 KiB.
const BLOCK_SLOTS: usize = 256;
const BLOCK_WORDS: usize = BLOCK_SLOTS * SLOT_WORDS;
const BLOCK_BYTES: u64 = (BLOCK_WORDS * 4) as u64;

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    /// Gives a T# its slot; the same words always get the same one.
    pub fn register_texture(&mut self, words: &ImageWords) -> Result<Registration, RegistryError> {
        if let Some(&index) = self.textures.by_key.get(words) {
            return Ok(Registration { index, new: false });
        }
        let image = gfx10::decode_image(words).ok_or(RegistryError::NotAnImage(*words))?;
        let entry = TextureEntry {
            words: *words,
            image,
            number: images::number(words),
        };
        let number = entry.number;
        let registration = self.textures.insert(*words, entry);
        self.version += u64::from(registration.new);
        if registration.new {
            self.changed(false, *words, images::slot(registration.index, number));
        }
        Ok(registration)
    }

    pub fn register_sampler(&mut self, words: &SamplerWords) -> Registration {
        let entry = SamplerEntry {
            words: *words,
            sampler: gfx10::decode_sampler(words),
        };
        let key = images::sampler_key(words);
        let registration = self.samplers.insert(key, entry);
        self.version += u64::from(registration.new);
        if registration.new {
            self.changed(true, key, images::slot(registration.index, Number::Float));
        }
        registration
    }

    /// Forgets a T#, when its texture is destroyed. Its slot is reused by a later registration.
    pub fn release_texture(&mut self, words: &ImageWords) -> bool {
        let removed = self.textures.remove(words).is_some();
        self.version += u64::from(removed);
        if removed {
            self.changed(false, *words, 0);
        }
        removed
    }

    pub fn release_sampler(&mut self, words: &SamplerWords) -> bool {
        let key = images::sampler_key(words);
        let removed = self.samplers.remove(&key).is_some();
        self.version += u64::from(removed);
        if removed {
            self.changed(true, key, 0);
        }
        removed
    }

    pub fn texture(&self, index: u32) -> Option<&TextureEntry> {
        self.textures.get(index)
    }

    /// Every registered texture with its slot.
    pub fn texture_slots(&self) -> impl Iterator<Item = (u32, &TextureEntry)> {
        self.textures
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.as_ref().map(|e| (index as u32, e)))
    }

    pub fn sampler(&self, index: u32) -> Option<&SamplerEntry> {
        self.samplers.get(index)
    }

    pub fn texture_count(&self) -> usize {
        self.textures.len()
    }

    pub fn sampler_count(&self) -> usize {
        self.samplers.len()
    }

    /// Registers every image descriptor in a block of heap memory laid out as slots of `stride` dwords (at least
    /// 8). Slots that are not images (buffers, zeros, samplers) are skipped. Returns the registrations made.
    pub fn scan_textures(&mut self, heap: &[u32], stride: usize) -> Vec<(usize, Registration)> {
        let mut found = Vec::new();
        self.scan_textures_with(heap, stride, |slot, r| found.push((slot, r)));
        found
    }

    /// `scan_textures` handing each registration to `each` instead of collecting them.
    pub fn scan_textures_with(
        &mut self,
        heap: &[u32],
        stride: usize,
        mut each: impl FnMut(usize, Registration),
    ) {
        for (slot, chunk) in heap.chunks_exact(stride.max(8)).enumerate() {
            let words: ImageWords = chunk[..8].try_into().expect("eight words");
            if gfx10::is_image(&words)
                && let Ok(registration) = self.register_texture(&words)
            {
                each(slot, registration);
            }
        }
    }

    /// `scan_textures_with` for heap memory at console address `base`, which also releases the textures its slots
    /// no longer hold, handing each released index to `released`. Only slots that changed since any earlier scan of
    /// the same addresses are looked at. Memory that is not 32-byte slots of 32-byte alignment is only registered
    /// from, as by `scan_textures_with`.
    pub fn track_textures_with(
        &mut self,
        base: u64,
        heap: &[u32],
        stride: usize,
        mut each: impl FnMut(Registration),
        mut released: impl FnMut(u32),
    ) {
        if stride != SLOT_WORDS || !base.is_multiple_of(SLOT_WORDS as u64 * 4) {
            self.scan_textures_with(heap, stride, |_, r| each(r));
            return;
        }
        let slots = heap.len() / SLOT_WORDS;
        let mut slot = 0;
        while slot < slots {
            let address = base + (slot * SLOT_WORDS * 4) as u64;
            let block = address / BLOCK_BYTES;
            let first = (address % BLOCK_BYTES) as usize / (SLOT_WORDS * 4);
            let count = (BLOCK_SLOTS - first).min(slots - slot);
            let now = &heap[slot * SLOT_WORDS..(slot + count) * SLOT_WORDS];
            self.track_block(block, first, now, &mut each, &mut released);
            slot += count;
        }
    }

    /// `now` are the words of the slots from `first` of the block at `block`.
    fn track_block(
        &mut self,
        block: u64,
        first: usize,
        now: &[u32],
        each: &mut impl FnMut(Registration),
        released: &mut impl FnMut(u32),
    ) {
        let words = first * SLOT_WORDS..first * SLOT_WORDS + now.len();
        let mut shadow = match self.shadows.remove(&block) {
            Some(shadow) => shadow,
            None if now.iter().all(|&w| w == 0) => return,
            None => vec![0; BLOCK_WORDS].into_boxed_slice(),
        };
        if shadow[words.clone()] != *now {
            let address = block * BLOCK_BYTES;
            for (i, chunk) in now.chunks_exact(SLOT_WORDS).enumerate() {
                let at = (first + i) * SLOT_WORDS;
                // The title may write the heap meanwhile: the shadow keeps the words that were looked at.
                let new: ImageWords = chunk.try_into().expect("eight words");
                let old: ImageWords = shadow[at..at + SLOT_WORDS].try_into().expect("eight words");
                if old != new {
                    shadow[at..at + SLOT_WORDS].copy_from_slice(&new);
                    let slot_address = address + (at * 4) as u64;
                    self.slot_changed(slot_address, old, new, each, released);
                }
            }
        }
        self.shadows.insert(block, shadow);
    }

    fn slot_changed(
        &mut self,
        address: u64,
        old: ImageWords,
        new: ImageWords,
        each: &mut impl FnMut(Registration),
        released: &mut impl FnMut(u32),
    ) {
        let failed = self.failed.remove(&address);
        if gfx10::is_image(&old)
            && !failed
            && let Some(count) = self.holders.get_mut(&old)
        {
            *count -= 1;
            if *count == 0 {
                self.holders.remove(&old);
                if let Some(&index) = self.textures.by_key.get(&old)
                    && self.release_texture(&old)
                {
                    released(index);
                }
            }
        }
        if gfx10::is_image(&new) {
            match self.register_texture(&new) {
                Ok(registration) => {
                    *self.holders.entry(new).or_insert(0) += 1;
                    each(registration);
                }
                Err(_) => {
                    self.failed.insert(address);
                }
            }
        }
    }

    /// Registers every non-zero S# in a block of heap memory laid out as slots of `stride` dwords (at least 4).
    pub fn scan_samplers(&mut self, heap: &[u32], stride: usize) -> Vec<(usize, Registration)> {
        let mut found = Vec::new();
        self.scan_samplers_with(heap, stride, |slot, r| found.push((slot, r)));
        found
    }

    pub fn scan_samplers_with(
        &mut self,
        heap: &[u32],
        stride: usize,
        mut each: impl FnMut(usize, Registration),
    ) {
        for (slot, chunk) in heap.chunks_exact(stride.max(4)).enumerate() {
            let words: SamplerWords = chunk[..4].try_into().expect("four words");
            if words != [0; 4] {
                each(slot, self.register_sampler(&words));
            }
        }
    }

    /// The slot word a shader gets for a T#: the bindless index with the number type in the top two bits; 0 when
    /// the descriptor is not registered.
    pub fn texture_slot(&self, words: &ImageWords) -> u32 {
        self.textures
            .by_key
            .get(words)
            .and_then(|index| self.textures.get(*index))
            .map_or(0, |entry| {
                images::slot(self.textures.by_key[words], entry.number)
            })
    }

    pub fn sampler_slot(&self, words: &SamplerWords) -> u32 {
        self.samplers
            .by_key
            .get(&images::sampler_key(words))
            .map_or(0, |index| images::slot(*index, Number::Float))
    }

    /// Changes whenever a registration is added or released.
    pub fn version(&self) -> u64 {
        self.version
    }

    fn changed(&mut self, sampler: bool, key: [u32; 8], slot: u32) {
        if self.built.is_some() {
            self.changes.push((sampler, key, slot));
        }
    }

    /// Applies the changes since the tables were made to them; false when one did not fit.
    fn patch_built(&mut self) -> bool {
        let Some(built) = self.built.as_mut() else {
            return false;
        };
        for (sampler, key, slot) in self.changes.drain(..) {
            let (table, occupied) = if sampler {
                (&mut built.samplers, &mut self.occupied[1])
            } else {
                (&mut built.textures, &mut self.occupied[0])
            };
            let which = usize::from(sampler);
            if slot == 0 {
                if let Some(base) = images::remove_at(table, &key)
                    && let Some(dirty) = self.dirty[which].as_mut()
                {
                    dirty.push(base);
                }
            } else {
                if *occupied >= images::capacity(table) {
                    return false;
                }
                let Some(base) = images::insert_at(table, &key, slot) else {
                    return false;
                };
                if let Some(dirty) = self.dirty[which].as_mut() {
                    dirty.push(base);
                }
                *occupied += 1;
            }
        }
        built.version = self.version;
        true
    }

    /// The entries of the texture and sampler tables changed since the last call (their first words), or `None`
    /// for a table to copy whole. Call it after `tables`.
    pub fn take_dirty(&mut self) -> [Option<Vec<usize>>; 2] {
        std::mem::replace(&mut self.dirty, [Some(Vec::new()), Some(Vec::new())])
    }

    /// The tables as the shaders read them: changed in place when something was registered or released since,
    /// made again when a change does not fit.
    pub fn tables(&mut self) -> Result<&Tables, RegistryError> {
        if self
            .built
            .as_ref()
            .is_some_and(|t| t.version != self.version)
            && !self.patch_built()
        {
            self.built = None;
        }
        self.changes.clear();
        if self
            .built
            .as_ref()
            .is_none_or(|t| t.version != self.version)
        {
            let textures: Vec<([u32; 8], u32)> = self
                .textures
                .by_key
                .iter()
                .map(|(key, index)| {
                    let entry = self.textures.get(*index).expect("registered");
                    (*key, images::slot(*index, entry.number))
                })
                .collect();
            let samplers: Vec<([u32; 8], u32)> = self
                .samplers
                .by_key
                .iter()
                .map(|(key, index)| (*key, images::slot(*index, Number::Float)))
                .collect();
            self.occupied = [textures.len(), samplers.len()];
            self.dirty = [None, None];
            self.built = Some(Tables {
                textures: images::table(&textures)?,
                samplers: images::table(&samplers)?,
                version: self.version,
            });
        }
        Ok(self.built.as_ref().expect("just built"))
    }
}
