//! Image affinity for the `Encode` stage: the KV-cache idea applied to
//! vision embeddings.
//!
//! An encode worker keeps the embeddings of recently encoded images in an
//! LRU cache (`EngineConfig::embedding_cache_images`, 256 by default), so an
//! image it has seen is free to "encode" again. The router cannot see that
//! cache, but it knows where it sent each image, so it keeps a mirror LRU per
//! encoder. This is a prediction (like the approximate KV indexer): it is
//! wrong if the engine's cache size differs or other traffic evicts images.
//! Its size is the router knob `embedding_cache_images`, because the router
//! cannot read the engine's configuration.

use lab_types::WorkerId;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;

/// The engine's default `embedding_cache_images`, used as the knob's default.
pub const DEFAULT_EMBEDDING_CACHE_IMAGES: usize = 256;

#[derive(Debug, Clone, Default)]
struct Lru {
    clock: u64,
    by_image: FxHashMap<u64, u64>,
    /// `clock -> image`, oldest first.
    by_age: BTreeMap<u64, u64>,
}

impl Lru {
    fn touch(&mut self, image: u64, capacity: usize) {
        self.clock += 1;
        if let Some(old) = self.by_image.insert(image, self.clock) {
            self.by_age.remove(&old);
        }
        self.by_age.insert(self.clock, image);
        self.shrink_to(capacity);
    }

    fn shrink_to(&mut self, capacity: usize) {
        while self.by_image.len() > capacity {
            let Some((_, evicted)) = self.by_age.pop_first() else { break };
            self.by_image.remove(&evicted);
        }
    }
}

/// One predicted embedding cache per worker.
#[derive(Debug, Clone)]
pub struct EmbeddingCaches {
    caches: Vec<Lru>,
    capacity: usize,
}

impl Default for EmbeddingCaches {
    fn default() -> Self {
        Self { caches: Vec::new(), capacity: DEFAULT_EMBEDDING_CACHE_IMAGES }
    }
}

impl EmbeddingCaches {
    pub fn resize(&mut self, n_workers: usize) {
        self.caches.resize(n_workers, Lru::default());
    }

    /// Images assumed to fit in each encoder's cache. Shrinking forgets the
    /// oldest at once; 0 remembers nothing (no image affinity).
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        for c in &mut self.caches {
            c.shrink_to(capacity);
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// How many of `images` we expect `worker` to have cached.
    pub fn cached(&self, worker: WorkerId, images: &[u64]) -> u32 {
        self.caches.get(worker.index()).map_or(0, |c| images.iter().filter(|i| c.by_image.contains_key(i)).count() as u32)
    }

    /// `worker` was sent these images.
    pub fn record(&mut self, worker: WorkerId, images: &[u64]) {
        if let Some(c) = self.caches.get_mut(worker.index()) {
            for &i in images {
                c.touch(i, self.capacity);
            }
        }
    }

    pub fn clear(&mut self, worker: WorkerId) {
        if let Some(c) = self.caches.get_mut(worker.index()) {
            *c = Lru::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_recent_images_and_evicts_the_oldest() {
        let mut e = EmbeddingCaches::default();
        e.resize(2);
        e.record(WorkerId(1), &[7, 8]);
        assert_eq!(e.cached(WorkerId(1), &[7, 8, 9]), 2);
        assert_eq!(e.cached(WorkerId(0), &[7]), 0);
        let many: Vec<u64> = (100..100 + DEFAULT_EMBEDDING_CACHE_IMAGES as u64).collect();
        e.record(WorkerId(1), &[8]); // 8 is now newer than 7
        e.record(WorkerId(1), &many[..many.len() - 1]);
        assert_eq!(e.cached(WorkerId(1), &[7, 8]), 1, "7 evicted, 8 kept");
        e.clear(WorkerId(1));
        assert_eq!(e.cached(WorkerId(1), &[8]), 0);
        e.record(WorkerId(9), &[1]); // unknown worker: ignored
    }

    #[test]
    fn capacity_is_a_setting() {
        let mut e = EmbeddingCaches::default();
        e.resize(1);
        e.record(WorkerId(0), &[1, 2, 3, 4]);
        e.set_capacity(2); // shrinking forgets the oldest at once
        assert_eq!(e.cached(WorkerId(0), &[1, 2, 3, 4]), 2);
        assert_eq!(e.cached(WorkerId(0), &[3, 4]), 2);
        e.record(WorkerId(0), &[5]);
        assert_eq!(e.cached(WorkerId(0), &[3, 4, 5]), 2, "3 evicted");
        e.set_capacity(0);
        e.record(WorkerId(0), &[6]);
        assert_eq!(e.cached(WorkerId(0), &[4, 5, 6]), 0, "0 = no affinity");
    }
}
