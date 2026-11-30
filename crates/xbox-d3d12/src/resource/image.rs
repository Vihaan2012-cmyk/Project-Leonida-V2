//! The Vulkan image behind a texture resource, and moving texels in and out of it.
//!
//! A texture is a `VkImage` the shaders reach through their T# (see the descriptor registry), never through
//! an address. Its data is in the console's tiled layout in game memory when the game wrote it there; the
//! layer detiles each subresource (`resource::layout`) and uploads it here.

use ash::vk;

use super::desc::{Dimension, ResourceDesc};
use crate::descriptor::format::{Format, Kind};
use crate::memory::{Class, Grant, Handles, Placement, Request};

/// Offsets of uploaded parts are multiples of every texel and block size there is (1 to 16 bytes, and 12).
const ALIGN: usize = 48;
/// Deferred texel bytes held before they are sent.
const DEFERRED_BYTES: usize = 256 << 20;

/// Texel uploads gathered on this thread to go up in one submission (`gather_uploads`, `flush_uploads`).
/// The texel bytes go straight into the staging buffer they are copied to the images from: gathered in memory of
/// our own first, they were copied once more into it at every submission.
#[derive(Default)]
struct Deferred {
    staging: Option<Staging>,
    len: usize,
    copies: Vec<(vk::Image, Vec<vk::BufferImageCopy>)>,
    /// New images to take from `UNDEFINED` to `GENERAL` before the copies.
    layouts: Vec<(vk::Image, vk::ImageSubresourceRange)>,
}

thread_local! {
    static DEFERRED: std::cell::RefCell<Option<Deferred>> = const { std::cell::RefCell::new(None) };
}

/// From now on this thread's texture uploads wait for `flush_uploads` and go up together: a submission read a
/// hundred textures from memory, each with its own staging buffer, submission and wait. The images must outlive
/// the flush.
pub fn gather_uploads() {
    DEFERRED.with(|d| *d.borrow_mut() = Some(Deferred::default()));
}

/// A host-visible buffer texel uploads are copied from, kept between submissions: making and freeing one for
/// every submission was most of the time a submission spent on the textures it read.
pub struct Staging {
    /// The device the buffer belongs to: a kept one is only handed to the same device.
    device: vk::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    size: u64,
}

// SAFETY: the mapping is only written by the thread holding the buffer, which `STAGING` hands out to one at a time.
unsafe impl Send for Staging {}

static STAGING: std::sync::Mutex<Option<Staging>> = std::sync::Mutex::new(None);
/// The largest staging buffer kept for the next submission.
const KEEP_STAGING: u64 = 256 << 20;

impl Staging {
    /// The kept buffer when it holds `size` bytes, else a new one.
    fn take(h: &Handles, size: u64) -> Result<Staging, ImageError> {
        let kept = STAGING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(kept) = kept {
            if kept.device == h.device.handle() && kept.size >= size {
                return Ok(kept);
            }
            if kept.device == h.device.handle() {
                GpuImage::drop_staging(h, kept.buffer, kept.memory);
            }
        }
        let size = size.max(16 << 20).next_power_of_two();
        let (buffer, memory, mapped) = GpuImage::staging(h, size)?;
        Ok(Staging {
            device: h.device.handle(),
            buffer,
            memory,
            mapped,
            size,
        })
    }

    /// Keeps the buffer for the next uploads, once the GPU is done copying from it.
    pub fn give_back(self, h: &Handles) {
        if self.size > KEEP_STAGING {
            GpuImage::drop_staging(h, self.buffer, self.memory);
            return;
        }
        let mut kept = STAGING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(old) = kept.replace(self)
            && old.device == h.device.handle()
        {
            GpuImage::drop_staging(h, old.buffer, old.memory);
        }
    }
}

/// The uploads gathered since `gather_uploads`, taken: gathering stops and they go up with `record_gathered`.
pub struct Gathered(Option<Deferred>);

pub fn take_gathered() -> Gathered {
    Gathered(DEFERRED.with(|d| d.borrow_mut().take()))
}

