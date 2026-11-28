use super::*;

const GPU: u64 = 0x2_0000_0000;
const POOL: u64 = 0x4_0000_0000;

type Entries<'a> = &'a [(u32, u32, u32)];

/// Region records and entries laid out as the title's mapper writes them.
struct Call {
    records: Vec<u8>,
    entries: Vec<Vec<u8>>,
}

impl Call {
    fn new(regions: &[(u64, Entries)]) -> Call {
        let entries: Vec<Vec<u8>> = regions
            .iter()
            .map(|(_, list)| {
                list.iter()
                    .flat_map(|(kind, tile, count)| {
                        [*kind, *tile, *count]
                            .into_iter()
                            .flat_map(u32::to_le_bytes)
                    })
                    .collect()
            })
            .collect();
        let mut records = Vec::new();
        for ((address, list), bytes) in regions.iter().zip(&entries) {
            records.extend_from_slice(&address.to_le_bytes());
            records.extend_from_slice(&(list.len() as u32).to_le_bytes());
            records.extend_from_slice(&0xdead_beefu32.to_le_bytes());
            records.extend_from_slice(&(bytes.as_ptr() as u64).to_le_bytes());
        }
        Call { records, entries }
    }

    fn read(&self, count: u32) -> TileMapX {
        let _keep = &self.entries;
        // SAFETY: the records and entries were laid out above and outlive the call.
        unsafe { TileMapX::read(count, self.records.as_ptr().cast(), POOL, 4096) }
    }
}

#[derive(Default)]
struct Recorder {
    log: Vec<String>,
    refuse: Option<u64>,
}

impl TileBinder for Recorder {
    fn bind(&mut self, va: u64, host: u64, len: u64) -> Result<(), String> {
        if self.refuse == Some(va) {
            return Err(format!("refused {va:#x}"));
        }
        self.log.push(format!("bind {va:#x} {host:#x} {len:#x}"));
        Ok(())
    }

    fn unbind(&mut self, va: u64, len: u64) -> Result<(), String> {
        self.log.push(format!("unbind {va:#x} {len:#x}"));
        Ok(())
    }
}

#[test]
fn regions_and_entries_are_read_from_the_titles_layout() {
    let call = Call::new(&[
        (GPU, &[(KIND_MAP, 7, 1), (KIND_MAP, 3, 1)]),
        (GPU + 40 * TILE, &[(KIND_NULL, 0, 5)]),
    ]);
    let map = call.read(2);
    assert_eq!((map.pool, map.pool_tiles), (POOL, 4096));
    assert_eq!(map.regions.len(), 2);
    assert_eq!(map.regions[0].address, GPU);
    assert_eq!(
        map.regions[0].entries,
        vec![
            TileEntry {
                kind: KIND_MAP,
                tile: 7,
                count: 1
            },
            TileEntry {
                kind: KIND_MAP,
                tile: 3,
                count: 1
            },
        ]
    );
    assert_eq!(map.regions[1].entries[0].kind, KIND_NULL);
    assert_eq!(map.regions[1].entries[0].count, 5);
}

#[test]
fn a_null_array_or_no_regions_reads_as_empty() {
    // SAFETY: a null array is allowed.
    let map = unsafe { TileMapX::read(3, std::ptr::null(), POOL, 0) };
    assert!(map.regions.is_empty());
    let call = Call::new(&[(GPU, &[(KIND_MAP, 1, 1)])]);
    assert!(call.read(0).regions.is_empty());
}

#[test]
fn a_region_without_entries_is_skipped_and_an_absurd_count_is_refused() {
    let call = Call::new(&[(GPU, &[]), (GPU + TILE, &[(KIND_MAP, 1, 1)])]);
    let map = call.read(2);
    assert_eq!(map.regions.len(), 1);
    assert_eq!(map.regions[0].address, GPU + TILE);
    assert!(call.read(MAX_REGIONS + 1).regions.is_empty());
}

#[test]
fn entries_cover_consecutive_tiles_and_neighbours_join() {
    let call = Call::new(&[(
        GPU,
        &[
            (KIND_MAP, 10, 1),
            (KIND_MAP, 11, 1),
            (KIND_MAP, 40, 1),
            (KIND_NULL, 0, 2),
        ],
    )]);
    let (edits, problems) = call.read(1).plan();
    assert!(problems.is_empty());
    assert_eq!(
        edits,
        vec![
            TileEdit::Bind {
                va: GPU,
                host: POOL + 10 * TILE,
                len: 2 * TILE
            },
            TileEdit::Bind {
                va: GPU + 2 * TILE,
                host: POOL + 40 * TILE,
                len: TILE
            },
            TileEdit::Unbind {
                va: GPU + 3 * TILE,
                len: 2 * TILE
            },
        ]
    );
}

