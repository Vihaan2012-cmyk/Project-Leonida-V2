//! The title's DXGI view of the display: `IDXGIDevice` (asked of the D3D12 device), its adapter and the adapter's
//! outputs. The title walks `GetAdapter`, `EnumOutputs(0)` and the output's display mode list to learn the refresh
//! rates the screen supports; the answers come from a [`DisplaySource`].
//!
//! Slots 0 to 7 of the device and adapter follow the PC order (`GetAdapter` 7, `EnumOutputs` 7, `GetDesc` 8). The
//! output's mode list is slot 21, measured: `(format, flags, count, modes)` with 32-byte entries, which is the PC
//! `DXGI_MODE_DESC1` layout. The title reads the word at `+8` of each entry, the refresh rate numerator, and
//! looks for 120.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use crate::com::{
    self, DXGI_ERROR_NOT_FOUND, E_INVALIDARG, E_POINTER, Kind, S_OK, add_ref, new_object,
    query_interface_for, release, state,
};
use crate::present::{AdapterDesc, DisplayTopology, OutputDesc, Presentation};

const DXGI_ERROR_MORE_DATA: u32 = 0x887A_0003;
const FORMAT_R8G8B8A8_UNORM: u32 = 28;
const MODE_ENTRY_SIZE: usize = 32;
/// The most refresh rates listed for an output.
const MAX_MODES: usize = 16;
const VTABLE_SLOTS: usize = 32;

/// One entry of an output's mode list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub numerator: u32,
    pub denominator: u32,
}

/// A mode the host's desktop supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMode {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}

/// Where the DXGI objects get their answers.
pub trait DisplaySource: Send + Sync {
    fn topology(&self) -> DisplayTopology;
    /// The mode list of output `index`.
    fn modes(&self, index: usize) -> Vec<DisplayMode>;
}

/// The mode list of an output: the host's refresh rates at the output's size (at any size when the host has none
/// there), or the output's own rate when the host cannot be asked. Rates ascend, one entry each.
pub fn modes_for(output: &OutputDesc, host: &[HostMode]) -> Vec<DisplayMode> {
    let mut rates: Vec<u32> = host
        .iter()
        .filter(|m| m.width == output.width && m.height == output.height)
        .map(|m| m.hz)
        .collect();
    if rates.is_empty() {
        rates = host.iter().map(|m| m.hz).collect();
    }
    if rates.is_empty() {
        rates.push(output.refresh_millihz.div_ceil(1000).max(1));
    }
    rates.retain(|hz| *hz > 1);
    rates.sort_unstable();
    rates.dedup();
    let skip = rates.len().saturating_sub(MAX_MODES);
    rates
        .into_iter()
        .skip(skip)
        .map(|hz| DisplayMode {
            width: output.width,
            height: output.height,
            numerator: hz,
            denominator: 1,
        })
        .collect()
}

/// The desktop's display modes.
#[cfg(windows)]
pub fn host_modes() -> Vec<HostMode> {
    use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, EnumDisplaySettingsW};
    let mut modes = Vec::new();
    for index in 0..4096u32 {
        // SAFETY: an all-zero DEVMODEW is valid; `dmSize` is set before the call as it requires.
        let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
        mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        // SAFETY: a null device name is the primary display; `mode` is writable.
        if unsafe { EnumDisplaySettingsW(std::ptr::null(), index, &mut mode) } == 0 {
            break;
        }
        let found = HostMode {
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            hz: mode.dmDisplayFrequency,
        };
        if !modes.contains(&found) {
            modes.push(found);
        }
    }
    modes
}

#[cfg(not(windows))]
pub fn host_modes() -> Vec<HostMode> {
    Vec::new()
}

fn cached_host_modes() -> &'static [HostMode] {
    static MODES: OnceLock<Vec<HostMode>> = OnceLock::new();
    MODES.get_or_init(host_modes)
}

/// A fixed topology; the modes are the output's own.
pub struct FixedDisplay {
    topology: DisplayTopology,
}

impl FixedDisplay {
    pub fn new(topology: DisplayTopology) -> FixedDisplay {
        FixedDisplay { topology }
    }
}

impl Default for FixedDisplay {
    fn default() -> FixedDisplay {
        FixedDisplay::new(DisplayTopology {
            adapter: AdapterDesc {
                name: "Leonida adapter".into(),
                vendor_id: 0,
                device_id: 0,
                dedicated_video_memory: 8 << 30,
            },
            outputs: vec![OutputDesc {
                name: "Leonida display".into(),
                width: 1920,
                height: 1080,
                refresh_millihz: 60_000,
                hdr: false,
            }],
        })
    }
}

impl DisplaySource for FixedDisplay {
    fn topology(&self) -> DisplayTopology {
        self.topology.clone()
    }

    fn modes(&self, index: usize) -> Vec<DisplayMode> {
        self.topology
            .outputs
            .get(index)
            .map(|o| modes_for(o, &[]))
            .unwrap_or_default()
    }
}

