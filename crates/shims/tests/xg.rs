//! The texture layout computer against the package's measured chains, and the two exports.

use shims::xg::abi;
use shims::xg::copy::{CopyError, copy_from, copy_into, texel_offset};
use shims::xg::layout::{
    Dimension, LayoutError, ResourceLayout, SwizzleMode, TextureSpec, compute, compute_slice_major,
    suggest_swizzle_mode,
};
use shims::xg::tiling::{NO_TILE, resource_tiling};

fn tex(width: u32, height: u32, mips: u32, format: u32, mode: SwizzleMode) -> TextureSpec {
    TextureSpec::texture_2d(width, height, mips, format, mode)
}

#[test]
fn single_mip_is_padded_to_one_tile() {
    let l = compute(&tex(64, 64, 1, 71, SwizzleMode::SW_4KB_S)).unwrap();
    assert_eq!(l.size, 4096);
    assert_eq!(l.first_tail, 1);
    assert_eq!(l.mips[0].offset, 0);
    assert_eq!(l.mips[0].size, 4096);
    assert!(!l.mips[0].in_tail);
    assert_eq!(l.alignment, 4096);
}

#[test]
fn sub_tile_mips_share_the_tail() {
    let l = compute(&tex(8, 4, 2, 71, SwizzleMode::SW_4KB_S)).unwrap();
    assert_eq!(l.size, 4096);
    assert_eq!(l.first_tail, 0);
    assert!(l.mips.iter().all(|m| m.in_tail));
    let origins: Vec<_> = l.mips.iter().map(|m| (m.tail_x, m.tail_y)).collect();
    assert_eq!(origins, [(16, 0), (8, 8)]);
}

#[test]
fn uncompressed_chain_is_sized_by_pixels() {
    let l = compute(&tex(128, 128, 8, 28, SwizzleMode::SW_4KB_S)).unwrap();
    assert_eq!(l.element_bytes, 4);
    assert_eq!(l.size, 90112);
    assert_eq!(l.first_tail, 3);
    let regions: Vec<_> = l.mips[..3].iter().map(|m| m.size).collect();
    assert_eq!(regions, [65536, 16384, 4096]);
    assert_eq!(l.mips[0].width_elements, 128);
    assert_eq!(l.mips[0].offset, 24576);
    assert_eq!(l.mips[1].offset, 8192);
    assert_eq!(l.mips[2].offset, 4096);
}

#[test]
fn size_is_standalone_regions_plus_one_tail_tile() {
    for (w, h, f, m) in [
        (256, 256, 71, 7),
        (1024, 1024, 98, 9),
        (128, 256, 98, 6),
        (512, 256, 28, 9),
    ] {
        let l = compute(&tex(w, h, m, f, SwizzleMode::SW_4KB_S)).unwrap();
        let standalone: u64 = l.mips.iter().filter(|m| !m.in_tail).map(|m| m.size).sum();
        let tail = if (l.first_tail as usize) < l.mips.len() {
            4096
        } else {
            0
        };
        assert_eq!(l.size, standalone + tail, "{w}x{h} format {f} mips {m}");
    }
    assert_eq!(
        compute(&tex(256, 256, 7, 71, SwizzleMode::SW_4KB_S))
            .unwrap()
            .size,
        45056
    );
}

#[test]
fn the_package_mode_zero_is_a_64k_tile() {
    let l = compute(&tex(512, 512, 1, 28, SwizzleMode::SW_64KB_D)).unwrap();
    assert_eq!(l.alignment, 65536);
    assert_eq!(l.size, 512 * 512 * 4);
    assert_eq!((l.tile_width_elements, l.tile_height_elements), (128, 128));
}

#[test]
fn full_chain_when_mip_count_is_zero() {
    let l = compute(&tex(256, 256, 0, 71, SwizzleMode::SW_4KB_S)).unwrap();
    assert_eq!(l.mips.len(), 9);
}

#[test]
fn arrays_are_mip_major_with_the_tail_first() {
    let mut spec = tex(256, 256, 6, 83, SwizzleMode::SW_64KB_D);
    spec.depth = 3;
    let l = compute(&spec).unwrap();
    assert!(l.mip_major);
    assert_eq!(l.slices, 3);
    assert_eq!(l.first_tail, 1);
    assert_eq!(l.size, 3 * 131072);
    assert_eq!(l.mips[1].offset, 0);
    assert_eq!(l.mips[1].slice_stride, 65536);
    assert_eq!(l.mips[0].offset, 3 * 65536);
    assert_eq!(l.mips[0].slice_stride, l.mips[0].size);
}

#[test]
fn cubemaps_hold_six_slice_major_faces() {
    let mut spec = tex(128, 128, 6, 71, SwizzleMode::SW_4KB_S);
    spec.cube = true;
    let l = compute(&spec).unwrap();
    assert_eq!(l.slices, 6);
    assert!(!l.mip_major);
    assert_eq!(l.size, 73728);
    assert_eq!(l.size / 6, 12288);
}

