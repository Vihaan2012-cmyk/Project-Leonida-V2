//! The image descriptor set translated shaders sample through (set 1).
//!
//! Each image descriptor (T#) and sampler descriptor (S#) the game can hand a shader is registered under its own
//! words and gets a slot (`descriptor::registry`). This set holds the Vulkan side: for slot `i`, a sampled image
//! view in the array of its view and number type, a view of it as a storage image when the texture can be written,
//! the sampler (and a comparison twin) at index `i`, and the two lookup tables as storage buffers. Replay runs one
//! list at a time and waits for the GPU, so the set is rewritten between submissions and needs no update-after-bind.

use std::sync::Mutex;

use ash::vk;
use shader_translate::images::{self, Number, View};

use self::ledger::{Bindings, Ledger};
use super::gpu::Gpu;
use super::views::ViewCache;
use crate::com;
use crate::descriptor::Descriptors;
use crate::descriptor::fasthash::FastSet;
use crate::descriptor::gfx10::ImageType;
use crate::descriptor::registry::TextureEntry;
use crate::descriptor::vulkan::{SamplerParams, ViewInfo, sampler_params};
use crate::pipeline::bindless_bindings;
use crate::resource::image::GpuImage;
use crate::resource::{Resource, ResourceId, Resources, desc};

/// A descriptor write: binding, array element, type, and what it holds.
type Info = (u32, u32, vk::DescriptorType, vk::DescriptorImageInfo);

mod audit;
#[cfg(test)]
mod audit_tests;
mod ledger;
#[cfg(test)]
mod ledger_tests;

struct TableBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: usize,
    capacity: u64,
    /// How many words were last copied in whole.
    words: usize,
}

/// `LEONIDA_WATCH_ADDRESS=<hex>[,<hex>...]` and `LEONIDA_WATCH_SIZE=<w>x<h>[,...]`: notes what descriptors of
/// these texture addresses, or of images this size, are bound to (addresses move from boot to boot; sizes do
/// not).
type Watched = (Vec<u64>, Vec<(u32, u32)>);

