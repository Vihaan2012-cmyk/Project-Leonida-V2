//! `CopyIntoSubresource` and `CopyFromSubresource`: moving one subresource between row-major memory and a
//! texture in its swizzle mode.
//!
//! Only the modes whose equations are measured are moved: linear, `SW_4KB_S` and `SW_64KB_D` for 2D
//! subresources. Everything else is reported, not guessed.

use assets::texture::tiling::{TileSize, intra_tile_offset, tile_dims};
use thiserror::Error;

use super::layout::{Dimension, ResourceLayout, SwizzleMode};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CopyError {
    #[error("swizzle mode {0} has no measured tile equation")]
    Mode(u32),
    #[error("tiled volumes have no measured copy")]
    Volume,
    #[error("subresource {subresource} is not in a texture of {levels} levels and {slices} slices")]
    Subresource {
        subresource: u32,
        levels: usize,
        slices: u32,
    },
    #[error("a {have} byte buffer is too small for the {need} bytes the subresource spans")]
    Short { have: usize, need: u64 },
}

/// Where one subresource lives: the byte offset of its region and the tile grid it is addressed through.
struct Placement {
    base: u64,
    width: u32,
    height: u32,
    depth: u32,
    element: usize,
    kind: Kind,
    /// Distance between depth slices of a linear volume.
    z_stride: u64,
}

enum Kind {
    Linear { pitch: u64 },
    Tiled(Grid),
}

struct Grid {
    tile: TileSize,
    log2_element: u32,
    tiles_per_row: u32,
    origin_x: u32,
    origin_y: u32,
}

fn split(layout: &ResourceLayout, subresource: u32) -> Result<(usize, u32), CopyError> {
    let levels = layout.mips.len();
    let slices = layout.slices.max(1);
    if levels == 0 || subresource as usize >= levels * slices as usize {
        return Err(CopyError::Subresource {
            subresource,
            levels,
            slices,
        });
    }
    Ok((subresource as usize % levels, subresource / levels as u32))
}

fn place(
    layout: &ResourceLayout,
    mode: SwizzleMode,
    dimension: Dimension,
    subresource: u32,
) -> Result<Placement, CopyError> {
    let (mip, slice) = split(layout, subresource)?;
    let m = &layout.mips[mip];
    let slice_base = if layout.mip_major {
        u64::from(slice) * m.slice_stride
    } else {
        u64::from(slice) * layout.slice_bytes
    };
    let element = layout.element_bytes as usize;
    let depth = if dimension == Dimension::D3 {
        m.padded_depth.max(1)
    } else {
        1
    };
    let kind = match mode.tile_bytes() {
        Ok(None) => Kind::Linear {
            pitch: u64::from(m.pitch_bytes),
        },
        Ok(Some(_)) if dimension == Dimension::D3 => return Err(CopyError::Volume),
        Ok(Some(bytes)) => {
            let tile = match (mode.0, TileSize::from_bytes(bytes)) {
                (5 | 10, Some(tile)) => tile,
                _ => return Err(CopyError::Mode(mode.0)),
            };
            let (tw, _) = tile_dims(tile, element.trailing_zeros());
            Kind::Tiled(Grid {
                tile,
                log2_element: element.trailing_zeros(),
                tiles_per_row: if m.in_tail {
                    1
                } else {
                    m.padded_width_elements / tw
                },
                origin_x: m.tail_x,
                origin_y: m.tail_y,
            })
        }
        Err(_) => return Err(CopyError::Mode(mode.0)),
    };
    Ok(Placement {
        base: slice_base + m.offset,
        width: m.width_elements,
        height: m.height_elements,
        depth,
        element,
        kind,
        z_stride: m.slice_stride,
    })
}

/// Byte offsets of the columns and of the rows of the subresource from its base. The in-tile address bits are
/// a permutation of x and y bits, so an element's offset is the sum of its column's and its row's.
fn offsets(p: &Placement) -> (Vec<u64>, Vec<u64>) {
    match &p.kind {
        Kind::Linear { pitch } => (
            (0..p.width)
                .map(|x| u64::from(x) * p.element as u64)
                .collect(),
            (0..p.height).map(|y| u64::from(y) * pitch).collect(),
        ),
        Kind::Tiled(g) => {
            let (tw, th) = tile_dims(g.tile, g.log2_element);
            let tile_bytes = u64::from(g.tile.bytes());
            let columns = (0..p.width)
                .map(|x| {
                    let x = x + g.origin_x;
                    u64::from(x / tw) * tile_bytes
                        + u64::from(intra_tile_offset(g.tile, g.log2_element, x, 0))
                })
                .collect();
            let rows = (0..p.height)
                .map(|y| {
                    let y = y + g.origin_y;
                    u64::from(y / th) * u64::from(g.tiles_per_row) * tile_bytes
                        + u64::from(intra_tile_offset(g.tile, g.log2_element, 0, y))
                })
                .collect();
            (columns, rows)
        }
    }
}