#[test]
fn volumes_use_three_dimensional_tiles() {
    let volume = |w, h, d, f| {
        compute(&TextureSpec {
            dimension: Dimension::D3,
            width: w,
            height: h,
            depth: d,
            mips: 1,
            format: f,
            cube: false,
            swizzle: SwizzleMode::SW_4KB_S,
        })
        .unwrap()
    };
    let v = volume(256, 32, 8, 54);
    assert_eq!((v.size, v.mips[0].padded_depth), (262144, 16));
    let v = volume(32, 32, 32, 10);
    assert_eq!((v.size, v.mips[0].padded_depth), (262144, 32));
    assert_eq!(volume(32, 64, 32, 10).size, 524288);
}

#[test]
fn impossible_textures_are_typed_errors() {
    let mode = SwizzleMode::SW_4KB_S;
    assert!(matches!(
        compute(&tex(64, 64, 20, 71, mode)),
        Err(LayoutError::Mips { .. })
    ));
    assert!(matches!(
        compute(&tex(1, 1, 2, 71, mode)),
        Err(LayoutError::Mips { .. })
    ));
    assert!(matches!(
        compute(&tex(0, 64, 1, 71, mode)),
        Err(LayoutError::Dimensions { .. })
    ));
    assert!(matches!(
        compute(&tex(64, 64, 1, 9999, mode)),
        Err(LayoutError::Format(9999))
    ));
    assert!(matches!(
        compute(&tex(64, 64, 1, 6, mode)),
        Err(LayoutError::Unsupported(_))
    ));
    assert!(matches!(
        compute(&tex(64, 64, 1, 28, SwizzleMode(30))),
        Err(LayoutError::Unsupported(_))
    ));
    let mut volume = tex(32, 32, 2, 10, mode);
    volume.dimension = Dimension::D3;
    volume.depth = 32;
    assert!(matches!(compute(&volume), Err(LayoutError::Unsupported(_))));
}

#[test]
fn linear_rows_are_256_byte_aligned() {
    let l = compute(&tex(100, 10, 1, 28, SwizzleMode::LINEAR)).unwrap();
    assert_eq!(l.mips[0].pitch_bytes, 512);
    assert_eq!(l.size, 5120);
    assert_eq!(l.alignment, 256);
}

#[test]
fn suggestions_follow_use_and_size() {
    let small = tex(64, 64, 1, 71, SwizzleMode::LINEAR);
    assert_eq!(suggest_swizzle_mode(&small, 0), SwizzleMode::SW_4KB_S);
    let large = tex(2048, 2048, 0, 98, SwizzleMode::LINEAR);
    assert_eq!(suggest_swizzle_mode(&large, 0), SwizzleMode::SW_64KB_D);
    assert_eq!(suggest_swizzle_mode(&small, 0x20), SwizzleMode::SW_64KB_R_X);
    assert_eq!(suggest_swizzle_mode(&small, 0x80), SwizzleMode::SW_64KB_R_X);
    assert_ne!(suggest_swizzle_mode(&small, 0x40), SwizzleMode::SW_4KB_S);
}

#[cfg(windows)]
mod exports {
    #![allow(unsafe_code)]

    use shims::xg::layout::SwizzleMode;

    const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
    const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;

    type Create = unsafe extern "win64" fn(*const [u32; 15], *mut *mut usize) -> i32;
    type Suggest = unsafe extern "win64" fn(*const [u32; 15], u32, *mut u32) -> i32;
    type Release = unsafe extern "win64" fn(*mut usize) -> u32;
    type GetLayout = unsafe extern "win64" fn(*mut usize, *mut u8) -> i32;
    type Texel =
        unsafe extern "win64" fn(*mut usize, u32, u32, u64, u32, u32, u32, *mut u32) -> u64;
    type Unknown = unsafe extern "win64" fn(*mut usize, usize, usize, usize, usize, usize) -> i32;

