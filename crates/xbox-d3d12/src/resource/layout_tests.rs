use super::layout::*;
use super::tiling::TileMode;

#[test]
fn one_mip_is_its_padded_surface() {
    let layout = compact_layout(TileMode::Sw64kD, 100, 100, 1, 4, 1).unwrap();
    assert_eq!(layout.size, 65536);
    assert_eq!(layout.first_tail, 1);
    assert_eq!(layout.mips[0].padded_w, 128);
    assert!(!layout.mips[0].in_tail);
}

#[test]
fn small_mips_share_the_first_tile() {
    let layout = compact_layout(TileMode::Sw64kD, 256, 256, 9, 4, 1).unwrap();
    assert_eq!(layout.first_tail, 2);
    assert_eq!(layout.size, 65536 + 65536 + 262144);
    assert_eq!(layout.mips[1].offset, 65536);
    assert_eq!(layout.mips[0].offset, 131072);
    let origin = |i: usize| (layout.mips[i].tile_x, layout.mips[i].tile_y);
    assert_eq!(origin(2), (64, 0));
    assert_eq!(origin(3), (0, 64));
    assert!(
        layout.mips[2..]
            .iter()
            .all(|m| m.in_tail && m.region == 65536)
    );
}

#[test]
fn tail_mips_stay_inside_the_first_tile() {
    for (w, h, element, block) in [
        (256, 256, 4, 1),
        (512, 128, 8, 4),
        (1024, 1024, 16, 4),
        (64, 64, 1, 1),
    ] {
        let mips = 32 - u32::max(w, h).leading_zeros();
        let layout = compact_layout(TileMode::Sw64kD, w, h, mips, element, block).unwrap();
        for m in layout.mips.iter().filter(|m| m.in_tail) {
            for (x, y) in [(0, 0), (m.blocks_w - 1, m.blocks_h - 1)] {
                let at = layout.block_offset(m.index, x, y).unwrap();
                assert!(at < 65536, "{w}x{h} mip {}: {at}", m.index);
            }
        }
    }
}

#[test]
fn blocks_of_different_mips_never_share_a_byte() {
    let layout = compact_layout(TileMode::Sw4kS, 100, 70, 7, 4, 1).unwrap();
    let mut owner = std::collections::HashMap::new();
    for m in &layout.mips {
        for y in 0..m.blocks_h {
            for x in 0..m.blocks_w {
                let at = layout.block_offset(m.index, x, y).unwrap();
                assert!(at + 4 <= layout.size);
                assert_eq!(owner.insert(at, m.index), None);
            }
        }
    }
}

#[test]
fn compressed_formats_count_blocks() {
    let layout = compact_layout(TileMode::Sw64kD, 1024, 512, 11, 8, 4).unwrap();
    assert_eq!(layout.mips[0].blocks_w, 256);
    assert_eq!(layout.mips[0].blocks_h, 128);
    assert_eq!(layout.mips[10].blocks_w, 1);
    assert_eq!(layout.mips[3].blocks_w, 32);
}

#[test]
fn bad_descriptions_are_refused() {
    assert_eq!(
        compact_layout(TileMode::Sw64kD, 64, 64, 8, 4, 1),
        Err(LayoutError::Mips {
            width: 64,
            height: 64,
            mips: 8
        })
    );
    assert_eq!(
        compact_layout(TileMode::Sw64kD, 64, 64, 1, 12, 1),
        Err(LayoutError::Element(12))
    );
    assert_eq!(
        compact_layout(TileMode::Sw64kD, 64, 64, 1, 4, 2),
        Err(LayoutError::Block(2))
    );
    assert_eq!(
        compact_layout(TileMode::Sw64kD, 0, 64, 1, 4, 1),
        Err(LayoutError::Empty)
    );
}

#[test]
fn a_mip_survives_writing_and_reading_back() {
    let layout = compact_layout(TileMode::Sw64kD, 256, 256, 9, 4, 1).unwrap();
    let mut memory = vec![0u8; layout.size as usize];
    for mip in [0u32, 1, 2, 5, 8] {
        let m = &layout.mips[mip as usize];
        let data: Vec<u8> = (0..m.blocks_w * m.blocks_h * 4)
            .map(|i| (i * 13 + mip) as u8)
            .collect();
        layout.write_mip(mip, &data, &mut memory).unwrap();
        assert_eq!(layout.detile_mip(mip, &memory).unwrap(), data, "mip {mip}");
    }
    assert!(layout.detile_mip(0, &memory[..100]).is_none());
}

#[test]
fn arrays_keep_slices_of_a_mip_together() {
    let array = array_layout(TileMode::Sw64kD, 256, 256, 6, 9, 4, 1).unwrap();
    assert_eq!(array.slices, 6);
    assert_eq!(array.mips[0], (6 * 65536 + 6 * 65536, 262144));
    assert_eq!(array.mips[1], (6 * 65536, 65536));
    assert_eq!(array.mips[2], (0, 65536));
    assert_eq!(array.size, 6 * 65536 + 6 * 65536 + 6 * 262144);
    let single = array_layout(TileMode::Sw64kD, 100, 100, 3, 1, 4, 1).unwrap();
    assert_eq!(single.size, 3 * 65536);
}

