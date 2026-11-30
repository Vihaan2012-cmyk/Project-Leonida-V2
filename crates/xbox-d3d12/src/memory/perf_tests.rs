//! Timings of what a submission does to find the CPU's writes; run with `--ignored --nocapture`.

use std::time::Instant;

use super::dirty::*;
use super::testing::*;

fn ms(t: Instant, per: u32) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0 / f64::from(per)
}

#[test]
#[ignore = "timing"]
fn bench_set_operations_over_thousands_of_runs() {
    let n = 20_000u64;
    let mut stale = RangeSet::default();
    for i in 0..n {
        stale.add(i * 8192 + 1024, i * 8192 + 5000);
    }
    let runs: Vec<(u64, u64)> = (0..n).map(|i| (i * 8192, i * 8192 + 4096)).collect();
    let t = Instant::now();
    let mut kept = 0;
    for _ in 0..50 {
        kept += subtract(&runs, &stale).len() + intersect(&runs, &stale).len();
    }
    eprintln!(
        "subtract + intersect of {n} runs against {n} ranges: {:.3} ms ({kept})",
        ms(t, 50)
    );
    let t = Instant::now();
    for round in 0..20u64 {
        for i in 0..n {
            stale.remove(i * 8192 + 2000 + round, i * 8192 + 2100 + round);
        }
    }
    eprintln!("{} removes: {:.3} ms", 20 * n, ms(t, 1));
}

#[test]
#[ignore = "timing"]
fn bench_scanning_idle_write_watched_memory() {
    let tiles = 256u64;
    let len = tiles * TILE;
    let region = Region::new(len, true);
    for offset in (0..len).step_by(4096) {
        region.touch(offset, 1);
    }
    let at = region.address;
    let mut state = Tiles::default();
    let mut scanner = Scanner::default();
    scanner.quiet = true;
    let mut out = Vec::new();
    for _ in 0..40 {
        out.clear();
        assert!(scanner.scan(&mut state, at, len, 0, &mut out));
    }
    let t = Instant::now();
    for round in 0..64u32 {
        scanner.round = round;
        out.clear();
        scanner.scan(&mut state, at, len, 0, &mut out);
    }
    eprintln!(
        "a quiet scan of {} MiB, 8 rounds: {:.3} ms",
        len >> 20,
        ms(t, 64)
    );
    let t = Instant::now();
    for _ in 0..64 {
        let _ = fetch(at, at + len);
    }
    eprintln!("one fetch over the same: {:.3} ms", ms(t, 64));
    let t = Instant::now();
    for _ in 0..4000 {
        let _ = fetch(at + 5 * TILE, at + 5 * TILE + 64 * 1024);
    }
    eprintln!("small fetch of 64 KiB: {:.4} ms", ms(t, 4000));
}

#[test]
#[ignore = "timing"]
fn bench_walking_every_bound_piece_against_a_cached_list() {
    use std::collections::{BTreeMap, HashMap};

    use crate::descriptor::fasthash::FastMap;

    let n = 40_000u64;
    let extents: BTreeMap<u64, (u64, u64)> = (0..n).map(|i| (i << 16, (1 << 16, i / 4))).collect();
    let std_map: HashMap<u64, u64> = (0..n / 4).map(|i| (i, i % 3)).collect();
    let fast_map: FastMap<u64, u64> = (0..n / 4).map(|i| (i, i % 3)).collect();
    let t = Instant::now();
    let mut sum = 0;
    for _ in 0..200 {
        for (&va, &(len, memory)) in &extents {
            if std_map.get(&memory) == Some(&1) {
                sum += va + len;
            }
        }
    }
    eprintln!(
        "40000 pieces, BTreeMap walk + std HashMap: {:.3} ms ({sum})",
        ms(t, 200)
    );
    let t = Instant::now();
    for _ in 0..200 {
        for (&va, &(len, memory)) in &extents {
            if fast_map.get(&memory) == Some(&1) {
                sum += va + len;
            }
        }
    }
    eprintln!(
        "40000 pieces, BTreeMap walk + FastMap: {:.3} ms ({sum})",
        ms(t, 200)
    );
    let list: Vec<(u64, u64, u64)> = extents
        .iter()
        .filter(|(_, (_, m))| fast_map.get(m) == Some(&1))
        .map(|(&va, &(len, m))| (va, len, m))
        .collect();
    let t = Instant::now();
    for _ in 0..200 {
        for &(va, len, _) in &list {
            sum += va + len;
        }
    }
    eprintln!(
        "{} watched pieces, cached list: {:.4} ms ({sum})",
        list.len(),
        ms(t, 200)
    );
}
