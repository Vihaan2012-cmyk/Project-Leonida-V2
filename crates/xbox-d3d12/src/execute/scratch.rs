//! A device-local buffer work passes through when Vulkan cannot take the title's data as it is: the depth of a
//! depth-stencil image copied into a depth-only one, and the records of an indirect mesh dispatch, clamped to the
//! group counts Vulkan allows. One submission records at a time and each waits for its fence; within one, the
//! argument copies take turns round a ring behind barriers.

use std::sync::Mutex;

use ash::vk;

use super::VkContext;

/// 3840 by 2160 32-bit depth values, the largest depth image the title copies, with room to spare, then the ring.
pub const SIZE: u64 = 64 << 20;
const RING_AT: u64 = 48 << 20;
const RING_LEN: u64 = SIZE - RING_AT;

/// Zeroes a mesh dispatch record whose group counts D3D12 and Vulkan do not allow (above 65,535 in a dimension or
/// 2^22 in all): written by a compute pass that was left out, or never, its counts are whatever the memory held,
/// and the GPU ran past its timeout on them and the device was lost.
const CLAMP_WGSL: &str = r"
struct Params {
    base: u32,
    count: u32,
    stride: u32,
    pad: u32,
}

var<immediate> p: Params;

@group(0) @binding(0) var<storage, read_write> words: array<u32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= p.count {
        return;
    }
    let at = p.base + id.x * p.stride;
    let x = words[at];
    let y = words[at + 1u];
    let z = words[at + 2u];
    var fits = x <= 65535u && y <= 65535u && z <= 65535u;
    if fits {
        let xy = x * y;
        fits = xy <= 4194304u && (xy == 0u || z <= 4194304u / xy);
    }
    if !fits {
        words[at] = 0u;
        words[at + 1u] = 0u;
        words[at + 2u] = 0u;
    }
}
";

/// The kernel's layout has the push range of the pipelines' shared layout (every stage, the whole block), so the
/// two are compatible for push constants and what a draw pushed stays in the command buffer across the kernel.
const PUSH_STAGES: vk::ShaderStageFlags = vk::ShaderStageFlags::ALL;
const PUSH_BYTES: u32 = shader_translate::PUSH_WORDS * 4;

struct Clamp {
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    set: vk::DescriptorSet,
}

struct Scratch {
    buffer: vk::Buffer,
    clamp: Option<Clamp>,
    cursor: u64,
}

static SCRATCH: Mutex<Option<Scratch>> = Mutex::new(None);

fn made(ctx: &VkContext) -> Option<vk::Buffer> {
    let device = &ctx.device;
    // SAFETY: a new buffer and its memory on `device`, bound once and kept for the life of the process.
    unsafe {
        let buffer = device
            .create_buffer(
                &vk::BufferCreateInfo::default().size(SIZE).usage(
                    vk::BufferUsageFlags::TRANSFER_SRC
                        | vk::BufferUsageFlags::TRANSFER_DST
                        | vk::BufferUsageFlags::STORAGE_BUFFER
                        | vk::BufferUsageFlags::INDIRECT_BUFFER,
                ),
                None,
            )
            .ok()?;
        let needs = device.get_buffer_memory_requirements(buffer);
        let memory = &ctx.memory;
        let index = (0..memory.memory_type_count).find(|&i| {
            needs.memory_type_bits & (1 << i) != 0
                && memory.memory_types[i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })?;
        let allocated = device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(index),
                None,
            )
            .ok()?;
        device.bind_buffer_memory(buffer, allocated, 0).ok()?;
        Some(buffer)
    }
}

fn clamp_spirv() -> Option<Vec<u32>> {
    let module = naga::front::wgsl::parse_str(CLAMP_WGSL).ok()?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .ok()?;
    let pipeline = naga::back::spv::PipelineOptions {
        shader_stage: naga::ShaderStage::Compute,
        entry_point: "main".into(),
    };
    let options = naga::back::spv::Options {
        lang_version: (1, 3),
        ..Default::default()
    };
    naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline)).ok()
}

fn clamp_made(ctx: &VkContext, buffer: vk::Buffer) -> Option<Clamp> {
    let words = clamp_spirv()?;
    let device = &ctx.device;
    // SAFETY: new objects on `device`, kept for the life of the process; the create infos outlive the calls.
    unsafe {
        let binding = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let set_layout = device
            .create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
                None,
            )
            .ok()?;
        let push = [vk::PushConstantRange::default()
            .stage_flags(PUSH_STAGES)
            .size(PUSH_BYTES)];
        let set_layouts = [set_layout];
        let layout = device
            .create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push),
                None,
            )
            .ok()?;
        let module = device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
            .ok()?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let created = device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout)],
            None,
        );
        device.destroy_shader_module(module, None);
        let pipeline = created.ok()?[0];
        let sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)];
        let pool = device
            .create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )
            .ok()?;
        let set = device
            .allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&set_layouts),
            )
            .ok()?[0];
        let info = [vk::DescriptorBufferInfo::default()
            .buffer(buffer)
            .offset(RING_AT)
            .range(RING_LEN)];
        device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&info)],
            &[],
        );
        Some(Clamp {
            layout,
            pipeline,
            set,
        })
    }
}

