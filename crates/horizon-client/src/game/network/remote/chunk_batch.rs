//! `ChunkBatchSizeCalculator`: how many chunks per tick the client asks the
//! server for, from how long its chunk batches take to arrive
//! (`ClientPacketListener.handleChunkBatchStart` /
//! `handleChunkBatchFinished`).
use std::time::Instant;

/// `ChunkBatchSizeCalculator`, timed by the monotonic clock vanilla reads
/// through `Util.getNanos` (`System.nanoTime`).
pub(in crate::game) struct ChunkBatchSizeCalculator {
    /// `aggregatedNanosPerChunk`.
    aggregated_nanos_per_chunk: f64,
    /// `oldSamplesWeight`.
    old_samples_weight: u32,
    /// `chunkBatchStartTime`, at construction until the first batch starts.
    started: Instant,
}

impl Default for ChunkBatchSizeCalculator {
    fn default() -> Self {
        Self {
            aggregated_nanos_per_chunk: 2_000_000.0,
            old_samples_weight: 1,
            started: Instant::now(),
        }
    }
}

impl ChunkBatchSizeCalculator {
    /// `onBatchStart`.
    pub(super) fn on_batch_start(&mut self) {
        self.started = Instant::now();
    }

    /// `onBatchFinished`: fold this batch's pace into the aggregate, clamped
    /// to a third-to-triple band around it, and answer the desired rate.
    pub(super) fn on_batch_finished(&mut self, batch_size: i32) -> f32 {
        if batch_size > 0 {
            let duration = self.started.elapsed().as_nanos() as f64;
            self.finish(batch_size, duration);
        }
        self.desired_chunks_per_tick()
    }

    fn finish(&mut self, batch_size: i32, duration_nanos: f64) {
        let nanos_per_chunk = duration_nanos / f64::from(batch_size);
        let clamped = nanos_per_chunk.clamp(
            self.aggregated_nanos_per_chunk / 3.0,
            self.aggregated_nanos_per_chunk * 3.0,
        );
        let weight = f64::from(self.old_samples_weight);
        self.aggregated_nanos_per_chunk =
            (self.aggregated_nanos_per_chunk * weight + clamped) / (weight + 1.0);
        self.old_samples_weight = (self.old_samples_weight + 1).min(49);
    }

    /// `getDesiredChunksPerTick`.
    fn desired_chunks_per_tick(&self) -> f32 {
        (7_000_000.0 / self.aggregated_nanos_per_chunk) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::ChunkBatchSizeCalculator;

    /// Vanilla's constants worked by hand: a fresh calculator aggregates
    /// 2,000,000 ns per chunk, so it first asks for 7,000,000 / 2,000,000 =
    /// 3.5 chunks per tick. A 10-chunk batch taking 10,000,000 ns is
    /// 1,000,000 ns a chunk (inside the 2,000,000/3..6,000,000 clamp band):
    /// the aggregate becomes (2,000,000*1 + 1,000,000) / 2 = 1,500,000 and
    /// the ask 7,000,000 / 1,500,000. A batch of 0 changes nothing.
    #[test]
    fn desired_rate_follows_vanillas_aggregate_math() {
        let mut c = ChunkBatchSizeCalculator::default();
        assert_eq!(c.on_batch_finished(0), 3.5);
        c.finish(10, 10_000_000.0);
        let desired = c.desired_chunks_per_tick();
        assert!(
            (desired - 7_000_000.0 / 1_500_000.0_f32).abs() < 1e-6,
            "{desired}"
        );
        assert_eq!(c.old_samples_weight, 2);
    }

    /// A pace outside the band is clamped to the aggregate's triple:
    /// 100,000,000 ns for one chunk clamps to 6,000,000, the aggregate
    /// becomes (2,000,000 + 6,000,000) / 2 = 4,000,000, and the ask falls to
    /// 7,000,000 / 4,000,000 = 1.75.
    #[test]
    fn a_slow_batch_only_moves_the_aggregate_to_the_clamp() {
        let mut c = ChunkBatchSizeCalculator::default();
        c.finish(1, 100_000_000.0);
        assert!((c.desired_chunks_per_tick() - 1.75).abs() < 1e-6);
    }
}
