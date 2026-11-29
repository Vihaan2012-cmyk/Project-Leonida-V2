//! The runtime hook the console D3D12 layer calls.
//!
//! Descriptors (T#, V#, S# words) carry only addresses, never a name or a hash, so a draw's textures and buffers
//! cannot be identified when they are bound. The only moments where identity is available are resource creation (when
//! the loader can tag the resource with the asset key it is streaming) and upload (when the bytes are in hand). The
//! filter therefore decides at those moments, remembers the decision against the resource's GPU address range, and
//! enforces it at bind and draw time by address, which also covers descriptor copies and re-created descriptors.
//!
//! Matching routes, in order of reliability:
//! 1. `ResourceTag`: the loader names the asset (64-bit key or 32-bit name hash). Exact, needs the loader to say.
//! 2. Content hash at upload: the payload of one upload, or of sequential uploads that together fill a resource
//!    whose size equals a blocked payload's length. Reliable only if the bytes the game uploads equal the inflated
//!    stream bytes the scan hashed; that was not measured (the game is never run).
//! 3. Memory at first use (`on_first_use`): placed resources are filled by the game straight in memory, without any
//!    copy the layer sees, so the first draw or view that uses one hashes the memory it holds. Same assumption as 2.
//! 4. Catalogue rewriting (`crate::vfs_link`): the game never asks for the blocked drawable at all. Independent of 1 and 2.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

use crate::blocklist::{BlockEntry, BlockIndex, Blocklist, ResourceKind};
use crate::hash::ContentHash;
use crate::settings::ContentSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResourceId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuKind {
    Buffer,
    Texture,
}

#[derive(Debug, Clone, Copy)]
pub struct ResourceDesc {
    pub id: ResourceId,
    pub kind: GpuKind,
    pub size: u64,
    /// The console GPU address the resource is mapped at, when it has one.
    pub gpu_address: Option<u64>,
}

/// Identity the loader knows about a resource it is about to fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceTag {
    Key64(u64),
    NameHash32(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Skip every draw that reads this buffer.
    Hide,
    /// Bind a neutral flat texture in its place.
    NeutralTexture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawDecision {
    Draw,
    Skip,
}

#[derive(Debug, Default)]
struct Pending {
    hasher: Option<Sha256>,
    next_offset: u64,
}

#[derive(Debug)]
struct Tracked {
    desc: ResourceDesc,
    pending: Pending,
    verdict: Verdict,
    ranges: Vec<(u64, ResourceId)>,
    memory_checked: bool,
}

#[derive(Debug)]
struct Range {
    end: u64,
    verdict: Verdict,
}

/// Hashes a resource id with one multiply: the map is asked about every resource a frame uses, and the default
/// hasher's rounds showed in the submission thread's profile.
#[derive(Default)]
struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type IdMap<V> = HashMap<ResourceId, V, std::hash::BuildHasherDefault<IdHasher>>;

#[derive(Debug, Default)]
struct State {
    resources: IdMap<Tracked>,
    /// Hidden ranges by start and owner: placed resources alias, so two may start at one address.
    ranges: BTreeMap<(u64, ResourceId), Range>,
    longest: u64,
}

impl State {
    fn insert_range(&mut self, owner: ResourceId, start: u64, length: u64, verdict: Verdict) {
        let length = length.max(1);
        self.longest = self.longest.max(length);
        self.ranges.insert(
            (start, owner),
            Range {
                end: start.saturating_add(length),
                verdict,
            },
        );
        if let Some(tracked) = self.resources.get_mut(&owner)
            && !tracked.ranges.contains(&(start, owner))
        {
            tracked.ranges.push((start, owner));
        }
    }
}

/// What the filter has hidden so far, for the boot notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilterStats {
    /// Resources the loader named that were on the blocklist.
    pub by_tag: u64,
    /// Payloads matched by their content when the game uploaded or copied them.
    pub by_upload: u64,
    /// Placed resources matched by the memory they held at first use.
    pub by_memory: u64,
    /// Draws skipped because they read a hidden buffer.
    pub draws_skipped: u64,
    /// Texture binds answered with the neutral texture.
    pub textures_neutralised: u64,
}

impl FilterStats {
    pub fn matched(&self) -> u64 {
        self.by_tag + self.by_upload + self.by_memory
    }
}

