//! Lookups for `Resources::refresh_written_in`, which asked every resource at every submission what the host had
//! written over: spans of address space by owner that answer for the ranges written only, and a hash of a
//! texture's bytes that tells a rewrite of the same bytes from a change.

use std::collections::BTreeMap;

use super::ResourceId;

/// Half-open spans of address space, one for each owner, found by the ranges they overlap.
#[derive(Default)]
pub struct Spans {
    spans: BTreeMap<(u64, ResourceId), u64>,
    /// The longest span ever held: no span that starts earlier than this before a range reaches it.
    reach: u64,
}

impl Spans {
    pub fn insert(&mut self, start: u64, id: ResourceId, len: u64) {
        self.reach = self.reach.max(len);
        self.spans.insert((start, id), len);
    }

    pub fn remove(&mut self, start: u64, id: ResourceId) -> bool {
        self.spans.remove(&(start, id)).is_some()
    }

    pub fn contains(&self, start: u64, id: ResourceId) -> bool {
        self.spans.contains_key(&(start, id))
    }

    pub fn keys(&self) -> impl Iterator<Item = (u64, ResourceId)> + '_ {
        self.spans.keys().copied()
    }

    pub fn clear(&mut self) {
        self.spans.clear();
        self.reach = 0;
    }

    /// The owners of spans that overlap one of `ranges`, an owner once for every range it overlaps.
    pub fn overlapping<'a>(
        &'a self,
        ranges: &'a [(u64, u64)],
    ) -> impl Iterator<Item = (u64, ResourceId)> + 'a {
        ranges.iter().flat_map(move |&(lo, hi)| {
            self.spans
                .range((lo.saturating_sub(self.reach), 0)..(hi, 0))
                .filter(move |&(&(start, _), &len)| start + len > lo)
                .map(|(&(start, id), _)| (start, id))
        })
    }
}

/// A hash of `bytes` that reads them four words at a time.
pub fn content_hash(bytes: &[u8]) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut lanes: [u64; 4] = [
        0x243f_6a88_85a3_08d3,
        0x1319_8a2e_0370_7344,
        0xa409_3822_299f_31d0,
        0x082e_fa98_ec4e_6c89,
    ];
    let mix = |lane: u64, word: u64| {
        let x = (lane ^ word).wrapping_mul(K);
        x ^ (x >> 32)
    };
    let mut blocks = bytes.chunks_exact(32);
    for block in &mut blocks {
        for (lane, word) in lanes.iter_mut().zip(block.chunks_exact(8)) {
            *lane = mix(
                *lane,
                u64::from_le_bytes(word.try_into().expect("eight bytes")),
            );
        }
    }
    let rest = blocks.remainder();
    let mut tail = [0u8; 32];
    tail[..rest.len()].copy_from_slice(rest);
    for (lane, word) in lanes.iter_mut().zip(tail.chunks_exact(8)) {
        *lane = mix(
            *lane,
            u64::from_le_bytes(word.try_into().expect("eight bytes")),
        );
    }
    let mut h = bytes.len() as u64;
    for lane in lanes {
        h = mix(h.rotate_left(17), lane);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_answer_for_the_ranges_they_overlap() {
        let mut spans = Spans::default();
        spans.insert(0x1000, 1, 0x4000);
        spans.insert(0x2000, 2, 0x1000);
        spans.insert(0x8000, 3, 0x1000);
        fn ids(spans: &Spans, ranges: &[(u64, u64)]) -> Vec<ResourceId> {
            let mut ids: Vec<_> = spans.overlapping(ranges).map(|(_, id)| id).collect();
            ids.sort_unstable();
            ids
        }
        assert_eq!(ids(&spans, &[(0x4800, 0x4900)]), vec![1]);
        assert_eq!(ids(&spans, &[(0x5000, 0x8000)]), Vec::<ResourceId>::new());
        assert_eq!(ids(&spans, &[(0x2fff, 0x3001)]), vec![1, 2]);
        assert_eq!(ids(&spans, &[(0x0, 0x1001), (0x8fff, 0x9000)]), vec![1, 3]);
        assert!(spans.remove(0x1000, 1));
        assert!(!spans.contains(0x1000, 1));
        assert_eq!(ids(&spans, &[(0x4800, 0x4900)]), Vec::<ResourceId>::new());
    }

    #[test]
    fn the_hash_follows_every_byte_and_the_length() {
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i * 7 % 251) as u8).collect();
        let base = content_hash(&bytes);
        assert_eq!(base, content_hash(&bytes.clone()));
        for at in [0, 7, 31, 32, 500, 995, 999] {
            let mut other = bytes.clone();
            other[at] ^= 1;
            assert_ne!(content_hash(&other), base, "byte {at}");
        }
        assert_ne!(content_hash(&bytes[..999]), base);
        assert_ne!(content_hash(&[0; 40]), content_hash(&[0; 41]));
        let mut swapped = bytes.clone();
        swapped.swap(0, 32);
        assert_ne!(content_hash(&swapped), base);
    }
}