#[test]
fn row_major_footprints_use_the_d3d12_alignments() {
    let (footprints, total) = row_major_footprints(100, 50, 1, 3, 1, [1, 1], 4);
    assert_eq!(footprints[0].row_pitch, 512);
    assert_eq!(footprints[0].row_bytes, 400);
    assert_eq!(footprints[0].size(), 512 * 50);
    assert_eq!(footprints[1].offset, 512 * 50);
    assert_eq!(footprints[1].row_pitch, 256);
    assert_eq!(footprints[2].offset % 512, 0);
    assert_eq!(total, footprints[2].offset + footprints[2].size());
    let (bc, _) = row_major_footprints(10, 10, 1, 1, 1, [4, 4], 8);
    assert_eq!(
        (bc[0].width_blocks, bc[0].rows, bc[0].row_bytes),
        (3, 3, 24)
    );
}

#[test]
fn array_subresources_do_not_share_bytes_and_round_trip() {
    let array = array_layout(TileMode::Sw64kD, 64, 64, 3, 7, 4, 1).unwrap();
    let mut owner = std::collections::HashMap::new();
    for slice in 0..3 {
        for m in &array.slice.mips {
            for y in 0..m.blocks_h {
                for x in 0..m.blocks_w {
                    let at = array.block_offset(slice, m.index, x, y).unwrap();
                    assert!(at + 4 <= array.size);
                    assert_eq!(owner.insert(at, (slice, m.index)), None);
                }
            }
        }
    }
    let mut memory = vec![0u8; array.size as usize];
    for (slice, mip) in [(0, 0), (2, 0), (1, 3), (2, 6)] {
        let m = &array.slice.mips[mip as usize];
        let rows: Vec<u8> = (0..m.blocks_w * m.blocks_h * 4)
            .map(|i| (i + slice * 7 + mip) as u8)
            .collect();
        array.tile(slice, mip, &rows, &mut memory).unwrap();
        assert_eq!(array.detile(slice, mip, &memory).unwrap(), rows);
    }
    assert!(array.block_offset(3, 0, 0, 0).is_none());
}

#[test]
fn a_mip_has_the_blocks_of_its_halved_texel_size() {
    let layout = compact_layout(TileMode::Sw64kD, 100, 60, 7, 4, 1).unwrap();
    assert_eq!((layout.mips[3].blocks_w, layout.mips[3].blocks_h), (12, 7));
    let bc = compact_layout(TileMode::Sw64kD, 100, 100, 7, 8, 4).unwrap();
    assert_eq!((bc.mips[3].blocks_w, bc.mips[3].blocks_h), (3, 3));
    assert_eq!((bc.mips[6].blocks_w, bc.mips[6].blocks_h), (1, 1));
}

/// The addressing as it was first written: one `block_offset` per block.
mod reference {
    use super::*;

    pub fn detile(array: &ArrayLayout, slice: u32, mip: u32, memory: &[u8]) -> Vec<u8> {
        let m = &array.slice.mips[mip as usize];
        let element = array.slice.element_bytes as usize;
        let mut out = vec![0; m.blocks_w as usize * m.blocks_h as usize * element];
        for y in 0..m.blocks_h {
            for x in 0..m.blocks_w {
                let at = array.block_offset(slice, mip, x, y).unwrap() as usize;
                let line = (y * m.blocks_w + x) as usize * element;
                out[line..line + element].copy_from_slice(&memory[at..at + element]);
            }
        }
        out
    }

    pub fn tile(array: &ArrayLayout, slice: u32, mip: u32, rows: &[u8], memory: &mut [u8]) {
        let m = &array.slice.mips[mip as usize];
        let element = array.slice.element_bytes as usize;
        for y in 0..m.blocks_h {
            for x in 0..m.blocks_w {
                let at = array.block_offset(slice, mip, x, y).unwrap() as usize;
                let line = (y * m.blocks_w + x) as usize * element;
                memory[at..at + element].copy_from_slice(&rows[line..line + element]);
            }
        }
    }

