//! `GetResourceTiling`: the answer of `ID3D12Device::GetResourceTiling` for a texture, in 64 KiB tiles.
//!
//! The title calls the computer's slot 10 with that method's six arguments (a tile count, a packed-mip
//! description, a tile shape, an in-out subresource count, the first subresource, and the per-subresource
//! tilings) and keeps the standard mip count, the packed tile count and each mip's tile grid.

use super::layout::{Dimension, LayoutError, TextureSpec, format_info};

/// `D3D12_SUBRESOURCE_TILING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubresourceTiling {
    pub width_tiles: u32,
    pub height_tiles: u16,
    pub depth_tiles: u16,
    pub start_tile: u32,
}

/// What `GetResourceTiling` fills in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiling {
    pub total_tiles: u32,
    pub standard_mips: u8,
    pub packed_mips: u8,
    pub packed_tiles: u32,
    pub packed_start_tile: u32,
    /// One tile in texels.
    pub shape: [u32; 3],
    /// Every subresource, slice by slice; packed mips have zero tiles and no start.
    pub subresources: Vec<SubresourceTiling>,
}

/// A packed mip's tiling entry has no start tile.
pub const NO_TILE: u32 = u32::MAX;

/// One tile in elements: the 64 KiB tile of the console's modes (2D) or the standard volume tile.
fn tile_elements(dimension: Dimension, element: u32) -> Result<[u32; 3], LayoutError> {
    if !matches!(element, 1 | 2 | 4 | 8 | 16) {
        return Err(LayoutError::Unsupported(
            "element sizes of 3 or 12 bytes in tiles",
        ));
    }
    let log = element.trailing_zeros();
    Ok(match dimension {
        Dimension::D2 => [1 << (8 - log / 2), 1 << (8 - log.div_ceil(2)), 1],
        Dimension::D3 => {
            const VOLUME: [[u32; 3]; 5] = [
                [64, 32, 32],
                [32, 32, 32],
                [32, 32, 16],
                [32, 16, 16],
                [16, 16, 16],
            ];
            VOLUME[log as usize]
        }
    })
}

pub fn resource_tiling(spec: &TextureSpec) -> Result<Tiling, LayoutError> {
    let (element, block) = format_info(spec.format).ok_or(LayoutError::Format(spec.format))?;
    if spec.width == 0 || spec.height == 0 || spec.depth == 0 {
        return Err(LayoutError::Dimensions {
            width: spec.width,
            height: spec.height,
            depth: spec.depth,
        });
    }
    let volume = spec.dimension == Dimension::D3;
    let full = 32
        - spec
            .width
            .max(spec.height)
            .max(if volume { spec.depth } else { 1 })
            .leading_zeros();
    let mips = if spec.mips == 0 { full } else { spec.mips };
    if mips > full {
        return Err(LayoutError::Mips {
            mips,
            width: spec.width,
            height: spec.height,
        });
    }
    let [tw, th, td] = tile_elements(spec.dimension, element)?;
    let slices = if volume {
        1
    } else {
        spec.depth * if spec.cube { 6 } else { 1 }
    };
    let extent = |i: u32| {
        (
            (spec.width.div_ceil(block) >> i).max(1),
            (spec.height.div_ceil(block) >> i).max(1),
            if volume { (spec.depth >> i).max(1) } else { 1 },
        )
    };
    // A mip is packed once either side is smaller than a tile, and every later one with it.
    let standard = (0..mips)
        .take_while(|&i| {
            let (w, h, d) = extent(i);
            w >= tw && h >= th && d >= td
        })
        .count() as u32;
    let packed = mips - standard;
    let packed_tiles = u32::from(packed > 0);

    let mut per_slice = Vec::new();
    let mut tiles_in_slice = 0u32;
    for i in 0..mips {
        if i < standard {
            let (w, h, d) = extent(i);
            let grid = SubresourceTiling {
                width_tiles: w.div_ceil(tw),
                height_tiles: h.div_ceil(th) as u16,
                depth_tiles: d.div_ceil(td) as u16,
                start_tile: tiles_in_slice,
            };
            tiles_in_slice +=
                grid.width_tiles * u32::from(grid.height_tiles) * u32::from(grid.depth_tiles);
            per_slice.push(grid);
        } else {
            per_slice.push(SubresourceTiling {
                width_tiles: 0,
                height_tiles: 0,
                depth_tiles: 0,
                start_tile: NO_TILE,
            });
        }
    }
    let standard_tiles = tiles_in_slice;
    let slice_tiles = standard_tiles + packed_tiles;
    let mut subresources = Vec::with_capacity((mips * slices) as usize);
    for slice in 0..slices {
        for grid in &per_slice {
            let mut grid = *grid;
            if grid.start_tile != NO_TILE {
                grid.start_tile += slice * slice_tiles;
            }
            subresources.push(grid);
        }
    }
    Ok(Tiling {
        total_tiles: slice_tiles * slices,
        standard_mips: standard as u8,
        packed_mips: packed as u8,
        packed_tiles,
        packed_start_tile: if packed > 0 { standard_tiles } else { 0 },
        shape: [tw * block, th * block, td],
        subresources,
    })
}
