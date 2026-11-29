//! `LEONIDA_CHECKPOINTS=1`: with `VK_NV_device_diagnostic_checkpoints`, a checkpoint before every draw, dispatch
//! and copy names it (the pipeline it uses); when the device is lost, the checkpoints the GPU reached last are noted,
//! which says what the GPU was running when it stopped. With `VK_AMD_buffer_marker` (NVIDIA has it too) the same
//! index is written into host memory where each command starts and once everything before it has finished, which
//! still reads back when the driver returns no checkpoints.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use ash::vk;

const RING: usize = 1 << 16;

static LOADER: OnceLock<ash::nv::device_diagnostic_checkpoints::Device> = OnceLock::new();
static LABELS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Whether the device is to be made with checkpoints.
pub fn requested() -> bool {
    std::env::var("LEONIDA_CHECKPOINTS").is_ok_and(|v| v == "1")
}

/// Loads the extension's functions for a device made with it.
pub fn install(instance: &ash::Instance, device: &ash::Device) {
    let _ = LOADER.set(ash::nv::device_diagnostic_checkpoints::Device::new(
        instance, device,
    ));
}

pub fn enabled() -> bool {
    LOADER.get().is_some() || MARKER.get().is_some()
}

struct Marker {
    loader: ash::amd::buffer_marker::Device,
    buffer: vk::Buffer,
    /// The mapped words: the last command started, the last before which everything finished.
    words: usize,
}

static MARKER: OnceLock<Marker> = OnceLock::new();

/// What each target view made shows: its resource, for the report on a lost device.
static VIEWS: Mutex<Option<std::collections::HashMap<u64, String>>> = Mutex::new(None);

/// Remembers what `view` shows, when checkpoints are on.
pub fn describe_view(view: vk::ImageView, what: impl FnOnce() -> String) {
    if !enabled() {
        return;
    }
    use ash::vk::Handle;
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let now = what();
    let map = views.get_or_insert_with(Default::default);
    match map.get_mut(&view.as_raw()) {
        Some(was) if !was.starts_with(&now) => *was = format!("{now}; earlier {was}"),
        Some(_) => {}
        None => {
            map.insert(view.as_raw(), now);
        }
    }
}

/// A label naming target views by what they show.
pub fn target_label(kind: &str, views: &[(&str, vk::ImageView, vk::Format, [u32; 2])]) -> String {
    use ash::vk::Handle;
    let known = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let parts: Vec<String> = views
        .iter()
        .map(|(role, view, format, extent)| {
            let what = known
                .as_ref()
                .and_then(|m| m.get(&view.as_raw()))
                .map_or("unknown resource", String::as_str);
            format!(
                "{role} {:#x} {format:?} {}x{} ({what})",
                view.as_raw(),
                extent[0],
                extent[1]
            )
        })
        .collect();
    format!("{kind}: {}", parts.join(", "))
}

/// Makes the host-visible words the GPU writes command indices into, for a device made with
/// `VK_AMD_buffer_marker`. They live as long as the process.
pub fn install_marker(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    device: &ash::Device,
) {
    // SAFETY: a buffer and memory of this device, bound and mapped once, never freed.
    let made = unsafe {
        (|| -> Result<Marker, vk::Result> {
            let buffer = device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(8)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )?;
            let needs = device.get_buffer_memory_requirements(buffer);
            let types = instance.get_physical_device_memory_properties(physical);
            let wanted =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let index = (0..types.memory_type_count)
                .find(|&i| {
                    needs.memory_type_bits & (1 << i) != 0
                        && types.memory_types[i as usize]
                            .property_flags
                            .contains(wanted)
                })
                .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)?;
            let memory = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(index),
                None,
            )?;
            device.bind_buffer_memory(buffer, memory, 0)?;
            let words = device.map_memory(memory, 0, 8, vk::MemoryMapFlags::empty())?;
            std::ptr::write_bytes(words.cast::<u8>(), 0, 8);
            Ok(Marker {
                loader: ash::amd::buffer_marker::Device::new(instance, device),
                buffer,
                words: words as usize,
            })
        })()
    };
    if let Ok(marker) = made {
        let _ = MARKER.set(marker);
    }
}