    pub fn detile_mip(layout: &CompactLayout, mip: u32, tiled: &[u8]) -> Vec<u8> {
        let m = &layout.mips[mip as usize];
        let element = layout.element_bytes as usize;
        let mut out = vec![0; m.blocks_w as usize * m.blocks_h as usize * element];
        for y in 0..m.blocks_h {
            for x in 0..m.blocks_w {
                let at = layout.block_offset(mip, x, y).unwrap() as usize;
                let line = (y * m.blocks_w + x) as usize * element;
                out[line..line + element].copy_from_slice(&tiled[at..at + element]);
            }
        }
        out
    }
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn mips_of(width: u32, height: u32) -> u32 {
    32 - width.max(height).leading_zeros()
}

#[test]
fn detiling_and_tiling_match_the_block_by_block_addressing_byte_for_byte() {
    for mode in [TileMode::Sw4kS, TileMode::Sw64kD] {
        for element in [1u32, 2, 4, 8, 16] {
            for (w, h, slices, block) in [
                (256, 256, 3, 1),
                (100, 70, 2, 1),
                (37, 211, 1, 1),
                (512, 128, 2, 4),
                (4, 4, 1, 4),
                (1, 1, 1, 1),
                (1000, 3, 2, 4),
            ] {
                let mips = mips_of(w, h);
                let array = array_layout(mode, w, h, slices, mips, element, block).unwrap();
                let memory = noise(array.size as usize, u64::from(w * 31 + h + element));
                let mut rebuilt = vec![0u8; array.size as usize];
                let mut expected = vec![0u8; array.size as usize];
                for slice in 0..slices {
                    for mip in 0..mips {
                        let what = format!("{mode:?} {w}x{h} e{element} b{block} s{slice} m{mip}");
                        let rows = array.detile(slice, mip, &memory).unwrap();
                        assert_eq!(
                            rows,
                            reference::detile(&array, slice, mip, &memory),
                            "{what}"
                        );
                        array.tile(slice, mip, &rows, &mut rebuilt).unwrap();
                        reference::tile(&array, slice, mip, &rows, &mut expected);
                    }
                }
                assert!(
                    rebuilt == expected,
                    "{mode:?} {w}x{h} e{element}: tiled memory differs"
                );
            }
        }
    }
}

#[test]
fn single_slice_mips_match_the_block_by_block_addressing() {
    for mode in [TileMode::Sw4kS, TileMode::Sw64kD] {
        let layout = compact_layout(mode, 300, 130, mips_of(300, 130), 4, 1).unwrap();
        let memory = noise(layout.size as usize, 5);
        for mip in 0..layout.mips.len() as u32 {
            assert_eq!(
                layout.detile_mip(mip, &memory).unwrap(),
                reference::detile_mip(&layout, mip, &memory),
                "{mode:?} mip {mip}"
            );
        }
    }
}

fn time<T>(what: &str, work: impl FnOnce() -> T) -> (T, std::time::Duration) {
    let start = std::time::Instant::now();
    let out = work();
    let took = start.elapsed();
    println!("{what}: {took:?}");
    (out, took)
}

fn compare_speed(what: &str, mode: TileMode, width: u32, height: u32, element: u32, block: u32) {
    let mips = mips_of(width, height);
    let array = array_layout(mode, width, height, 1, mips, element, block).unwrap();
    let memory = noise(array.size as usize, 99);
    println!(
        "{what}: {width}x{height}, {mips} mips, {} MiB of tiled memory",
        array.size >> 20
    );
    let (old, old_detile) = time("  detile, block by block", || {
        (0..mips)
            .map(|mip| reference::detile(&array, 0, mip, &memory))
            .collect::<Vec<_>>()
    });
    let (new, new_detile) = time("  detile, tables and runs", || {
        (0..mips)
            .map(|mip| array.detile(0, mip, &memory).unwrap())
            .collect::<Vec<_>>()
    });
    assert!(old == new, "{what}: detiled mips differ");
    let mut old_memory = vec![0u8; array.size as usize];
    let mut new_memory = vec![0u8; array.size as usize];
    let (_, old_tile) = time("  tile, block by block", || {
        for (mip, rows) in old.iter().enumerate() {
            reference::tile(&array, 0, mip as u32, rows, &mut old_memory);
        }
    });
    let (_, new_tile) = time("  tile, tables and runs", || {
        for (mip, rows) in new.iter().enumerate() {
            array.tile(0, mip as u32, rows, &mut new_memory).unwrap();
        }
    });
    assert!(old_memory == new_memory, "{what}: tiled memory differs");
    println!(
        "  speed-up: detile {:.1}x, tile {:.1}x",
        old_detile.as_secs_f64() / new_detile.as_secs_f64().max(1e-9),
        old_tile.as_secs_f64() / new_tile.as_secs_f64().max(1e-9),
    );
}

#[test]
fn a_4k_rgba8_texture_with_mips_detiles_the_same_and_faster() {
    compare_speed("RGBA8 64K_D", TileMode::Sw64kD, 4096, 4096, 4, 1);
}

#[test]
fn a_4k_block_compressed_texture_with_mips_detiles_the_same_and_faster() {
    compare_speed("BC7 64K_D", TileMode::Sw64kD, 4096, 4096, 16, 4);
    compare_speed("BC1 4K_S", TileMode::Sw4kS, 4096, 4096, 8, 4);
}