    fn shim<T: Copy>(name: &str) -> T {
        let address = shims::builtin()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} registered"))
            .address;
        assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<usize>());
        // SAFETY: `T` is the function pointer type of the shim's shape.
        unsafe { std::mem::transmute_copy(&address) }
    }

    /// The console's `D3D12_RESOURCE_DESC` as the builder at rva 0x4ecc940 fills it: dimension (3 = 2D), padding,
    /// alignment, width (64-bit), height, depth or array and mips (16-bit each), format, sample count and
    /// quality, the swizzle field and the D3D12 flags (`d3d12_flags`: 1 render target).
    fn desc(
        width: u32,
        height: u32,
        mips: u32,
        format: u32,
        d3d12_flags: u32,
        swizzle: u32,
    ) -> [u32; 15] {
        [
            3,
            0,
            0,
            0,
            width,
            0,
            height,
            1 | (mips << 16),
            format,
            1,
            0,
            swizzle,
            d3d12_flags,
            0,
            0,
        ]
    }

    fn slot<T: Copy>(computer: *mut usize, index: usize) -> T {
        // SAFETY: the object's first word is its vtable, which has 32 slots.
        unsafe {
            let table = *computer as *const usize;
            std::mem::transmute_copy(&*table.add(index))
        }
    }

    #[test]
    fn a_computer_reports_the_chain_layout() {
        let create: Create = shim("XGCreateTextureComputer");
        let mut computer = std::ptr::null_mut();
        let d = desc(128, 128, 8, 28, 0, 0x100 | SwizzleMode::SW_4KB_S.0);
        // SAFETY: valid description and out pointer.
        assert_eq!(unsafe { create(&d, &mut computer) }, 0);
        assert!(!computer.is_null());
        let mut out = vec![0u8; 4096];
        let layout: GetLayout = slot(computer, 2);
        // SAFETY: the buffer is larger than the structure.
        assert_eq!(unsafe { layout(computer, out.as_mut_ptr()) }, 0);
        let u64_at = |at: usize| u64::from_le_bytes(out[at..at + 8].try_into().unwrap());
        let u32_at = |at: usize| u32::from_le_bytes(out[at..at + 4].try_into().unwrap());
        assert_eq!(u64_at(0), 90112, "size");
        assert_eq!(u32_at(8), 4096, "alignment");
        assert_eq!(u32_at(12), 1, "planes");
        assert_eq!(u32_at(16), 8, "mip levels");
        let plane = 0x18;
        assert_eq!(u32_at(plane + 4), 4, "bytes per element");
        assert_eq!(u64_at(plane + 8), 90112, "plane size");
        assert_eq!(
            u64_at(plane + 0x10),
            90112,
            "slice stride of a single slice"
        );
        let mip = |i: usize| plane + 0x38 + i * 0x70;
        assert_eq!(u64_at(mip(0)), 65536, "mip 0 size");
        assert_eq!(u64_at(mip(0) + 8), 24576, "mip 0 offset");
        assert_eq!(u64_at(mip(0) + 0x10), 65536, "mip 0 2D slice size");
        assert_eq!(u32_at(mip(0) + 0x1c), 512, "mip 0 pitch in bytes");
        assert_eq!(u64_at(mip(1) + 8), 8192, "mip 1 offset");
        assert_eq!(u32_at(mip(1) + 0x1c), 256, "mip 1 pitch in bytes");
        let release: Release = slot(computer, 1);
        // SAFETY: the one reference this call made.
        assert_eq!(unsafe { release(computer) }, 0);
    }

    #[test]
    fn unknown_slots_answer_not_implemented_and_write_nothing() {
        let create: Create = shim("XGCreateTextureComputer");
        let mut computer = std::ptr::null_mut();
        let d = desc(64, 64, 1, 71, 0, 0x100 | SwizzleMode::SW_4KB_S.0);
        // SAFETY: as above.
        assert_eq!(unsafe { create(&d, &mut computer) }, 0);
        for index in [7, 11, 31] {
            let call: Unknown = slot(computer, index);
            // SAFETY: the shim ignores its arguments.
            assert_eq!(unsafe { call(computer, 0, 0, 0, 0, 0) }, E_NOTIMPL);
        }
        let release: Release = slot(computer, 1);
        // SAFETY: as above.
        unsafe { release(computer) };
    }

    #[test]
    fn slot_6_is_get_texel_element_offset_bytes() {
        use shims::xg::copy::texel_offset;
        use shims::xg::layout::{Dimension, TextureSpec, compute_slice_major};
        let mode = SwizzleMode::SW_4KB_S;
        let create: Create = shim("XGCreateTextureComputer");
        let mut computer = std::ptr::null_mut();
        let d = desc(256, 128, 5, 28, 0, 0x100 | mode.0);
        // SAFETY: valid description and out pointer.
        assert_eq!(unsafe { create(&d, &mut computer) }, 0);
        let l = compute_slice_major(&TextureSpec::texture_2d(256, 128, 5, 28, mode)).unwrap();
        let texel: Texel = slot(computer, 6);
        for (mip, x, y) in [(0u32, 0u32, 0u32), (0, 255, 127), (1, 17, 9), (3, 5, 2)] {
            let mut bits = 0xFFFF_FFFFu32;
            // SAFETY: a bit offset out value.
            let got = unsafe { texel(computer, 0, mip, u64::from(x), y, 0, 0, &mut bits) };
            assert_eq!(
                got,
                texel_offset(&l, mode, Dimension::D2, mip, x, y, 0).unwrap()
            );
            assert_eq!(bits, 0);
        }
        // SAFETY: a null bit offset is allowed; an unplaceable subresource answers offset 0.
        assert_eq!(
            unsafe { texel(computer, 0, 9, 0, 0, 0, 0, std::ptr::null_mut()) },
            0
        );
        let release: Release = slot(computer, 1);
        // SAFETY: the one reference this call made.
        unsafe { release(computer) };
    }

    #[test]
    fn a_failed_creation_still_stores_a_usable_object() {
        let create: Create = shim("XGCreateTextureComputer");
        let mut computer = std::ptr::null_mut();
        let d = desc(0, 64, 1, 71, 0, 0x100 | SwizzleMode::SW_4KB_S.0);
        // SAFETY: as above.
        assert_eq!(unsafe { create(&d, &mut computer) }, E_INVALIDARG);
        assert!(!computer.is_null());
        let layout: GetLayout = slot(computer, 2);
        let mut out = [0u8; 64];
        // SAFETY: a buffer; the empty object writes nothing.
        assert_eq!(unsafe { layout(computer, out.as_mut_ptr()) }, E_NOTIMPL);
        assert_eq!(out, [0u8; 64]);
        let release: Release = slot(computer, 1);
        // SAFETY: the empty object is never freed.
        unsafe { release(computer) };
    }

    #[test]
    fn a_suggested_mode_is_written_to_the_callers_field() {
        let suggest: Suggest = shim("XGSuggestSwizzleMode");
        let mut mode = 0u32;
        let d = desc(64, 64, 1, 71, 0, 0);
        // SAFETY: valid pointers.
        assert_eq!(unsafe { suggest(&d, 0, &mut mode) }, 0);
        assert_eq!(mode, 0x100 | SwizzleMode::SW_4KB_S.0);
        let d = desc(1920, 1080, 1, 28, 1, 0);
        // SAFETY: as above.
        assert_eq!(unsafe { suggest(&d, 0, &mut mode) }, 0);
        assert_eq!(mode, 0x100 | SwizzleMode::SW_64KB_R_X.0);
        let d = desc(0, 0, 1, 28, 0, 0);
        mode = 0;
        // SAFETY: as above.
        assert_eq!(unsafe { suggest(&d, 0, &mut mode) }, E_INVALIDARG);
        assert_eq!(mode, 0);
    }

    type Tiling = unsafe extern "win64" fn(
        *mut usize,
        *mut u32,
        *mut [u8; 12],
        *mut [u32; 3],
        *mut u32,
        u32,
        *mut [u8; 12],
    ) -> i32;
    type CopyInto =
        unsafe extern "win64" fn(*mut usize, *mut u8, u32, u32, *const u8, u32, u32) -> i32;
    type CopyFrom =
        unsafe extern "win64" fn(*mut usize, *mut u8, u32, u32, usize, *const u8, u32, u32) -> i32;

    #[test]
    fn slot_10_is_get_resource_tiling() {
        let create: Create = shim("XGCreateTextureComputer");
        let mut computer = std::ptr::null_mut();
        // 256x256 RGBA8, a full chain, in 64KB_D.
        let d = desc(256, 256, 9, 28, 0, 0x100 | SwizzleMode::SW_64KB_D.0);
        // SAFETY: valid description and out pointer.
        assert_eq!(unsafe { create(&d, &mut computer) }, 0);
        let tiling: Tiling = slot(computer, 10);
        let (mut tiles, mut packed, mut shape) = (0u32, [0u8; 12], [0u32; 3]);
        let mut count = 16u32;
        let mut entries = [[0u8; 12]; 16];
        // SAFETY: every pointer is a writable structure of the D3D12 shapes.
        let status = unsafe {
            tiling(
                computer,
                &mut tiles,
                &mut packed,
                &mut shape,
                &mut count,
                0,
                entries.as_mut_ptr(),
            )
        };
        assert_eq!(status, 0);
        assert_eq!(shape, [128, 128, 1]);
        assert_eq!((packed[0], packed[1]), (2, 7), "standard and packed mips");
        assert_eq!(tiles, 4 + 1 + 1);
        assert_eq!(count, 9, "one entry per subresource");
        let width = |i: usize| u32::from_le_bytes(entries[i][0..4].try_into().unwrap());
        let height = |i: usize| u16::from_le_bytes(entries[i][4..6].try_into().unwrap());
        let start = |i: usize| u32::from_le_bytes(entries[i][8..12].try_into().unwrap());
        assert_eq!((width(0), height(0), start(0)), (2, 2, 2));
        assert_eq!((width(1), height(1), start(1)), (1, 1, 1));
        assert_eq!(width(2), 0);
        let release: Release = slot(computer, 1);
        // SAFETY: the one reference this call made.
        unsafe { release(computer) };
    }

    #[test]
    fn slots_8_and_9_tile_and_detile_every_subresource() {
        let create: Create = shim("XGCreateTextureComputer");
        let mut computer = std::ptr::null_mut();
        let d = desc(128, 64, 8, 28, 0, 0x100 | SwizzleMode::SW_4KB_S.0);
        // SAFETY: valid description and out pointer.
        assert_eq!(unsafe { create(&d, &mut computer) }, 0);
        let mut out = vec![0u8; 4096];
        let layout: GetLayout = slot(computer, 2);
        // SAFETY: the buffer is larger than the structure.
        assert_eq!(unsafe { layout(computer, out.as_mut_ptr()) }, 0);
        let size = u64::from_le_bytes(out[0..8].try_into().unwrap()) as usize;
        let mut tiled = vec![0u8; size];
        let into: CopyInto = slot(computer, 8);
        let from: CopyFrom = slot(computer, 9);
        let mut sources = Vec::new();
        for mip in 0..8u32 {
            let (w, h) = ((128u32 >> mip).max(1), (64u32 >> mip).max(1));
            let source: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 + mip) as u8).collect();
            // SAFETY: the buffers hold the subresource and the resource.
            let status = unsafe {
                into(
                    computer,
                    tiled.as_mut_ptr(),
                    0,
                    mip,
                    source.as_ptr(),
                    w * 4,
                    0,
                )
            };
            assert_eq!(status, 0, "mip {mip}");
            sources.push((w, source));
        }
        for (mip, (w, source)) in sources.iter().enumerate() {
            let mut back = vec![0u8; source.len()];
            // SAFETY: as above.
            let status = unsafe {
                from(
                    computer,
                    back.as_mut_ptr(),
                    0,
                    mip as u32,
                    0,
                    tiled.as_ptr(),
                    w * 4,
                    0,
                )
            };
            assert_eq!(status, 0, "mip {mip}");
            assert_eq!(&back, source, "mip {mip}");
        }
        let release: Release = slot(computer, 1);
        // SAFETY: the one reference this call made.
        unsafe { release(computer) };
    }
}