/// The scratch buffer of [`SIZE`] bytes, made on first use; `None` when it cannot be made.
pub fn buffer(ctx: &VkContext) -> Option<vk::Buffer> {
    let mut slot = SCRATCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_none() {
        *slot = Some(Scratch {
            buffer: made(ctx)?,
            clamp: None,
            cursor: 0,
        });
    }
    slot.as_ref().map(|s| s.buffer)
}

fn barrier(
    ctx: &VkContext,
    cb: vk::CommandBuffer,
    from: (vk::PipelineStageFlags2, vk::AccessFlags2),
    to: (vk::PipelineStageFlags2, vk::AccessFlags2),
) {
    let barriers = [vk::MemoryBarrier2::default()
        .src_stage_mask(from.0)
        .src_access_mask(from.1)
        .dst_stage_mask(to.0)
        .dst_access_mask(to.1)];
    // SAFETY: `cb` is recording outside a rendering scope; the barrier borrows live data.
    unsafe {
        ctx.device.cmd_pipeline_barrier2(
            cb,
            &vk::DependencyInfo::default().memory_barriers(&barriers),
        )
    };
}

/// Copies the `max` records of an indirect mesh dispatch at `args` in `source`, `stride` bytes apart, into the
/// scratch ring and zeroes those whose counts Vulkan does not allow; returns the buffer and offset to dispatch
/// from. Records commands on `cb`, which must be outside a rendering scope, and binds a compute pipeline and
/// descriptor set of its own, and writes the first four words of the push block: the caller binds and pushes its own
/// again. `None` when the records do not fit the ring or the
/// kernel could not be made; the caller then dispatches from `args` as it is.
pub fn clamp_mesh_records(
    ctx: &VkContext,
    cb: vk::CommandBuffer,
    source: vk::Buffer,
    args: u64,
    stride: u32,
    max: u32,
) -> Option<(vk::Buffer, u64)> {
    if max == 0 || !stride.is_multiple_of(4) || !args.is_multiple_of(4) {
        return None;
    }
    let bytes = u64::from(max - 1) * u64::from(stride) + 12;
    if bytes > RING_LEN / 4 {
        return None;
    }
    buffer(ctx)?;
    let mut slot = SCRATCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let scratch = slot.as_mut()?;
    if scratch.clamp.is_none() {
        scratch.clamp = clamp_made(ctx, scratch.buffer);
    }
    let clamp = scratch.clamp.as_ref()?;
    if scratch.cursor + bytes > RING_LEN {
        scratch.cursor = 0;
    }
    let at = scratch.cursor;
    scratch.cursor = (at + bytes).next_multiple_of(256);
    let target = RING_AT + at;
    let device = &ctx.device;
    barrier(
        ctx,
        cb,
        (
            vk::PipelineStageFlags2::ALL_COMMANDS,
            vk::AccessFlags2::MEMORY_WRITE | vk::AccessFlags2::MEMORY_READ,
        ),
        (
            vk::PipelineStageFlags2::ALL_TRANSFER,
            vk::AccessFlags2::TRANSFER_READ | vk::AccessFlags2::TRANSFER_WRITE,
        ),
    );
    let region = vk::BufferCopy::default()
        .src_offset(args)
        .dst_offset(target)
        .size(bytes);
    let params = [(at / 4) as u32, max, stride / 4, 0];
    let push: Vec<u8> = params.iter().flat_map(|w| w.to_le_bytes()).collect();
    // SAFETY: `cb` is recording outside a rendering scope; the copy stays inside both buffers, and the kernel's
    // descriptor set names the ring, which the push constants index within.
    unsafe {
        device.cmd_copy_buffer(cb, source, scratch.buffer, &[region]);
        barrier(
            ctx,
            cb,
            (
                vk::PipelineStageFlags2::ALL_TRANSFER,
                vk::AccessFlags2::TRANSFER_WRITE,
            ),
            (
                vk::PipelineStageFlags2::COMPUTE_SHADER,
                vk::AccessFlags2::SHADER_STORAGE_READ | vk::AccessFlags2::SHADER_STORAGE_WRITE,
            ),
        );
        device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, clamp.pipeline);
        device.cmd_bind_descriptor_sets(
            cb,
            vk::PipelineBindPoint::COMPUTE,
            clamp.layout,
            0,
            &[clamp.set],
            &[],
        );
        device.cmd_push_constants(cb, clamp.layout, PUSH_STAGES, 0, &push);
        device.cmd_dispatch(cb, max.div_ceil(64), 1, 1);
        barrier(
            ctx,
            cb,
            (
                vk::PipelineStageFlags2::COMPUTE_SHADER,
                vk::AccessFlags2::SHADER_STORAGE_WRITE,
            ),
            (
                vk::PipelineStageFlags2::DRAW_INDIRECT,
                vk::AccessFlags2::INDIRECT_COMMAND_READ,
            ),
        );
    }
    Some((scratch.buffer, target))
}

