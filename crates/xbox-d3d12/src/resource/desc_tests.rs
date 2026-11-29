use super::desc::*;
use crate::descriptor::format::dxgi;
use crate::resource::tiling::swizzle;

#[test]
fn a_buffer_is_rounded_to_64_kib() {
    let info = ResourceDesc::buffer(100_000).allocation_info().unwrap();
    assert_eq!(
        info,
        AllocationInfo {
            size: 131072,
            alignment: 65536
        }
    );
    assert_eq!(
        ResourceDesc::buffer(65536).allocation_info().unwrap().size,
        65536
    );
}

#[test]
fn a_buffer_with_texture_fields_is_refused() {
    let mut desc = ResourceDesc::buffer(256);
    desc.format = dxgi::R8G8B8A8_UNORM;
    assert_eq!(desc.validate(), Err(DescError::Buffer));
}

#[test]
fn zero_mips_means_the_whole_chain() {
    assert_eq!(
        ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 256, 64, 0).mips(),
        9
    );
    assert_eq!(
        ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 256, 64, 3).mips(),
        3
    );
    assert_eq!(
        ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 4, 4, 9).mips(),
        3
    );
    let mut volume = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 8, 8, 0);
    volume.dimension = Dimension::Texture3D;
    volume.depth_or_array_size = 64;
    assert_eq!(volume.mips(), 7);
    assert_eq!(volume.array_size(), 1);
    assert_eq!(volume.depth(), 64);
}

#[test]
fn a_tiled_texture_takes_its_mip_chain_in_tiles() {
    let desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 256, 256, 0);
    let info = desc.allocation_info().unwrap();
    assert_eq!(info.size, 65536 + 65536 + 262144);
    assert_eq!(info.alignment, 65536);
    let mut array = desc;
    array.depth_or_array_size = 6;
    assert_eq!(
        array.allocation_info().unwrap().size,
        6 * (65536 + 65536 + 262144)
    );
}

#[test]
fn compressed_textures_count_blocks() {
    let desc = ResourceDesc::texture_2d(dxgi::BC7_UNORM, 512, 512, 1);
    let layout = desc.compact_layout().unwrap();
    assert_eq!(layout.mips[0].blocks_w, 128);
    assert_eq!(desc.allocation_info().unwrap().size, 4 * 65536);
}

#[test]
fn a_row_major_texture_uses_copyable_footprints() {
    let mut desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 100, 50, 1);
    desc.layout = Layout::RowMajor;
    assert_eq!(desc.allocation_info().unwrap().size, 65536);
    desc.height = 1000;
    assert_eq!(
        desc.allocation_info().unwrap().size,
        (512u64 * 1000).next_multiple_of(65536)
    );
}

#[test]
fn a_multisampled_texture_is_aligned_to_4_mib() {
    let mut desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 64, 64, 1);
    desc.sample_count = 4;
    desc.layout = Layout::Undefined64K;
    let info = desc.allocation_info().unwrap();
    assert_eq!(info.alignment, 4 * 1024 * 1024);
    assert_eq!(info.size, 4 * 1024 * 1024);
}

#[test]
fn unknown_formats_and_empty_textures_are_refused() {
    let desc = ResourceDesc::texture_2d(200, 16, 16, 1);
    assert_eq!(desc.validate(), Err(DescError::Format(200)));
    let desc = ResourceDesc::texture_2d(dxgi::R8_UNORM, 0, 16, 1);
    assert!(matches!(desc.validate(), Err(DescError::Empty(0, 16))));
}

#[test]
fn raw_layout_values_map_to_the_enum() {
    assert_eq!(Layout::from_raw(0x10a), Some(Layout::Swizzle(10)));
    assert_eq!(Layout::from_raw(0x100), Some(Layout::Swizzle(0)));
    assert_eq!(Layout::from_raw(0x1ff), Some(Layout::Swizzle(0xff)));
    assert_eq!(Layout::from_raw(1), Some(Layout::RowMajor));
    assert_eq!(Layout::from_raw(7), None);
    assert_eq!(Layout::from_raw(0x200), None);
    assert_eq!(Dimension::from_raw(3), Some(Dimension::Texture2D));
    assert_eq!(Dimension::from_raw(0), None);
}

#[test]
fn every_layout_value_the_title_writes_survives_a_round_trip() {
    for raw in [0, 1, 2, 3, 0x100, 0x102, 0x105, 0x10a, 0x118] {
        assert_eq!(Layout::from_raw(raw).unwrap().raw(), raw);
    }
}

fn with_layout(layout: Layout) -> ResourceDesc {
    let mut desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 100, 60, 1);
    desc.layout = layout;
    desc
}

#[test]
fn the_swizzle_values_the_title_writes_choose_how_texels_are_read() {
    use super::tiling::TileMode;
    assert_eq!(with_layout(Layout::Swizzle(0)).storage(), Storage::RowMajor);
    assert_eq!(
        with_layout(Layout::Swizzle(5)).storage(),
        Storage::Tiled(TileMode::Sw4kS)
    );
    assert_eq!(
        with_layout(Layout::Swizzle(10)).storage(),
        Storage::Tiled(TileMode::Sw64kD)
    );
    // The 1D unordered-access texture takes the 256-byte display tile.
    assert_eq!(
        with_layout(Layout::Swizzle(2)).storage(),
        Storage::Tiled(TileMode::Sw256D)
    );
    // What a render or depth target is suggested.
    for mode in [24, 27] {
        assert_eq!(
            with_layout(Layout::Swizzle(mode)).storage(),
            Storage::Unsupported(mode)
        );
    }
    assert_eq!(
        with_layout(Layout::Unknown).storage(),
        Storage::Tiled(TileMode::Sw64kD)
    );
    assert_eq!(
        with_layout(Layout::Standard64K).storage(),
        Storage::RowMajor
    );
}