/// Small textures in the 256-byte modes, which the title asks for: tiles of 256 bytes, every level its own.
#[test]
fn the_256_byte_modes_pad_each_level_to_256_byte_tiles() {
    // 32x32 RGBA8 (4 bytes per texel) in a 256-byte mode: 8x8 tiles, levels of 4096, 1024, 256, 256, 256, 256.
    let l = compute(&tex(32, 32, 0, 28, SwizzleMode(1))).unwrap();
    assert_eq!(l.alignment, 256);
    assert_eq!((l.tile_width_elements, l.tile_height_elements), (8, 8));
    assert_eq!(l.first_tail, l.mips.len() as u32, "no shared tail");
    let sizes: Vec<u64> = l.mips.iter().map(|m| m.size).collect();
    assert_eq!(sizes, vec![4096, 1024, 256, 256, 256, 256]);
    assert_eq!(l.size, sizes.iter().sum::<u64>());
    // 1-byte texels: 16x16 tiles.
    let r8 = compute(&tex(16, 16, 1, 61, SwizzleMode(2))).unwrap();
    assert_eq!((r8.tile_width_elements, r8.tile_height_elements), (16, 16));
    assert_eq!(r8.size, 256);
}

fn runtime(w: u32, h: u32, mips: u32, format: u32, mode: SwizzleMode) -> ResourceLayout {
    compute_slice_major(&tex(w, h, mips, format, mode)).unwrap()
}