/// The presenter's topology (the Vulkan adapter, the window's size) with the host desktop's refresh rates.
pub struct PresentedDisplay {
    presentation: Arc<Presentation>,
    fallback: FixedDisplay,
}

impl PresentedDisplay {
    pub fn new(presentation: Arc<Presentation>) -> PresentedDisplay {
        PresentedDisplay {
            presentation,
            fallback: FixedDisplay::default(),
        }
    }
}

impl DisplaySource for PresentedDisplay {
    fn topology(&self) -> DisplayTopology {
        self.presentation
            .topology()
            .unwrap_or_else(|| self.fallback.topology())
    }

    fn modes(&self, index: usize) -> Vec<DisplayMode> {
        self.topology()
            .outputs
            .get(index)
            .map(|o| modes_for(o, cached_host_modes()))
            .unwrap_or_default()
    }
}

struct DxgiDevice {
    display: Arc<dyn DisplaySource>,
    frame_latency: AtomicU32,
}

struct DxgiAdapter {
    display: Arc<dyn DisplaySource>,
}

struct DxgiOutput {
    display: Arc<dyn DisplaySource>,
    index: usize,
}

/// An `IDXGIDevice` for the title, with one reference for the caller.
pub fn new_dxgi_device(display: Arc<dyn DisplaySource>) -> *mut c_void {
    static TABLE: OnceLock<usize> = OnceLock::new();
    let table = *TABLE.get_or_init(|| {
        com::build_vtable(
            VTABLE_SLOTS,
            &[
                (0, f_device_qi as *const () as usize),
                (1, add_ref as *const () as usize),
                (2, release as *const () as usize),
                (3, f_set_private as *const () as usize),
                (4, f_set_private as *const () as usize),
                (5, f_get_private as *const () as usize),
                (7, f_get_adapter as *const () as usize),
                (12, f_set_frame_latency as *const () as usize),
                (13, f_get_frame_latency as *const () as usize),
            ],
        ) as usize
    });
    new_object(
        Kind::DxgiDevice,
        table as *const usize,
        DxgiDevice {
            display,
            frame_latency: AtomicU32::new(3),
        },
    ) as *mut c_void
}

fn new_adapter(display: Arc<dyn DisplaySource>) -> *mut c_void {
    static TABLE: OnceLock<usize> = OnceLock::new();
    let table = *TABLE.get_or_init(|| {
        com::build_vtable(
            VTABLE_SLOTS,
            &[
                (0, f_adapter_qi as *const () as usize),
                (1, add_ref as *const () as usize),
                (2, release as *const () as usize),
                (3, f_set_private as *const () as usize),
                (4, f_set_private as *const () as usize),
                (5, f_get_private as *const () as usize),
                (7, f_enum_outputs as *const () as usize),
                (8, f_adapter_desc as *const () as usize),
            ],
        ) as usize
    });
    new_object(
        Kind::DxgiAdapter,
        table as *const usize,
        DxgiAdapter { display },
    ) as *mut c_void
}

fn new_output(display: Arc<dyn DisplaySource>, index: usize) -> *mut c_void {
    static TABLE: OnceLock<usize> = OnceLock::new();
    let table = *TABLE.get_or_init(|| {
        com::build_vtable(
            VTABLE_SLOTS,
            &[
                (0, f_output_qi as *const () as usize),
                (1, add_ref as *const () as usize),
                (2, release as *const () as usize),
                (3, f_set_private as *const () as usize),
                (4, f_set_private as *const () as usize),
                (5, f_get_private as *const () as usize),
                (21, f_display_mode_list as *const () as usize),
            ],
        ) as usize
    });
    new_object(
        Kind::DxgiOutput,
        table as *const usize,
        DxgiOutput { display, index },
    ) as *mut c_void
}

unsafe extern "win64" fn f_device_qi(
    this: *mut c_void,
    riid: *const u8,
    out: *mut *mut c_void,
) -> u32 {
    // SAFETY: a DXGI device of this layer; COM arguments.
    unsafe { query_interface_for(Kind::DxgiDevice, this, riid, out) }
}

unsafe extern "win64" fn f_adapter_qi(
    this: *mut c_void,
    riid: *const u8,
    out: *mut *mut c_void,
) -> u32 {
    // SAFETY: a DXGI adapter of this layer; COM arguments.
    unsafe { query_interface_for(Kind::DxgiAdapter, this, riid, out) }
}

unsafe extern "win64" fn f_output_qi(
    this: *mut c_void,
    riid: *const u8,
    out: *mut *mut c_void,
) -> u32 {
    // SAFETY: a DXGI output of this layer; COM arguments.
    unsafe { query_interface_for(Kind::DxgiOutput, this, riid, out) }
}

/// `SetPrivateData` and `SetPrivateDataInterface`: accepted, not stored.
unsafe extern "win64" fn f_set_private(
    _this: *mut c_void,
    _guid: *const u8,
    _size: u32,
    _data: *const c_void,
) -> u32 {
    S_OK
}