#[test]
fn a_run_of_tiles_in_one_entry_maps_consecutive_pool_tiles() {
    let call = Call::new(&[(GPU, &[(KIND_MAP, 100, 4)])]);
    let (edits, _) = call.read(1).plan();
    assert_eq!(
        edits,
        vec![TileEdit::Bind {
            va: GPU,
            host: POOL + 100 * TILE,
            len: 4 * TILE
        }]
    );
}

#[test]
fn the_edits_follow_the_order_of_the_regions() {
    let call = Call::new(&[
        (GPU + 8 * TILE, &[(KIND_NULL, 0, 3)]),
        (GPU + 8 * TILE, &[(KIND_MAP, 5, 1)]),
    ]);
    let mut recorder = Recorder::default();
    let problems = apply(&call.read(2), &mut recorder);
    assert!(problems.is_empty());
    assert_eq!(
        recorder.log,
        vec![
            format!("unbind {:#x} {:#x}", GPU + 8 * TILE, 3 * TILE),
            format!(
                "bind {:#x} {:#x} {:#x}",
                GPU + 8 * TILE,
                POOL + 5 * TILE,
                TILE
            ),
        ]
    );
}

#[test]
fn an_unknown_kind_still_takes_its_place_in_the_region() {
    let call = Call::new(&[(GPU, &[(9, 0, 2), (KIND_MAP, 1, 1)])]);
    let (edits, problems) = call.read(1).plan();
    assert_eq!(problems.len(), 1);
    assert_eq!(
        edits,
        vec![TileEdit::Bind {
            va: GPU + 2 * TILE,
            host: POOL + TILE,
            len: TILE
        }]
    );
}

#[test]
fn an_unaligned_region_or_pool_is_reported_and_nothing_is_bound() {
    let call = Call::new(&[(GPU + 0x1000, &[(KIND_MAP, 1, 1)])]);
    let (edits, problems) = call.read(1).plan();
    assert!(edits.is_empty());
    assert_eq!(problems.len(), 1);

    let call = Call::new(&[(GPU, &[(KIND_MAP, 1, 1), (KIND_MAP, 2, 1)])]);
    let mut map = call.read(1);
    map.pool = POOL + 0x10;
    let (edits, problems) = map.plan();
    assert!(edits.is_empty());
    assert_eq!(problems.len(), 1);
    map.pool = 0;
    assert!(map.plan().0.is_empty());
}

#[test]
fn a_failed_edit_is_reported_and_the_rest_still_run() {
    let call = Call::new(&[
        (GPU, &[(KIND_MAP, 1, 1)]),
        (GPU + 4 * TILE, &[(KIND_MAP, 2, 1)]),
    ]);
    let mut recorder = Recorder {
        refuse: Some(GPU),
        ..Default::default()
    };
    let problems = apply(&call.read(2), &mut recorder);
    assert_eq!(problems, vec![format!("refused {GPU:#x}")]);
    assert_eq!(recorder.log.len(), 1);
}

#[test]
fn the_address_space_shows_pool_tiles_at_gpu_addresses_and_clears_them() {
    use crate::memory::testing::*;
    use crate::memory::{AddressSpace, Config};

    let gpus = TestGpu::open_all();
    if gpus.is_empty() {
        eprintln!("skipped: no GPU with sparse binding and host import");
    }
    for gpu in &gpus {
        let mut space = AddressSpace::new(
            gpu.handles.clone(),
            Config {
                base: 0,
                size: Some(1 << 38),
                chunk: 1 << 30,
            },
        )
        .unwrap();
        let pool = Region::new(8 * TILE, false);
        // Near the pool: some GPUs bound the window to 4 GiB.
        let view = 1u64 << 31;
        let call = Call::new(&[
            (view, &[(KIND_MAP, 5, 1), (KIND_MAP, 2, 1)]),
            (view + 6 * TILE, &[(KIND_MAP, 7, 1)]),
        ]);
        let mut map = call.read(2);
        map.pool = pool.address - 2 * TILE;
        let problems = apply_to_space(&map, &mut space);
        assert!(problems.is_empty(), "{problems:?}");
        let bound = |tile: u64| space.is_bound(view + tile * TILE);
        assert!(bound(0) && bound(1) && !bound(2) && bound(6));

        let call = Call::new(&[(view, &[(KIND_NULL, 0, 2)])]);
        assert!(apply_to_space(&call.read(1), &mut space).is_empty());
        assert!(
            !space.is_bound(view)
                && !space.is_bound(view + TILE)
                && space.is_bound(view + 6 * TILE)
        );
    }
}