/// Byte offset from the start of the texture memory of element `(x, y)` of depth slice `z` of a subresource: the
/// address `walk` visits for it, without walking the subresource. Coordinates are in elements (blocks for
/// compressed formats).
pub fn texel_offset(
    layout: &ResourceLayout,
    mode: SwizzleMode,
    dimension: Dimension,
    subresource: u32,
    x: u32,
    y: u32,
    z: u32,
) -> Result<u64, CopyError> {
    let p = place(layout, mode, dimension, subresource)?;
    let in_plane = match &p.kind {
        Kind::Linear { pitch } => u64::from(y) * pitch + u64::from(x) * p.element as u64,
        Kind::Tiled(g) => {
            let (tw, th) = tile_dims(g.tile, g.log2_element);
            let tile_bytes = u64::from(g.tile.bytes());
            let (x, y) = (x + g.origin_x, y + g.origin_y);
            u64::from(y / th) * u64::from(g.tiles_per_row) * tile_bytes
                + u64::from(x / tw) * tile_bytes
                + u64::from(intra_tile_offset(g.tile, g.log2_element, x, y))
        }
    };
    Ok(p.base + u64::from(z) * p.z_stride + in_plane)
}

/// Calls `visit(texture offset, linear offset)` for every element of the subresource.
#[allow(clippy::too_many_arguments)]
fn walk(
    layout: &ResourceLayout,
    mode: SwizzleMode,
    dimension: Dimension,
    subresource: u32,
    row_pitch: usize,
    slice_pitch: usize,
    texture_len: usize,
    linear_len: usize,
    mut visit: impl FnMut(usize, usize),
) -> Result<(), CopyError> {
    let p = place(layout, mode, dimension, subresource)?;
    let (columns, rows) = offsets(&p);
    let row = p.width as usize * p.element;
    let row_pitch = if row_pitch == 0 { row } else { row_pitch };
    let slice_pitch = if slice_pitch == 0 {
        row_pitch * p.height as usize
    } else {
        slice_pitch
    };
    let linear_need = (u64::from(p.depth) - 1) * slice_pitch as u64
        + (u64::from(p.height) - 1) * row_pitch as u64
        + row as u64;
    if (linear_len as u64) < linear_need {
        return Err(CopyError::Short {
            have: linear_len,
            need: linear_need,
        });
    }
    let reach = p.base
        + columns.iter().max().copied().unwrap_or(0)
        + rows.iter().max().copied().unwrap_or(0)
        + p.element as u64
        + (u64::from(p.depth) - 1) * p.z_stride;
    if (texture_len as u64) < reach {
        return Err(CopyError::Short {
            have: texture_len,
            need: reach,
        });
    }
    for z in 0..p.depth as usize {
        let z_texture = p.base + z as u64 * p.z_stride;
        for (y, row_offset) in rows.iter().enumerate() {
            let line = z * slice_pitch + y * row_pitch;
            for (x, column_offset) in columns.iter().enumerate() {
                visit(
                    (z_texture + row_offset + column_offset) as usize,
                    line + x * p.element,
                );
            }
        }
    }
    Ok(())
}

/// Row-major `linear` into the texture memory `texture`.
#[allow(clippy::too_many_arguments)]
pub fn copy_into(
    layout: &ResourceLayout,
    mode: SwizzleMode,
    dimension: Dimension,
    subresource: u32,
    linear: &[u8],
    row_pitch: usize,
    slice_pitch: usize,
    texture: &mut [u8],
) -> Result<(), CopyError> {
    let element = layout.element_bytes as usize;
    let texture_len = texture.len();
    walk(
        layout,
        mode,
        dimension,
        subresource,
        row_pitch,
        slice_pitch,
        texture_len,
        linear.len(),
        |to, from| texture[to..to + element].copy_from_slice(&linear[from..from + element]),
    )
}

/// The texture memory `texture` into row-major `linear`.
#[allow(clippy::too_many_arguments)]
pub fn copy_from(
    layout: &ResourceLayout,
    mode: SwizzleMode,
    dimension: Dimension,
    subresource: u32,
    texture: &[u8],
    row_pitch: usize,
    slice_pitch: usize,
    linear: &mut [u8],
) -> Result<(), CopyError> {
    let element = layout.element_bytes as usize;
    let linear_len = linear.len();
    walk(
        layout,
        mode,
        dimension,
        subresource,
        row_pitch,
        slice_pitch,
        texture.len(),
        linear_len,
        |from, to| linear[to..to + element].copy_from_slice(&texture[from..from + element]),
    )
}