#[derive(Default)]
struct Counters {
    by_tag: AtomicU64,
    by_upload: AtomicU64,
    by_memory: AtomicU64,
    draws_skipped: AtomicU64,
    textures_neutralised: AtomicU64,
}

/// Resources are allocated in multiples of this, so a blocked payload that fills all but less than this of a
/// resource is the whole resource.
const ALLOCATION_SLACK: u64 = 64 * 1024;

pub struct ContentFilter {
    active: bool,
    index: BlockIndex,
    state: Mutex<State>,
    counters: Counters,
}

fn verdict_of(entry: &BlockEntry) -> Verdict {
    match entry.kind {
        ResourceKind::Texture => Verdict::NeutralTexture,
        _ => Verdict::Hide,
    }
}

impl ContentFilter {
    /// The lock survives a panic elsewhere: a poisoned filter must keep hiding, not panic in the game's threads.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A filter that does nothing: nudity set to `allow`, or no blocklist.
    pub fn disabled() -> Self {
        Self {
            active: false,
            index: BlockIndex::default(),
            state: Mutex::default(),
            counters: Counters::default(),
        }
    }

    pub fn new(settings: ContentSettings, blocklist: &Blocklist) -> Self {
        if !settings.blocks_nudity() || blocklist.entries.is_empty() {
            return Self::disabled();
        }
        Self {
            active: true,
            index: blocklist.index(),
            state: Mutex::default(),
            counters: Counters::default(),
        }
    }

    pub fn stats(&self) -> FilterStats {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        FilterStats {
            by_tag: load(&self.counters.by_tag),
            by_upload: load(&self.counters.by_upload),
            by_memory: load(&self.counters.by_memory),
            draws_skipped: load(&self.counters.draws_skipped),
            textures_neutralised: load(&self.counters.textures_neutralised),
        }
    }

    /// How many blocklist entries the filter works from.
    pub fn entries(&self) -> usize {
        self.index.len()
    }