fn watched(image: &crate::descriptor::gfx10::Image) -> bool {
    static WATCHED: std::sync::OnceLock<Watched> = std::sync::OnceLock::new();
    let (addresses, sizes) = WATCHED.get_or_init(|| {
        let list = |name: &str| std::env::var(name).unwrap_or_default();
        let addresses = list("LEONIDA_WATCH_ADDRESS")
            .split(',')
            .filter_map(|a| u64::from_str_radix(a.trim().trim_start_matches("0x"), 16).ok())
            .collect();
        let sizes = list("LEONIDA_WATCH_SIZE")
            .split(',')
            .filter_map(|s| {
                let (w, h) = s.trim().split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .collect();
        (addresses, sizes)
    });
    addresses.contains(&image.address) || sizes.contains(&(image.width, image.height))
}

/// Notes the first few image descriptors that name nothing this layer can bind, and why.
fn note_unresolved(resources: &Resources, entry: &TextureEntry) {
    static NOTED: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
    let image = &entry.image;
    {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        if (noted.len() >= 24 && !watched(image)) || noted.contains(&image.address) {
            return;
        }
        noted.push(image.address);
    }
    let found = match resources.find(image.address) {
        Some((id, offset)) => match resources.get(id) {
            Some(r) => format!(
                "inside {:?} {:?} {}x{} format {} at offset {offset:#x}, image {}",
                id,
                r.origin,
                r.desc.width,
                r.desc.height,
                r.desc.format,
                r.image.is_some()
            ),
            None => "inside a resource that is gone".to_string(),
        },
        None => format!(
            "inside no resource, memory {}",
            if crate::resource::host::backed(image.address, 1, false) {
                "mapped"
            } else {
                "not mapped"
            }
        ),
    };
    com::note(format!(
        "an image descriptor of {:#x} ({}x{} format {}) is not bound: {found}",
        image.address, image.width, image.height, image.format
    ));
}

/// Feedback words tested together for being all zero.
const FEEDBACK_BLOCK: usize = 64;

/// Unplaced descriptors kept between updates at most (`Bindless::take_unplaced`).
const UNPLACED_LIMIT: usize = 4096;

#[derive(Default)]
struct State {
    pending_textures: Vec<u32>,
    /// Registered image descriptors naming memory no resource covers, for `take_unplaced`.
    unplaced: Vec<TextureEntry>,
    pending_samplers: Vec<u32>,
    tables_version: Option<u64>,
    textures: Option<TableBuffer>,
    samplers: Option<TableBuffer>,
    /// One word per slot that programs set when they use it (`images::FEEDBACK`).
    feedback: Option<TableBuffer>,
    /// Slots whose texture's image was let go (`evict_slots`): they show the fallback and are not made again until
    /// a program uses them (`revive`).
    evicted: FastSet<u32>,
    ledger: Ledger,
    audit: audit::Audit,
    made_samplers: Vec<vk::Sampler>,
}

pub struct Bindless {
    device: ash::Device,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    pub layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    pub set: vk::DescriptorSet,
    /// Entries in each image and sampler array: slot indices below this have somewhere to go.
    pub count: u32,
    max_bias: f32,
    reduction: bool,
    anisotropy: bool,
    state: Mutex<State>,
    /// What every element holds until a texture or sampler is written there (`fallback`).
    fallback: Option<super::fallback::Fallback>,
    handles: crate::memory::Handles,
    /// 64-bit image atomics are enabled, so the wide atomic arrays are used.
    atomics64: bool,
}

fn view_of(ty: ImageType) -> Option<View> {
    Some(match ty {
        ImageType::D2 | ImageType::D2Msaa => View::D2,
        ImageType::D2Array | ImageType::Cube | ImageType::D2MsaaArray => View::D2Array,
        ImageType::D3 => View::D3,
        ImageType::D1 | ImageType::D1Array => return None,
    })
}

impl Bindless {
    pub fn new(gpu: &Gpu) -> Result<Bindless, vk::Result> {
        let device = gpu.ctx.device.clone();
        let count = gpu.image_array.min(gpu.sampler_array).max(2);
        let bindings = bindless_bindings(count);
        let flags: Vec<vk::DescriptorBindingFlags> = bindings
            .iter()
            .map(|b| {
                if b.descriptor_count > 1 {
                    vk::DescriptorBindingFlags::PARTIALLY_BOUND
                } else {
                    vk::DescriptorBindingFlags::empty()
                }
            })
            .collect();
        let mut flag_info =
            vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags);
        // SAFETY: plain create calls on a live device; everything is destroyed in Drop.
        unsafe {
            let layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    .bindings(&bindings)
                    .push_next(&mut flag_info),
                None,
            )?;
            let sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(9 * count),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(15 * count),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::SAMPLER)
                    .descriptor_count(2 * count),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(3),
            ];
            let pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            let layouts = [layout];
            let set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&layouts),
            )?[0];
            let fallback = super::fallback::Fallback::new(
                &gpu.handles,
                &device,
                gpu.optional.image_atomics_64,
            );
            match &fallback {
                Some(fallback) => fallback.fill(&device, set, count),
                None => com::note_once(
                    "the bindless fallback images could not be made: unwritten slots stay unwritten",
                ),
            }
            Ok(Bindless {
                atomics64: gpu.optional.image_atomics_64,
                fallback,
                handles: gpu.handles.clone(),
                device,
                instance: gpu.ctx.instance.clone(),
                physical: gpu.ctx.physical,
                layout,
                pool,
                set,
                count,
                max_bias: gpu.ctx.properties.limits.max_sampler_lod_bias,
                reduction: gpu.sampler_min_max,
                anisotropy: gpu.ctx.properties.limits.max_sampler_anisotropy > 1.0,
                state: Mutex::new(State::default()),
            })
        }
    }

    /// Points `slots` at the fallbacks now, before their texture's image is let go; once a program uses one again
    /// (`revive`) it is pending and written again when its texture has an image.
    pub fn evict_slots(&self, slots: &[u32]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.give_back(&mut state, slots);
        state.evicted.extend(slots.iter().copied());
    }

    /// Sets the bindings `slots` hold real views in back to the fallbacks. Bindings never written hold them
    /// already.
    fn give_back(&self, state: &mut State, slots: &[u32]) {
        let mut infos = Vec::new();
        for &slot in slots {
            state.audit.clear(slot);
            let bindings = state.ledger.clear(slot);
            self.fallbacks_for(slot, &bindings, &mut infos);
        }
        self.write_infos(&infos);
    }

    fn fallbacks_for(&self, slot: u32, bindings: &Bindings, out: &mut Vec<Info>) {
        let Some(fallback) = &self.fallback else {
            return;
        };
        if bindings.as_slice().is_empty() {
            return;
        }
        let mut all = Vec::new();
        fallback.writes_at(slot, &mut all);
        out.extend(
            all.into_iter()
                .filter(|(binding, ..)| bindings.contains(*binding)),
        );
    }

    fn write_infos(&self, infos: &[Info]) {
        if infos.is_empty() {
            return;
        }
        let image_infos: Vec<[vk::DescriptorImageInfo; 1]> =
            infos.iter().map(|(_, _, _, i)| [*i]).collect();
        let writes: Vec<vk::WriteDescriptorSet> = infos
            .iter()
            .zip(&image_infos)
            .map(|((binding, element, ty, _), info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(*binding)
                    .dst_array_element(*element)
                    .descriptor_type(*ty)
                    .image_info(info)
            })
            .collect();
        // SAFETY: no submitted work uses the set while the executor holds it between submissions; the infos outlive
        // the call.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    /// `LEONIDA_DESCRIPTOR_AUDIT=1`: notes the slots that still hold a view of `image`, which is about to be
    /// destroyed (`what` says why). Call it after the slots of the image's owners were given back.
    pub fn audit_destroyed(&self, image: vk::Image, what: &str) {
        if !audit::enabled() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let raw = vk::Handle::as_raw(image);
        for (slot, binding) in state.audit.naming(raw) {
            let owner = state.ledger.owner(slot);
            if state.audit.may_note() {
                com::note(format!(
                    "LEONIDA_DESCRIPTOR_AUDIT: image {raw:#x} {what} while slot {slot} binding {binding} still holds a view of it (ledger owner {owner:?})"
                ));
            }
        }
    }

    /// Texture slots whose descriptors were released: they hold the fallbacks again, since a later registration
    /// that takes one may leave it unwritten while its texture has no image, and the image the slot held before is
    /// let go without the slot being known to name it.
    pub fn forget_textures(&self, slots: &[u32]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.give_back(&mut state, slots);
        for slot in slots {
            state.evicted.remove(slot);
        }
    }

    /// The resources whose images `slots` hold.
    pub fn owners_of(&self, slots: &[u32]) -> Vec<ResourceId> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ledger.owners_of(slots)
    }

    /// The slots that hold the image of one of `ids`.
    pub fn slots_of(&self, ids: &std::collections::HashSet<ResourceId>) -> Vec<u32> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ledger.slots_of(ids)
    }

    /// Lets evicted slots that programs used be made again.
    pub fn revive(&self, used: &[u32]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.evicted.is_empty() {
            return;
        }
        for slot in used {
            if state.evicted.remove(slot) {
                state.pending_textures.push(*slot);
            }
        }
    }

    /// The texture slots programs used since the last call, which it clears. Call it only while no submitted work runs.
    pub fn take_feedback(&self) -> Vec<u32> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(table) = state.feedback.as_ref() else {
            return Vec::new();
        };
        let count = (self.count as usize).min(table.capacity as usize / 4);
        // SAFETY: the mapping holds `capacity` bytes of host-coherent memory, and no submitted work writes it now.
        let words = unsafe { std::slice::from_raw_parts_mut(table.ptr as *mut u32, count) };
        let mut used = Vec::new();
        for (chunk, block) in words.chunks_mut(FEEDBACK_BLOCK).enumerate() {
            if block.iter().fold(0, |any, &word| any | word) == 0 {
                continue;
            }
            for (offset, word) in block.iter_mut().enumerate() {
                if *word != 0 {
                    used.push((chunk * FEEDBACK_BLOCK + offset) as u32);
                    *word = 0;
                }
            }
        }
        used
    }

    /// A descriptor was registered under `index`; its view is made on the next `update`.
    /// The image descriptors the last updates found naming memory no texture covers (none at all, or a buffer):
    /// the title wrote them itself, for textures it laid out in its own memory.
    /// The addresses of the textures registered since the last `update`, for making deferred images first.
    pub fn pending_addresses(&self, descriptors: &Descriptors) -> Vec<u64> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .pending_textures
            .iter()
            .filter(|index| !state.evicted.contains(index))
            .filter_map(|&index| descriptors.registry.texture(index))
            .map(|entry| entry.image.address)
            .collect()
    }

    pub fn take_unplaced(&self) -> Vec<TextureEntry> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unplaced,
        )
    }

    pub fn note_texture(&self, index: u32) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_textures
            .push(index);
    }

    pub fn note_sampler(&self, index: u32) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_samplers
            .push(index);
    }

    /// A host-visible storage buffer holding `words`, made or grown in `slot`. `read_back` asks for memory the CPU
    /// reads fast (host cached, where there is such): the feedback words read from write-combined memory took five
    /// milliseconds a submission.
    fn table_buffer(
        &self,
        slot: &mut Option<TableBuffer>,
        words: &[u32],
        read_back: bool,
    ) -> Result<vk::Buffer, vk::Result> {
        let bytes = (words.len() * 4) as u64;
        if slot.as_ref().is_none_or(|t| t.capacity < bytes) {
            self.release_table(slot);
            let capacity = bytes.next_power_of_two().max(4096);
            // SAFETY: fresh objects; the mapping lives until `release_table`.
            unsafe {
                let buffer = self.device.create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(capacity)
                        .usage(vk::BufferUsageFlags::STORAGE_BUFFER),
                    None,
                )?;
                let needs = self.device.get_buffer_memory_requirements(buffer);
                let types = self
                    .instance
                    .get_physical_device_memory_properties(self.physical);
                let want =
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
                let fits = |i: &u32, want: vk::MemoryPropertyFlags| {
                    needs.memory_type_bits & (1 << i) != 0
                        && types.memory_types[*i as usize]
                            .property_flags
                            .contains(want)
                };
                let cached = want | vk::MemoryPropertyFlags::HOST_CACHED;
                let Some(kind) = (0..types.memory_type_count)
                    .find(|i| read_back && fits(i, cached))
                    .or_else(|| (0..types.memory_type_count).find(|i| fits(i, want)))
                else {
                    self.device.destroy_buffer(buffer, None);
                    return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY);
                };
                let memory = self.device.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(needs.size)
                        .memory_type_index(kind),
                    None,
                )?;
                self.device.bind_buffer_memory(buffer, memory, 0)?;
                let ptr =
                    self.device
                        .map_memory(memory, 0, needs.size, vk::MemoryMapFlags::empty())?
                        as usize;
                *slot = Some(TableBuffer {
                    buffer,
                    memory,
                    ptr,
                    capacity,
                    words: 0,
                });
            }
        }
        let table = slot.as_mut().expect("made above");
        table.words = words.len();
        // SAFETY: the mapping holds `capacity >= bytes` bytes of host-coherent memory no submitted work reads now.
        unsafe {
            std::ptr::copy_nonoverlapping(
                words.as_ptr() as *const u8,
                table.ptr as *mut u8,
                bytes as usize,
            )
        };
        Ok(table.buffer)
    }

    fn release_table(&self, slot: &mut Option<TableBuffer>) {
        if let Some(t) = slot.take() {
            // SAFETY: no submitted work uses the table: replay waits for the GPU before the next update.
            unsafe {
                self.device.unmap_memory(t.memory);
                self.device.destroy_buffer(t.buffer, None);
                self.device.free_memory(t.memory, None);
            }
        }
    }

    fn make_sampler(
        &self,
        params: &SamplerParams,
        compare: bool,
    ) -> Result<vk::Sampler, vk::Result> {
        let mut info = params.create_info();
        if !self.anisotropy {
            info = info.anisotropy_enable(false);
        }
        if compare && !params.unnormalized {
            info = info
                .compare_enable(true)
                .compare_op(params.compare.unwrap_or(vk::CompareOp::LESS_OR_EQUAL));
        }
        let mut reduction =
            vk::SamplerReductionModeCreateInfo::default().reduction_mode(params.reduction);
        if self.reduction && params.reduction != vk::SamplerReductionMode::WEIGHTED_AVERAGE {
            info = info.push_next(&mut reduction);
        }
        // SAFETY: a plain create call on a live device; destroyed in Drop.
        unsafe { self.device.create_sampler(&info, None) }
    }

    /// The view a storage descriptor of `image` takes: with no channel swizzle, which a storage image cannot have,
    /// and none at all when the image was made without storage use or the view's format cannot be stored to.
    fn storage_view(
        &self,
        views: &ViewCache,
        image: &GpuImage,
        info: &ViewInfo,
        aspect: vk::ImageAspectFlags,
    ) -> Option<vk::ImageView> {
        if !image.usage.contains(vk::ImageUsageFlags::STORAGE) {
            com::note_once(format!(
                "a {:?} texture is written by shaders but its image has no storage use on this GPU",
                image.format
            ));
            return None;
        }
        // SAFETY: a pure query on the physical device.
        let features = unsafe {
            self.instance
                .get_physical_device_format_properties(self.physical, info.format)
                .optimal_tiling_features
        };
        if !features.contains(vk::FormatFeatureFlags::STORAGE_IMAGE) {
            com::note_once(format!(
                "a {:?} view cannot be stored to; its storage descriptor is left unwritten",
                info.format
            ));
            return None;
        }
        views
            .get(
                image.image,
                info,
                aspect,
                super::views::identity(),
                vk::ImageUsageFlags::STORAGE,
            )
            .ok()
    }

    /// Brings the set up to date with what has been registered since the last call.
    /// `stand_in` names a texture to show in place of one the content filter hides.
    pub fn update(
        &self,
        descriptors: &mut Descriptors,
        resources: &Resources,
        views: &ViewCache,
        stand_in: &dyn Fn(&Resource) -> Option<ResourceId>,
    ) -> Result<(), vk::Result> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut infos: Vec<Info> = Vec::new();
        let pending = std::mem::take(&mut state.pending_textures);
        let mut retry = Vec::new();
        for index in pending {
            if index >= self.count {
                com::note_once(format!(
                    "image descriptor slot {index} is beyond the {} entries of the bindless set",
                    self.count
                ));
                continue;
            }
            // An evicted slot waits for a program to use it (`revive` makes it pending again); looking for its
            // image every submission took milliseconds once thousands were evicted.
            if state.evicted.contains(&index) {
                continue;
            }
            let Some(entry) = descriptors.registry.texture(index).copied() else {
                continue;
            };
            let Some(view_kind) = view_of(entry.image.ty) else {
                com::note_once("a 1D texture descriptor was registered; 1D views are not bound");
                continue;
            };
            let Some((mut resource, mut info)) = resources.view_for(&entry.image) else {
                note_unresolved(resources, &entry);
                if state.unplaced.len() < UNPLACED_LIMIT
                    && resources
                        .find(entry.image.address)
                        .and_then(|(id, _)| resources.get(id))
                        .is_none_or(|r| r.image.is_none() && !r.deferred)
                    && resources.space().is_bound(entry.image.address)
                {
                    state.unplaced.push(entry);
                }
                retry.push(index);
                continue;
            };
            if watched(&entry.image) {
                let pieces = resources
                    .space()
                    .host_pieces(resource.memory, resource.size);
                com::note(format!(
                    "LEONIDA_WATCH_ADDRESS: a descriptor of {:#x} is bound to {:?} {:?} {}x{} format {} at address {:#x}, memory {:#x}+{:#x}, image {}, host backed {}, bound in {} piece(s) from {:?}",
                    entry.image.address,
                    resource.id,
                    resource.origin,
                    resource.desc.width,
                    resource.desc.height,
                    resource.desc.format,
                    resource.address,
                    resource.memory,
                    resource.size,
                    resource
                        .image
                        .as_ref()
                        .map_or(0, |i| vk::Handle::as_raw(i.image)),
                    crate::resource::host::backed(resource.memory, resource.size, false),
                    pieces.len(),
                    pieces.first().map(|p| (
                        format!("{:#x}", p.0),
                        format!("{:#x}", p.1),
                        format!("{:#x}", p.2)
                    ))
                ));
            }
            if matches!(entry.image.ty, ImageType::D2 | ImageType::D2Array)
                && entry.number == Number::Float
                && let Some(neutral) = stand_in(resource).and_then(|id| resources.get(id))
                && let Some(image) = neutral.image.as_ref()
            {
                resource = neutral;
                info.view_type = if entry.image.ty == ImageType::D2 {
                    vk::ImageViewType::TYPE_2D
                } else {
                    vk::ImageViewType::TYPE_2D_ARRAY
                };
                info.format = image.format;
                info.base_mip = 0;
                info.mips = 1;
                info.base_layer = 0;
                info.layers = 1;
                info.min_lod = 0.0;
                info.samples = 1;
            }
            let Some(gpu_image) = resource.image.as_ref() else {
                retry.push(index);
                continue;
            };
            let color = gpu_image.aspect == vk::ImageAspectFlags::COLOR;
            let aspect = if color {
                vk::ImageAspectFlags::COLOR
            } else if entry.number == Number::Uint
                && gpu_image.aspect.contains(vk::ImageAspectFlags::STENCIL)
            {
                vk::ImageAspectFlags::STENCIL
            } else {
                vk::ImageAspectFlags::DEPTH
            };
            let view = match views.get(
                gpu_image.image,
                &info,
                aspect,
                info.components,
                gpu_image.usage & vk::ImageUsageFlags::SAMPLED,
            ) {
                Ok(v) => v,
                Err(e) => {
                    com::note_once(format!("an image view could not be made: {e}"));
                    continue;
                }
            };
            let mut real: Vec<Info> = Vec::with_capacity(3);
            real.push((
                images::binding(view_kind, entry.number),
                index,
                vk::DescriptorType::SAMPLED_IMAGE,
                vk::DescriptorImageInfo::default()
                    .image_view(view)
                    .image_layout(vk::ImageLayout::GENERAL),
            ));
            if color
                && resource.desc.has_flag(desc::ALLOW_UNORDERED_ACCESS)
                && let Some(storage) = self.storage_view(views, gpu_image, &info, aspect)
            {
                real.push((
                    images::storage_binding(view_kind, entry.number),
                    index,
                    vk::DescriptorType::STORAGE_IMAGE,
                    vk::DescriptorImageInfo::default()
                        .image_view(storage)
                        .image_layout(vk::ImageLayout::GENERAL),
                ));
                // The views image atomics go through: the texel as one 32-bit or 64-bit unsigned integer. They
                // were never written, so every image atomic of the title went through an element holding
                // nothing, and the GPU faulted writing to address 0 as the world's first frame ran.
                let wide = match resource.desc.format_info().map(|f| f.bytes) {
                    Ok(4) => Some(false),
                    Ok(8) if self.atomics64 => Some(true),
                    _ => None,
                };
                if let Some(wide) = wide {
                    let mut atomic = info;
                    atomic.format = if wide {
                        vk::Format::R64_UINT
                    } else {
                        vk::Format::R32_UINT
                    };
                    if let Some(view) = self.storage_view(views, gpu_image, &atomic, aspect) {
                        real.push((
                            images::atomic_binding(view_kind, wide),
                            index,
                            vk::DescriptorType::STORAGE_IMAGE,
                            vk::DescriptorImageInfo::default()
                                .image_view(view)
                                .image_layout(vk::ImageLayout::GENERAL),
                        ));
                    }
                }
            }
            let mut bindings = Bindings::default();
            for (binding, ..) in &real {
                bindings.push(*binding);
            }
            if audit::enabled() {
                let raw = vk::Handle::as_raw(gpu_image.image);
                state.audit.record(index, raw, bindings.as_slice());
            }
            let stale = state.ledger.write(index, resource.id, bindings);
            self.fallbacks_for(index, &stale, &mut infos);
            infos.extend(real);
        }
        retry.truncate(1 << 16);
        state.pending_textures = retry;
        let pending = std::mem::take(&mut state.pending_samplers);
        for index in pending {
            if index >= self.count {
                continue;
            }
            let Some(entry) = descriptors.registry.sampler(index).copied() else {
                continue;
            };
            let params = sampler_params(&entry.sampler, self.max_bias);
            for compare in [false, true] {
                match self.make_sampler(&params, compare) {
                    Ok(sampler) => {
                        state.made_samplers.push(sampler);
                        infos.push((
                            if compare {
                                images::COMPARE_SAMPLERS
                            } else {
                                images::SAMPLERS
                            },
                            index,
                            vk::DescriptorType::SAMPLER,
                            vk::DescriptorImageInfo::default().sampler(sampler),
                        ));
                    }
                    Err(e) => com::note_once(format!("a sampler could not be made: {e}")),
                }
            }
        }
        let version = descriptors.registry.version();
        let mut buffers = Vec::new();
        if state.tables_version != Some(version) {
            if let Err(e) = descriptors.tables() {
                com::note_once(format!("the descriptor lookup tables failed: {e}"));
                self.write_infos(&infos);
                return Ok(());
            }
            let [texture_changes, sampler_changes] = descriptors.take_table_changes();
            let tables = descriptors.tables().expect("made above");
            let (textures, samplers) = (&tables.textures, &tables.samplers);
            let patched =
                |slot: &Option<TableBuffer>, words: &[u32], changes: &Option<Vec<usize>>| {
                    let (Some(table), Some(changes)) = (slot.as_ref(), changes.as_ref()) else {
                        return false;
                    };
                    if table.capacity < (words.len() * 4) as u64 || table.words != words.len() {
                        return false;
                    }
                    for &base in changes {
                        let entry = &words[base..base + images::ENTRY_WORDS];
                        // SAFETY: the mapping holds `capacity` bytes, past the entry's end; no submitted work reads
                        // the table now.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                entry.as_ptr(),
                                (table.ptr as *mut u32).add(base),
                                entry.len(),
                            )
                        };
                    }
                    true
                };
            // Only the entries that changed are written when the table was patched in place: copying the whole
            // table to write-combined memory took milliseconds at every submission while the world streamed in.
            if !patched(&state.textures, textures, &texture_changes) {
                let mut slot = state.textures.take();
                let first = self.table_buffer(&mut slot, textures, false);
                state.textures = slot;
                match first {
                    Ok(buffer) => {
                        buffers.push((images::TEXTURE_TABLE, buffer, (textures.len() * 4) as u64))
                    }
                    Err(e) => {
                        self.write_infos(&infos);
                        return Err(e);
                    }
                }
            }
            if !patched(&state.samplers, samplers, &sampler_changes) {
                let mut slot = state.samplers.take();
                let second = self.table_buffer(&mut slot, samplers, false);
                state.samplers = slot;
                match second {
                    Ok(buffer) => {
                        buffers.push((images::SAMPLER_TABLE, buffer, (samplers.len() * 4) as u64))
                    }
                    Err(e) => {
                        self.write_infos(&infos);
                        return Err(e);
                    }
                }
            }
            state.tables_version = Some(version);
        }
        if state.feedback.is_none() {
            let mut slot = None;
            let zeros = vec![0u32; self.count as usize];
            let made = self.table_buffer(&mut slot, &zeros, true);
            state.feedback = slot;
            let made = match made {
                Ok(buffer) => buffer,
                Err(e) => {
                    self.write_infos(&infos);
                    return Err(e);
                }
            };
            buffers.push((images::FEEDBACK, made, u64::from(self.count) * 4));
        }
        if infos.is_empty() && buffers.is_empty() {
            return Ok(());
        }
        let buffer_infos: Vec<[vk::DescriptorBufferInfo; 1]> = buffers
            .iter()
            .map(|(_, buffer, bytes)| {
                [vk::DescriptorBufferInfo::default()
                    .buffer(*buffer)
                    .range((*bytes).max(4))]
            })
            .collect();
        let image_infos: Vec<[vk::DescriptorImageInfo; 1]> =
            infos.iter().map(|(_, _, _, i)| [*i]).collect();
        let mut writes = Vec::with_capacity(infos.len() + buffers.len());
        for (i, (binding, _, _)) in buffers.iter().enumerate() {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(*binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&buffer_infos[i]),
            );
        }
        for (i, (binding, element, ty, _)) in infos.iter().enumerate() {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(*binding)
                    .dst_array_element(*element)
                    .descriptor_type(*ty)
                    .image_info(&image_infos[i]),
            );
        }
        // SAFETY: the set is not in use by any submitted work; the infos outlive the call.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        Ok(())
    }
}

impl Drop for Bindless {
    fn drop(&mut self) {
        let mut state = std::mem::take(self.state.get_mut().unwrap_or_else(|e| e.into_inner()));
        let (mut textures, mut samplers) = (state.textures.take(), state.samplers.take());
        self.release_table(&mut textures);
        self.release_table(&mut samplers);
        let mut feedback = state.feedback.take();
        self.release_table(&mut feedback);
        // SAFETY: the owner drops this once the GPU is idle.
        unsafe {
            for sampler in state.made_samplers.drain(..) {
                self.device.destroy_sampler(sampler, None);
            }
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device.destroy_descriptor_set_layout(self.layout, None);
            if let Some(fallback) = self.fallback.as_mut() {
                fallback.destroy(&self.handles, &self.device);
            }
        }
    }
}