unsafe extern "win64" fn f_get_private(
    _this: *mut c_void,
    _guid: *const u8,
    size: *mut u32,
    _data: *mut c_void,
) -> u32 {
    if !size.is_null() {
        // SAFETY: `size` is writable when not null.
        unsafe { *size = 0 };
    }
    DXGI_ERROR_NOT_FOUND
}

unsafe extern "win64" fn f_get_adapter(this: *mut c_void, out: *mut *mut c_void) -> u32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a DXGI device of this layer; `out` is writable.
    unsafe {
        let device = state::<DxgiDevice>(this);
        *out = new_adapter(device.display.clone());
    }
    S_OK
}

unsafe extern "win64" fn f_set_frame_latency(this: *mut c_void, latency: u32) -> u32 {
    if latency == 0 || latency > 16 {
        return E_INVALIDARG;
    }
    // SAFETY: a DXGI device of this layer.
    unsafe { state::<DxgiDevice>(this) }
        .frame_latency
        .store(latency, Ordering::Relaxed);
    S_OK
}

unsafe extern "win64" fn f_get_frame_latency(this: *mut c_void, out: *mut u32) -> u32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a DXGI device of this layer; `out` is writable.
    unsafe {
        *out = state::<DxgiDevice>(this)
            .frame_latency
            .load(Ordering::Relaxed)
    };
    S_OK
}

unsafe extern "win64" fn f_enum_outputs(
    this: *mut c_void,
    index: u32,
    out: *mut *mut c_void,
) -> u32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a DXGI adapter of this layer; `out` is writable.
    unsafe {
        *out = std::ptr::null_mut();
        let display = &state::<DxgiAdapter>(this).display;
        if display.topology().enum_outputs(index as usize).is_none() {
            return DXGI_ERROR_NOT_FOUND;
        }
        *out = new_output(display.clone(), index as usize);
    }
    S_OK
}

/// `DXGI_ADAPTER_DESC`, 304 bytes: 128 UTF-16 units of name, vendor, device, sub-system, revision, then the video,
/// system and shared memory sizes and the LUID.
const ADAPTER_DESC_SIZE: usize = 304;

unsafe extern "win64" fn f_adapter_desc(this: *mut c_void, desc: *mut u8) -> u32 {
    if desc.is_null() {
        return E_POINTER;
    }
    // SAFETY: a DXGI adapter of this layer.
    let adapter = unsafe { state::<DxgiAdapter>(this) }
        .display
        .topology()
        .adapter;
    let mut bytes = [0u8; ADAPTER_DESC_SIZE];
    for (i, unit) in adapter.name.encode_utf16().take(127).enumerate() {
        bytes[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    bytes[256..260].copy_from_slice(&adapter.vendor_id.to_le_bytes());
    bytes[260..264].copy_from_slice(&adapter.device_id.to_le_bytes());
    bytes[272..280].copy_from_slice(&adapter.dedicated_video_memory.to_le_bytes());
    // SAFETY: `desc` has room for a `DXGI_ADAPTER_DESC`.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), desc, ADAPTER_DESC_SIZE) };
    S_OK
}

/// `(format, flags, count, modes)`: with null `modes` the count is written; otherwise at most `*count` entries
/// are, and `DXGI_ERROR_MORE_DATA` says there are more. Every format is served the same modes.
unsafe extern "win64" fn f_display_mode_list(
    this: *mut c_void,
    format: u32,
    _flags: u32,
    count: *mut u32,
    modes: *mut u8,
) -> u32 {
    if count.is_null() {
        return E_POINTER;
    }
    // SAFETY: a DXGI output of this layer.
    let output = unsafe { state::<DxgiOutput>(this) };
    let list = output.display.modes(output.index);
    // SAFETY: `count` is writable, checked above.
    let asked = unsafe { *count } as usize;
    if modes.is_null() {
        // SAFETY: as above.
        unsafe { *count = list.len() as u32 };
        return S_OK;
    }
    let written = list.len().min(asked);
    let format = if format == 0 {
        FORMAT_R8G8B8A8_UNORM
    } else {
        format
    };
    for (i, mode) in list.iter().take(written).enumerate() {
        let words = [
            mode.width,
            mode.height,
            mode.numerator,
            mode.denominator,
            format,
            0,
            0,
            0,
        ];
        // SAFETY: the caller's buffer holds `*count` entries of 32 bytes and `i < *count`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                words.as_ptr() as *const u8,
                modes.add(i * MODE_ENTRY_SIZE),
                MODE_ENTRY_SIZE,
            );
        }
    }
    // SAFETY: `count` is writable.
    unsafe { *count = written as u32 };
    if written < list.len() {
        DXGI_ERROR_MORE_DATA
    } else {
        S_OK
    }
}

#[cfg(test)]
mod tests;