#[test]
fn a_4k_tiled_texture_is_laid_out_in_4k_tiles() {
    use super::tiling::TileMode;
    let small = with_layout(Layout::Swizzle(5));
    let layout = small.compact_layout().unwrap();
    assert_eq!(layout.mode, TileMode::Sw4kS);
    // 100x60 of 4 bytes in 32x32 tiles: 4x2 tiles of 4 KiB, and the allocation rounds to 64 KiB.
    assert_eq!(layout.size, 8 * 4096);
    assert_eq!(small.allocation_info().unwrap().size, 65536);
    let big = with_layout(Layout::Swizzle(10)).compact_layout().unwrap();
    assert_eq!(big.size, 65536);
}

#[test]
fn a_4k_tiled_texture_that_asks_for_small_placement_gets_4k_alignment() {
    let mut small = with_layout(Layout::Swizzle(5));
    small.alignment = 4096;
    let info = small.allocation_info().unwrap();
    assert_eq!((info.size, info.alignment), (8 * 4096, 4096));
    let mut big_tiles = with_layout(Layout::Swizzle(10));
    big_tiles.alignment = 4096;
    let info = big_tiles.allocation_info().unwrap();
    assert_eq!((info.size, info.alignment), (65536, 65536));
    let mut linear = with_layout(Layout::Swizzle(0));
    linear.alignment = 4096;
    assert_eq!(linear.allocation_info().unwrap().alignment, 4096);
}

#[test]
fn an_open_layout_with_small_placement_is_4k_tiled_and_4k_aligned() {
    use super::tiling::TileMode;
    let mut desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 32, 32, 1);
    desc.layout = Layout::Unknown;
    desc.alignment = 4096;
    assert_eq!(desc.storage(), Storage::Tiled(TileMode::Sw4kS));
    let info = desc.allocation_info().unwrap();
    assert_eq!((info.size, info.alignment), (4096, 4096));
    desc.flags = ALLOW_RENDER_TARGET;
    assert_eq!(desc.storage(), Storage::Tiled(TileMode::Sw64kD));
    assert_eq!(desc.allocation_info().unwrap().alignment, 65536);
    desc.flags = 0;
    desc.alignment = 0;
    assert_eq!(desc.storage(), Storage::Tiled(TileMode::Sw64kD));
}

#[test]
fn a_linear_texture_is_sized_by_rows_not_tiles() {
    let mut desc = with_layout(Layout::Swizzle(0));
    desc.height = 1000;
    assert_eq!(
        desc.allocation_info().unwrap().size,
        (512u64 * 1000).next_multiple_of(65536)
    );
}

#[test]
fn each_swizzle_mode_detiles_what_the_tiling_formula_places() {
    use super::tiling::{TileMode, Tiled2D};
    for (number, mode) in [(5, TileMode::Sw4kS), (10, TileMode::Sw64kD)] {
        let mut desc = with_layout(Layout::Swizzle(number));
        desc.width = 70;
        desc.height = 40;
        let layout = desc.array_layout().unwrap();
        let surface = Tiled2D::new(mode, 4, 70, 40).unwrap();
        let mut memory = vec![0u8; layout.size as usize];
        let rows: Vec<u8> = (0..70 * 40 * 4).map(|i| (i * 7 + 3) as u8).collect();
        layout.tile(0, 0, &rows, &mut memory).unwrap();
        for (x, y) in [(0, 0), (1, 0), (0, 1), (31, 31), (69, 39)] {
            let at = surface.offset(x, y).unwrap() as usize;
            let line = (y * 70 + x) as usize * 4;
            assert_eq!(
                &memory[at..at + 4],
                &rows[line..line + 4],
                "{mode:?} ({x},{y})"
            );
        }
        assert_eq!(layout.detile(0, 0, &memory).unwrap(), rows, "{mode:?}");
    }
}

#[test]
fn a_tiled_volume_takes_whole_thick_tiles() {
    let mut desc = ResourceDesc::texture_2d(dxgi::R16_FLOAT, 256, 32, 1);
    desc.dimension = Dimension::Texture3D;
    desc.depth_or_array_size = 8;
    desc.layout = Layout::Swizzle(swizzle::SW_4KB_S);
    desc.alignment = SMALL_ALIGNMENT;
    assert_eq!(desc.allocation_info().unwrap().size, 256 * 1024);
    desc.format = dxgi::R16G16B16A16_FLOAT;
    desc.width = 32;
    desc.height = 64;
    desc.depth_or_array_size = 32;
    assert_eq!(desc.allocation_info().unwrap().size, 512 * 1024);
    desc.layout = Layout::RowMajor;
    desc.format = dxgi::R16_FLOAT;
    desc.width = 256;
    desc.height = 32;
    desc.depth_or_array_size = 8;
    assert_eq!(desc.allocation_info().unwrap().size, 128 * 1024);
}

#[test]
fn a_typeless_depth_buffer_is_made_in_its_depth_format() {
    let mut desc = ResourceDesc::texture_2d(dxgi::R16_TYPELESS, 32, 8, 1);
    assert_eq!(desc.image_format_info().unwrap().dxgi, dxgi::R16_TYPELESS);
    desc.flags |= ALLOW_DEPTH_STENCIL;
    assert_eq!(desc.image_format_info().unwrap().dxgi, dxgi::D16_UNORM);
    desc.format = dxgi::R32_TYPELESS;
    assert_eq!(desc.image_format_info().unwrap().dxgi, dxgi::D32_FLOAT);
    desc.format = dxgi::R8G8B8A8_TYPELESS;
    assert_eq!(
        desc.image_format_info().unwrap().dxgi,
        dxgi::R8G8B8A8_TYPELESS
    );
}
