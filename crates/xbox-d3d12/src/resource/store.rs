//! The resources a device has made: their GPU addresses, their memory and the lookup from an address back to
//! the resource.
//!
//! A buffer's GPU address is its game address (`heap_base + address` is what shaders compute), so a buffer is
//! host memory at that address bound into the address space. A committed buffer gets an address chosen here and
//! committed host memory at it, so the CPU pointer of a mapped upload buffer is its GPU address. A buffer
//! placed by the game (`CreatePlacedResourceX`) lives in memory the game already mapped. A texture is a
//! `VkImage`; its GPU address is only the key its descriptors carry, the game address of a placed texture or an
//! address from a range no memory is mapped at.
//!
//! What a range of game memory holds is told to the address space, which decides where to keep it. A texture
//! whose tiled data was detiled into its image (`upload_texture`) is **cold**: only the image is read, so the
//! window's device-local copy of its memory is released. Buffers, placed or committed, targets and unordered-access
//! textures are **hot**, and so is whatever a view over an address names (`mark_hot`, called from the layers that
//! create them). `refresh_written` finds the textures the title wrote again and makes their images anew.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ash::vk::Handle;

use super::desc::{AllocationInfo, DescError, ResourceDesc, Storage};
use super::image::{GpuImage, ImageError};
use super::layout;
use super::shared::SharedImages;
use super::va::{VaAllocator, commit_host, release_host};
use crate::descriptor::format::Kind;
use crate::descriptor::gfx10;
use crate::descriptor::vulkan::{ViewInfo, fit_view, view_info};
use crate::memory::{AddressSpace, Handles, LOW_LIMIT, MemoryError, PAGE, SyncPolicy};

pub type ResourceId = u32;

/// Where a committed resource's memory lives, as the heap type says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapKind {
    Default,
    Upload,
    Readback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Committed(HeapKind),
    /// In memory the game mapped at the address it named.
    Placed,
    /// Address space with no memory until tiles are mapped into it.
    Reserved,
}

#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    #[error("{0}")]
    Desc(#[from] DescError),
    #[error("{0}")]
    Memory(#[from] MemoryError),
    #[error("{0}")]
    Image(#[from] ImageError),
    #[error("no address space left for {0:#x} bytes")]
    OutOfAddresses(u64),
    #[error("could not commit {0:#x} bytes of host memory at {1:#x}")]
    HostMemory(u64, u64),
    #[error("{0:#x} is not 64 KiB aligned")]
    Unaligned(u64),
    #[error("{address:#x}..+{len:#x} overlaps another resource")]
    Overlap { address: u64, len: u64 },
    #[error("resource {0} does not exist")]
    Unknown(ResourceId),
    #[error("resource {0} has no texture")]
    NotATexture(ResourceId),
    #[error("resource {0} has no memory the game wrote its texels in")]
    NoGuestMemory(ResourceId),
    #[error("the memory of resource {0} is not mapped yet")]
    Unmapped(ResourceId),
    #[error("tiled data of {0:?} textures is not handled")]
    Format(Kind),
    #[error("swizzle mode {0} has no equations in this layer")]
    Swizzle(u8),
}

pub struct Resource {
    pub id: ResourceId,
    pub desc: ResourceDesc,
    pub origin: Origin,
    /// `GetGPUVirtualAddress`.
    pub address: u64,
    /// Bytes of address space it holds.
    pub size: u64,
    /// The game memory a placed texture's texels are in; the address for anything else.
    pub memory: u64,
    pub image: Option<GpuImage>,
    owns_host: bool,
    /// The address is a key from the image range even though the memory is the game's.
    keyed: bool,
    /// A placed texture only sampled whose image is made when something first uses it (`materialize`): the
    /// title streams far more textures into memory than it draws with, and their images took gigabytes.
    pub deferred: bool,
    /// The submission a program last used this texture in (`mark_used`), for letting the images of idle ones go.
    pub last_used: u64,
    /// A copy or resolve wrote its image: the texels are only there, not in game memory, and making the image
    /// again from game memory would lose them.
    pub gpu_written: bool,
}

impl Resource {
    /// The bytes the game wrote straight into the memory of a placed resource, when that memory is readable.
    pub fn placed_bytes(&self) -> Option<&[u8]> {
        if self.origin != Origin::Placed || !super::host::backed(self.memory, self.size, false) {
            return None;
        }
        // SAFETY: checked to be committed, readable host memory, `size` bytes long; it stays mapped while the
        // resource exists.
        Some(unsafe { std::slice::from_raw_parts(self.memory as *const u8, self.size as usize) })
    }

    /// The CPU pointer of a buffer whose memory is on the host at its GPU address.
    pub fn cpu_address(&self) -> Option<u64> {
        (self.desc.is_buffer() && self.origin != Origin::Reserved).then_some(self.address)
    }
}

/// Addresses images are keyed by in the T#s that name them; nothing is mapped there.
const KEY_BASE: u64 = 1 << 44;
const KEY_END: u64 = 1 << 45;
/// The first part of the window, under 4 GiB, kept for what must be there (descriptor heaps).
const LOW_SIZE: u64 = 256 << 20;

mod sampled;

/// Textures `HostIndex::fresh` holds at most.
const FRESH_LIMIT: usize = 1 << 16;

use self::sampled::{Spans, content_hash};

/// The host memory behind the sampled placed textures (`AddressSpace::host_pieces`), as of the binding change
/// count it was taken at: asking the address space again for every texture at every submission that wrote
/// anything took milliseconds once a game held tens of thousands of textures.
struct HostIndex {
    changes: u64,
    spans: Spans,
    /// Sampled textures made since the pieces were taken, to be added.
    fresh: Vec<ResourceId>,
}

pub struct Resources {
    space: Arc<Mutex<AddressSpace>>,
    low: VaAllocator,
    general: VaAllocator,
    keys: VaAllocator,
    by_address: BTreeMap<u64, ResourceId>,
    /// Textures placed inside the memory of a resource that is not a texture (`create_inside`), by address: kept
    /// apart from `by_address`, where they would hide the rest of the resource around them from `find`.
    inside: BTreeMap<u64, ResourceId>,
    items: HashMap<ResourceId, Resource>,
    next: ResourceId,
    /// Placed textures whose image was made from their memory, by the game address of that memory.
    detiled: Mutex<BTreeSet<(u64, ResourceId)>>,
    /// Textures read while only part of their memory was mapped, with the bytes mapped then: read again once more
    /// is. The loading screen's layers were read as their tiles streamed in and kept the zeros of the rest.
    partial: Mutex<(BTreeMap<ResourceId, u64>, ResourceId)>,
    /// Textures whose memory was written while no program had used them for a while: read again once one does.
    /// Reading every written texture at once cost the world's submissions 30-45 ms each, movie planes no frame
    /// showed among them.
    stale: Mutex<BTreeSet<ResourceId>>,
    /// The submission each texture was last read again for written memory at. The world streams a texture in over
    /// many submissions, a mip or a page at a time, and reading all of it again after each write read the same
    /// textures dozens of times a second.
    last_read: Mutex<HashMap<ResourceId, u64>>,
    /// The submission count `mark_used` stamps textures with (`set_tick`).
    tick: std::sync::atomic::AtomicU64,
    host_behind: Mutex<HostIndex>,
    /// Placed textures only sampled that have an image, by their memory.
    sampled: Spans,
    /// What the bytes of a sampled texture hashed to when its image was last made from them, for the ones it was
    /// checked for: a rewrite of the same bytes does not make the image again.
    content: Mutex<HashMap<ResourceId, u64>>,
    images: SharedImages,
    /// Images of evicted textures kept for the next texture made with the same description, oldest first: the
    /// world streams the same sizes and formats back in, and making an image took a millisecond.
    parked: std::collections::VecDeque<(ResourceDesc, GpuImage)>,
    parked_bytes: u64,
    /// Every resource by its address and by its memory: looking through all of them for the ones at one place took
    /// milliseconds at each texture made and each resource let go once the world held a hundred thousand.
    at_address: HashMap<u64, Vec<ResourceId>>,
    at_memory: HashMap<u64, Vec<ResourceId>>,
}

/// Bytes of evicted images `Resources::parked` keeps at most: 256 MiB, or `LEONIDA_PARKED_MB`.
fn parked_bytes_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("LEONIDA_PARKED_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
            << 20
    })
}

impl Resources {
    pub fn new(space: AddressSpace) -> Resources {
        Resources::shared(Arc::new(Mutex::new(space)))
    }

