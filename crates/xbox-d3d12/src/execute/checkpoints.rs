//! `LEONIDA_CHECKPOINTS=1`: with `VK_NV_device_diagnostic_checkpoints`, a checkpoint before every draw, dispatch
//! and copy names it (the pipeline it uses); when the device is lost, the checkpoints the GPU reached last are noted,
//! which says what the GPU was running when it stopped.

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
    LOADER.get().is_some()
}

/// A checkpoint before the next command recorded into `cb`.
pub fn mark(cb: vk::CommandBuffer, label: impl FnOnce() -> String) {
    let Some(loader) = LOADER.get() else {
        return;
    };
    let at = NEXT.fetch_add(1, Ordering::Relaxed) % RING;
    {
        let mut labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
        if labels.len() < RING {
            labels.resize(RING, String::new());
        }
        labels[at] = label();
    }
    // SAFETY: `cb` is recording; the marker is an index, never dereferenced by the driver.
    unsafe { loader.cmd_set_checkpoint(cb, (at + 1) as *const c_void) };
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
