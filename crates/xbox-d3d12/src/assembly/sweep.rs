//! The idle-texture sweep, spread over submissions: a sweep finds every texture no program used for a while, but
//! letting their images go costs driver calls per texture, so the textures are queued and a few go after each
//! submission instead of thousands at once.

use std::time::{Duration, Instant};

use crate::resource::ResourceId;

/// Textures let go in one step; each step is one batch of fallback descriptor writes.
pub const STEP: usize = 8;

/// A submission keeps starting steps until it has spent this long; it always runs one.
pub const BUDGET: Duration = Duration::from_millis(4);

/// Where a sweep's time went.
#[derive(Default, Clone, Copy, Debug)]
pub struct Spent {
    pub scan: Duration,
    pub slots: Duration,
    pub write: Duration,
    pub evict: Duration,
    pub forget: Duration,
}

impl Spent {
    pub fn total(&self) -> Duration {
        self.scan + self.slots + self.write + self.evict + self.forget
    }

    pub fn describe(&self) -> String {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        format!(
            "scan {:.1} ms, slots {:.1} ms, fallbacks written {:.1} ms, images let go {:.1} ms, views destroyed {:.1} ms",
            ms(self.scan),
            ms(self.slots),
            ms(self.write),
            ms(self.evict),
            ms(self.forget)
        )
    }
}

/// The textures one sweep found and has not yet let go.
#[derive(Default)]
pub struct SweepQueue {
    pending: Vec<ResourceId>,
    /// A texture used at or after this submission is no longer idle and stays.
    before: u64,
    pub freed: usize,
    pub slots: usize,
    pub found: usize,
    pub steps: usize,
    pub spent: Spent,
    pub handles: Vec<u64>,
}

impl SweepQueue {
    pub const fn new() -> SweepQueue {
        SweepQueue {
            pending: Vec::new(),
            before: 0,
            freed: 0,
            slots: 0,
            found: 0,
            steps: 0,
            spent: Spent {
                scan: Duration::ZERO,
                slots: Duration::ZERO,
                write: Duration::ZERO,
                evict: Duration::ZERO,
                forget: Duration::ZERO,
            },
            handles: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// A new sweep: `idle` replaces what the last one left, since every texture still idle is found again.
    pub fn refill(&mut self, idle: Vec<ResourceId>, before: u64, scan: Duration) {
        *self = SweepQueue {
            found: idle.len(),
            pending: idle,
            before,
            ..SweepQueue::new()
        };
        self.spent.scan = scan;
    }

    /// The next up to `STEP` textures for which `idle(id, before)` still holds: the ones used, changed or destroyed
    /// since the sweep found them stay.
    pub fn next_step(&mut self, idle: impl Fn(ResourceId, u64) -> bool) -> Vec<ResourceId> {
        let mut step = Vec::with_capacity(STEP);
        while step.len() < STEP {
            let Some(id) = self.pending.pop() else {
                break;
            };
            if idle(id, self.before) {
                step.push(id);
            }
        }
        step
    }

    /// Whether a submission that started at `started` may begin another step.
    pub fn may_continue(&self, started: Instant) -> bool {
        !self.pending.is_empty() && started.elapsed() < BUDGET
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: u32) -> Vec<ResourceId> {
        (1..=n).collect()
    }

    #[test]
    fn steps_hand_out_every_idle_texture_once() {
        let mut queue = SweepQueue::new();
        queue.refill(ids(1000), 600, Duration::ZERO);
        let mut seen = std::collections::HashSet::new();
        while !queue.is_empty() {
            let step = queue.next_step(|_, _| true);
            assert!(step.len() <= STEP);
            for id in step {
                assert!(seen.insert(id));
            }
        }
        assert_eq!(seen.len(), 1000);
    }

    #[test]
    fn a_texture_used_since_the_sweep_stays_and_a_gone_one_is_skipped() {
        let mut queue = SweepQueue::new();
        queue.refill(ids(20), 600, Duration::ZERO);
        let mut got = Vec::new();
        while !queue.is_empty() {
            got.extend(queue.next_step(|id, before| {
                let used = match id {
                    3 => Some(600),
                    4 => None,
                    5 => Some(900),
                    _ => Some(599),
                };
                used.is_some_and(|used| used < before)
            }));
        }
        got.sort_unstable();
        assert_eq!(got.len(), 17);
        assert!(![3, 4, 5].iter().any(|id| got.contains(id)));
    }

    #[test]
    fn a_new_sweep_replaces_what_is_left() {
        let mut queue = SweepQueue::new();
        queue.refill(ids(100), 600, Duration::ZERO);
        queue.next_step(|_, _| true);
        queue.refill(vec![7, 8], 720, Duration::ZERO);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.next_step(|_, _| true).len(), 2);
    }

    #[test]
    fn a_hundred_thousand_idle_textures_queue_and_drain_quickly() {
        let mut queue = SweepQueue::new();
        let started = Instant::now();
        queue.refill(ids(100_000), 600, Duration::ZERO);
        let mut taken = 0;
        while !queue.is_empty() {
            taken += queue.next_step(|_, _| true).len();
        }
        eprintln!("100k queued and drained in {:?}", started.elapsed());
        assert_eq!(taken, 100_000);
    }
}