    /// Whether the running game can ever match anything: the filter sees no names, only the bytes it is handed,
    /// so a blocklist without content hashes hides nothing.
    pub fn can_match(&self) -> bool {
        self.active && self.index.has_content()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn index(&self) -> &BlockIndex {
        &self.index
    }

    /// The game created a resource. `tag` is what the loader knows about it, if anything.
    pub fn on_create(&self, desc: ResourceDesc, tag: Option<ResourceTag>) -> Verdict {
        if !self.active {
            return Verdict::Allow;
        }
        let verdict = tag
            .and_then(|tag| match tag {
                ResourceTag::Key64(key) => self.index.by_key(key),
                ResourceTag::NameHash32(hash) => self.index.by_name_hash(hash),
            })
            .map_or(Verdict::Allow, verdict_of);
        if verdict != Verdict::Allow {
            self.counters.by_tag.fetch_add(1, Ordering::Relaxed);
        }
        let mut state = self.lock();
        let mut tracked = Tracked {
            desc,
            pending: Pending::default(),
            verdict,
            ranges: Vec::new(),
            memory_checked: false,
        };
        if verdict == Verdict::Allow
            && self.index.has_content()
            && self.index.may_match_length(desc.size)
        {
            tracked.pending.hasher = Some(Sha256::new());
        }
        state.resources.insert(desc.id, tracked);
        if verdict != Verdict::Allow
            && let Some(start) = desc.gpu_address
        {
            state.insert_range(desc.id, start, desc.size, verdict);
        }
        verdict
    }

    /// The game wrote `data` at `offset` into a resource, by copy or upload. Returns the resource's verdict.
    pub fn on_upload(&self, id: ResourceId, offset: u64, data: &[u8]) -> Verdict {
        if !self.active {
            return Verdict::Allow;
        }
        let mut state = self.lock();
        let Some(tracked) = state.resources.get_mut(&id) else {
            return Verdict::Allow;
        };
        if tracked.verdict != Verdict::Allow {
            return tracked.verdict;
        }
        let len = data.len() as u64;
        let mut found = None;
        if self.index.may_match_length(len) {
            found = self
                .index
                .by_content(&ContentHash::of(data))
                .map(|entry| (offset, len, verdict_of(entry)));
        }
        if found.is_none()
            && let Some(hasher) = tracked.pending.hasher.as_mut()
        {
            if offset == tracked.pending.next_offset {
                hasher.update(data);
                tracked.pending.next_offset += len;
                if tracked.pending.next_offset == tracked.desc.size {
                    let digest = tracked.pending.hasher.take().unwrap().finalize();
                    found = self
                        .index
                        .by_content(&ContentHash::from_digest(digest.into()))
                        .map(|entry| (0, tracked.desc.size, verdict_of(entry)));
                }
            } else {
                tracked.pending.hasher = None;
            }
        }
        let Some((from, length, verdict)) = found else {
            return Verdict::Allow;
        };
        self.counters.by_upload.fetch_add(1, Ordering::Relaxed);
        if from == 0 && length == tracked.desc.size {
            tracked.verdict = verdict;
        }
        if let Some(base) = tracked.desc.gpu_address {
            state.insert_range(id, base + from, length, verdict);
        }
        verdict
    }

    /// The first draw or view that uses a resource the game fills in place. Placed resources get their bytes
    /// written straight into memory, with no copy for `on_upload` to see, so the filter looks at the memory itself,
    /// once: `memory` is called to read it and returns `None` while it is not readable (the check then waits for
    /// a later use). The memory is compared with every blocked payload that fits in it, from its start.
    pub fn on_first_use<'a>(
        &self,
        id: ResourceId,
        memory: impl FnOnce() -> Option<&'a [u8]>,
    ) -> Verdict {
        if !self.active || !self.index.has_content() {
            return Verdict::Allow;
        }
        let mut state = self.lock();
        let Some(tracked) = state.resources.get_mut(&id) else {
            return Verdict::Allow;
        };
        if tracked.verdict != Verdict::Allow || tracked.memory_checked {
            return tracked.verdict;
        }
        let size = tracked.desc.size;
        let base = tracked.desc.gpu_address;
        if !self.index.lengths().any(|len| len <= size) {
            tracked.memory_checked = true;
            return Verdict::Allow;
        }
        let Some(bytes) = memory() else {
            return Verdict::Allow;
        };
        tracked.memory_checked = true;
        let mut found = None;
        for len in self
            .index
            .lengths()
            .filter(|len| *len <= bytes.len() as u64)
        {
            if let Some(entry) = self
                .index
                .by_content(&ContentHash::of(&bytes[..len as usize]))
            {
                found = Some((len, verdict_of(entry)));
                break;
            }
        }
        let Some((length, verdict)) = found else {
            return Verdict::Allow;
        };
        self.counters.by_memory.fetch_add(1, Ordering::Relaxed);
        let whole = size.saturating_sub(length) < ALLOCATION_SLACK;
        if whole {
            tracked.verdict = verdict;
        }
        if let Some(base) = base {
            let covered = if whole { size.max(length) } else { length };
            state.insert_range(id, base, covered, verdict);
        }
        verdict
    }

    /// The game freed a resource.
    pub fn on_release(&self, id: ResourceId) {
        if !self.active {
            return;
        }
        let mut state = self.lock();
        if let Some(tracked) = state.resources.remove(&id) {
            for key in tracked.ranges {
                state.ranges.remove(&key);
            }
        }
    }

    /// The verdict for a whole resource, by id.
    pub fn resource_verdict(&self, id: ResourceId) -> Verdict {
        if !self.active {
            return Verdict::Allow;
        }
        let state = self.lock();
        state
            .resources
            .get(&id)
            .map_or(Verdict::Allow, |tracked| tracked.verdict)
    }

    /// The verdict for whatever a descriptor or buffer address points into.
    pub fn address_verdict(&self, address: u64) -> Verdict {
        if !self.active {
            return Verdict::Allow;
        }
        let state = self.lock();
        let mut found = Verdict::Allow;
        for ((start, _), range) in state.ranges.range(..=(address, ResourceId(u64::MAX))).rev() {
            if start.saturating_add(state.longest) <= address {
                break;
            }
            if address < range.end {
                if range.verdict == Verdict::Hide {
                    return Verdict::Hide;
                }
                found = range.verdict;
            }
        }
        found
    }

    /// A texture is bound for a draw, through a descriptor holding `address`.
    pub fn on_bind_texture(&self, address: u64) -> Verdict {
        let verdict = self.address_verdict(address);
        if verdict == Verdict::NeutralTexture {
            self.counters
                .textures_neutralised
                .fetch_add(1, Ordering::Relaxed);
        }
        verdict
    }