/// Host-visible bytes the records of profiled indirect mesh dispatches are copied to (`LEONIDA_GPU_PROFILE`), with
/// what each copy was: the pipeline's label, where its records start, how many and how far apart.
struct Readback {
    buffer: vk::Buffer,
    ptr: usize,
    cursor: u64,
    copies: Vec<(String, u64, u32, u32)>,
}

const READBACK: u64 = 1 << 20;

static READBACKS: Mutex<Option<Readback>> = Mutex::new(None);

fn readback_made(ctx: &VkContext) -> Option<Readback> {
    let device = &ctx.device;
    // SAFETY: a new buffer and its memory on `device`, mapped and kept for the life of the process.
    unsafe {
        let buffer = device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(READBACK)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )
            .ok()?;
        let needs = device.get_buffer_memory_requirements(buffer);
        let memory = &ctx.memory;
        let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let index = (0..memory.memory_type_count).find(|&i| {
            needs.memory_type_bits & (1 << i) != 0
                && memory.memory_types[i as usize]
                    .property_flags
                    .contains(want)
        })?;
        let allocated = device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(index),
                None,
            )
            .ok()?;
        device.bind_buffer_memory(buffer, allocated, 0).ok()?;
        let ptr = device
            .map_memory(allocated, 0, READBACK, vk::MemoryMapFlags::empty())
            .ok()? as usize;
        Some(Readback {
            buffer,
            ptr,
            cursor: 0,
            copies: Vec::new(),
        })
    }
}

/// Copies the `max` records of an indirect mesh dispatch at `offset` in `source` (after it ran) to host memory, to
/// be read by `report_readbacks` once the submission is done. Records commands on `cb` outside a rendering scope.
pub fn read_back_records(
    ctx: &VkContext,
    cb: vk::CommandBuffer,
    label: String,
    (source, offset): (vk::Buffer, u64),
    stride: u32,
    max: u32,
) {
    if max == 0 {
        return;
    }
    let bytes = u64::from(max - 1) * u64::from(stride) + 12;
    let mut slot = READBACKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_none() {
        *slot = readback_made(ctx);
    }
    let Some(r) = slot.as_mut() else {
        return;
    };
    if r.cursor + bytes > READBACK {
        return;
    }
    let at = r.cursor;
    r.cursor = (at + bytes).next_multiple_of(16);
    r.copies.push((label, at, max, stride));
    barrier(
        ctx,
        cb,
        (
            vk::PipelineStageFlags2::ALL_COMMANDS,
            vk::AccessFlags2::MEMORY_WRITE,
        ),
        (
            vk::PipelineStageFlags2::ALL_TRANSFER,
            vk::AccessFlags2::TRANSFER_READ,
        ),
    );
    let region = vk::BufferCopy::default()
        .src_offset(offset)
        .dst_offset(at)
        .size(bytes);
    // SAFETY: `cb` is recording outside a rendering scope; the copy stays inside both buffers.
    unsafe { ctx.device.cmd_copy_buffer(cb, source, r.buffer, &[region]) };
}

/// The group counts the records copied since the last call held, by pipeline: calls, the most groups one record
/// asked for and the groups in all. Call once the submission that copied them is done.
pub fn report_readbacks() -> Vec<(String, u32, u64, u64)> {
    let mut slot = READBACKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(r) = slot.as_mut() else {
        return Vec::new();
    };
    let mut out: Vec<(String, u32, u64, u64)> = Vec::new();
    let mut probes = 0;
    for (label, at, max, stride) in r.copies.drain(..) {
        if label.starts_with("probe") {
            // SAFETY: the mapping holds `READBACK` bytes and the copy that wrote these 32 finished.
            let words =
                unsafe { std::slice::from_raw_parts((r.ptr + at as usize) as *const u32, 8) };
            if probes < 6 {
                crate::com::note(format!("{label}: the GPU saw {words:08x?}"));
            }
            probes += 1;
            continue;
        }
        let mut most = 0u64;
        let mut all = 0u64;
        for i in 0..u64::from(max) {
            let base = at + i * u64::from(stride);
            // SAFETY: the mapping holds `READBACK` bytes and the copy that wrote these finished.
            let words =
                unsafe { std::slice::from_raw_parts((r.ptr + base as usize) as *const u32, 3) };
            let groups = u64::from(words[0]) * u64::from(words[1]) * u64::from(words[2]);
            most = most.max(groups);
            all += groups;
        }
        match out.iter_mut().find(|o| o.0 == label) {
            Some(o) => {
                o.1 += 1;
                o.2 = o.2.max(most);
                o.3 += all;
            }
            None => out.push((label, 1, most, all)),
        }
    }
    r.cursor = 0;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clamp_kernel_compiles() {
        assert!(clamp_spirv().is_some_and(|w| !w.is_empty()));
    }
}
