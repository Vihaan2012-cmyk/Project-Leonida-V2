//! Creating and releasing resources on behalf of the title, with the content filter told of each.

use std::sync::PoisonError;
use std::sync::atomic::{AtomicU64, Ordering};

use ash::vk;
use content_filter::{GpuKind, ResourceDesc as FilterDesc, ResourceId as FilterId};

use super::hooks;
use super::state::Assembly;
use crate::descriptor::format::{self, dxgi};
use crate::descriptor::gfx10::{self, ImageType};
use crate::descriptor::registry::TextureEntry;
use crate::descriptor::views::ViewResource;
use crate::execute::barrier;
use crate::execute::{Barrier, ImageRef, Resource as ReplayResource};
use crate::resource::desc::{Dimension, Layout, ResourceDesc, SMALL_ALIGNMENT};
use crate::resource::{HeapKind, Origin, Resource, ResourceError, ResourceId};

#[derive(Clone, Copy)]
enum AddressTexture {
    Placed,
    Replaced,
    Covered,
    FromDescriptor,
}

static ADDRESS_TEXTURES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn address_texture_counts() -> [u64; 4] {
    ADDRESS_TEXTURES
        .each_ref()
        .map(|n| n.load(Ordering::Relaxed))
}

/// Counts one more and returns how many textures were seen in all.
fn note_address_texture(kind: AddressTexture) -> u64 {
    let n = ADDRESS_TEXTURES[kind as usize].fetch_add(1, Ordering::Relaxed) + 1;
    let [placed, replaced, covered, described] = address_texture_counts();
    if n.is_power_of_two() && n >= 8 {
        crate::com::note(format!(
            "textures sampled from memory no resource covered: {placed} viewed from addresses and {described} named by descriptors the title wrote were placed by this layer, {replaced} placed again over another, {covered} inside a texture of the title's"
        ));
    }
    placed + replaced + covered + described
}

/// The last of the swizzle modes whose tiles are at most 4 KiB (linear, the 256-byte ones and the 4 KiB ones).
const SW_4KB_R: u8 = 7;

/// A texture whose layout is linear or tiled in at most 4 KiB takes 4 KiB alignment rather than 64 KiB, so its
/// extent is its own memory: the title packs small textures 4 KiB apart.
fn with_small_placement(desc: &ResourceDesc) -> ResourceDesc {
    let mut desc = *desc;
    if desc.alignment == 0 && matches!(desc.layout, Layout::Swizzle(mode) if mode <= SW_4KB_R) {
        desc.alignment = SMALL_ALIGNMENT;
    }
    desc
}

/// The texture a descriptor the title wrote itself describes: its size, mips, layers and format, with the
/// T#'s tile mode as the layout. `None` for a 1D or multisampled image and a format this layer has no entry for.
pub(super) fn desc_of_descriptor(entry: &TextureEntry) -> Option<ResourceDesc> {
    let image = &entry.image;
    if matches!(image.ty, ImageType::D1 | ImageType::D1Array) || image.samples > 1 {
        return None;
    }
    let format = format::from_gfx10(image.format)?;
    let mut desc =
        ResourceDesc::texture_2d(format.dxgi, image.width, image.height, image.resource_mips);
    if image.ty == ImageType::D3 {
        desc.dimension = Dimension::Texture3D;
        desc.depth_or_array_size = image.depth;
    } else {
        desc.depth_or_array_size = image.first_layer + image.layer_count;
    }
    desc.layout = Layout::Swizzle(gfx10::tile_mode(&entry.words));
    Some(desc)
}

/// How a resource gets its memory.
#[derive(Debug, Clone, Copy)]
pub enum Placement {
    Committed(HeapKind),
    /// In memory the title mapped at this address.
    Placed(u64),
    /// A texture at this address inside a resource that is not one (`Resources::create_inside`).
    Inside(u64),
    Reserved,
}