#[test]
fn runtime_arrays_are_slice_major() {
    let mut spec = tex(256, 256, 6, 83, SwizzleMode::SW_64KB_D);
    spec.depth = 3;
    let l = compute_slice_major(&spec).unwrap();
    let one = compute(&tex(256, 256, 6, 83, SwizzleMode::SW_64KB_D)).unwrap();
    assert!(!l.mip_major);
    assert_eq!(l.slices, 3);
    assert_eq!(l.slice_bytes, one.size);
    assert_eq!(l.size, 3 * one.size);
    assert_eq!(l.mips, one.mips);
    let single = compute_slice_major(&tex(64, 64, 3, 71, SwizzleMode::SW_4KB_S)).unwrap();
    assert_eq!(single.slice_bytes, single.size);
}

#[test]
fn the_resource_structure_has_the_measured_strides() {
    assert_eq!(std::mem::size_of::<abi::MipOut>(), 0x70);
    assert_eq!(std::mem::size_of::<abi::PlaneOut>(), 0x6c8);
    assert_eq!(
        std::mem::offset_of!(abi::PlaneOut, slice_stride_bytes),
        0x10
    );
    assert_eq!(std::mem::offset_of!(abi::ResourceOut, plane), 0x18);
    assert_eq!(abi::resource_bytes(3), 0x18 + 0x38 + 3 * 0x70);
    let mut spec = tex(128, 128, 4, 28, SwizzleMode::SW_4KB_S);
    spec.depth = 4;
    let layout = compute_slice_major(&spec).unwrap();
    let out = abi::resource_out(&layout, 3).unwrap();
    assert_eq!(out.plane[0].slice_stride_bytes, layout.slice_bytes);
    assert_eq!(out.plane[0].mips[1].offset_bytes, layout.mips[1].offset);
    assert_eq!(out.plane[0].mips[1].pitch_bytes, layout.mips[1].pitch_bytes);
    assert_eq!(out.plane[0].mips[1].size_bytes, layout.mips[1].size);
}

