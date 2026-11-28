//! `GetResourceTiling`: the answer of `ID3D12Device::GetResourceTiling` for a texture, in the tiles of its
//! swizzle mode (64 KiB for the 64 KiB modes).
//!
//! The title calls the computer's slot 10 with that method's six arguments (a tile count, a packed-mip
//! description, a tile shape, an in-out subresource count, the first subresource, and the per-subresource
//! tilings) and turns the answer into the start and size arrays of its resource slot (`sub_003441f0`,
//! `sub_051fb680`): per standard mip the grid's width and height bytes and the low 16 bits of its start
//! tile, for the packed mips the tile count of the whole slice minus the standard mips', and the start
//! tile of every entry times 16 pages. Three things in that code fix the answer's shape:
//!
//! - the pack stores a resource smallest first, so the title reads the tail at tile 0 and a bigger mip
//!   further on: `start` must grow as the mip number falls, the packed tail first;
//! - the standard mips are the ones the console's layout keeps in tiles of their own, which is the
//!   address library's tail rule (`layout::compute`), not the "either side under a tile" rule of
//!   D3D12; the title merges surplus standard mips into the tail but cannot invent missing ones;
//! - arrays answer slice 0's chain; later slices follow one slice's tiles apart.

use super::layout::{Dimension, LayoutError, TextureSpec, compute_slice_major, format_info};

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

/// One tile in elements of the standard volume tile (volumes have no mip tail in the layout code).
fn volume_tile(element: u32) -> Result<[u32; 3], LayoutError> {
    if !matches!(element, 1 | 2 | 4 | 8 | 16) {
        return Err(LayoutError::Unsupported(
            "element sizes of 3 or 12 bytes in tiles",
        ));
    }
    const VOLUME: [[u32; 3]; 5] = [
        [64, 32, 32],
        [32, 32, 32],
        [32, 32, 16],
        [32, 16, 16],
        [16, 16, 16],
    ];
    Ok(VOLUME[element.trailing_zeros() as usize])
}

fn volume_tiling(spec: &TextureSpec) -> Result<Tiling, LayoutError> {
    let (element, block) = format_info(spec.format).ok_or(LayoutError::Format(spec.format))?;
    if spec.width == 0 || spec.height == 0 || spec.depth == 0 {
        return Err(LayoutError::Dimensions {
            width: spec.width,
            height: spec.height,
            depth: spec.depth,
        });
    }
    let full = 32 - spec.width.max(spec.height).max(spec.depth).leading_zeros();
    let mips = if spec.mips == 0 { full } else { spec.mips };
    if mips > full {
        return Err(LayoutError::Mips {
            mips,
            width: spec.width,
            height: spec.height,
        });
    }
    let [tw, th, td] = volume_tile(element)?;
    let extent = |i: u32| {
        (
            (spec.width.div_ceil(block) >> i).max(1),
            (spec.height.div_ceil(block) >> i).max(1),
            (spec.depth >> i).max(1),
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
    let mut grids = Vec::new();
    let mut next = packed_tiles;
    for i in (0..standard).rev() {
        let (w, h, d) = extent(i);
        let grid = SubresourceTiling {
            width_tiles: w.div_ceil(tw),
            height_tiles: h.div_ceil(th) as u16,
            depth_tiles: d.div_ceil(td) as u16,
            start_tile: next,
        };
        next += grid.width_tiles * u32::from(grid.height_tiles) * u32::from(grid.depth_tiles);
        grids.push(grid);
    }
    grids.reverse();
    let mut subresources = grids;
    subresources.extend((standard..mips).map(|_| packed_entry()));
    Ok(Tiling {
        total_tiles: next,
        standard_mips: standard as u8,
        packed_mips: packed as u8,
        packed_tiles,
        packed_start_tile: 0,
        shape: [tw * block, th * block, td],
        subresources,
    })
}

fn packed_entry() -> SubresourceTiling {
    SubresourceTiling {
        width_tiles: 0,
        height_tiles: 0,
        depth_tiles: 0,
        start_tile: NO_TILE,
    }
}

/// The tiling of a texture as the console's layout stores it: the packed tail in the first tile, then the
/// standard mips smallest first, each slice holding its whole chain.
pub fn resource_tiling(spec: &TextureSpec) -> Result<Tiling, LayoutError> {
    if spec.dimension == Dimension::D3 {
        return volume_tiling(spec);
    }
    let layout = compute_slice_major(spec)?;
    let tile = spec
        .swizzle
        .tile_bytes()?
        .ok_or(LayoutError::Unsupported("tiling of a linear texture"))?;
    let tile = u64::from(tile);
    let tiles = |bytes: u64| (bytes / tile) as u32;
    let mips = layout.mips.len();
    let standard = (layout.first_tail as usize).min(mips);
    let packed = mips - standard;
    let slice_tiles = tiles(layout.slice_bytes.max(tile));
    let mut per_slice = Vec::with_capacity(mips);
    for mip in &layout.mips[..standard] {
        per_slice.push(SubresourceTiling {
            width_tiles: mip.padded_width_elements / layout.tile_width_elements,
            height_tiles: (mip.padded_height_elements / layout.tile_height_elements) as u16,
            depth_tiles: 1,
            start_tile: tiles(mip.offset),
        });
    }
    per_slice.extend((standard..mips).map(|_| packed_entry()));
    let mut subresources = Vec::with_capacity(mips * layout.slices as usize);
    for slice in 0..layout.slices {
        for grid in &per_slice {
            let mut grid = *grid;
            if grid.start_tile != NO_TILE {
                grid.start_tile += slice * slice_tiles;
            }
            subresources.push(grid);
        }
    }
    Ok(Tiling {
        total_tiles: slice_tiles * layout.slices,
        standard_mips: standard as u8,
        packed_mips: packed as u8,
        packed_tiles: u32::from(packed > 0),
        packed_start_tile: 0,
        shape: [
            layout.tile_width_elements * layout.block,
            layout.tile_height_elements * layout.block,
            1,
        ],
        subresources,
    })
}