    /// Resources over an address space that others (the `XMem*` shims, through `memory::hooks`) also use: every
    /// use here takes the same lock, briefly.
    pub fn shared(space: Arc<Mutex<AddressSpace>>) -> Resources {
        let (base, size) = space
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .window();
        let end = base + size;
        let start = base.max(PAGE);
        let low_end = (start + LOW_SIZE).min(LOW_LIMIT).min(end);
        Resources {
            space,
            low: VaAllocator::new(start, low_end),
            general: VaAllocator::new(low_end, end),
            keys: VaAllocator::new(KEY_BASE, KEY_END),
            by_address: BTreeMap::new(),
            inside: BTreeMap::new(),
            items: HashMap::new(),
            next: 1,
            detiled: Mutex::new(BTreeSet::new()),
            partial: Mutex::new((BTreeMap::new(), 0)),
            stale: Mutex::new(BTreeSet::new()),
            last_read: Mutex::new(HashMap::new()),
            tick: std::sync::atomic::AtomicU64::new(0),
            host_behind: Mutex::new(HostIndex {
                changes: u64::MAX,
                spans: Spans::default(),
                fresh: Vec::new(),
            }),
            sampled: Spans::default(),
            content: Mutex::new(HashMap::new()),
            images: SharedImages::default(),
            parked: std::collections::VecDeque::new(),
            parked_bytes: 0,
            at_address: HashMap::new(),
            at_memory: HashMap::new(),
        }
    }