#[test]
fn tiling_counts_64k_tiles_and_packs_small_mips() {
    // 1024x1024 BC1: 4x4 blocks of 8 bytes, a 128x64 block tile, which is 512x256 texels.
    let t = resource_tiling(&tex(1024, 1024, 0, 71, SwizzleMode::SW_64KB_D)).unwrap();
    assert_eq!(t.shape, [512, 256, 1]);
    assert_eq!((t.standard_mips, t.packed_mips), (2, 9));
    assert_eq!(t.total_tiles, 8 + 2 + 1);
    assert_eq!((t.packed_tiles, t.packed_start_tile), (1, 0));
    assert_eq!(t.subresources[0].width_tiles, 2);
    assert_eq!(t.subresources[0].height_tiles, 4);
    assert_eq!(t.subresources[0].start_tile, 1 + 2);
    assert_eq!(t.subresources[1].start_tile, 1);
    assert_eq!(t.subresources[2].start_tile, NO_TILE);
    // A single mip smaller than a tile is a standalone mip padded to one tile, as the layout stores it.
    let t = resource_tiling(&tex(64, 64, 1, 28, SwizzleMode::SW_64KB_D)).unwrap();
    assert_eq!((t.standard_mips, t.packed_mips, t.total_tiles), (1, 0, 1));
    // An array keeps every slice's chain together, the second slice one chain further on.
    let mut spec = tex(256, 256, 3, 28, SwizzleMode::SW_64KB_D);
    spec.depth = 3;
    let t = resource_tiling(&spec).unwrap();
    assert_eq!(t.total_tiles, 3 * (4 + 1 + 1));
    assert_eq!(t.subresources.len(), 9);
    assert_eq!(t.subresources[0].start_tile, 2);
    assert_eq!(t.subresources[3].start_tile, 6 + 2);
    // Volumes use the standard 3D tile.
    let t = resource_tiling(&TextureSpec {
        dimension: Dimension::D3,
        depth: 32,
        ..tex(64, 64, 1, 28, SwizzleMode::SW_64KB_D)
    })
    .unwrap();
    assert_eq!(t.shape, [32, 32, 16]);
    assert_eq!(t.total_tiles, 2 * 2 * 2);
    assert!(resource_tiling(&tex(64, 64, 1, 9999, SwizzleMode::SW_64KB_D)).is_err());
}

/// What the title makes of the answer (`sub_003441f0` and `sub_051fb680`): per standard mip the start tile
/// and the grid, the packed entry last as the slice's tiles minus the standard ones, each in 16-page tiles.
fn title_spans(t: &shims::xg::tiling::Tiling, slices: u32) -> Vec<(u32, u32)> {
    let standard = usize::from(t.standard_mips);
    let grids = &t.subresources[..standard];
    let used: u32 = grids
        .iter()
        .map(|g| g.width_tiles * u32::from(g.height_tiles))
        .sum();
    let mut spans: Vec<(u32, u32)> = grids
        .iter()
        .map(|g| {
            (
                g.start_tile * 16,
                g.width_tiles * u32::from(g.height_tiles) * 16,
            )
        })
        .collect();
    spans.push((0, (t.total_tiles / slices - used) * 16));
    spans
}

#[test]
fn the_titles_spans_follow_the_pack_smallest_first() {
    // 512x512 BC7 over a full chain: the tail tile, a 16-page mip 1, a 64-page mip 0, back to back.
    let t = resource_tiling(&tex(512, 512, 0, 98, SwizzleMode::SW_64KB_S)).unwrap();
    assert_eq!((t.standard_mips, t.packed_mips, t.total_tiles), (2, 8, 6));
    assert_eq!(title_spans(&t, 1), [(32, 64), (16, 16), (0, 16)]);
    // One standard mip of eight tiles after the tail tile: 128 pages at page 16.
    let t = resource_tiling(&tex(1024, 512, 0, 98, SwizzleMode::SW_64KB_D)).unwrap();
    assert_eq!(title_spans(&t, 1).last(), Some(&(0, 16)));
    let spans = title_spans(&t, 1);
    for pair in spans.windows(2) {
        assert_eq!(pair[1].0 + pair[1].1, pair[0].0);
    }
    assert_eq!(spans[0].0 + spans[0].1, t.total_tiles * 16);
    // An array shares the rule: per slice the same chain.
    let mut spec = tex(512, 512, 0, 98, SwizzleMode::SW_64KB_S);
    spec.depth = 4;
    let t = resource_tiling(&spec).unwrap();
    assert_eq!(t.total_tiles, 4 * 6);
    assert_eq!(title_spans(&t, 4), [(32, 64), (16, 16), (0, 16)]);
    // A cube has six slices of one chain.
    let mut spec = tex(512, 512, 0, 98, SwizzleMode::SW_64KB_S);
    spec.cube = true;
    let t = resource_tiling(&spec).unwrap();
    assert_eq!(t.total_tiles, 6 * 6);
    assert_eq!(title_spans(&t, 6), [(32, 64), (16, 16), (0, 16)]);
}