/// An image as replay names it.
pub fn image_ref(resource: &Resource) -> Option<ImageRef> {
    let image = resource.image.as_ref()?;
    Some(ImageRef {
        image: image.image,
        format: image.format,
        aspect: image.aspect,
        extent: image.extent,
        mips: image.mips,
        layers: image.layers,
    })
}

impl Assembly {
    pub fn create_resource(
        &self,
        placement: Placement,
        desc: &ResourceDesc,
        state: u32,
    ) -> Result<ResourceId, ResourceError> {
        let (id, image, filter_desc, counts) = {
            let mut resources = self.resources();
            let before = resources.image_counts();
            let id = match placement {
                Placement::Committed(heap) => resources.create_committed(desc, heap)?,
                Placement::Placed(va) => resources.create_placed(va, desc)?,
                Placement::Inside(va) => resources.create_inside(va, desc)?,
                Placement::Reserved => resources.create_reserved(desc)?,
            };
            let counts = (before, resources.image_counts());
            let r = resources.get(id).expect("just created");
            (
                id,
                image_ref(r),
                FilterDesc {
                    id: FilterId(u64::from(id)),
                    kind: if desc.is_buffer() {
                        GpuKind::Buffer
                    } else {
                        GpuKind::Texture
                    },
                    size: r.size,
                    gpu_address: Some(r.address),
                },
                counts,
            )
        };
        if !desc.is_buffer() {
            let ((made_before, reused_before), (made, reused)) = counts;
            if let Some(least) = big_texture_pixels()
                && desc.width * u64::from(desc.height) >= least
            {
                let r = self.resources();
                let at = r.get(id).map_or(0, |r| r.memory);
                crate::com::note(format!(
                    "LEONIDA_NOTE_BIG: {id} {:?} {}x{}x{} format {} mips {} layout {:#x} at {at:#x}, {:?}{}",
                    desc.dimension,
                    desc.width,
                    desc.height,
                    desc.depth_or_array_size,
                    desc.format,
                    desc.mip_levels,
                    desc.layout.raw(),
                    placement,
                    if reused != reused_before {
                        ", sharing the image of an earlier texture there"
                    } else {
                        ""
                    }
                ));
            }
            if reused != reused_before && reused.is_power_of_two() {
                crate::com::note(format!(
                    "placed textures: {reused} took the image of one placed before at the same address with the same description, {made} images made"
                ));
            } else if made != made_before && made.is_multiple_of(256) {
                let (sampled, read, unread) = self.resources().sampled_image_use();
                crate::com::note(format!(
                    "{made} texture images made so far ({reused} placed textures shared one); {sampled} placed                      textures only sampled have one, {read} of them read, {} MiB in the unread ones",
                    unread >> 20
                ));
            }
        }
        if let Some(filter) = hooks::content_filter() {
            filter.on_create(filter_desc, None);
        }
        if let Some(image) = image
            && state != 0
            && state != 0xFFFF_FFFF
        {
            // A new image is in `GENERAL`; the title's initial state may mean another layout, set at the start of
            // the next submission.
            self.pending_transitions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((id, image, state));
        }
        Ok(id)
    }