    pub fn space(&self) -> MutexGuard<'_, AddressSpace> {
        self.space.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn space_mut(&mut self) -> MutexGuard<'_, AddressSpace> {
        self.space()
    }

    fn handles(&self) -> Handles {
        self.space().handles().clone()
    }

    /// The handles images are read back through (`dump`).
    pub(super) fn handles_for_dump(&self) -> Handles {
        self.handles()
    }

    /// Every resource with an image.
    pub(super) fn textures(&self) -> impl Iterator<Item = &Resource> {
        self.items.values().filter(|r| r.image.is_some())
    }

    pub fn shared_space(&self) -> &Arc<Mutex<AddressSpace>> {
        &self.space
    }

    /// The value of the shaders' `heap_base` push constants.
    pub fn heap_base(&self) -> u64 {
        self.space().heap_base()
    }

    /// Committed host memory under 4 GiB, bound into the address space and zeroed, for descriptor heaps: nearly
    /// every shader truncates a descriptor table's address to 32 bits. The CPU pointer is the address.
    pub fn alloc_low(&mut self, len: u64, policy: SyncPolicy) -> Result<u64, ResourceError> {
        let len = len.next_multiple_of(PAGE);
        self.alloc_committed(len, true, policy, policy == SyncPolicy::WriteWatch)
    }

    pub fn free_low(&mut self, va: u64, len: u64) {
        let len = len.next_multiple_of(PAGE);
        let _ = self.space().unmap(va, len);
        release_host(va);
        self.free_va(va, len);
    }

    /// Tells the allocators the game uses `address..address + len` itself (memory it reserved and mapped), so no
    /// resource is given addresses there.
    pub fn note_game_range(&mut self, address: u64, len: u64) {
        let _ = self.low.reserve(address, len) || self.general.reserve(address, len);
    }

    /// Takes an address from `general` (or `low` when asked) where host memory can be committed: addresses the
    /// process already uses for something else are skipped and kept out of the allocator.
    fn alloc_committed(
        &mut self,
        len: u64,
        low: bool,
        policy: SyncPolicy,
        write_watch: bool,
    ) -> Result<u64, ResourceError> {
        for _ in 0..64 {
            let va = if low {
                self.low.alloc(len, PAGE)
            } else {
                self.general
                    .alloc(len, PAGE)
                    .or_else(|| self.low.alloc(len, PAGE))
            }
            .ok_or(ResourceError::OutOfAddresses(len))?;
            match self.commit(va, len, policy, write_watch) {
                Ok(()) => return Ok(va),
                Err(ResourceError::HostMemory(..)) => continue,
                Err(e) => {
                    self.free_va(va, len);
                    return Err(e);
                }
            }
        }
        Err(ResourceError::OutOfAddresses(len))
    }

    fn free_va(&mut self, va: u64, len: u64) {
        if va < self.low_end() {
            self.low.free(va, len);
        } else {
            self.general.free(va, len);
        }
    }

    fn low_end(&self) -> u64 {
        let (base, size) = self.space().window();
        (base.max(PAGE) + LOW_SIZE).min(LOW_LIMIT).min(base + size)
    }

    fn commit(
        &mut self,
        va: u64,
        len: u64,
        policy: SyncPolicy,
        write_watch: bool,
    ) -> Result<(), ResourceError> {
        if !commit_host(va, len, write_watch) {
            return Err(ResourceError::HostMemory(len, va));
        }
        let mut space = self.space();
        if let Err(e) = space.map_host(va, len, policy) {
            drop(space);
            release_host(va);
            return Err(e.into());
        }
        space.mark_hot(va, len);
        Ok(())
    }

    fn insert(
        &mut self,
        desc: ResourceDesc,
        origin: Origin,
        (address, memory, size): (u64, u64, u64),
        image: Option<GpuImage>,
        owns_host: bool,
    ) -> ResourceId {
        let id = self.next;
        self.next += 1;
        // Aliasing buffers may start at the same address; the first one keeps the entry.
        self.by_address.entry(address).or_insert(id);
        self.index(id, address, memory);
        self.items.insert(
            id,
            Resource {
                id,
                desc,
                origin,
                address,
                size,
                memory,
                image,
                owns_host,
                keyed: false,
                deferred: false,
                last_used: 0,
                gpu_written: false,
            },
        );
        self.track_sampled(id);
        id
    }

    /// Keeps `sampled` right for `id` after its image came or went.
    fn track_sampled(&mut self, id: ResourceId) {
        self.forget_content(id);
        let Some(r) = self.items.get(&id) else {
            return;
        };
        if r.origin == Origin::Placed && r.image.is_some() && r.desc.detiles_for_sampling() {
            let (memory, size) = (r.memory, r.size);
            self.sampled.insert(memory, id, size);
            let behind = self
                .host_behind
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            if behind.fresh.len() >= FRESH_LIMIT {
                // Nobody asked for the pieces for a long while: they are taken whole at the next ask.
                behind.fresh.clear();
                behind.changes = u64::MAX;
            }
            behind.fresh.push(id);
        }
    }

    fn untrack_sampled(&mut self, memory: u64, id: ResourceId) {
        self.sampled.remove(memory, id);
        self.forget_content(id);
    }

    fn forget_content(&mut self, id: ResourceId) {
        self.content
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    /// Makes the image of a texture whose image was deferred, and reads its texels from memory. True when it made
    /// one. A texture placed where another with the same description has an image takes that one.
    pub fn materialize(&mut self, id: ResourceId) -> Result<bool, ResourceError> {
        let Some(r) = self.items.get(&id) else {
            return Ok(false);
        };
        if !r.deferred || r.image.is_some() {
            return Ok(false);
        }
        let (memory, desc) = (r.memory, r.desc);
        let started = std::time::Instant::now();
        let mut parked = false;
        let image = match self.placed_image_of(memory, &desc) {
            Some(image) => image,
            None => match self.parked.iter().position(|(d, _)| *d == desc) {
                Some(at) => {
                    let (_, image) = self.parked.remove(at).expect("found");
                    self.parked_bytes -= image.grant.size;
                    parked = true;
                    image
                }
                None => {
                    let image = GpuImage::create_with(&self.handles(), &desc, target_use(&desc))?;
                    self.images.note_made();
                    image
                }
            },
        };
        IMAGE_NANOS.fetch_add(
            started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Some(r) = self.items.get_mut(&id) {
            r.image = Some(image);
            r.deferred = false;
        }
        self.track_sampled(id);
        match self.upload_texture(id) {
            Ok(()) => {}
            Err(ResourceError::Unmapped(_)) => {
                if parked {
                    self.replace_parked_image(id, &desc);
                }
            }
            Err(e) => crate::com::note_once(format!(
                "a deferred texture's texels were not read when its image was made: {e}"
            )),
        }
        Ok(true)
    }

    /// A texture given an evicted image of another texture whose own memory could not be read keeps that other
    /// texture's texels on screen: it gets a new image instead, and the evicted one is let go.
    fn replace_parked_image(&mut self, id: ResourceId, desc: &ResourceDesc) {
        let handles = self.handles();
        let Ok(fresh) = GpuImage::create_with(&handles, desc, target_use(desc)) else {
            return;
        };
        self.images.note_made();
        let Some(old) = self.items.get_mut(&id).and_then(|r| r.image.replace(fresh)) else {
            return;
        };
        self.track_sampled(id);
        if self.images.release(old.image) {
            old.destroy(&handles);
        }
    }

    /// Reads a placed texture's texels into its image, making the image first when it was deferred.
    pub fn ensure_image(&mut self, id: ResourceId) -> Result<(), ResourceError> {
        if self.materialize(id)? {
            return Ok(());
        }
        self.upload_texture(id)
    }

    /// The deferred texture at `address`, if one starts there or covers it.
    pub fn deferred_at(&self, address: u64) -> Option<ResourceId> {
        let (id, _) = self.find(address)?;
        self.items.get(&id).filter(|r| r.deferred).map(|r| r.id)
    }

    /// `CreateCommittedResource`: an address and memory of its own.
    pub fn create_committed(
        &mut self,
        desc: &ResourceDesc,
        heap: HeapKind,
    ) -> Result<ResourceId, ResourceError> {
        let AllocationInfo { size, .. } = desc.allocation_info()?;
        if desc.is_buffer() {
            let (policy, watch) = match heap {
                HeapKind::Upload if upload_copied_whole() => (SyncPolicy::Always, false),
                HeapKind::Upload => (SyncPolicy::WriteWatch, true),
                _ => (SyncPolicy::Marked, false),
            };
            let va = self.alloc_committed(size, false, policy, watch)?;
            return Ok(self.insert(*desc, Origin::Committed(heap), (va, va, size), None, true));
        }
        let key = self
            .keys
            .alloc(size, PAGE)
            .ok_or(ResourceError::OutOfAddresses(size))?;
        match GpuImage::create(&self.handles(), desc) {
            Ok(image) => {
                self.images.note_made();
                Ok(self.insert(
                    *desc,
                    Origin::Committed(heap),
                    (key, key, size),
                    Some(image),
                    false,
                ))
            }
            Err(e) => {
                self.keys.free(key, size);
                Err(e.into())
            }
        }
    }

    /// `CreatePlacedResourceX(va, desc, ...)`: the resource is the memory the game mapped at `va`. A buffer
    /// whose pages are not yet bound into the address space (the game maps them without telling this layer) gets
    /// them bound here.
    pub fn create_placed(
        &mut self,
        va: u64,
        desc: &ResourceDesc,
    ) -> Result<ResourceId, ResourceError> {
        let AllocationInfo { size, .. } = desc.allocation_info()?;
        if desc.is_buffer() {
            // D3D12 lets placed resources alias, and the title places buffers over memory other buffers use.
            self.note_game_range(va, size);
            // The console places buffers at any address in memory the title mapped; the window binds whole pages.
            let last = (va + size).next_multiple_of(PAGE);
            let mut at = va - va % PAGE;
            while at < last {
                if self.space().is_bound(at) {
                    at += PAGE;
                    continue;
                }
                let mut end = at + PAGE;
                while end < last && !self.space().is_bound(end) {
                    end += PAGE;
                }
                // Out of memory to back it, the buffer is still made: the title cannot take the failure (it read
                // through the missing resource and stopped), and its pages are bound when memory is found for them
                // (`map_host` again on a later placement).
                if let Err(e) = self.space().map_host(at, end - at, SyncPolicy::Always) {
                    crate::com::note_once(format!(
                        "a placed buffer's pages could not be backed ({e}); it is made over unbound pages"
                    ));
                }
                at = end;
            }
            self.space().mark_hot(va, size);
            return Ok(self.insert(*desc, Origin::Placed, (va, va, size), None, false));
        }
        let shared = self.placed_image_of(va, desc);
        if shared.is_none() && desc.detiles_for_sampling() && images_deferred() {
            let (address, keyed) = if self.by_address.contains_key(&va) {
                (
                    self.keys
                        .alloc(size, PAGE)
                        .ok_or(ResourceError::OutOfAddresses(size))?,
                    true,
                )
            } else {
                (va, false)
            };
            let id = self.insert(*desc, Origin::Placed, (address, va, size), None, false);
            if let Some(r) = self.items.get_mut(&id) {
                r.keyed = keyed;
                r.deferred = true;
            }
            return Ok(id);
        }
        let image = match shared {
            Some(image) => image,
            None => {
                if let Some(other) = self
                    .items
                    .values()
                    .find(|r| r.origin == Origin::Placed && r.memory == va && r.image.is_some())
                {
                    note_separate_alias(va, &other.desc, desc);
                }
                let image = GpuImage::create_with(&self.handles(), desc, target_use(desc))?;
                self.images.note_made();
                image
            }
        };
        if !desc.detiles_for_sampling() {
            self.space().mark_hot(va, size);
        }
        let (address, keyed) = if self.by_address.contains_key(&va) {
            let Some(key) = self.keys.alloc(size, PAGE) else {
                if self.images.release(image.image) {
                    image.destroy(&self.handles());
                }
                return Err(ResourceError::OutOfAddresses(size));
            };
            (key, true)
        } else {
            (va, false)
        };
        let id = self.insert(
            *desc,
            Origin::Placed,
            (address, va, size),
            Some(image),
            false,
        );
        if let Some(r) = self.items.get_mut(&id) {
            r.keyed = keyed;
        }
        Ok(id)
    }

    /// A texture the title samples from memory inside a resource that is not one (a buffer it sub-allocates
    /// textures from): placed like `create_placed`, but found only by `view_for`, so the resource around it keeps
    /// answering `find` for every address it holds.
    pub fn create_inside(
        &mut self,
        va: u64,
        desc: &ResourceDesc,
    ) -> Result<ResourceId, ResourceError> {
        if desc.is_buffer() {
            return Err(ResourceError::NotATexture(0));
        }
        let AllocationInfo { size, .. } = desc.allocation_info()?;
        let image = GpuImage::create(&self.handles(), desc)?;
        self.images.note_made();
        let id = self.next;
        self.next += 1;
        self.index(id, va, va);
        self.items.insert(
            id,
            Resource {
                id,
                desc: *desc,
                origin: Origin::Placed,
                address: va,
                size,
                memory: va,
                image: Some(image),
                owns_host: false,
                keyed: false,
                deferred: false,
                last_used: 0,
                gpu_written: false,
            },
        );
        self.inside.insert(va, id);
        // In the index the refresh of written textures looks through: without it the loading screen's layers, made
        // before the title wrote their texels, were never read again and drew black.
        self.track_sampled(id);
        Ok(id)
    }

    /// The texture `create_inside` placed holding `address`.
    fn inside_at(&self, address: u64) -> Option<ResourceId> {
        let (&start, &id) = self.inside.range(..=address).next_back()?;
        let r = self.items.get(&id)?;
        (address < start + r.size).then_some(id)
    }

    /// The image of a live texture placed at `va` with this very description, shared with a resource made now: the
    /// title places its targets again over the same memory and the console keeps no new memory for it.
    fn index(&mut self, id: ResourceId, address: u64, memory: u64) {
        self.at_address.entry(address).or_default().push(id);
        self.at_memory.entry(memory).or_default().push(id);
    }

    fn unindex(&mut self, id: ResourceId, address: u64, memory: u64) {
        for (map, key) in [
            (&mut self.at_address, address),
            (&mut self.at_memory, memory),
        ] {
            if let Some(ids) = map.get_mut(&key) {
                ids.retain(|&i| i != id);
                if ids.is_empty() {
                    map.remove(&key);
                }
            }
        }
    }

    fn placed_image_of(&mut self, va: u64, desc: &ResourceDesc) -> Option<GpuImage> {
        let image = self
            .at_memory
            .get(&va)
            .into_iter()
            .flatten()
            .filter_map(|id| self.items.get(id))
            .filter(|r| r.origin == Origin::Placed && r.memory == va)
            .filter(|r| {
                r.desc == *desc || r.image.as_ref().is_some_and(|i| aliases(&r.desc, i, desc))
            })
            .filter_map(|r| r.image.as_ref())
            .min_by_key(|i| i.image.as_raw())?
            .alias();
        self.images.share(image.image);
        Some(image)
    }

    /// Placed textures only sampled: how many have an image, how many of those had their texels read, and the
    /// bytes of the images never read.
    pub fn sampled_image_use(&self) -> (usize, usize, u64) {
        let detiled = self.detiled.lock().unwrap_or_else(PoisonError::into_inner);
        let read: std::collections::HashSet<ResourceId> =
            detiled.iter().map(|&(_, id)| id).collect();
        drop(detiled);
        let (mut with, mut was_read, mut unread_bytes) = (0, 0, 0u64);
        for r in self.items.values() {
            if r.origin == Origin::Placed
                && r.desc.detiles_for_sampling()
                && let Some(image) = r.image.as_ref()
            {
                with += 1;
                if read.contains(&r.id) {
                    was_read += 1;
                } else {
                    unread_bytes += image.grant.size;
                }
            }
        }
        (with, was_read, unread_bytes)
    }

    /// How many images were made and how many resources took an existing one instead.
    pub fn image_counts(&self) -> (u64, u64) {
        (self.images.made, self.images.reused)
    }

    /// Notes that a program used the texture in submission `tick`.
    pub fn mark_gpu_written(&mut self, id: ResourceId) {
        if let Some(r) = self.items.get_mut(&id) {
            r.gpu_written = true;
        }
    }

    /// The submission count textures are stamped with as programs use them.
    pub fn set_tick(&self, tick: u64) {
        self.tick.store(tick, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn mark_used(&mut self, id: ResourceId, tick: u64) {
        if let Some(r) = self.items.get_mut(&id) {
            r.last_used = tick;
        }
    }

    /// Placed, sampled-only textures whose image has not been used since submission `before`: game memory holds
    /// their texels, as on the console, and the image is made again from it when a program uses them.
    pub fn idle_textures(&self, before: u64) -> Vec<ResourceId> {
        self.items
            .values()
            .filter(|r| Self::is_idle_candidate(r, before))
            .filter(|r| !self.image_is_shared(r.id))
            .map(|r| r.id)
            .collect()
    }

    /// Whether `id` would be one of `idle_textures(before)` now.
    pub fn is_idle_texture(&self, id: ResourceId, before: u64) -> bool {
        self.items
            .get(&id)
            .is_some_and(|r| Self::is_idle_candidate(r, before) && !self.image_is_shared(id))
    }

    fn is_idle_candidate(r: &Resource, before: u64) -> bool {
        r.origin == Origin::Placed
            && r.image.is_some()
            && r.last_used < before
            && !r.gpu_written
            && r.desc.detiles_for_sampling()
    }

    /// Lets the image of `id` go and makes it deferred again: the next use makes it from game memory. Returns the
    /// image, whose views the caller forgets, when there was one to let go.
    pub fn evict(&mut self, id: ResourceId) -> Option<ash::vk::Image> {
        if self.image_is_shared(id) {
            return None;
        }
        let handles = self.handles();
        let r = self.items.get_mut(&id)?;
        if r.origin != Origin::Placed || r.gpu_written || !r.desc.detiles_for_sampling() {
            return None;
        }
        let image = r.image.take()?;
        r.deferred = true;
        let (memory, handle, desc) = (r.memory, image.image, r.desc);
        self.untrack_sampled(memory, id);
        if self.images.release(handle) {
            self.parked_bytes += image.grant.size;
            self.parked.push_back((desc, image));
            while self.parked_bytes > parked_bytes_most()
                && let Some((_, old)) = self.parked.pop_front()
            {
                self.parked_bytes -= old.grant.size;
                old.destroy(&handles);
            }
        }
        self.detiled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(memory, id));
        Some(handle)
    }

    /// Whether other resources use the image of this one.
    pub fn image_is_shared(&self, id: ResourceId) -> bool {
        self.items
            .get(&id)
            .and_then(|r| r.image.as_ref())
            .is_some_and(|i| self.images.is_shared(i.image))
    }

    /// `CreateReservedResource`: a buffer is address space with nothing behind it until `map_tiles`; a texture is
    /// fully backed.
    pub fn create_reserved(&mut self, desc: &ResourceDesc) -> Result<ResourceId, ResourceError> {
        let AllocationInfo { size, .. } = desc.allocation_info()?;
        if desc.is_buffer() {
            let va = self
                .general
                .alloc(size, PAGE)
                .or_else(|| self.low.alloc(size, PAGE))
                .ok_or(ResourceError::OutOfAddresses(size))?;
            return Ok(self.insert(*desc, Origin::Reserved, (va, va, size), None, false));
        }
        let key = self
            .keys
            .alloc(size, PAGE)
            .ok_or(ResourceError::OutOfAddresses(size))?;
        match GpuImage::create(&self.handles(), desc) {
            Ok(image) => {
                self.images.note_made();
                Ok(self.insert(
                    *desc,
                    Origin::Reserved,
                    (key, key, size),
                    Some(image),
                    false,
                ))
            }
            Err(e) => {
                self.keys.free(key, size);
                Err(e.into())
            }
        }
    }

    /// `UpdateTileMappings` for a reserved buffer: `len` bytes at `offset` now show the host memory at `host`.
    pub fn map_tiles(
        &mut self,
        id: ResourceId,
        offset: u64,
        host: u64,
        len: u64,
    ) -> Result<(), ResourceError> {
        let r = self.items.get(&id).ok_or(ResourceError::Unknown(id))?;
        let va = r.address + offset;
        let mut space = self.space();
        space.map_host_at(va, host, len, SyncPolicy::Always)?;
        space.mark_hot(va, len);
        Ok(())
    }

    /// A tile range back to nothing.
    pub fn unmap_tiles(
        &mut self,
        id: ResourceId,
        offset: u64,
        len: u64,
    ) -> Result<(), ResourceError> {
        let r = self.items.get(&id).ok_or(ResourceError::Unknown(id))?;
        Ok(self.space().unmap(r.address + offset, len)?)
    }

    pub fn destroy(&mut self, id: ResourceId) -> Result<(), ResourceError> {
        let r = self.items.remove(&id).ok_or(ResourceError::Unknown(id))?;
        self.untrack_sampled(r.memory, id);
        self.unindex(id, r.address, r.memory);
        super::stale::forget(id);
        if self.inside.get(&r.address) == Some(&id) {
            self.inside.remove(&r.address);
        }
        if self.by_address.get(&r.address) == Some(&id) {
            self.by_address.remove(&r.address);
            if let Some(alias) = self
                .at_address
                .get(&r.address)
                .into_iter()
                .flatten()
                .filter_map(|other| self.items.get(other))
                .find(|other| {
                    other.address == r.address && self.inside.get(&other.address) != Some(&other.id)
                })
                .map(|other| other.id)
            {
                self.by_address.insert(r.address, alias);
            }
        }
        self.detiled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(r.memory, id));
        let key = (r.image.is_some() || r.deferred) && (r.origin != Origin::Placed || r.keyed);
        if let Some(image) = r.image {
            if self.images.release(image.image) {
                image.destroy(&self.handles());
            }
        } else if r.desc.is_buffer() {
            match r.origin {
                Origin::Committed(_) => {
                    let _ = self.space().unmap(r.address, r.size);
                    if r.owns_host {
                        release_host(r.address);
                    }
                    self.free_va(r.address, r.size);
                }
                Origin::Reserved => {
                    let _ = self.space().unmap(r.address, r.size);
                    self.free_va(r.address, r.size);
                }
                Origin::Placed => {}
            }
        }
        if key {
            self.keys.free(r.address, r.size);
        }
        Ok(())
    }

    pub fn get(&self, id: ResourceId) -> Option<&Resource> {
        self.items.get(&id)
    }

    /// The resource holding a GPU address, and the offset of the address in it.
    pub fn find(&self, address: u64) -> Option<(ResourceId, u64)> {
        let (&start, &id) = self.by_address.range(..=address).next_back()?;
        let r = &self.items[&id];
        (address < start + r.size).then_some((id, address - start))
    }

    /// The texture a registered image descriptor names, and the Vulkan view to make of it.
    pub fn view_for(&self, image: &gfx10::Image) -> Option<(&Resource, ViewInfo)> {
        let found = self.find(image.address).map(|(id, _)| id);
        let id = match found.and_then(|id| self.items.get(&id)) {
            Some(r) if r.image.is_some() => r.id,
            _ => self.inside_at(image.address).or(found)?,
        };
        let r = self.items.get(&id)?;
        Self::view_of(r, image)
    }

    /// The target a render target or depth view names. Placed targets alias: the title places a depth buffer, a
    /// colour target and textures over the same memory, and the resource the address finds first may be another
    /// kind than the view, which bound a colour image as a depth attachment and the GPU faulted writing it. Then
    /// the live resource of the view's kind and size placed over that memory is taken; `None` when there is none.
    pub fn target_for(&self, image: &gfx10::Image, depth: bool) -> Option<(&Resource, ViewInfo)> {
        let fits = |r: &Resource| {
            r.image
                .as_ref()
                .is_some_and(|i| i.aspect.contains(ash::vk::ImageAspectFlags::DEPTH) == depth)
                && r.desc.width >= u64::from(image.width)
                && r.desc.height >= image.height
        };
        if let Some(found) = self.view_for(image)
            && fits(found.0)
        {
            return Some(found);
        }
        let r = self
            .items
            .values()
            .filter(|r| r.memory == image.address && fits(r))
            .max_by_key(|r| {
                (
                    r.desc.width == u64::from(image.width) && r.desc.height == image.height,
                    r.id,
                )
            })?;
        Self::view_of(r, image)
    }

    fn view_of<'a>(r: &'a Resource, image: &gfx10::Image) -> Option<(&'a Resource, ViewInfo)> {
        let gpu = r.image.as_ref()?;
        let format = r.desc.format_info().ok()?;
        let mut info = view_info(image, format)?;
        if format.kind != Kind::Color {
            info.format = gpu.format;
        }
        fit_view(
            &mut info,
            gpu.format,
            gpu.mutable_format,
            gpu.mips,
            gpu.layers,
        );
        Some((r, info))
    }

    fn texture(&self, id: ResourceId) -> Result<&Resource, ResourceError> {
        let r = self.items.get(&id).ok_or(ResourceError::Unknown(id))?;
        if r.image.is_none() {
            return Err(ResourceError::NotATexture(id));
        }
        Ok(r)
    }

    /// Reads a placed texture's texels out of the game memory it sits in (console tiled, or row-major with the
    /// `GetCopyableFootprints` pitches) and writes them to the image. Block-compressed and uncompressed colour
    /// formats only.
    pub fn upload_texture(&self, id: ResourceId) -> Result<(), ResourceError> {
        TEXTURE_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let started = std::time::Instant::now();
        let result = self.upload_texture_now(id);
        READ_NANOS.fetch_add(
            started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        result
    }

    fn upload_texture_now(&self, id: ResourceId) -> Result<(), ResourceError> {
        let r = self.texture(id)?;
        let (desc, image) = (&r.desc, r.image.as_ref().expect("checked"));
        if r.origin != Origin::Placed {
            return Err(ResourceError::NoGuestMemory(id));
        }
        let info = desc.format_info()?;
        if info.kind != Kind::Color {
            return Err(ResourceError::Format(info.kind));
        }
        if let Storage::Unsupported(mode) = desc.storage() {
            return Err(ResourceError::Swizzle(mode));
        }
        let gathered;
        let memory: &[u8] = if super::host::backed(r.memory, r.size, false) {
            // SAFETY: checked to be committed, readable host memory, `size` bytes long.
            unsafe { std::slice::from_raw_parts(r.memory as *const u8, r.size as usize) }
        } else {
            let (bytes, mapped) = self.gather_partial(r.memory, r.size);
            if mapped == 0 {
                return Err(ResourceError::Unmapped(id));
            }
            {
                let mut partial = self.partial.lock().unwrap_or_else(PoisonError::into_inner);
                if mapped < r.size {
                    partial.0.insert(id, mapped);
                } else {
                    partial.0.remove(&id);
                }
            }
            // Nothing is read until all of it is mapped: the image may hold the texels of a texture placed there
            // before (`placed_image_of`), and zeros for the missing part wrote over the loading screen's layers.
            if mapped < r.size {
                return Err(ResourceError::Unmapped(id));
            }
            static PARTIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if mapped < r.size && PARTIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                crate::com::note(format!(
                    "a texture is not read yet: only {mapped} of {} bytes of {:?} ({}x{} format {}) are mapped; it is read once all are",
                    r.size, id, desc.width, desc.height, desc.format
                ));
            }
            gathered = bytes;
            &gathered
        };
        let sampled = desc.detiles_for_sampling();
        if sampled {
            self.space().rebase_writes(r.memory, r.size);
        }
        let handles = self.handles();
        let mut parts = Batch::default();
        if r.size >= BIG_UPLOAD {
            crate::com::note_once(format!(
                "a texture of {} MiB is read from memory ({}x{}x{}, {} mips): uploaded in batches of {} MiB",
                r.size >> 20,
                desc.width,
                desc.height,
                desc.depth_or_array_size,
                desc.mips(),
                BIG_UPLOAD >> 20
            ));
        }
        if desc.is_tiled() {
            let array = desc.array_layout()?;
            for slice in 0..desc.array_size() {
                for mip in 0..desc.mips() {
                    let rows = array
                        .detile(slice, mip, memory)
                        .ok_or(ResourceError::NoGuestMemory(id))?;
                    parts.push(image, &handles, (mip, slice, rows))?;
                }
            }
        } else {
            let (footprints, _) = layout::row_major_footprints(
                desc.width as u32,
                desc.height,
                desc.depth(),
                desc.mips(),
                desc.array_size(),
                info.block,
                info.bytes,
            );
            for (index, f) in footprints.iter().enumerate() {
                let (slice, mip) = (index as u32 / desc.mips(), index as u32 % desc.mips());
                let mut rows =
                    Vec::with_capacity((f.row_bytes * u64::from(f.rows * f.depth)) as usize);
                for row in 0..u64::from(f.rows * f.depth) {
                    let at = (f.offset + row * f.row_pitch) as usize;
                    let row = memory
                        .get(at..at + f.row_bytes as usize)
                        .ok_or(ResourceError::NoGuestMemory(id))?;
                    rows.extend_from_slice(row);
                }
                parts.push(image, &handles, (mip, slice, rows))?;
            }
        }
        parts.flush(image, &handles)?;
        if crate::assembly::big_texture_pixels()
            .is_some_and(|least| desc.width * u64::from(desc.height) >= least)
        {
            let sum = memory.iter().step_by(4099).fold(0u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
            crate::com::note(format!(
                "LEONIDA_NOTE_BIG: {id} {}x{} read from {:#x}+{:#x}, sample hash {sum:016x}",
                desc.width, desc.height, r.memory, r.size
            ));
        }
        super::stale::read(id, memory);
        if let Some(len) = small_texels(desc, r.size)
            && !self.space().tracks_writes(r.memory, len as u64)
        {
            super::stale::read_small(id, &memory[..len]);
        }
        if sampled {
            let mut space = self.space();
            space.watch_writes(r.memory, r.size);
            space.mark_cold(r.memory, r.size);
            drop(space);
            self.note_detiled(r.memory, id);
        }
        Ok(())
    }

    /// Makes the image of every small texture again whose memory changed since it was read (`stale::SMALL`).
    /// Call it before a submission is recorded, with the address space unlocked.
    pub fn refresh_small(&self) -> usize {
        let mut made = 0;
        for (id, then) in super::stale::small() {
            let Some(r) = self.items.get(&id) else {
                super::stale::forget(id);
                continue;
            };
            let Some(len) = small_texels(&r.desc, r.size) else {
                continue;
            };
            let now = if super::host::backed(r.memory, len as u64, false) {
                // SAFETY: checked to be committed, readable host memory, `len` bytes long.
                super::stale::hash(unsafe {
                    std::slice::from_raw_parts(r.memory as *const u8, len)
                })
            } else {
                match self.gather(r.memory, r.size) {
                    Some(bytes) => super::stale::hash(&bytes[..len]),
                    None => continue,
                }
            };
            super::stale::checked_small(id, now != then);
            if now != then && self.upload_texture(id).is_ok() {
                made += 1;
                if made >= SMALL_PER_SUBMISSION {
                    break;
                }
            }
        }
        made
    }

    /// `LEONIDA_STALE_CHECK`: reads the memory of the textures due again and makes the image of each whose memory
    /// changed since it was read. Call it with the address space unlocked.
    pub fn check_stale(&self) {
        let due = super::stale::due();
        if due.is_empty() {
            return;
        }
        let mut changed = Vec::new();
        for (id, then) in &due {
            let Some(r) = self.items.get(id) else {
                super::stale::forget(*id);
                continue;
            };
            let now = if super::host::backed(r.memory, r.size, false) {
                // SAFETY: checked to be committed, readable host memory, `size` bytes long.
                super::stale::hash(unsafe {
                    std::slice::from_raw_parts(r.memory as *const u8, r.size as usize)
                })
            } else {
                match self.gather(r.memory, r.size) {
                    Some(bytes) => super::stale::hash(&bytes),
                    None => continue,
                }
            };
            if now != *then && self.upload_texture(*id).is_ok() {
                changed.push(format!(
                    "{:?} {}x{} format {} layout {:?} memory {:#x}+{:#x}",
                    id, r.desc.width, r.desc.height, r.desc.format, r.desc.layout, r.memory, r.size
                ));
            }
        }
        super::stale::report(due.len(), &changed);
    }

    /// The bytes the GPU sees at `va..va + len` when the host has none at that address: memory the title's page
    /// pool shows there through tile mappings (`MapTilesX`), read piece by piece. `None` unless every byte is
    /// bound to committed host memory.
    fn gather(&self, va: u64, len: u64) -> Option<Vec<u8>> {
        let pieces = self.space().host_pieces(va, len);
        if pieces.iter().map(|p| p.2).sum::<u64>() != len {
            return None;
        }
        let (bytes, mapped) = stitch(va, len, &pieces);
        (mapped == len).then_some(bytes)
    }

    /// `gather`, but a range only partly bound still gives the bound parts: the bytes (zero where nothing is bound)
    /// and how many of them came from memory.
    /// Reads again every texture read with part of its memory missing once more of it is mapped. Returns how many.
    pub fn refresh_partial(&self) -> usize {
        // A round of at most this many a submission, from where the last one stopped.
        const ROUND: usize = 128;
        let waiting: Vec<(ResourceId, u64)> = {
            let mut partial = self.partial.lock().unwrap_or_else(PoisonError::into_inner);
            let (map, cursor) = &mut *partial;
            let round: Vec<(ResourceId, u64)> = map
                .range(*cursor..)
                .chain(map.range(..*cursor))
                .take(ROUND)
                .map(|(&id, &mapped)| (id, mapped))
                .collect();
            *cursor = round.last().map_or(0, |(id, _)| id + 1);
            round
        };
        let mut made = 0;
        for (id, before) in waiting {
            let Some(r) = self.items.get(&id).filter(|r| r.image.is_some()) else {
                self.partial
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
                    .remove(&id);
                continue;
            };
            let now = self.mapped_bytes(r.memory, r.size);
            if now > before && self.upload_texture(id).is_ok() {
                made += 1;
            }
        }
        made
    }

    /// The bytes of `va..va + len` bound to committed host memory.
    fn mapped_bytes(&self, va: u64, len: u64) -> u64 {
        if super::host::backed(va, len, false) {
            return len;
        }
        self.space()
            .host_pieces(va, len)
            .into_iter()
            .filter(|&(from, host, part)| {
                from >= va && from - va + part <= len && super::host::backed(host, part, false)
            })
            .map(|(_, _, part)| part)
            .sum()
    }

    fn gather_partial(&self, va: u64, len: u64) -> (Vec<u8>, u64) {
        let pieces = self.space().host_pieces(va, len);
        if pieces.is_empty() {
            return (Vec::new(), 0);
        }
        stitch(va, len, &pieces)
    }

    /// Makes the image of every detiled texture again whose memory the title wrote since it was made (the host's
    /// own writes reported to the address space, and the write watch). Returns how many it made.
    pub fn refresh_written(&self) -> usize {
        self.refresh_written_in(&[])
    }

    /// `refresh_written`, and also every placed texture only sampled that `host_written` (memory Leonida's own
    /// code wrote for the title) overlaps, at its address or through the tiles mapped there, whether or not its memory is tracked as cold and whether or not an
    /// earlier read of it succeeded: a movie's frame texture whose first read came before the title mapped its
    /// memory, or whose range the address space counts as hot, still shows the frames written into it.
    pub fn refresh_written_in(&self, host_written: &[(u64, u64)]) -> usize {
        let written = merged_ranges(self.space().take_cold_writes());
        let mut hit = BTreeSet::new();
        if !written.is_empty() {
            // Every texture read from memory, as before the sampled index: one only in the index when it detiles
            // for sampling, and the loading screen's layers were read from memory without being in it.
            let detiled = self.detiled.lock().unwrap_or_else(PoisonError::into_inner);
            hit.extend(
                detiled
                    .iter()
                    .filter(|(memory, id)| {
                        let size = self.items.get(id).map_or(0, |r| r.size);
                        overlaps(&written, *memory, memory + size)
                    })
                    .map(|&(_, id)| id),
            );
        }
        GPU_HITS.fetch_add(hit.len() as u64, std::sync::atomic::Ordering::Relaxed);
        if !host_written.is_empty() {
            let host_written = merged_ranges(host_written.to_vec());
            let mut from_host: BTreeSet<ResourceId> = self
                .sampled
                .overlapping(&host_written)
                .map(|(_, id)| id)
                .collect();
            let space = self.space();
            let changes = space.binding_changes();
            let mut behind = self
                .host_behind
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let pieces = |r: &Resource| -> Vec<(u64, u64)> {
                space
                    .host_pieces(r.memory, r.size)
                    .into_iter()
                    .map(|(_, host, len)| (host, len))
                    .collect()
            };
            if behind.changes != changes {
                behind.changes = changes;
                behind.spans.clear();
                behind.fresh.clear();
                for (memory, id) in self.sampled.keys() {
                    if let Some(r) = self.items.get(&id).filter(|r| r.memory == memory) {
                        for (host, len) in pieces(r) {
                            behind.spans.insert(host, id, len);
                        }
                    }
                }
            } else {
                for id in std::mem::take(&mut behind.fresh) {
                    if let Some(r) = self.items.get(&id) {
                        for (host, len) in pieces(r) {
                            behind.spans.insert(host, id, len);
                        }
                    }
                }
            }
            from_host.extend(
                behind
                    .spans
                    .overlapping(&host_written)
                    .filter_map(|(_, id)| {
                        let r = self.items.get(&id)?;
                        self.sampled.contains(r.memory, id).then_some(id)
                    }),
            );
            drop(behind);
            drop(space);
            let host_written = &host_written[..];
            self.note_host_refresh(host_written, &from_host);
            HOST_HITS.fetch_add(
                from_host.iter().filter(|id| !hit.contains(id)).count() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            hit.extend(from_host);
        }
        let ready = self.split_stale(hit);
        ready
            .into_iter()
            .filter(|&id| match self.refresh_texture(id) {
                Ok(made) => {
                    if made {
                        self.count_remade(id);
                    }
                    made
                }
                Err(e) => {
                    crate::com::note_once(format!(
                        "a texture whose memory was written could not be made again: {e}"
                    ));
                    false
                }
            })
            .count()
    }

    /// Of the textures whose memory was written, those to read now: every one a program used in the last few
    /// submissions or that no feedback covers, and those left stale earlier that a program used since. The others
    /// wait in `stale`.
    fn split_stale(&self, written: BTreeSet<ResourceId>) -> Vec<ResourceId> {
        const RECENT: u64 = 2;
        /// Submissions between two reads of one texture while its memory keeps being written.
        const SETTLE: u64 = 8;
        let now = self.tick.load(std::sync::atomic::Ordering::Relaxed);
        let mut last_read = self.last_read.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = |r: &Resource, last_read: &HashMap<ResourceId, u64>| {
            (r.last_used != 0 && now.saturating_sub(r.last_used) > RECENT)
                || last_read
                    .get(&r.id)
                    .is_some_and(|&at| now.saturating_sub(at) < SETTLE)
        };
        let mut stale = self.stale.lock().unwrap_or_else(PoisonError::into_inner);
        let mut ready = Vec::with_capacity(written.len());
        for id in written {
            match self.items.get(&id) {
                Some(r) if idle(r, &last_read) => {
                    stale.insert(id);
                }
                _ => {
                    stale.remove(&id);
                    ready.push(id);
                }
            }
        }
        stale.retain(|id| match self.items.get(id) {
            Some(r) if idle(r, &last_read) => true,
            Some(_) => {
                ready.push(*id);
                false
            }
            None => false,
        });
        STALE_LEFT.store(stale.len() as u64, std::sync::atomic::Ordering::Relaxed);
        for &id in &ready {
            last_read.insert(id, now);
        }
        if last_read.len() > 1 << 16 {
            last_read.retain(|_, at| now.saturating_sub(*at) < SETTLE);
        }
        ready
    }

    fn count_remade(&self, id: ResourceId) {
        let Some(r) = self.items.get(&id) else {
            return;
        };
        let key = format!(
            "{}x{}x{} format {} flags {:#x}, {} KiB",
            r.desc.width,
            r.desc.height,
            r.desc.depth_or_array_size,
            r.desc.format,
            r.desc.flags,
            r.size >> 10
        );
        *REMADE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_insert(0) += 1;
    }

    /// Records that the image of `id` was made from the texels at `memory`.
    fn note_detiled(&self, memory: u64, id: ResourceId) {
        self.detiled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((memory, id));
        self.content
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    /// A hash of the bytes of a sampled texture's memory, `None` when they cannot be read whole.
    fn memory_hash(&self, r: &Resource) -> Option<u64> {
        if super::host::backed(r.memory, r.size, false) {
            // SAFETY: checked to be committed, readable host memory, `size` bytes long.
            Some(content_hash(unsafe {
                std::slice::from_raw_parts(r.memory as *const u8, r.size as usize)
            }))
        } else {
            self.gather(r.memory, r.size)
                .map(|bytes| content_hash(&bytes))
        }
    }

    /// Makes the image of `id` again from its memory, unless the image was made from the very bytes that are there
    /// now: a rewrite of the same texels, or a write over memory beside the texture in the same page, costs a hash
    /// and not a detile and an upload. True when it was made again.
    fn refresh_texture(&self, id: ResourceId) -> Result<bool, ResourceError> {
        let Some(r) = self.items.get(&id) else {
            return self.upload_texture(id).map(|()| true);
        };
        if r.origin != Origin::Placed
            || r.image.is_none()
            || r.gpu_written
            || !r.desc.detiles_for_sampling()
        {
            return self.upload_texture(id).map(|()| true);
        }
        // Writes after this point are news at the next refresh, as they are after a read for an upload.
        self.space().rebase_writes(r.memory, r.size);
        let Some(hash) = self.memory_hash(r) else {
            return self.upload_texture(id).map(|()| true);
        };
        let same = self
            .content
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            == Some(&hash);
        if same {
            let mut space = self.space();
            space.watch_writes(r.memory, r.size);
            space.mark_cold(r.memory, r.size);
            return Ok(false);
        }
        self.upload_texture(id)?;
        // The memory is only taken as what the image holds if it did not change while the image was made.
        let after = self
            .items
            .get(&id)
            .filter(|r| r.image.is_some())
            .and_then(|r| self.memory_hash(r));
        let mut content = self.content.lock().unwrap_or_else(PoisonError::into_inner);
        if after == Some(hash) {
            content.insert(id, hash);
        } else {
            content.remove(&id);
        }
        Ok(true)
    }

    /// The first few times host writes arrive, notes every texture over them and whether it is made again, so a
    /// movie that stays black shows which frame textures its draw samples were missed.
    fn note_host_refresh(&self, host_written: &[(u64, u64)], remade: &BTreeSet<ResourceId>) {
        static NOTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if NOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 3 {
            return;
        }
        let over: Vec<String> = self
            .items
            .values()
            .filter(|r| {
                remade.contains(&r.id)
                    || host_written
                        .iter()
                        .any(|&(lo, hi)| r.memory < hi && lo < r.memory + r.size)
            })
            .map(|r| {
                format!(
                    "{:?} {:?} {}x{} format {} memory {:#x}+{:#x} image {} flags {:#x}{}",
                    r.id,
                    r.origin,
                    r.desc.width,
                    r.desc.height,
                    r.desc.format,
                    r.memory,
                    r.size,
                    r.image.is_some(),
                    r.desc.flags,
                    if remade.contains(&r.id) {
                        " (made again)"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        let starts: Vec<String> = host_written.iter().map(|r| format!("{:#x}", r.0)).collect();
        crate::com::note(format!(
            "host writes over {} range(s) at {}: {} texture(s) there: {}",
            host_written.len(),
            starts.join(" "),
            over.len(),
            over.join("; ")
        ));
    }

    /// Gives the device-local copy of detiled textures' memory back (`AddressSpace::release_cold`), and moves the
    /// game's memory out of device-local memory while the mirror is past a budget that shrank
    /// (`AddressSpace::fit_budget`). Call it between submissions, with the GPU idle.
    pub fn release_detiled(&self) -> u64 {
        let mut space = self.space();
        let cold = space.release_cold().unwrap_or(0);
        cold + space.fit_budget().unwrap_or(0)
    }

    /// Says the GPU reads or writes `address..address + len` through the window: a view named it, a submission
    /// writes it. Not texture memory then.
    pub fn mark_hot(&self, address: u64, len: u64) {
        self.space().mark_hot(address, len);
    }

    /// The reverse: the image's texels written back into the game memory of a placed texture.
    pub fn download_texture(&self, id: ResourceId) -> Result<(), ResourceError> {
        let r = self.texture(id)?;
        let (desc, image) = (&r.desc, r.image.as_ref().expect("checked"));
        if r.origin != Origin::Placed {
            return Err(ResourceError::NoGuestMemory(id));
        }
        let info = desc.format_info()?;
        if info.kind != Kind::Color {
            return Err(ResourceError::Format(info.kind));
        }
        if let Storage::Unsupported(mode) = desc.storage() {
            return Err(ResourceError::Swizzle(mode));
        }
        if !super::host::backed(r.memory, r.size, true) {
            return Err(ResourceError::Unmapped(id));
        }
        // SAFETY: checked above to be committed, writable host memory; the game does not write the texture while
        // it is being read back.
        let memory =
            unsafe { std::slice::from_raw_parts_mut(r.memory as *mut u8, r.size as usize) };
        let handles = self.handles();
        if desc.is_tiled() {
            let array = desc.array_layout()?;
            for slice in 0..desc.array_size() {
                for mip in 0..desc.mips() {
                    let m = &array.slice.mips[mip as usize];
                    let bytes = (m.blocks_w * m.blocks_h * info.bytes) as usize;
                    let rows = image.download(&handles, mip, slice, bytes)?;
                    array
                        .tile(slice, mip, &rows, memory)
                        .ok_or(ResourceError::NoGuestMemory(id))?;
                }
            }
        } else {
            let (footprints, _) = layout::row_major_footprints(
                desc.width as u32,
                desc.height,
                desc.depth(),
                desc.mips(),
                desc.array_size(),
                info.block,
                info.bytes,
            );
            for (index, f) in footprints.iter().enumerate() {
                let (slice, mip) = (index as u32 / desc.mips(), index as u32 % desc.mips());
                let total = (f.row_bytes * u64::from(f.rows * f.depth)) as usize;
                let rows = image.download(&handles, mip, slice, total)?;
                for row in 0..u64::from(f.rows * f.depth) {
                    let at = (f.offset + row * f.row_pitch) as usize;
                    let from = (row * f.row_bytes) as usize;
                    memory
                        .get_mut(at..at + f.row_bytes as usize)
                        .ok_or(ResourceError::NoGuestMemory(id))?
                        .copy_from_slice(&rows[from..from + f.row_bytes as usize]);
                }
            }
        }
        Ok(())
    }
}

/// Most small textures made again in one submission (`Resources::refresh_small`): each is a GPU round trip.
const SMALL_PER_SUBMISSION: usize = 6;

/// The bytes of a small row-major texture's texels, from its start, for one only sampled: what
/// `Resources::refresh_small` hashes at every submission. Small textures share their 4 KiB of memory with whatever
/// the title keeps after them, so only the texels themselves are compared.
fn small_texels(desc: &ResourceDesc, size: u64) -> Option<usize> {
    if !desc.detiles_for_sampling() || desc.storage() != Storage::RowMajor {
        return None;
    }
    let info = desc.format_info().ok()?;
    let (_, total) = layout::row_major_footprints(
        desc.width as u32,
        desc.height,
        desc.depth(),
        desc.mips(),
        desc.array_size(),
        info.block,
        info.bytes,
    );
    (total <= super::stale::SMALL && total <= size).then_some(total as usize)
}

/// A placed colour texture takes render target use when its format allows it, so a render target the title
/// places later over the same memory with another format of the class can share its image (`aliases`): the title
/// renders a movie into a UNORM target and samples the same memory as an sRGB texture placed first.
fn target_use(desc: &ResourceDesc) -> ash::vk::ImageUsageFlags {
    if desc
        .format_info()
        .is_ok_and(|f| f.kind == Kind::Color && !f.compressed())
    {
        ash::vk::ImageUsageFlags::COLOR_ATTACHMENT
    } else {
        ash::vk::ImageUsageFlags::empty()
    }
}

/// Whether a texture described by `new` can be the image `image` of a texture described by `old` placed at the
/// same memory: the same texels in the same layout, read through another format of the same size, and the
/// image made with the uses `new` needs.
fn aliases(old: &ResourceDesc, image: &GpuImage, new: &ResourceDesc) -> bool {
    let (Ok(a), Ok(b)) = (old.format_info(), new.format_info()) else {
        return false;
    };
    let needs = |flag: u32, usage: ash::vk::ImageUsageFlags| {
        !new.has_flag(flag) || image.usage.contains(usage)
    };
    old.dimension == new.dimension
        && old.width == new.width
        && old.height == new.height
        && old.depth_or_array_size == new.depth_or_array_size
        && old.mip_levels == new.mip_levels
        && old.sample_count == new.sample_count
        && old.storage() == new.storage()
        && a.kind == Kind::Color
        && b.kind == Kind::Color
        && (a.block, a.bytes) == (b.block, b.bytes)
        && (a.vulkan == b.vulkan || image.mutable_format)
        && needs(
            super::desc::ALLOW_RENDER_TARGET,
            ash::vk::ImageUsageFlags::COLOR_ATTACHMENT,
        )
        && needs(
            super::desc::ALLOW_UNORDERED_ACCESS,
            ash::vk::ImageUsageFlags::STORAGE,
        )
}

/// Notes (a few times) a texture placed over memory another texture is placed at whose image it cannot share:
/// what one renders, the other does not show.
fn note_separate_alias(va: u64, old: &ResourceDesc, new: &ResourceDesc) {
    static NOTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if NOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
        crate::com::note(format!(
            "a texture placed at {va:#x} ({}x{} format {} flags {:#x} layout {:?}) gets its own image beside the one placed there before ({}x{} format {} flags {:#x} layout {:?})",
            new.width,
            new.height,
            new.format,
            new.flags,
            new.layout,
            old.width,
            old.height,
            old.format,
            old.flags,
            old.layout
        ));
    }
}

/// `pieces` (`(va, host, len)` as `AddressSpace::host_pieces` gives them) laid over `va..va + len`: the bytes, zero
/// where no piece lies or its host memory is not committed, and how many came from memory.
fn stitch(va: u64, len: u64, pieces: &[(u64, u64, u64)]) -> (Vec<u8>, u64) {
    let mut bytes = vec![0u8; len as usize];
    let mut mapped = 0;
    for &(from, host, part) in pieces {
        if from < va || from - va + part > len || !super::host::backed(host, part, false) {
            continue;
        }
        let at = (from - va) as usize;
        // SAFETY: checked to be committed, readable host memory, `part` bytes long.
        bytes[at..at + part as usize].copy_from_slice(unsafe {
            std::slice::from_raw_parts(host as *const u8, part as usize)
        });
        mapped += part;
    }
    (bytes, mapped)
}

/// How many bytes of detiled texels one upload holds at most before they are sent: a whole mip chain of a large
/// array or volume, held with its staging copy, took gigabytes at once.
const BIG_UPLOAD: u64 = 256 << 20;

/// Subresources waiting to go up in one submission.
#[derive(Default)]
struct Batch {
    parts: Vec<(u32, u32, Vec<u8>)>,
    bytes: u64,
}

impl Batch {
    fn push(
        &mut self,
        image: &GpuImage,
        handles: &crate::memory::Handles,
        part: (u32, u32, Vec<u8>),
    ) -> Result<(), ResourceError> {
        self.bytes += part.2.len() as u64;
        self.parts.push(part);
        if self.bytes >= BIG_UPLOAD {
            self.flush(image, handles)?;
        }
        Ok(())
    }

    fn flush(
        &mut self,
        image: &GpuImage,
        handles: &crate::memory::Handles,
    ) -> Result<(), ResourceError> {
        image.upload_all(handles, &self.parts)?;
        self.parts.clear();
        self.bytes = 0;
        Ok(())
    }
}

static TEXTURE_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Textures read again for written memory since the last `take_remade`, by description.
static REMADE: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// The descriptions of the textures read again most since the last call, with how many times.
pub fn take_remade() -> String {
    let mut all: Vec<(String, u64)> = std::mem::take(&mut *REMADE.lock().unwrap_or_else(PoisonError::into_inner))
        .into_iter()
        .collect();
    all.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    all.iter()
        .take(8)
        .map(|(key, n)| format!("{n} x {key}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Textures left stale after the last refresh, waiting for a program to use them.
static STALE_LEFT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many textures wait stale for a program to use them.
pub fn stale_left() -> u64 {
    STALE_LEFT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Textures made again for memory the GPU wrote, and for memory the host wrote.
static GPU_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOST_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Textures made again over GPU-written and host-written memory since the last call.
pub fn take_written_hits() -> (u64, u64) {
    (
        GPU_HITS.swap(0, std::sync::atomic::Ordering::Relaxed),
        HOST_HITS.swap(0, std::sync::atomic::Ordering::Relaxed),
    )
}
static IMAGE_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static READ_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Time spent making images of deferred textures and reading textures from memory since the last call.
pub fn take_texture_times() -> (std::time::Duration, std::time::Duration) {
    let take = |a: &std::sync::atomic::AtomicU64| {
        std::time::Duration::from_nanos(a.swap(0, std::sync::atomic::Ordering::Relaxed))
    };
    (take(&IMAGE_NANOS), take(&READ_NANOS))
}

/// Textures read from game memory into their images since the last call, for the submission timings.
pub fn take_texture_reads() -> u64 {
    TEXTURE_READS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Whether placed textures only sampled get their image when first used (`Resources::materialize`) rather than
/// when placed: on unless `LEONIDA_EAGER_IMAGES=1`.
fn images_deferred() -> bool {
    static DEFERRED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEFERRED.get_or_init(|| std::env::var("LEONIDA_EAGER_IMAGES").map_or(true, |v| v != "1"))
}

/// `ranges` sorted with overlapping and touching ones joined.
fn merged_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    ranges.dedup_by(|next, kept| {
        let joins = next.0 <= kept.1;
        if joins {
            kept.1 = kept.1.max(next.1);
        }
        joins
    });
    ranges
}

/// Whether `lo..hi` overlaps any of `sorted` (from `merged_ranges`).
fn overlaps(sorted: &[(u64, u64)], lo: u64, hi: u64) -> bool {
    let at = sorted.partition_point(|&(_, end)| end <= lo);
    sorted.get(at).is_some_and(|&(start, _)| start < hi)
}

/// `LEONIDA_UPLOAD_WHOLE=1`: upload-heap buffers are copied to the GPU whole before every submission instead of
/// by the pages write watch finds written, for telling a missed write from other faults.
fn upload_copied_whole() -> bool {
    static WHOLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WHOLE.get_or_init(|| std::env::var("LEONIDA_UPLOAD_WHOLE").is_ok_and(|v| v == "1"))
}

#[cfg(test)]
mod overlap_tests {
    use super::{merged_ranges, overlaps};

    #[test]
    fn a_range_overlaps_the_merged_ranges_it_touches_and_no_others() {
        let ranges = merged_ranges(vec![(0x8000, 0x9000), (0x1000, 0x2000), (0x1800, 0x3000)]);
        assert_eq!(ranges, [(0x1000, 0x3000), (0x8000, 0x9000)]);
        assert!(overlaps(&ranges, 0x2fff, 0x3001));
        assert!(!overlaps(&ranges, 0x3000, 0x8000));
        assert!(overlaps(&ranges, 0x0, 0x1001));
        assert!(!overlaps(&ranges, 0x9000, 0xa000));
        assert!(!overlaps(&[], 0, 1));
    }
}

#[cfg(test)]
mod stitch_tests {
    use super::stitch;

    #[test]
    fn bound_parts_land_where_they_lie_and_the_rest_reads_as_zero() {
        let (a, b) = (vec![1u8; 16], vec![2u8; 8]);
        let pieces = [
            (0x1000, a.as_ptr() as u64, 16),
            (0x1020, b.as_ptr() as u64, 8),
        ];
        let (bytes, mapped) = stitch(0x1000, 0x30, &pieces);
        assert_eq!(mapped, 24);
        assert_eq!(bytes.len(), 0x30);
        assert!(bytes[..16].iter().all(|&x| x == 1));
        assert!(bytes[16..0x20].iter().all(|&x| x == 0));
        assert!(bytes[0x20..0x28].iter().all(|&x| x == 2));
        assert!(bytes[0x28..].iter().all(|&x| x == 0));
    }

    #[test]
    fn a_piece_outside_the_range_or_over_unbacked_memory_is_skipped() {
        let a = [7u8; 16];
        let pieces = [
            (0x0ff8, a.as_ptr() as u64, 16),
            (0x1010, 0, 16),
            (0x1000, a.as_ptr() as u64, 4),
        ];
        let (bytes, mapped) = stitch(0x1000, 0x20, &pieces);
        assert_eq!(mapped, 4);
        assert_eq!(&bytes[..5], [7, 7, 7, 7, 0]);
    }

    #[test]
    fn nothing_bound_maps_nothing() {
        assert_eq!(stitch(0x1000, 8, &[]), (vec![0; 8], 0));
    }
}

#[cfg(test)]
mod refresh_tests;