#[test]
fn tiling_takes_the_layouts_tail_rule_not_the_either_side_rule() {
    // BC7 tile is 256x256 texels. In a 512x256 chain mip 1 is 256x128: half a tile high, so D3D12 packs it
    // and everything after, but the layout keeps it standalone (a tail needs the width within half a tile
    // and the height within one tile), so the standard mips are the layout's two.
    let spec = tex(512, 256, 3, 98, SwizzleMode::SW_64KB_S);
    let t = resource_tiling(&spec).unwrap();
    let l = compute(&spec).unwrap();
    assert_eq!(u32::from(t.standard_mips), l.first_tail);
    assert_eq!((t.standard_mips, t.packed_mips), (2, 1));
    assert_eq!(t.total_tiles as u64, l.size / 65536);
    assert_eq!(t.total_tiles, 2 + 1 + 1);
}

#[test]
fn tiling_in_a_4k_mode_counts_4k_tiles() {
    let t = resource_tiling(&tex(512, 512, 0, 98, SwizzleMode::SW_4KB_S)).unwrap();
    let l = compute(&tex(512, 512, 0, 98, SwizzleMode::SW_4KB_S)).unwrap();
    assert_eq!(t.total_tiles as u64, l.size / 4096);
    assert_eq!(t.shape, [64, 64, 1]);
    assert_eq!(t.packed_start_tile, 0);
}

fn fill(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(31) as u8) ^ salt)
        .collect()
}

#[test]
fn copies_round_trip_through_both_measured_modes() {
    for (mode, format, mips) in [
        (SwizzleMode::SW_4KB_S, 28, 8),
        (SwizzleMode::SW_64KB_D, 28, 9),
        (SwizzleMode::SW_4KB_S, 71, 6),
        (SwizzleMode::SW_64KB_D, 61, 4),
    ] {
        let l = runtime(512, 256, mips, format, mode);
        let mut tiled = vec![0u8; l.size as usize];
        for m in 0..l.mips.len() {
            let row = l.mips[m].width_elements as usize * l.element_bytes as usize;
            let source = fill(row * l.mips[m].height_elements as usize, m as u8);
            copy_into(&l, mode, Dimension::D2, m as u32, &source, 0, 0, &mut tiled).unwrap();
            let mut back = vec![0u8; source.len()];
            copy_from(&l, mode, Dimension::D2, m as u32, &tiled, 0, 0, &mut back).unwrap();
            assert_eq!(back, source, "mode {} format {format} mip {m}", mode.0);
        }
    }
}

#[test]
fn a_copied_mip_lands_where_the_tile_equation_puts_it() {
    use assets::texture::tiling::{Region, TileSize, detile};
    let mode = SwizzleMode::SW_4KB_S;
    let l = runtime(256, 128, 1, 28, mode);
    let source = fill(256 * 128 * 4, 3);
    let mut tiled = vec![0u8; l.size as usize];
    copy_into(&l, mode, Dimension::D2, 0, &source, 0, 0, &mut tiled).unwrap();
    let region = Region {
        tile: TileSize::K4,
        log2_element: 2,
        tiles_per_row: l.mips[0].padded_width_elements / l.tile_width_elements,
        origin_x: 0,
        origin_y: 0,
        width: 256,
        height: 128,
    };
    assert_eq!(detile(&region, &tiled).unwrap(), source);
}

#[test]
fn array_slices_sit_a_slice_apart_and_pitches_are_honoured() {
    let mode = SwizzleMode::SW_4KB_S;
    let mut spec = tex(64, 64, 1, 28, mode);
    spec.depth = 3;
    let l = compute_slice_major(&spec).unwrap();
    let mut tiled = vec![0u8; l.size as usize];
    // Rows padded to 300 bytes.
    let mut padded = vec![0xEEu8; 300 * 64];
    let tight = fill(64 * 4 * 64, 9);
    for y in 0..64 {
        padded[y * 300..y * 300 + 256].copy_from_slice(&tight[y * 256..(y + 1) * 256]);
    }
    copy_into(&l, mode, Dimension::D2, 2, &padded, 300, 0, &mut tiled).unwrap();
    assert!(tiled[..2 * l.slice_bytes as usize].iter().all(|&b| b == 0));
    let mut back = vec![0u8; tight.len()];
    copy_from(&l, mode, Dimension::D2, 2, &tiled, 0, 0, &mut back).unwrap();
    assert_eq!(back, tight);
}