    /// Records the initial states of the images made since the last submission whose resources still hold them.
    pub(super) fn record_initial_states(
        &self,
        resources: &crate::resource::Resources,
        cb: vk::CommandBuffer,
    ) {
        let pending = std::mem::take(
            &mut *self
                .pending_transitions
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let barriers: Vec<Barrier> = pending
            .into_iter()
            .filter(|(id, image, _)| {
                resources
                    .get(*id)
                    .and_then(|r| r.image.as_ref())
                    .is_some_and(|i| i.image == image.image)
            })
            .map(|(_, image, state)| Barrier::Transition {
                resource: ReplayResource::Image(image),
                subresource: None,
                before: 0,
                after: super::bridge::adjust_state(state),
            })
            .collect();
        if !barriers.is_empty() {
            // SAFETY: `cb` is recording and outside a rendering scope; the images are alive.
            unsafe { barrier::record(&self.gpu.ctx.device, cb, &barriers) };
        }
    }

    /// A texture the title samples from memory no resource object covers. `from_view`: the title described it
    /// in a view from an address (`CreateShaderResourceViewX`, `CreateUnorderedAccessViewX`); otherwise it wrote the
    /// texture's descriptor itself and the description is read from that (`desc_of_descriptor`). The console samples
    /// the memory as it is, which here needs an image: the first sight of such memory places a texture there, and a
    /// view of the same address with another description places it again, as the title has laid out another texture
    /// there. A description read from a descriptor never displaces one. Its texels are read at the next submission.
    /// True when a texture was placed, so descriptors already registered for the address are bound again.
    pub(super) fn place_address_texture(
        &self,
        address: u64,
        desc: &ResourceDesc,
        from_view: bool,
    ) -> bool {
        let desc = with_small_placement(desc);
        let textures = || {
            self.address_textures
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let cached = textures().by_address.get(&address).copied();
        if cached.is_some_and(|(known, _)| known == desc || !from_view) {
            return false;
        }
        let found = {
            let resources = self.resources();
            resources.find(address).map(|(id, offset)| {
                let texture = resources
                    .get(id)
                    .is_some_and(|r| r.image.is_some() || r.deferred);
                (id, offset, texture)
            })
        };
        let (stale, placement) = match found {
            Some((id, offset, _)) if textures().placed.contains(&id) => {
                if offset == 0 && !from_view {
                    return false;
                }
                ((offset == 0).then_some(id), Placement::Placed(address))
            }
            Some((_, _, false)) => (cached.and_then(|(_, id)| id), Placement::Inside(address)),
            Some(_) => {
                textures().by_address.insert(address, (desc, None));
                note_address_texture(AddressTexture::Covered);
                return false;
            }
            None => (None, Placement::Placed(address)),
        };
        if let Some(id) = stale {
            {
                let mut textures = textures();
                textures.placed.remove(&id);
                textures.by_address.remove(&address);
            }
            self.release_resource(id);
        }
        match self.create_resource(placement, &desc, 0) {
            Ok(id) => {
                {
                    let mut textures = textures();
                    textures.by_address.insert(address, (desc, Some(id)));
                    textures.placed.insert(id);
                }
                self.pending_uploads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(id);
                let total = note_address_texture(if stale.is_some() {
                    AddressTexture::Replaced
                } else if from_view {
                    AddressTexture::Placed
                } else {
                    AddressTexture::FromDescriptor
                });
                if total <= 6 || !from_view && address_texture_counts()[3] <= 6 {
                    crate::com::note(format!(
                        "a texture {} at {address:#x} was placed: {}x{}x{} mips {} format {} layout {:?} flags {:#x}",
                        if from_view {
                            "viewed from an address"
                        } else {
                            "named by a descriptor the title wrote"
                        },
                        desc.width,
                        desc.height,
                        desc.depth_or_array_size,
                        desc.mip_levels,
                        desc.format,
                        desc.layout,
                        desc.flags
                    ));
                }
                true
            }
            Err(e) => {
                textures().by_address.insert(address, (desc, None));
                crate::com::note_once(format!(
                    "a texture sampled from memory no resource covers could not be placed: {e}"
                ));
                false
            }
        }
    }

    /// Places textures for the descriptors the title wrote itself that name memory no resource covers
    /// (`Bindless::take_unplaced`). Call it outside a submission.
    pub(super) fn place_described_textures(&self) {
        for entry in self.bindless.take_unplaced() {
            if let Some(desc) = desc_of_descriptor(&entry) {
                self.place_address_texture(entry.image.address, &desc, false);
            }
        }
    }

    /// The title let `id` go: it goes at the start of the next submission, when no earlier one is running. Waiting
    /// on the title's thread for the submission running then held the submitting thread ~80 ms a submission while
    /// the world streamed, as each release took the submission lock in turn.
    pub(super) fn release_resource(&self, id: ResourceId) {
        self.pending_releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id);
    }

    /// Lets go every resource released since the last call. The caller holds the submission lock.
    pub(super) fn drain_releases(&self) {
        let ids = std::mem::take(
            &mut *self
                .pending_releases
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        if ids.is_empty() {
            return;
        }
        if let Some(filter) = hooks::content_filter() {
            for &id in &ids {
                filter.on_release(FilterId(u64::from(id)));
            }
        }
        let mut resources = self.resources();
        let images: Vec<(ResourceId, vk::Image)> = ids
            .iter()
            .filter_map(|&id| {
                resources
                    .get(id)
                    .and_then(|r| r.image.as_ref().map(|i| (id, i.image)))
            })
            .collect();
        // Bindless slots written from the title's descriptors keep naming the texture after the title lets it go;
        // on the console a stale descriptor reads whatever memory is there, here it read the destroyed image
        // (READ_INVALID in a mesh shader) and the device was lost. They hold the fallbacks until written again.
        // A texture that shares its image with another gives its slots up too: they stay this one's, and when
        // the other lets the image go it finds only its own.
        let with_images: std::collections::HashSet<ResourceId> =
            images.iter().map(|&(id, _)| id).collect();
        if !with_images.is_empty() {
            let slots = self.bindless.slots_of(&with_images);
            if !slots.is_empty() {
                self.bindless.evict_slots(&slots);
            }
        }
        for (id, image) in images {
            if !resources.image_is_shared(id) {
                self.bindless.audit_destroyed(image, "released");
                self.views.forget(image);
            }
        }
        for id in ids {
            let _ = resources.destroy(id);
        }
    }

    /// A one-texel grey texture standing in for a texture the content filter hides.
    pub fn neutral_texture(&self) -> Option<ViewResource> {
        let mut slot = self.neutral.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 1, 1, 1);
            let id = self
                .create_resource(Placement::Committed(HeapKind::Default), &desc, 0)
                .ok()?;
            let resources = self.resources();
            let handles = resources.space().handles().clone();
            let image = resources.get(id)?.image.as_ref()?;
            let _ = image.upload(&handles, 0, 0, &[128, 128, 128, 255]);
            *slot = Some(id);
        }
        let id = (*slot)?;
        self.resources().get(id).map(ViewResource::from)
    }

