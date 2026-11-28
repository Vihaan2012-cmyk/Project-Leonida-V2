//! What the driver says about each pipeline it built: whether the application's pipeline cache already held it.
//!
//! Every graphics and compute create call chains a `VkPipelineCreationFeedbackCreateInfo` (core in Vulkan 1.3);
//! [`CreationCounters::record`] files the answer as a hit, a miss with its build time, or unreported when the
//! driver left the feedback invalid.

use std::sync::atomic::{AtomicU64, Ordering};

use ash::vk;

/// Hits, misses and unreported creations since the environment started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreationStats {
    /// Pipelines found whole in the application's pipeline cache.
    pub hits: u64,
    /// Pipelines the driver had to compile (or found only in its own cache).
    pub misses: u64,
    /// Time the misses took, in nanoseconds.
    pub miss_nanos: u64,
    /// Creations whose feedback the driver did not fill in.
    pub unreported: u64,
}

impl CreationStats {
    /// The counts made after `earlier` was read.
    pub fn since(&self, earlier: &CreationStats) -> CreationStats {
        CreationStats {
            hits: self.hits.saturating_sub(earlier.hits),
            misses: self.misses.saturating_sub(earlier.misses),
            miss_nanos: self.miss_nanos.saturating_sub(earlier.miss_nanos),
            unreported: self.unreported.saturating_sub(earlier.unreported),
        }
    }

    /// The text the service's periodic note carries.
    pub fn describe(&self) -> String {
        let mean = self
            .miss_nanos
            .checked_div(self.misses)
            .map_or(0, |nanos| nanos / 1_000_000);
        let mut text = format!(
            "{} cache hits, {} misses ({:.1} s, {} ms each)",
            self.hits,
            self.misses,
            self.miss_nanos as f64 / 1e9,
            mean
        );
        if self.unreported != 0 {
            text += &format!(", {} unreported", self.unreported);
        }
        text
    }
}

#[derive(Debug, Default)]
pub struct CreationCounters {
    hits: AtomicU64,
    misses: AtomicU64,
    miss_nanos: AtomicU64,
    unreported: AtomicU64,
}

impl CreationCounters {
    pub fn record(&self, feedback: &vk::PipelineCreationFeedback) {
        let flags = feedback.flags;
        if !flags.contains(vk::PipelineCreationFeedbackFlags::VALID) {
            self.unreported.fetch_add(1, Ordering::Relaxed);
        } else if flags.contains(vk::PipelineCreationFeedbackFlags::APPLICATION_PIPELINE_CACHE_HIT)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            self.miss_nanos
                .fetch_add(feedback.duration, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> CreationStats {
        CreationStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            miss_nanos: self.miss_nanos.load(Ordering::Relaxed),
            unreported: self.unreported.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feedback(
        flags: vk::PipelineCreationFeedbackFlags,
        duration: u64,
    ) -> vk::PipelineCreationFeedback {
        vk::PipelineCreationFeedback { flags, duration }
    }

    #[test]
    fn a_creation_is_a_hit_a_miss_or_unreported() {
        let counters = CreationCounters::default();
        let valid = vk::PipelineCreationFeedbackFlags::VALID;
        let hit = valid | vk::PipelineCreationFeedbackFlags::APPLICATION_PIPELINE_CACHE_HIT;
        counters.record(&feedback(hit, 5));
        counters.record(&feedback(valid, 2_000_000));
        counters.record(&feedback(valid, 4_000_000));
        counters.record(&feedback(vk::PipelineCreationFeedbackFlags::empty(), 9));
        assert_eq!(
            counters.stats(),
            CreationStats {
                hits: 1,
                misses: 2,
                miss_nanos: 6_000_000,
                unreported: 1
            }
        );
    }

    #[test]
    fn a_hit_flag_without_the_valid_flag_is_not_believed() {
        let counters = CreationCounters::default();
        counters.record(&feedback(
            vk::PipelineCreationFeedbackFlags::APPLICATION_PIPELINE_CACHE_HIT,
            1,
        ));
        assert_eq!(counters.stats().hits, 0);
        assert_eq!(counters.stats().unreported, 1);
    }

    #[test]
    fn the_note_text_gives_counts_and_mean_miss_time() {
        let stats = CreationStats {
            hits: 7,
            misses: 2,
            miss_nanos: 3_000_000_000,
            unreported: 0,
        };
        assert_eq!(
            stats.describe(),
            "7 cache hits, 2 misses (3.0 s, 1500 ms each)"
        );
        assert_eq!(
            CreationStats::default().describe(),
            "0 cache hits, 0 misses (0.0 s, 0 ms each)"
        );
        let more = CreationStats {
            hits: 9,
            misses: 2,
            miss_nanos: 3_500_000_000,
            unreported: 1,
        };
        let delta = more.since(&stats);
        assert_eq!(
            (delta.hits, delta.miss_nanos, delta.unreported),
            (2, 500_000_000, 1)
        );
    }
}