impl Gathered {
    /// Gives the staging buffer back when nothing was gathered into it.
    fn nothing(self, h: &Handles) -> Option<Deferred> {
        let deferred = self.0?;
        if deferred.copies.is_empty() && deferred.layouts.is_empty() {
            if let Some(staging) = deferred.staging {
                staging.give_back(h);
            }
            return None;
        }
        Some(deferred)
    }
}

/// Records the gathered uploads at the start of `command`, before anything that samples the images. The staging
/// buffer returned must be given back once the GPU has run the command buffer.
pub fn record_gathered(
    h: &Handles,
    command: vk::CommandBuffer,
    gathered: Gathered,
) -> Result<Option<Staging>, ImageError> {
    let Some(mut deferred) = gathered.nothing(h) else {
        return Ok(None);
    };
    let staging = match deferred.staging.take() {
        Some(staging) => staging,
        None => Staging::take(h, 1)?,
    };
    record_copies(&h.device, command, staging.buffer, &deferred);
    // SAFETY: as in `record_copies`; makes the copies visible to the commands after them.
    unsafe {
        h.device.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)],
            &[],
            &[],
        );
    }
    Ok(Some(staging))
}

fn record_copies(
    device: &ash::Device,
    command: vk::CommandBuffer,
    buffer: vk::Buffer,
    deferred: &Deferred,
) {
    let layouts: Vec<vk::ImageMemoryBarrier> = deferred
        .layouts
        .iter()
        .map(|(image, range)| general_barrier(*image, *range))
        .collect();
    if !layouts.is_empty() {
        // SAFETY: recording into a command buffer being recorded; the images are alive.
        unsafe {
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &layouts,
            );
        }
    }
    let barrier = [vk::MemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)];
    for (i, (image, regions)) in deferred.copies.iter().enumerate() {
        // SAFETY: recording into a command buffer being recorded; the buffer and images are alive, and the
        // barrier orders copies to an image uploaded twice.
        unsafe {
            if i > 0 {
                device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &barrier,
                    &[],
                    &[],
                );
            }
            device.cmd_copy_buffer_to_image(command, buffer, *image, vk::ImageLayout::GENERAL, regions);
        }
    }
}

