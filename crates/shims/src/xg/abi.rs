//! The structures the texture computer writes into the title's memory.
//!
//! Measured from the title's readers: a mip entry is 0x70 bytes; its size (+0), offset (+8), 2D slice size
//! (+0x10) and pitch in bytes (+0x1c) are read. A plane is 0x38 bytes of header followed by 15 mip entries
//! (0x6c8 in all) and its array slice stride is read at +0x10. The resource header is 0x18 bytes and the
//! first plane follows it. The other fields are the public XG header's as best recalled, and nothing read
//! by the title depends on them.

use super::layout::ResourceLayout;
use super::tiling::{SubresourceTiling, Tiling};

pub const MAX_MIPS: usize = 15;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MipOut {
    pub size_bytes: u64,
    pub offset_bytes: u64,
    pub slice_2d_size_bytes: u64,
    pub pitch_pixels: u32,
    pub pitch_bytes: u32,
    pub alignment_bytes: u32,
    pub padded_width_elements: u32,
    pub padded_height_elements: u32,
    pub padded_depth_or_array: u32,
    pub rest: [u8; 0x40],
}

impl MipOut {
    const ZERO: MipOut = MipOut {
        size_bytes: 0,
        offset_bytes: 0,
        slice_2d_size_bytes: 0,
        pitch_pixels: 0,
        pitch_bytes: 0,
        alignment_bytes: 0,
        padded_width_elements: 0,
        padded_height_elements: 0,
        padded_depth_or_array: 0,
        rest: [0; 0x40],
    };
}

#[repr(C)]
pub struct PlaneOut {
    pub usage: u32,
    pub bytes_per_element: u32,
    pub size_bytes: u64,
    /// The distance between array slices: the title addresses slice `s` of a mip as
    /// `s * slice_stride_bytes + mip.offset_bytes`.
    pub slice_stride_bytes: u64,
    pub base_alignment_bytes: u32,
    pub rest: [u8; 0x1c],
    pub mips: [MipOut; MAX_MIPS],
}

#[repr(C)]
pub struct ResourceOut {
    pub size_bytes: u64,
    pub base_alignment_bytes: u32,
    pub planes: u32,
    pub mip_levels: u32,
    pub dimension: u32,
    pub plane: [PlaneOut; 1],
}

const _: () = {
    assert!(std::mem::size_of::<MipOut>() == 0x70);
    assert!(std::mem::offset_of!(PlaneOut, mips) == 0x38);
    assert!(std::mem::size_of::<PlaneOut>() == 0x6c8);
    assert!(std::mem::offset_of!(ResourceOut, plane) == 0x18);
};

/// Bytes of a `ResourceOut` this layout fills: the header, the plane's header and the levels in use.
pub fn resource_bytes(levels: usize) -> usize {
    std::mem::offset_of!(ResourceOut, plane)
        + std::mem::offset_of!(PlaneOut, mips)
        + levels * std::mem::size_of::<MipOut>()
}

pub fn mip_out(layout: &ResourceLayout, i: usize) -> MipOut {
    let m = &layout.mips[i];
    MipOut {
        size_bytes: m.size,
        offset_bytes: m.offset,
        slice_2d_size_bytes: m.slice_stride,
        pitch_pixels: m.padded_width_elements,
        pitch_bytes: m.pitch_bytes,
        alignment_bytes: layout.alignment,
        padded_width_elements: m.padded_width_elements,
        padded_height_elements: m.padded_height_elements,
        padded_depth_or_array: m.padded_depth,
        rest: [0; 0x40],
    }
}

/// `dimension` is the description's `D3D12_RESOURCE_DIMENSION`.
pub fn resource_out(layout: &ResourceLayout, dimension: u32) -> Option<Box<ResourceOut>> {
    if layout.mips.is_empty() || layout.mips.len() > MAX_MIPS {
        return None;
    }
    let mut mips = [MipOut::ZERO; MAX_MIPS];
    for (i, mip) in mips.iter_mut().enumerate().take(layout.mips.len()) {
        *mip = mip_out(layout, i);
    }
    let slices = u64::from(layout.slices.max(1));
    let plane = PlaneOut {
        usage: 0,
        bytes_per_element: layout.element_bytes,
        size_bytes: layout.size,
        slice_stride_bytes: if layout.slice_bytes != 0 {
            layout.slice_bytes
        } else {
            layout.size / slices
        },
        base_alignment_bytes: layout.alignment,
        rest: [0; 0x1c],
        mips,
    };
    Some(Box::new(ResourceOut {
        size_bytes: layout.size,
        base_alignment_bytes: layout.alignment,
        planes: 1,
        mip_levels: layout.mips.len() as u32,
        dimension,
        plane: [plane],
    }))
}

/// `D3D12_PACKED_MIP_INFO`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PackedMipInfo {
    pub standard_mips: u8,
    pub packed_mips: u8,
    pub tiles_for_packed_mips: u32,
    pub start_tile: u32,
}

/// `D3D12_TILE_SHAPE`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TileShape {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
}

/// `D3D12_SUBRESOURCE_TILING`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SubresourceTilingOut {
    pub width_tiles: u32,
    pub height_tiles: u16,
    pub depth_tiles: u16,
    pub start_tile: u32,
}

const _: () = {
    assert!(std::mem::size_of::<PackedMipInfo>() == 12);
    assert!(std::mem::size_of::<TileShape>() == 12);
    assert!(std::mem::size_of::<SubresourceTilingOut>() == 12);
};

pub fn packed_mip_info(t: &Tiling) -> PackedMipInfo {
    PackedMipInfo {
        standard_mips: t.standard_mips,
        packed_mips: t.packed_mips,
        tiles_for_packed_mips: t.packed_tiles,
        start_tile: t.packed_start_tile,
    }
}

pub fn tile_shape(t: &Tiling) -> TileShape {
    TileShape {
        width: t.shape[0],
        height: t.shape[1],
        depth: t.shape[2],
    }
}

pub fn subresource_tiling(t: &SubresourceTiling) -> SubresourceTilingOut {
    SubresourceTilingOut {
        width_tiles: t.width_tiles,
        height_tiles: t.height_tiles,
        depth_tiles: t.depth_tiles,
        start_tile: t.start_tile,
    }
}
