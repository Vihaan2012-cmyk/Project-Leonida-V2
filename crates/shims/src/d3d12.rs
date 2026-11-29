//! The console graphics entry point: `D3D12XboxCreateDevice` creates the assembled device of the `xbox-d3d12` crate
//! (one Vulkan device behind every part: replay, pipelines, memory, descriptors, presentation). Methods and
//! interfaces that crate does not know are noted in the trace, by interface, slot and method name from
//! `d3d12_slots.txt`, with the caller's address, and fail with `E_NOTIMPL`.
//!
//! The entry point's shape, `(adapter, params, riid, out)` with a 24-word parameter block, was measured in the
//! executable, not documented. `D3D12SerializeVersionedRootSignature` is the public function; the arguments of
//! `D3D12ConfigureVirtualMemoryX` are not known, so it succeeds and records what it was given.

use std::ffi::c_void;

use config::{AspectMode, PipelineNotReady, WindowMode};
use xbox_d3d12::assembly::{
    self, AssemblyConfig, InputEvent, Output, PipelinesSeen, WindowOptionsConfig,
};
use xbox_d3d12::compile_queue::DrawPolicy;
use xbox_d3d12::present::ScaleMode;

use crate::gameinput::config::MouseButton;
use crate::gameinput::{RawInput, submit_input};
use crate::trace::{image_offset, note};
use crate::{Shim, fidelityfx, presentation};

fn trace_note(text: String) {
    note(text);
}

fn forward_motion(dx: i32, dy: i32) {
    submit_input(RawInput::MouseMove { dx, dy });
}

fn forward_input(event: InputEvent) {
    let button = |b: xbox_d3d12::assembly::MouseButton| match b {
        xbox_d3d12::assembly::MouseButton::Left => MouseButton::Left,
        xbox_d3d12::assembly::MouseButton::Right => MouseButton::Right,
        xbox_d3d12::assembly::MouseButton::Middle => MouseButton::Middle,
        xbox_d3d12::assembly::MouseButton::X1 => MouseButton::X1,
        xbox_d3d12::assembly::MouseButton::X2 => MouseButton::X2,
    };
    submit_input(match event {
        InputEvent::Key {
            virtual_key,
            scan_code,
            down,
        } => RawInput::Key {
            virtual_key,
            scan_code,
            down,
        },
        InputEvent::MouseMove { dx, dy } => RawInput::MouseMove { dx, dy },
        InputEvent::MouseButton { button: b, down } => RawInput::MouseButton {
            button: button(b),
            down,
        },
        InputEvent::MouseWheel { dx, dy } => RawInput::MouseWheel { dx, dy },
        InputEvent::Focus(focus) => RawInput::Focus(focus),
    });
}

/// The window and presenter the player chose (`presentation::get()`), as the assembly takes them.
pub fn assembly_config() -> AssemblyConfig {
    let chosen = presentation::get();
    let graphics = &chosen.graphics;
    let mut config = AssemblyConfig::windowed();
    config.frame_limit = chosen.frame_limit;
    config.output = Output::Window(WindowOptionsConfig {
        size: (graphics.window_width.max(1), graphics.window_height.max(1)),
        borderless: graphics.window_mode != WindowMode::Windowed,
        ..WindowOptionsConfig::default()
    });
    config.present.prefer_hdr = graphics.hdr;
    config.present.scale = match graphics.aspect_mode {
        AspectMode::Stretch => ScaleMode::Stretch,
        AspectMode::Letterbox | AspectMode::Native => ScaleMode::Fit,
    };
    config.draw_policy = match graphics.pipeline_not_ready {
        PipelineNotReady::Wait => DrawPolicy::Wait,
        PipelineNotReady::Skip => DrawPolicy::Skip,
    };
    let output = crate::loader::output_dir();
    xbox_d3d12::pipeline::shaders::set_disk_cache(output.join("translations"));
    crate::bvh_builder::for_the_game();
    config
        .pipeline_cache
        .get_or_insert_with(|| output.join("game-pipelines.cache"));
    if config.pipelines_seen.is_none() {
        config.pipelines_seen = Some(PipelinesSeen::beside(output.join("pipelines-seen")));
    }
    config
}