/// Sends the uploads gathered since `gather_uploads` in one submission, waits for it, and stops gathering.
pub fn flush_uploads(h: &Handles) -> Result<(), ImageError> {
    let Some(mut deferred) = take_gathered().nothing(h) else {
        return Ok(());
    };
    let staging = match deferred.staging.take() {
        Some(staging) => staging,
        None => Staging::take(h, 1)?,
    };
    let result = submit_on(h, |device, command| {
        record_copies(device, command, staging.buffer, &deferred)
    });
    staging.give_back(h);
    result
}

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("Vulkan call failed: {0}")]
    Vulkan(#[from] vk::Result),
    #[error("{0:?} images with these usages are not supported by the GPU")]
    Unsupported(vk::Format),
    #[error("no device-local memory type fits the image")]
    NoMemory,
    #[error("a multisampled image has no texels to copy")]
    Multisampled,
    #[error("subresource {mip}/{layer} is outside the image")]
    Subresource { mip: u32, layer: u32 },
    #[error("{0}")]
    Desc(#[from] super::desc::DescError),
}

pub struct GpuImage {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    /// How the memory was granted: device-local, or spilled to system memory the GPU reads over PCIe.
    pub grant: Grant,
    pub format: vk::Format,
    pub extent: [u32; 3],
    pub mips: u32,
    pub layers: u32,
    pub samples: u32,
    pub aspect: vk::ImageAspectFlags,
    /// The usages the image was made with: `supported_usage` may have dropped some the description asked for.
    pub usage: vk::ImageUsageFlags,
    /// Whether views of the image may take other formats of its class.
    pub mutable_format: bool,
}

fn usage_for(desc: &ResourceDesc, info: &Format) -> vk::ImageUsageFlags {
    let mut usage = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
    if !desc.has_flag(super::desc::DENY_SHADER_RESOURCE) {
        usage |= vk::ImageUsageFlags::SAMPLED;
    }
    if desc.has_flag(super::desc::ALLOW_RENDER_TARGET) {
        usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
    }
    if desc.has_flag(super::desc::ALLOW_DEPTH_STENCIL) || info.kind != Kind::Color {
        usage |= vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT;
    }
    if desc.has_flag(super::desc::ALLOW_UNORDERED_ACCESS) {
        usage |= vk::ImageUsageFlags::STORAGE;
    }
    usage
}

fn aspect_of(info: &Format, format: vk::Format) -> vk::ImageAspectFlags {
    match (info.kind, format) {
        (Kind::Color, _) => vk::ImageAspectFlags::COLOR,
        (_, vk::Format::D16_UNORM | vk::Format::D32_SFLOAT | vk::Format::X8_D24_UNORM_PACK32) => {
            vk::ImageAspectFlags::DEPTH
        }
        _ => vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
    }
}

/// The Vulkan format to store a depth-stencil texture in: the console's 24-bit depth falls back to 32-bit
/// floating point where the GPU has no D24.
fn storage_format(h: &Handles, info: &Format, usage: vk::ImageUsageFlags) -> vk::Format {
    if info.vulkan != vk::Format::D24_UNORM_S8_UINT {
        return info.vulkan;
    }
    // SAFETY: a pure query on the physical device the handles name.
    let supported = unsafe {
        h.instance
            .get_physical_device_image_format_properties(
                h.physical,
                info.vulkan,
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                usage,
                vk::ImageCreateFlags::empty(),
            )
            .is_ok()
    };
    if supported {
        info.vulkan
    } else {
        vk::Format::D32_SFLOAT_S8_UINT
    }
}

/// `usage`, less the uses the GPU cannot combine with `format`: for a color format a depth attachment first (typeless
/// formats ask for both), then storage, then color attachment; for a depth format storage, then color attachment.
/// Each use dropped is noted once.
fn supported_usage(
    h: &Handles,
    format: vk::Format,
    ty: vk::ImageType,
    flags: vk::ImageCreateFlags,
    usage: vk::ImageUsageFlags,
) -> Result<vk::ImageUsageFlags, ImageError> {
    let fits = |usage: vk::ImageUsageFlags| {
        // SAFETY: a pure query on the physical device the handles name.
        unsafe {
            h.instance
                .get_physical_device_image_format_properties(
                    h.physical,
                    format,
                    ty,
                    vk::ImageTiling::OPTIMAL,
                    usage,
                    flags,
                )
                .is_ok()
        }
    };
    let depth = matches!(
        format,
        vk::Format::D16_UNORM
            | vk::Format::D16_UNORM_S8_UINT
            | vk::Format::D24_UNORM_S8_UINT
            | vk::Format::X8_D24_UNORM_PACK32
            | vk::Format::D32_SFLOAT
            | vk::Format::D32_SFLOAT_S8_UINT
    );
    let order = if depth {
        [
            vk::ImageUsageFlags::STORAGE,
            vk::ImageUsageFlags::COLOR_ATTACHMENT,
            vk::ImageUsageFlags::empty(),
        ]
    } else {
        [
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            vk::ImageUsageFlags::STORAGE,
            vk::ImageUsageFlags::COLOR_ATTACHMENT,
        ]
    };
    let mut usage = usage;
    for drop in order {
        if fits(usage) {
            return Ok(usage);
        }
        if !drop.is_empty() && usage.contains(drop) {
            usage &= !drop;
            crate::com::note_once(format!(
                "{format:?} images cannot also be {drop:?} on this GPU: made without that use"
            ));
        }
    }
    if fits(usage) {
        Ok(usage)
    } else {
        Err(ImageError::Unsupported(format))
    }
}

impl GpuImage {
    /// A second handle on the same image and memory. Only one of the owners may `destroy` it, the last
    /// (`SharedImages`).
    pub(super) fn alias(&self) -> GpuImage {
        GpuImage {
            image: self.image,
            memory: self.memory,
            grant: self.grant,
            format: self.format,
            extent: self.extent,
            mips: self.mips,
            layers: self.layers,
            samples: self.samples,
            aspect: self.aspect,
            usage: self.usage,
            mutable_format: self.mutable_format,
        }
    }

    pub fn create(h: &Handles, desc: &ResourceDesc) -> Result<GpuImage, ImageError> {
        Self::create_with(h, desc, vk::ImageUsageFlags::empty())
    }

    /// `create`, with uses beyond those the description asks for (each dropped where the format lacks it), which
    /// change nothing else about the image: its memory is budgeted as the description's.
    pub fn create_with(
        h: &Handles,
        desc: &ResourceDesc,
        extra: vk::ImageUsageFlags,
    ) -> Result<GpuImage, ImageError> {
        desc.validate()?;
        let info = desc.image_format_info()?;
        let usage = usage_for(desc, info) | extra;
        let format = storage_format(h, info, usage);
        let layers = desc.array_size();
        let (ty, extent) = match desc.dimension {
            Dimension::Texture1D => (vk::ImageType::TYPE_1D, [desc.width as u32, 1, 1]),
            Dimension::Texture3D => (
                vk::ImageType::TYPE_3D,
                [desc.width as u32, desc.height, desc.depth()],
            ),
            _ => (vk::ImageType::TYPE_2D, [desc.width as u32, desc.height, 1]),
        };
        let mut flags = vk::ImageCreateFlags::empty();
        if info.typeless
            || info.vulkan != format
            || desc.has_flag(super::desc::ALLOW_UNORDERED_ACCESS)
        {
            flags |= vk::ImageCreateFlags::MUTABLE_FORMAT;
        }
        let fits = |flags: vk::ImageCreateFlags| {
            // SAFETY: a pure query on the physical device the handles name.
            unsafe {
                h.instance
                    .get_physical_device_image_format_properties(
                        h.physical,
                        format,
                        ty,
                        vk::ImageTiling::OPTIMAL,
                        usage,
                        flags,
                    )
                    .is_ok()
            }
        };
        // A descriptor may view the image as another format of its class (an sRGB image as UNORM).
        if info.kind == Kind::Color
            && !flags.contains(vk::ImageCreateFlags::MUTABLE_FORMAT)
            && fits(flags | vk::ImageCreateFlags::MUTABLE_FORMAT)
        {
            flags |= vk::ImageCreateFlags::MUTABLE_FORMAT;
        }
        if desc.dimension == Dimension::Texture2D && layers >= 6 {
            flags |= vk::ImageCreateFlags::CUBE_COMPATIBLE;
        }
        let usage = supported_usage(h, format, ty, flags, usage)?;
        let samples = vk::SampleCountFlags::from_raw(desc.sample_count.max(1));
        let create = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(ty)
            .format(format)
            .extent(vk::Extent3D {
                width: extent[0],
                height: extent[1],
                depth: extent[2],
            })
            .mip_levels(desc.mips())
            .array_layers(layers)
            .samples(samples)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: fresh objects, destroyed by `GpuImage::destroy`; on failure the ones made are destroyed here.
        unsafe {
            let _ = h
                .instance
                .get_physical_device_image_format_properties(
                    h.physical,
                    format,
                    ty,
                    vk::ImageTiling::OPTIMAL,
                    usage,
                    flags,
                )
                .map_err(|_| ImageError::Unsupported(format))?;
            let image = h.device.create_image(&create, None)?;
            let needs = h.device.get_image_memory_requirements(image);
            let class = if desc.has_flag(super::desc::ALLOW_RENDER_TARGET)
                || desc.has_flag(super::desc::ALLOW_DEPTH_STENCIL)
                || desc.has_flag(super::desc::ALLOW_UNORDERED_ACCESS)
                || info.kind != Kind::Color
            {
                Class::Target
            } else {
                Class::Texture
            };
            let grant = match h.budget.allocate(
                &h.device,
                &Request {
                    size: needs.size,
                    type_bits: needs.memory_type_bits,
                    class,
                    device_address: false,
                },
            ) {
                Ok(grant) => grant,
                Err(e) => {
                    h.device.destroy_image(image, None);
                    return Err(e.into());
                }
            };
            let memory = grant.memory;
            if let Err(e) = h.device.bind_image_memory(image, memory, 0) {
                h.device.destroy_image(image, None);
                h.device.free_memory(memory, None);
                h.budget.release(&grant);
                return Err(e.into());
            }
            let made = GpuImage {
                image,
                memory,
                grant,
                format,
                extent,
                mips: desc.mips(),
                layers,
                samples: desc.sample_count.max(1),
                aspect: aspect_of(info, format),
                usage,
                mutable_format: flags.contains(vk::ImageCreateFlags::MUTABLE_FORMAT),
            };
            if let Err(e) = made.to_general(h) {
                made.destroy(h);
                return Err(e);
            }
            Ok(made)
        }
    }

    /// Every descriptor reads the image in `GENERAL`, so that is the layout it lives in. While uploads are gathered
    /// the transition goes with them: a submission and a wait for each new image took a millisecond.
    fn to_general(&self, h: &Handles) -> Result<(), ImageError> {
        let gathered = DEFERRED.with(|d| {
            d.borrow_mut()
                .as_mut()
                .map(|d| d.layouts.push((self.image, self.range())))
                .is_some()
        });
        if gathered {
            return Ok(());
        }
        self.submit(h, |device, command| {
            let barrier = [general_barrier(self.image, self.range())];
            // SAFETY: recording into a command buffer `submit` made.
            unsafe {
                device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &barrier,
                );
            }
        })
    }

    fn range(&self) -> vk::ImageSubresourceRange {
        vk::ImageSubresourceRange::default()
            .aspect_mask(self.aspect)
            .level_count(self.mips)
            .layer_count(self.layers)
    }

    /// Records into a one-time command buffer on the handles' queue, and waits.
    fn submit(
        &self,
        h: &Handles,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) -> Result<(), ImageError> {
        submit_on(h, record)
    }

    fn check(&self, mip: u32, layer: u32) -> Result<(), ImageError> {
        if mip >= self.mips || layer >= self.layers {
            return Err(ImageError::Subresource { mip, layer });
        }
        Ok(())
    }

    fn mip_extent(&self, mip: u32) -> vk::Extent3D {
        vk::Extent3D {
            width: (self.extent[0] >> mip).max(1),
            height: (self.extent[1] >> mip).max(1),
            depth: (self.extent[2] >> mip).max(1),
        }
    }

    fn staging(
        h: &Handles,
        size: u64,
    ) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8), ImageError> {
        // SAFETY: a fresh host-visible buffer the caller destroys with `drop_staging`.
        unsafe {
            let buffer = h.device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )?;
            let needs = h.device.get_buffer_memory_requirements(buffer);
            let types = h.instance.get_physical_device_memory_properties(h.physical);
            let want =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let Some(kind) = (0..types.memory_type_count).find(|i| {
                needs.memory_type_bits & (1 << i) != 0
                    && types.memory_types[*i as usize]
                        .property_flags
                        .contains(want)
            }) else {
                h.device.destroy_buffer(buffer, None);
                return Err(ImageError::NoMemory);
            };
            let memory = h.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(kind),
                None,
            )?;
            h.device.bind_buffer_memory(buffer, memory, 0)?;
            let mapped = h
                .device
                .map_memory(memory, 0, size, vk::MemoryMapFlags::empty())?
                as *mut u8;
            Ok((buffer, memory, mapped))
        }
    }

    fn drop_staging(h: &Handles, buffer: vk::Buffer, memory: vk::DeviceMemory) {
        // SAFETY: the copy that used them has completed.
        unsafe {
            h.device.destroy_buffer(buffer, None);
            h.device.free_memory(memory, None);
        }
    }

    /// Writes one subresource from tightly packed rows of blocks, and waits for the copy.
    pub fn upload(&self, h: &Handles, mip: u32, layer: u32, rows: &[u8]) -> Result<(), ImageError> {
        self.check(mip, layer)?;
        if self.samples > 1 {
            return Ok(());
        }
        let (buffer, memory, mapped) = Self::staging(h, rows.len().max(1) as u64)?;
        // SAFETY: `mapped` is a mapping of at least `rows.len()` bytes.
        unsafe { std::ptr::copy_nonoverlapping(rows.as_ptr(), mapped, rows.len()) };
        let region = [vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(self.aspect)
                    .mip_level(mip)
                    .base_array_layer(layer)
                    .layer_count(1),
            )
            .image_extent(self.mip_extent(mip))];
        let result = self.submit(h, |device, command| {
            // SAFETY: recording into a command buffer `submit` made; the buffer and image are alive.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    command,
                    buffer,
                    self.image,
                    vk::ImageLayout::GENERAL,
                    &region,
                );
            }
        });
        Self::drop_staging(h, buffer, memory);
        result
    }

    /// Writes several subresources, each `(mip, layer, rows)` as `upload` takes it, with one staging buffer and one
    /// submission: a texture read from memory took a submission and a wait for every mip of every slice.
    pub fn upload_all(&self, h: &Handles, parts: &[(u32, u32, Vec<u8>)]) -> Result<(), ImageError> {
        if self.samples > 1 || parts.is_empty() {
            return Ok(());
        }
        let mut offsets = Vec::with_capacity(parts.len());
        let mut total = 0usize;
        for (mip, layer, rows) in parts {
            self.check(*mip, *layer)?;
            offsets.push(total);
            total = (total + rows.len()).next_multiple_of(ALIGN);
        }
        if self.defer(h, parts, total)? {
            return Ok(());
        }
        let (buffer, memory, mapped) = Self::staging(h, total.max(1) as u64)?;
        for ((_, _, rows), &at) in parts.iter().zip(&offsets) {
            // SAFETY: `mapped` is a mapping of `total` bytes and each part fits at its offset.
            unsafe { std::ptr::copy_nonoverlapping(rows.as_ptr(), mapped.add(at), rows.len()) };
        }
        let regions: Vec<vk::BufferImageCopy> = parts
            .iter()
            .zip(&offsets)
            .map(|((mip, layer, _), &at)| {
                vk::BufferImageCopy::default()
                    .buffer_offset(at as u64)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(self.aspect)
                            .mip_level(*mip)
                            .base_array_layer(*layer)
                            .layer_count(1),
                    )
                    .image_extent(self.mip_extent(*mip))
            })
            .collect();
        let result = self.submit(h, |device, command| {
            // SAFETY: recording into a command buffer `submit` made; the buffer and image are alive.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    command,
                    buffer,
                    self.image,
                    vk::ImageLayout::GENERAL,
                    &regions,
                );
            }
        });
        Self::drop_staging(h, buffer, memory);
        result
    }

    /// Adds the parts to this thread's deferred uploads when they are being gathered (`gather_uploads`); false
    /// when they are not, and the caller uploads them now.
    fn defer(
        &self,
        h: &Handles,
        parts: &[(u32, u32, Vec<u8>)],
        total: usize,
    ) -> Result<bool, ImageError> {
        // Room for every part at its aligned offset.
        let room = total + parts.len() * ALIGN;
        if room > DEFERRED_BYTES {
            return Ok(false);
        }
        let full = DEFERRED.with(|d| {
            d.borrow()
                .as_ref()
                .map(|d| !d.copies.is_empty() && d.len + room > DEFERRED_BYTES)
        });
        match full {
            None => return Ok(false),
            Some(true) => {
                flush_uploads(h)?;
                gather_uploads();
            }
            Some(false) => {}
        }
        let needs_staging = DEFERRED.with(|d| d.borrow().as_ref().is_some_and(|d| d.staging.is_none()));
        if needs_staging {
            let staging = Staging::take(h, DEFERRED_BYTES as u64)?;
            DEFERRED.with(|d| {
                if let Some(d) = d.borrow_mut().as_mut() {
                    d.staging = Some(staging);
                }
            });
        }
        DEFERRED.with(|d| {
            let mut d = d.borrow_mut();
            let d = d.as_mut().expect("gathering");
            let mapped = d.staging.as_ref().expect("taken above").mapped;
            let mut regions = Vec::with_capacity(parts.len());
            for (mip, layer, rows) in parts {
                let at = d.len;
                // SAFETY: the staging buffer holds `DEFERRED_BYTES`, past `at + rows.len()` (checked above), and
                // the GPU reads none of it until the gathered copies are recorded.
                unsafe { std::ptr::copy_nonoverlapping(rows.as_ptr(), mapped.add(at), rows.len()) };
                d.len = (at + rows.len()).next_multiple_of(ALIGN);
                regions.push(
                    vk::BufferImageCopy::default()
                        .buffer_offset(at as u64)
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(self.aspect)
                                .mip_level(*mip)
                                .base_array_layer(*layer)
                                .layer_count(1),
                        )
                        .image_extent(self.mip_extent(*mip)),
                );
            }
            d.copies.push((self.image, regions));
        });
        Ok(true)
    }

    /// Reads one subresource back as tightly packed rows of blocks; `bytes` is how many.
    pub fn download(
        &self,
        h: &Handles,
        mip: u32,
        layer: u32,
        bytes: usize,
    ) -> Result<Vec<u8>, ImageError> {
        self.check(mip, layer)?;
        if self.samples > 1 {
            return Err(ImageError::Multisampled);
        }
        let (buffer, memory, mapped) = Self::staging(h, bytes.max(1) as u64)?;
        let region = [vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(self.aspect)
                    .mip_level(mip)
                    .base_array_layer(layer)
                    .layer_count(1),
            )
            .image_extent(self.mip_extent(mip))];
        let result = self.submit(h, |device, command| {
            // SAFETY: as in `upload`.
            unsafe {
                device.cmd_copy_image_to_buffer(
                    command,
                    self.image,
                    vk::ImageLayout::GENERAL,
                    buffer,
                    &region,
                );
            }
        });
        // SAFETY: the copy completed and `mapped` covers `bytes`.
        let data = result.map(|()| unsafe { std::slice::from_raw_parts(mapped, bytes).to_vec() });
        Self::drop_staging(h, buffer, memory);
        data
    }

    /// Releases the image and its memory once the GPU is done with it.
    /// The caller promises no work still uses the image.
    pub fn destroy(self, h: &Handles) {
        crate::memory::reaper::reap(
            &h.device,
            crate::memory::reaper::Retired {
                views: Vec::new(),
                images: vec![self.image],
                buffers: Vec::new(),
                memory: vec![self.memory],
            },
        );
        h.budget.release(&self.grant);
    }

    /// Whether the image lives in device-local memory.
    pub fn device_local(&self) -> bool {
        self.grant.placement == Placement::DeviceLocal
    }
}

/// Records into a one-time command buffer on the handles' queue, and waits.
fn submit_on(
    h: &Handles,
    record: impl FnOnce(&ash::Device, vk::CommandBuffer),
) -> Result<(), ImageError> {
    let device = &h.device;
    // SAFETY: the pool, command buffer and fence are made and destroyed here; the queue is used under its
    // lock and waited on.
    unsafe {
        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(h.queue_family),
            None,
        )?;
        let result = (|| {
            let command = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )?[0];
            device.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            record(device, command);
            device.end_command_buffer(command)?;
            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let commands = [command];
            let submitted = {
                let _guard = h.queue_lock.lock().unwrap_or_else(|e| e.into_inner());
                device.queue_submit(
                    h.queue,
                    &[vk::SubmitInfo::default().command_buffers(&commands)],
                    fence,
                )
            };
            let waited = submitted.and_then(|()| device.wait_for_fences(&[fence], true, u64::MAX));
            device.destroy_fence(fence, None);
            waited
        })();
        device.destroy_command_pool(pool, None);
        result?;
    }
    Ok(())
}

fn general_barrier(
    image: vk::Image,
    range: vk::ImageSubresourceRange,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::GENERAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(range)
        .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
}