    /// The texels a placed texture holds in game memory are read into its image the first time it is used.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn refresh_placed_texture(&self, resource: *mut std::ffi::c_void) {
        // SAFETY: the title's resource.
        let Some(object) = (unsafe { super::objects::resource_of(resource) }) else {
            return;
        };
        let mut resources = self.resources();
        if resources.get(object.id).is_some_and(|r| r.deferred) {
            if let Err(e) = resources.materialize(object.id) {
                crate::com::note_once(format!("a deferred texture's image could not be made: {e}"));
            }
            self.uploaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(object.id);
            return;
        }
        let placed = resources
            .get(object.id)
            .is_some_and(|r| r.origin == Origin::Placed && r.image.is_some());
        if !placed
            || !self
                .uploaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(object.id)
        {
            return;
        }
        match resources.upload_texture(object.id) {
            Ok(()) => {}
            Err(ResourceError::Unmapped(_)) => {
                self.uploaded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&object.id);
                crate::com::note_once(
                    "a placed texture was used before its memory was mapped: its texels are read on a later use",
                );
            }
            Err(e) => crate::com::note_once(format!("placed texture texels were not read: {e}")),
        }
    }
}

/// `LEONIDA_NOTE_BIG=<pixels>`: notes every texture of at least that many pixels as it is made, with where it is
/// and whether it took an earlier texture's image, for following what a screen draws from.
pub(crate) fn big_texture_pixels() -> Option<u64> {
    static LEAST: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *LEAST.get_or_init(|| {
        std::env::var("LEONIDA_NOTE_BIG")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    })
}