/// The commands between the last one before which everything finished and the last one started, after the
/// device was lost.
pub fn report_markers() -> Option<String> {
    let marker = MARKER.get()?;
    // SAFETY: the mapped, coherent words `install_marker` made; the GPU no longer runs.
    let (started, finished) = unsafe {
        let words = marker.words as *const u32;
        (words.read_volatile(), words.add(1).read_volatile())
    };
    let labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
    let name = |at: u32| {
        let at = (at as usize).wrapping_sub(1);
        labels.get(at).map_or("?", String::as_str).to_string()
    };
    let span = started.wrapping_sub(finished).min(12);
    let between: Vec<String> = (0..=span)
        .map(|i| {
            let at = finished.wrapping_add(i);
            format!("#{} {}", at.wrapping_sub(1), name(at))
        })
        .collect();
    Some(format!(
        "everything before #{} finished, #{} started: {}",
        finished.wrapping_sub(1),
        started.wrapping_sub(1),
        between.join("; ")
    ))
}

/// A checkpoint before the next command recorded into `cb`.
pub fn mark(cb: vk::CommandBuffer, label: impl FnOnce() -> String) {
    if !enabled() {
        return;
    }
    let at = NEXT.fetch_add(1, Ordering::Relaxed) % RING;
    {
        let mut labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
        if labels.len() < RING {
            labels.resize(RING, String::new());
        }
        labels[at] = label();
    }
    let value = (at + 1) as u32;
    if let Some(m) = MARKER.get() {
        // SAFETY: `cb` is recording; the buffer is the marker's own.
        unsafe {
            m.loader.cmd_write_buffer_marker(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                m.buffer,
                0,
                value,
            );
            m.loader.cmd_write_buffer_marker(
                cb,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                m.buffer,
                4,
                value,
            );
        }
    }
    if let Some(loader) = LOADER.get() {
        // SAFETY: `cb` is recording; the marker is an index, never dereferenced by the driver.
        unsafe { loader.cmd_set_checkpoint(cb, (at + 1) as *const c_void) };
    }
}

/// What the queue's last checkpoints name, after the device was lost.
pub fn report(queue: vk::Queue) -> Option<String> {
    let loader = LOADER.get()?;
    // SAFETY: a queue of the device the loader was made for.
    let count = unsafe { loader.get_queue_checkpoint_data_len(queue) };
    let mut data = vec![vk::CheckpointDataNV::default(); count];
    // SAFETY: as above; `data` has room for `count` entries.
    unsafe { loader.get_queue_checkpoint_data(queue, &mut data) };
    let labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
    let lines: Vec<String> = data
        .iter()
        .map(|c| {
            let at = (c.p_checkpoint_marker as usize).wrapping_sub(1);
            let label = labels.get(at).map_or("?", String::as_str);
            format!("{:?}: #{at} {label}", c.stage)
        })
        .collect();
    Some(lines.join("; "))
}

static FAULT: OnceLock<ash::ext::device_fault::Device> = OnceLock::new();

/// Loads `VK_EXT_device_fault` for a device made with it.
pub fn install_fault(instance: &ash::Instance, device: &ash::Device) {
    let _ = FAULT.set(ash::ext::device_fault::Device::new(instance, device));
}

/// What the driver says the lost device faulted on: its description and the addresses involved.
pub fn fault() -> Option<String> {
    let loader = FAULT.get()?;
    let get = loader.fp().get_device_fault_info_ext;
    let mut counts = vk::DeviceFaultCountsEXT::default();
    // SAFETY: a lost device of this loader; counts first, as the extension asks.
    let _ = unsafe { get(loader.device(), &mut counts, std::ptr::null_mut()) };
    let mut addresses =
        vec![vk::DeviceFaultAddressInfoEXT::default(); counts.address_info_count as usize];
    let mut vendors =
        vec![vk::DeviceFaultVendorInfoEXT::default(); counts.vendor_info_count as usize];
    counts.vendor_binary_size = 0;
    let mut info = vk::DeviceFaultInfoEXT {
        p_address_infos: addresses.as_mut_ptr(),
        p_vendor_infos: vendors.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: the arrays have the counts the first call gave.
    let _ = unsafe { get(loader.device(), &mut counts, &mut info) };
    let text = |chars: &[std::ffi::c_char]| {
        let bytes: Vec<u8> = chars
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let mut out = text(&info.description);
    for a in &addresses {
        out.push_str(&format!(
            "; {:?} at {:#x} (within {:#x})",
            a.address_type, a.reported_address, a.address_precision
        ));
    }
    for v in &vendors {
        out.push_str(&format!(
            "; vendor {}: {:#x} {:#x}",
            text(&v.description),
            v.vendor_fault_code,
            v.vendor_fault_data
        ));
    }
    Some(out)
}
