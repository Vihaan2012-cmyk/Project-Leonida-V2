//! A device-local buffer copies pass through when Vulkan has no direct copy between two images: the depth of a
//! depth-stencil image into a depth-only one. One submission records at a time and each waits for its fence, so
//! the buffer is reused from one copy to the next behind a barrier.

use std::sync::Mutex;

use ash::vk;

use super::VkContext;

/// 3840 by 2160 32-bit depth values, the largest depth image the title copies, with room to spare.
pub const SIZE: u64 = 64 << 20;

struct Scratch {
    buffer: vk::Buffer,
}

static SCRATCH: Mutex<Option<Scratch>> = Mutex::new(None);

/// The scratch buffer of [`SIZE`] bytes, made on first use; `None` when it cannot be made.
pub fn buffer(ctx: &VkContext) -> Option<vk::Buffer> {
    let mut slot = SCRATCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(scratch) = &*slot {
        return Some(scratch.buffer);
    }
    let device = &ctx.device;
    // SAFETY: a new buffer and its memory on `device`, bound once and kept for the life of the process.
    let buffer = unsafe {
        let buffer = device
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(SIZE)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST),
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
        buffer
    };
    *slot = Some(Scratch { buffer });
    Some(buffer)
}