    /// A draw is about to be recorded with these vertex, index and mesh buffer addresses. A draw reading any hidden
    /// buffer is skipped.
    pub fn on_draw(&self, buffer_addresses: &[u64]) -> DrawDecision {
        if buffer_addresses
            .iter()
            .any(|address| self.address_verdict(*address) == Verdict::Hide)
        {
            self.counters.draws_skipped.fetch_add(1, Ordering::Relaxed);
            DrawDecision::Skip
        } else {
            DrawDecision::Draw
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocklist::fixtures::drawable_entry;
    use crate::blocklist::{ContentRecord, Replacement};
    use crate::hash::murmur64;
    use crate::names::{Category, name_keys};
    use crate::settings::NudityMode;

    const PAGE: &[u8] = b"synthetic vertex page of a blocked drawable, 0123456789abcdef";

    fn blocklist() -> Blocklist {
        let mut list = Blocklist::new("1.0.2.1");
        let mut drawable = drawable_entry(
            "bodygenitalsgen_fr1_008_regular_ws00_full",
            Category::Genitals,
            Replacement::Hide,
        );
        drawable.content.push(ContentRecord {
            hash: ContentHash::of(PAGE),
            len: PAGE.len() as u64,
        });
        list.entries.push(drawable);
        list.entries.push(BlockEntry {
            kind: ResourceKind::Texture,
            category: Category::Genitals,
            name: None,
            name_hash32: None,
            keys64: vec![0x5B68_29CF_EC0F_41A1],
            content: Vec::new(),
            replacement: Replacement::Neutral,
        });
        list
    }

    fn filter() -> ContentFilter {
        ContentFilter::new(ContentSettings::default(), &blocklist())
    }

    fn buffer(id: u64, size: u64, address: u64) -> ResourceDesc {
        ResourceDesc {
            id: ResourceId(id),
            kind: GpuKind::Buffer,
            size,
            gpu_address: Some(address),
        }
    }

    #[test]
    fn a_tagged_drawable_is_hidden_at_creation_and_its_draws_are_skipped() {
        let filter = filter();
        let key = name_keys("bodygenitalsgen_fr1_008_regular_ws00_full").1[0];
        let verdict = filter.on_create(buffer(1, 4096, 0x1000), Some(ResourceTag::Key64(key)));
        assert_eq!(verdict, Verdict::Hide);
        assert_eq!(filter.on_draw(&[0x1000]), DrawDecision::Skip);
        assert_eq!(filter.on_draw(&[0x1000 + 4095]), DrawDecision::Skip);
        assert_eq!(filter.on_draw(&[0x1000 + 4096]), DrawDecision::Draw);
        assert_eq!(filter.on_draw(&[0x0FFF, 0x9000]), DrawDecision::Draw);
        filter.on_release(ResourceId(1));
        assert_eq!(filter.on_draw(&[0x1000]), DrawDecision::Draw);
    }

    #[test]
    fn a_tagged_texture_gets_the_neutral_texture_at_bind() {
        let filter = filter();
        let desc = ResourceDesc {
            id: ResourceId(2),
            kind: GpuKind::Texture,
            size: 1 << 16,
            gpu_address: Some(0x40_0000),
        };
        let verdict = filter.on_create(desc, Some(ResourceTag::Key64(0x5B68_29CF_EC0F_41A1)));
        assert_eq!(verdict, Verdict::NeutralTexture);
        assert_eq!(filter.on_bind_texture(0x40_0100), Verdict::NeutralTexture);
        assert_eq!(filter.on_draw(&[0x40_0100]), DrawDecision::Draw);
    }

    #[test]
    fn an_untagged_resource_is_matched_by_the_content_of_one_upload() {
        let filter = filter();
        assert_eq!(
            filter.on_create(buffer(3, PAGE.len() as u64, 0x8000), None),
            Verdict::Allow
        );
        assert_eq!(filter.on_upload(ResourceId(3), 0, PAGE), Verdict::Hide);
        assert_eq!(filter.resource_verdict(ResourceId(3)), Verdict::Hide);
        assert_eq!(filter.on_draw(&[0x8000 + 10]), DrawDecision::Skip);
    }

    #[test]
    fn chunked_sequential_uploads_are_hashed_as_one_payload() {
        let filter = filter();
        filter.on_create(buffer(4, PAGE.len() as u64, 0x8000), None);
        let (first, second) = PAGE.split_at(20);
        assert_eq!(filter.on_upload(ResourceId(4), 0, first), Verdict::Allow);
        assert_eq!(filter.on_upload(ResourceId(4), 20, second), Verdict::Hide);
        assert_eq!(filter.address_verdict(0x8000), Verdict::Hide);
    }

    #[test]
    fn out_of_order_chunks_do_not_match_and_other_payloads_are_allowed() {
        let filter = filter();
        filter.on_create(buffer(5, PAGE.len() as u64, 0x8000), None);
        let (first, second) = PAGE.split_at(20);
        assert_eq!(filter.on_upload(ResourceId(5), 20, second), Verdict::Allow);
        assert_eq!(filter.on_upload(ResourceId(5), 0, first), Verdict::Allow);
        filter.on_create(buffer(6, 64, 0xA000), None);
        assert_eq!(
            filter.on_upload(ResourceId(6), 0, &[7u8; 64]),
            Verdict::Allow
        );
        assert_eq!(filter.on_draw(&[0x8000, 0xA000]), DrawDecision::Draw);
    }

    #[test]
    fn a_blocked_page_inside_a_larger_resource_only_blocks_its_own_range() {
        let filter = filter();
        filter.on_create(buffer(7, 1 << 20, 0x10_0000), None);
        assert_eq!(filter.on_upload(ResourceId(7), 4096, PAGE), Verdict::Hide);
        assert_eq!(filter.resource_verdict(ResourceId(7)), Verdict::Allow);
        assert_eq!(filter.on_draw(&[0x10_0000 + 4096 + 3]), DrawDecision::Skip);
        assert_eq!(filter.on_draw(&[0x10_0000 + 100]), DrawDecision::Draw);
    }

    #[test]
    fn allow_mode_and_an_empty_blocklist_do_nothing() {
        let settings = ContentSettings {
            nudity: NudityMode::Allow,
        };
        let filter = ContentFilter::new(settings, &blocklist());
        assert!(!filter.is_active());
        let key = murmur64(b"bodygenitalsgen_fr1_008_regular_ws00_full");
        assert_eq!(
            filter.on_create(buffer(1, 16, 0x1000), Some(ResourceTag::Key64(key))),
            Verdict::Allow
        );
        assert_eq!(filter.on_draw(&[0x1000]), DrawDecision::Draw);
        assert!(!ContentFilter::new(ContentSettings::default(), &Blocklist::new("x")).is_active());
    }

    #[test]
    fn unknown_resources_and_ids_are_allowed() {
        let filter = filter();
        assert_eq!(filter.on_upload(ResourceId(99), 0, b"x"), Verdict::Allow);
        assert_eq!(filter.resource_verdict(ResourceId(99)), Verdict::Allow);
        assert_eq!(
            filter.on_create(buffer(8, 16, 0x2000), Some(ResourceTag::Key64(1))),
            Verdict::Allow
        );
        assert_eq!(
            filter.on_create(buffer(9, 16, 0x3000), Some(ResourceTag::NameHash32(5))),
            Verdict::Allow
        );
    }

    #[test]
    fn name_hash_tags_work_too() {
        let filter = filter();
        let hash = name_keys("bodygenitalsgen_fr1_008_regular_ws00_full").0;
        assert_eq!(
            filter.on_create(buffer(10, 16, 0x5000), Some(ResourceTag::NameHash32(hash))),
            Verdict::Hide
        );
    }

    #[test]
    fn a_placed_resource_is_matched_by_its_memory_at_first_use() {
        let filter = filter();
        filter.on_create(buffer(11, 8192, 0x20_0000), None);
        let mut memory = vec![0u8; 8192];
        memory[..PAGE.len()].copy_from_slice(PAGE);
        let mut reads = 0;
        assert_eq!(
            filter.on_first_use(ResourceId(11), || {
                reads += 1;
                Some(memory.as_slice())
            }),
            Verdict::Hide
        );
        assert_eq!(reads, 1);
        assert_eq!(filter.on_draw(&[0x20_0000 + 8000]), DrawDecision::Skip);
        assert_eq!(filter.resource_verdict(ResourceId(11)), Verdict::Hide);
        filter.on_release(ResourceId(11));
        assert_eq!(filter.on_draw(&[0x20_0000]), DrawDecision::Draw);
    }

    #[test]
    fn first_use_reads_memory_once_and_waits_while_it_is_unreadable() {
        let filter = filter();
        filter.on_create(buffer(12, 4096, 0x30_0000), None);
        assert_eq!(filter.on_first_use(ResourceId(12), || None), Verdict::Allow);
        let memory = vec![9u8; 4096];
        let mut reads = 0;
        for _ in 0..3 {
            filter.on_first_use(ResourceId(12), || {
                reads += 1;
                Some(memory.as_slice())
            });
        }
        assert_eq!(reads, 1);
        filter.on_create(buffer(13, 16, 0x40_0000), None);
        assert_eq!(
            filter.on_first_use(ResourceId(13), || panic!(
                "too small to hold a blocked payload"
            )),
            Verdict::Allow
        );
        assert_eq!(filter.on_first_use(ResourceId(99), || None), Verdict::Allow);
    }

    #[test]
    fn a_placed_texture_found_at_first_use_gets_the_neutral_texture() {
        let mut list = blocklist();
        list.entries.push(BlockEntry {
            kind: ResourceKind::Texture,
            category: Category::Genitals,
            name: None,
            name_hash32: None,
            keys64: Vec::new(),
            content: vec![ContentRecord {
                hash: ContentHash::of(b"console tiled texels"),
                len: 20,
            }],
            replacement: Replacement::Neutral,
        });
        let filter = ContentFilter::new(ContentSettings::default(), &list);
        let desc = ResourceDesc {
            id: ResourceId(14),
            kind: GpuKind::Texture,
            size: 20,
            gpu_address: Some(1 << 44),
        };
        filter.on_create(desc, None);
        assert_eq!(filter.on_bind_texture(1 << 44), Verdict::Allow);
        assert_eq!(
            filter.on_first_use(ResourceId(14), || Some(&b"console tiled texels"[..])),
            Verdict::NeutralTexture
        );
        assert_eq!(filter.on_bind_texture(1 << 44), Verdict::NeutralTexture);
    }

    #[test]
    fn aliased_resources_keep_their_own_ranges() {
        let filter = filter();
        let key = name_keys("bodygenitalsgen_fr1_008_regular_ws00_full").1[0];
        filter.on_create(buffer(20, 4096, 0x50_0000), Some(ResourceTag::Key64(key)));
        filter.on_create(buffer(21, 256, 0x50_0000), Some(ResourceTag::Key64(key)));
        filter.on_release(ResourceId(21));
        assert_eq!(filter.on_draw(&[0x50_0800]), DrawDecision::Skip);
        filter.on_release(ResourceId(20));
        assert_eq!(filter.on_draw(&[0x50_0800]), DrawDecision::Draw);
    }

    #[test]
    fn a_hidden_range_is_found_behind_a_shorter_one_that_starts_later() {
        let filter = filter();
        let key = name_keys("bodygenitalsgen_fr1_008_regular_ws00_full").1[0];
        filter.on_create(
            buffer(22, 1 << 16, 0x60_0000),
            Some(ResourceTag::Key64(key)),
        );
        filter.on_create(buffer(23, 16, 0x60_0100), Some(ResourceTag::Key64(key)));
        assert_eq!(filter.on_draw(&[0x60_8000]), DrawDecision::Skip);
    }

    #[test]
    fn a_blocked_payload_at_the_start_of_a_pooled_buffer_hides_only_its_own_range() {
        let filter = filter();
        let size = 8 << 20;
        filter.on_create(buffer(40, size, 0x100_0000), None);
        let mut memory = vec![0u8; size as usize];
        memory[..PAGE.len()].copy_from_slice(PAGE);
        assert_eq!(
            filter.on_first_use(ResourceId(40), || Some(memory.as_slice())),
            Verdict::Hide
        );
        assert_eq!(filter.resource_verdict(ResourceId(40)), Verdict::Allow);
        assert_eq!(filter.on_draw(&[0x100_0000 + 10]), DrawDecision::Skip);
        assert_eq!(
            filter.on_draw(&[0x100_0000 + (1 << 20)]),
            DrawDecision::Draw
        );
        assert_eq!(filter.on_draw(&[0x100_0000 + size - 1]), DrawDecision::Draw);
    }

    #[test]
    fn a_blocked_payload_filling_its_allocation_hides_the_whole_resource() {
        let filter = filter();
        let size = PAGE.len() as u64 + 4096;
        filter.on_create(buffer(41, size, 0x200_0000), None);
        let mut memory = vec![0u8; size as usize];
        memory[..PAGE.len()].copy_from_slice(PAGE);
        filter.on_first_use(ResourceId(41), || Some(memory.as_slice()));
        assert_eq!(filter.resource_verdict(ResourceId(41)), Verdict::Hide);
        assert_eq!(filter.on_draw(&[0x200_0000 + size - 1]), DrawDecision::Skip);
    }

    #[test]
    fn same_length_but_different_bytes_is_never_matched() {
        let filter = filter();
        let mut other = PAGE.to_vec();
        other[7] ^= 1;
        filter.on_create(buffer(42, PAGE.len() as u64, 0x300_0000), None);
        assert_eq!(filter.on_upload(ResourceId(42), 0, &other), Verdict::Allow);
        assert_eq!(
            filter.on_first_use(ResourceId(42), || Some(other.as_slice())),
            Verdict::Allow
        );
        assert_eq!(filter.on_draw(&[0x300_0000]), DrawDecision::Draw);
    }

    #[test]
    fn a_copy_of_a_blocked_payload_into_another_resource_is_hidden_too() {
        let filter = filter();
        filter.on_create(buffer(43, 1 << 16, 0x400_0000), None);
        filter.on_create(buffer(44, 1 << 16, 0x410_0000), None);
        assert_eq!(filter.on_upload(ResourceId(43), 0, PAGE), Verdict::Hide);
        assert_eq!(filter.on_upload(ResourceId(44), 512, PAGE), Verdict::Hide);
        assert_eq!(filter.on_draw(&[0x410_0000 + 512]), DrawDecision::Skip);
        assert_eq!(filter.on_draw(&[0x410_0000 + 511]), DrawDecision::Draw);
    }

    #[test]
    fn resources_that_only_the_gpu_writes_are_never_matched() {
        let filter = filter();
        filter.on_create(buffer(45, 1 << 16, 0x500_0000), None);
        assert_eq!(filter.on_first_use(ResourceId(45), || None), Verdict::Allow);
        assert_eq!(filter.on_draw(&[0x500_0000]), DrawDecision::Draw);
    }

    #[test]
    fn the_stats_count_what_was_hidden() {
        let filter = filter();
        let key = name_keys("bodygenitalsgen_fr1_008_regular_ws00_full").1[0];
        filter.on_create(buffer(50, 4096, 0x1000), Some(ResourceTag::Key64(key)));
        filter.on_create(buffer(51, PAGE.len() as u64, 0x8000), None);
        filter.on_upload(ResourceId(51), 0, PAGE);
        filter.on_create(buffer(52, 8192, 0x20_0000), None);
        let mut memory = vec![0u8; 8192];
        memory[..PAGE.len()].copy_from_slice(PAGE);
        filter.on_first_use(ResourceId(52), || Some(memory.as_slice()));
        filter.on_draw(&[0x1000]);
        filter.on_draw(&[0x9_0000]);
        let desc = ResourceDesc {
            id: ResourceId(53),
            kind: GpuKind::Texture,
            size: 1 << 16,
            gpu_address: Some(0x40_0000),
        };
        filter.on_create(desc, Some(ResourceTag::Key64(0x5B68_29CF_EC0F_41A1)));
        filter.on_bind_texture(0x40_0000);
        assert_eq!(
            filter.stats(),
            FilterStats {
                by_tag: 2,
                by_upload: 1,
                by_memory: 1,
                draws_skipped: 1,
                textures_neutralised: 1
            }
        );
        assert_eq!(filter.stats().matched(), 4);
    }

    #[test]
    fn a_blocklist_with_only_names_cannot_match_anything_at_run_time() {
        let mut list = Blocklist::new("1.0.2.1");
        list.entries.push(drawable_entry(
            "bodygenitalsgen_fr1_008_regular_ws00_full",
            Category::Genitals,
            Replacement::Hide,
        ));
        let filter = ContentFilter::new(ContentSettings::default(), &list);
        assert!(filter.is_active() && !filter.can_match());
        assert!(ContentFilter::new(ContentSettings::default(), &blocklist()).can_match());
    }

    #[test]
    fn a_poisoned_lock_does_not_stop_the_filter() {
        let filter = std::sync::Arc::new(filter());
        filter.on_create(
            buffer(30, 4096, 0x70_0000),
            Some(ResourceTag::Key64(
                name_keys("bodygenitalsgen_fr1_008_regular_ws00_full").1[0],
            )),
        );
        let held = filter.clone();
        let _ = std::thread::spawn(move || {
            let _guard = held.state.lock().unwrap();
            panic!("a thread dies holding the lock");
        })
        .join();
        assert_eq!(filter.on_draw(&[0x70_0010]), DrawDecision::Skip);
    }
}