/// The game's own tile logo from its folder (`xbs_logo_150.png`, the package's store art), as RGBA8, for the
/// window icon. Read where the game is; nothing of it is kept.
fn game_icon(dir: &std::path::Path) -> Option<(Vec<u8>, u32, u32)> {
    let bytes = std::fs::read(dir.join("xbs_logo_150.png")).ok()?;
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buffer).ok()?;
    let pixels = &buffer[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .chunks_exact(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((rgba, frame.width, frame.height))
}

/// Stops recording the pipelines the game creates and writes the pipeline cache, so the next start finds them
/// built. Safe to call more than once; the game may exit without releasing its device.
pub fn shutdown() {
    if let Some(assembly) = assembly::current() {
        assembly.pipeline_service.shutdown();
    }
}

/// Builds the assembled device (and with it the address space the `XMem*` shims report to) before the game
/// allocates. `leonida run` may call it early; `D3D12XboxCreateDevice` calls it when nobody did.
pub fn prepare() -> Result<(), xbox_d3d12::assembly::AssemblyError> {
    if let Some((rgba, width, height)) = crate::loader::game_dir().and_then(|dir| game_icon(&dir)) {
        xbox_d3d12::present::window::set_icon(rgba, width, height);
    }
    xbox_d3d12::com::set_trace(trace_note);
    xbox_d3d12::com::set_address_format(image_offset);
    assembly::set_input_sink(forward_input);
    assembly::set_motion_sink(forward_motion);
    assembly::set_frame_limit(presentation::get().frame_limit);
    #[cfg(windows)]
    assembly::set_heap_allocator(Some(crate::xmem::title_heap_allocator()));
    assembly::init(assembly_config()).map(|_| ())
}

/// # Safety
/// The measured console shape: `params` points at 24 readable words or is null, `riid` at an IID, `out` is
/// writable or null.
unsafe extern "win64" fn create_device(
    _adapter: *mut c_void,
    params: *const u32,
    riid: *const u8,
    out: *mut *mut c_void,
) -> u32 {
    if let Err(e) = prepare() {
        note(format!("the assembled device could not be built: {e}"));
        return 0x887A_0004;
    }
    // SAFETY: as the caller promises.
    let result = unsafe { assembly::create_assembled_device(params, riid, out) };
    if result == 0 {
        connect_services();
    }
    result
}

/// DXGI formats the upscaler's host images have a pixel format for.
fn pixel_format(dxgi: u32) -> Option<upscale::PixelFormat> {
    use upscale::PixelFormat as P;
    Some(match dxgi {
        2 => P::Rgba32Float,
        10 => P::Rgba16Float,
        16 => P::Rg32Float,
        24 => P::Rgb10A2Unorm,
        26 => P::R11G11B10Float,
        28 => P::Rgba8Unorm,
        34 => P::Rg16Float,
        37 => P::Rg16Snorm,
        40 | 41 => P::R32Float,
        54 => P::R16Float,
        56 => P::R16Unorm,
        61 => P::R8Unorm,
        _ => return None,
    })
}

/// The game's textures for the upscaler, read and written through the assembled device.
struct Textures;

impl fidelityfx::integration::TextureAccess for Textures {
    fn read(
        &self,
        resource: &fidelityfx::integration::UpscaleResource,
    ) -> Result<upscale::Image, fidelityfx::integration::UpscaleFailure> {
        let fail = |text: String| fidelityfx::integration::UpscaleFailure(text);
        let data = assembly::access::read_texture(resource.resource).map_err(fail)?;
        let format = pixel_format(data.format).ok_or_else(|| {
            fail(format!(
                "DXGI format {} has no upscaler pixel format",
                data.format
            ))
        })?;
        Ok(upscale::Image {
            width: data.width,
            height: data.height,
            format,
            data: data.bytes,
        })
    }

    fn write(
        &self,
        resource: &fidelityfx::integration::UpscaleResource,
        image: &upscale::Image,
    ) -> Result<(), fidelityfx::integration::UpscaleFailure> {
        assembly::access::write_texture(resource.resource, image.width, image.height, &image.data)
            .map_err(fidelityfx::integration::UpscaleFailure)
    }
}

/// DirectStorage requests bound for a buffer are written into it; other GPU destinations are not supported yet.
#[cfg(windows)]
fn gpu_copy(upload: &crate::dstorage::GpuUpload<'_>) -> i32 {
    use crate::dstorage::GpuDestination;
    match upload.destination {
        GpuDestination::Buffer { resource, offset } => {
            match assembly::access::write_buffer(*resource, *offset, upload.data) {
                Ok(()) => 0,
                Err(e) => {
                    note(format!("a DirectStorage copy into a buffer failed: {e}"));
                    0x8000_4005_u32 as i32
                }
            }
        }
        other => {
            note(format!(
                "a DirectStorage request for {other:?} was not copied: only buffer destinations are supported"
            ));
            0x8000_4001_u32 as i32
        }
    }
}

/// What other layers need once the device exists: the upscaler's texture access and DirectStorage's GPU copy.
fn connect_services() {
    fidelityfx::integration::set_texture_access(Some(std::sync::Arc::new(Textures)));
    #[cfg(windows)]
    crate::dstorage::set_gpu_copy(Some(gpu_copy));
}

/// `D3D12SerializeVersionedRootSignature(desc, blob, error)`.
///
/// # Safety
/// The public shape: `desc` is a readable versioned description, `blob` writable, `error` writable or null.
unsafe extern "win64" fn serialize_versioned_root_signature(
    desc: *const u8,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> u32 {
    // SAFETY: as the caller promises.
    unsafe { assembly::serialize_versioned_root_signature(desc, blob, error) }
}

/// `D3D12ConfigureVirtualMemoryX`: measured as one pointer argument, a zeroed 32-byte block whose dword at +4 is a
/// count; the title only tests the result for failure. Its meaning is not measured, so it succeeds and the block it
/// was given is recorded.
///
/// # Safety
/// `block` is null or 32 readable bytes.
unsafe extern "win64" fn configure_virtual_memory(block: *const u32) -> u32 {
    let words = if block.is_null() {
        "null".to_string()
    } else {
        // SAFETY: as the caller promises.
        unsafe { std::slice::from_raw_parts(block, 8) }
            .iter()
            .map(|w| format!("{w:08x}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    note(format!(
        "D3D12ConfigureVirtualMemoryX was called with {words}; its meaning is not measured, so it succeeded"
    ));
    0
}

pub fn shims() -> Vec<Shim> {
    vec![
        Shim {
            dll: "d3d12_xs.dll",
            name: "D3D12XboxCreateDevice",
            address: create_device as *const () as usize,
        },
        Shim {
            dll: "d3d12_xs.dll",
            name: "D3D12SerializeVersionedRootSignature",
            address: serialize_versioned_root_signature as *const () as usize,
        },
        Shim {
            dll: "d3d12_xs.dll",
            name: "D3D12ConfigureVirtualMemoryX",
            address: configure_virtual_memory as *const () as usize,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shims_name_the_device_and_the_two_exports_the_dry_run_listed() {
        let names: Vec<&str> = shims().iter().map(|s| s.name).collect();
        assert!(names.contains(&"D3D12SerializeVersionedRootSignature"));
        assert!(names.contains(&"D3D12ConfigureVirtualMemoryX"));
        assert!(names.contains(&"D3D12XboxCreateDevice"));
    }

    #[test]
    fn the_unmeasured_virtual_memory_call_succeeds_with_or_without_a_block() {
        let block = [0u32; 8];
        // SAFETY: a null pointer and 32 readable bytes.
        unsafe {
            assert_eq!(configure_virtual_memory(std::ptr::null()), 0);
            assert_eq!(configure_virtual_memory(block.as_ptr()), 0);
        }
    }
}