#[test]
fn linear_and_unmeasured_modes_are_told_apart() {
    let l = runtime(100, 10, 1, 28, SwizzleMode::LINEAR);
    let mut memory = vec![0u8; l.size as usize];
    let source = fill(100 * 4 * 10, 5);
    let mode = SwizzleMode::LINEAR;
    copy_into(&l, mode, Dimension::D2, 0, &source, 0, 0, &mut memory).unwrap();
    assert_eq!(&memory[512..512 + 400], &source[400..800]);
    let mode = SwizzleMode::SW_64KB_R_X;
    let l = runtime(64, 64, 1, 28, mode);
    let mut memory = vec![0u8; l.size as usize];
    let result = copy_into(
        &l,
        mode,
        Dimension::D2,
        0,
        &[0u8; 64 * 64 * 4],
        0,
        0,
        &mut memory,
    );
    assert_eq!(result, Err(CopyError::Mode(SwizzleMode::SW_64KB_R_X.0)));
}

#[test]
fn a_texel_offset_is_where_the_copy_puts_the_element() {
    for (mode, format, mips) in [
        (SwizzleMode::SW_4KB_S, 28, 8),
        (SwizzleMode::SW_64KB_D, 28, 9),
        (SwizzleMode::SW_4KB_S, 71, 6),
        (SwizzleMode::SW_64KB_D, 71, 4),
        (SwizzleMode::LINEAR, 28, 5),
    ] {
        let l = runtime(512, 256, mips, format, mode);
        let element = l.element_bytes as usize;
        let mut tiled = vec![0u8; l.size as usize];
        for m in 0..l.mips.len() {
            let (w, h) = (
                l.mips[m].width_elements as usize,
                l.mips[m].height_elements as usize,
            );
            let mut source = vec![0u8; w * h * element];
            for i in 0..w * h {
                source[i * element..i * element + 4].copy_from_slice(&(i as u32 + 1).to_le_bytes());
            }
            copy_into(&l, mode, Dimension::D2, m as u32, &source, 0, 0, &mut tiled).unwrap();
            for (x, y) in [
                (0, 0),
                (w - 1, 0),
                (0, h - 1),
                (w - 1, h - 1),
                (w / 2, h / 3),
            ] {
                let at = texel_offset(&l, mode, Dimension::D2, m as u32, x as u32, y as u32, 0)
                    .unwrap() as usize;
                let index = (y * w + x) as u32 + 1;
                assert_eq!(
                    tiled[at..at + 4],
                    index.to_le_bytes(),
                    "mode {} format {format} mip {m} at {x},{y}",
                    mode.0
                );
            }
        }
    }
}

#[test]
fn a_texel_offset_of_a_slice_adds_the_slice_base() {
    let mode = SwizzleMode::SW_4KB_S;
    let mut spec = tex(64, 64, 3, 28, mode);
    spec.depth = 3;
    let l = compute_slice_major(&spec).unwrap();
    let flat = texel_offset(&l, mode, Dimension::D2, 1, 5, 7, 0).unwrap();
    let third = texel_offset(&l, mode, Dimension::D2, 2 * 3 + 1, 5, 7, 0).unwrap();
    assert_eq!(third - flat, 2 * l.slice_bytes);
    assert!(texel_offset(&l, mode, Dimension::D2, 9, 0, 0, 0).is_err());
}

/// What the title's own copy writes is what the renderer's detiler reads back, in the mode the layout field names.
#[test]
fn the_renderer_detiles_what_the_computer_copies_in() {
    use xbox_d3d12::resource::desc::{Layout, ResourceDesc};
    for (mode, format, mips) in [
        (SwizzleMode::SW_4KB_S, 28, 8),
        (SwizzleMode::SW_64KB_D, 28, 9),
        (SwizzleMode::SW_4KB_S, 71, 6),
        (SwizzleMode::SW_64KB_D, 61, 4),
    ] {
        let l = runtime(512, 256, mips, format, mode);
        let mut desc = ResourceDesc::texture_2d(format, 512, 256, mips);
        desc.layout = Layout::from_raw(0x100 | mode.0).unwrap();
        let reader = desc.array_layout().unwrap();
        assert_eq!(reader.size, l.size, "mode {} format {format}", mode.0);
        let mut tiled = vec![0u8; l.size as usize];
        for m in 0..l.mips.len() {
            let row = l.mips[m].width_elements as usize * l.element_bytes as usize;
            let source = fill(row * l.mips[m].height_elements as usize, m as u8);
            copy_into(&l, mode, Dimension::D2, m as u32, &source, 0, 0, &mut tiled).unwrap();
            assert_eq!(
                reader.detile(0, m as u32, &tiled).unwrap(),
                source,
                "mode {} format {format} mip {m}",
                mode.0
            );
        }
    }
}
