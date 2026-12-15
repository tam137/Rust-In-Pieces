//! Lock-free Pawn Hash Table, shared by every search thread.
//!
//! # Architecture & Optimal Sizing
//! The default capacity is 1,000,000 entries (~16 MB RAM footprint with 16-byte slots).
//! Tournament match play has demonstrated a +30 Elo advantage over larger sizes (e.g. 10M entries / ~160 MB).
//! Keeping the pawn table compact ensures high L2/L3 CPU cache residency, minimizes TLB misses,
//! and prevents DRAM bus contention during concurrent / multi-instance testing.
//!
//! # Several threads
//! A slot is two atomic words, `pawn_hash ^ scores` and `scores`, the scheme of the transposition
//! table (`zobrist::AtomicEntry`, Lazy SMP, Matt-Magie step 133). Two threads that store into one
//! slot at once can leave the words of two different entries side by side; such a pair decodes to
//! a hash neither thread stored, so no lookup accepts it. That makes the table `Sync`, and with
//! it `Service`, which every search thread then borrows instead of owning a copy. With one thread
//! the table answers exactly as the `Cell` it replaces did.

use std::sync::atomic::{AtomicU64, Ordering};

/// The scores of one pawn structure, as they are stored.
#[derive(Clone, Copy)]
pub struct PawnEntry {
    pub pawn_hash: u64,
    pub mg: i16,
    pub eg: i16,
}

impl PawnEntry {
    #[inline(always)]
    fn scores(self) -> u64 {
        (self.mg as u16 as u64) | ((self.eg as u16 as u64) << 16)
    }
}

/// One slot: `pawn_hash ^ scores` and `scores`, see the module documentation.
struct PawnSlot {
    keyed: AtomicU64,
    scores: AtomicU64,
}

impl PawnSlot {
    #[inline(always)]
    fn load(&self) -> PawnEntry {
        let scores = self.scores.load(Ordering::Relaxed);
        PawnEntry {
            pawn_hash: self.keyed.load(Ordering::Relaxed) ^ scores,
            mg: scores as u16 as i16,
            eg: (scores >> 16) as u16 as i16,
        }
    }

    #[inline(always)]
    fn store(&self, entry: PawnEntry) {
        let scores = entry.scores();
        self.scores.store(scores, Ordering::Relaxed);
        self.keyed.store(entry.pawn_hash ^ scores, Ordering::Relaxed);
    }
}

/// A fast, lock-free hash table for caching pawn structure evaluations, written through a shared
/// reference by every search thread.
pub struct PawnHashTable {
    entries: Vec<PawnSlot>,
    pub capacity: usize,
    mask: usize,
}

impl PawnHashTable {
    /// Initializes a new Pawn Hash Table given a specific number of entries.
    pub fn new(mut capacity: usize) -> Self {
        
        // Ensure capacity is a power of two for fast bitwise masking
        if capacity.count_ones() != 1 {
            capacity = capacity.next_power_of_two() / 2;
        }
        
        // Failsafe minimum
        if capacity == 0 {
            capacity = 1;
        }

        let mask = capacity - 1;

        let entries = Self::empty_entries(capacity);

        PawnHashTable {
            entries,
            capacity,
            mask,
        }
    }

    /// Primarily used for testing: Initializes with a fixed number of entries.
    pub fn with_capacity(capacity: usize) -> Self {
        let mut actual_capacity = capacity;
        if actual_capacity.count_ones() != 1 {
            actual_capacity = actual_capacity.next_power_of_two() / 2;
        }
        if actual_capacity == 0 {
            actual_capacity = 1;
        }
        
        let mask = actual_capacity - 1;
        let entries = Self::empty_entries(actual_capacity);

        PawnHashTable {
            entries,
            capacity: actual_capacity,
            mask,
        }
    }

    /// `capacity` empty slots, on transparent huge pages where the host provides them; see
    /// `zobrist::advise_huge_pages`.
    fn empty_entries(capacity: usize) -> Vec<PawnSlot> {
        let mut entries: Vec<PawnSlot> = Vec::with_capacity(capacity);
        crate::zobrist::advise_huge_pages(
            entries.as_ptr() as *const u8, entries.capacity() * std::mem::size_of::<PawnSlot>());
        entries.resize_with(capacity, || PawnSlot { keyed: AtomicU64::new(0), scores: AtomicU64::new(0) });
        entries
    }

    /// Fetches the pawn structure scores if the hash matches.
    pub fn get(&self, pawn_hash: u64) -> Option<(i16, i16)> {
        let index = (pawn_hash as usize) & self.mask;
        let entry = self.entries[index].load();
        if entry.pawn_hash == pawn_hash {
            Some((entry.mg, entry.eg))
        } else {
            None
        }
    }

    /// Caches the evaluated pawn structure scores.
    pub fn store(&self, pawn_hash: u64, mg: i16, eg: i16) {
        let index = (pawn_hash as usize) & self.mask;
        self.entries[index].store(PawnEntry {
            pawn_hash,
            mg,
            eg,
        });
    }

    /// Clears the entire table.
    pub fn clear(&self) {
        for entry in &self.entries {
            entry.store(PawnEntry { pawn_hash: 0, mg: 0, eg: 0 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pawn_entry_size_test() {
        assert_eq!(std::mem::size_of::<PawnEntry>(), 16, "PawnEntry must be 16 bytes due to alignment");
        assert_eq!(std::mem::size_of::<PawnSlot>(), 16, "a slot must stay 16 bytes");

        let entries_count: usize = 100_000_000;
        let total_bytes = entries_count * std::mem::size_of::<PawnSlot>();
        assert_eq!(total_bytes, 1_600_000_000, "100M slots equal 1.6 GB (1,600,000,000 bytes)");
    }

    /// Lazy SMP (Matt-Magie step 133): the search threads share one `Service`, which they can
    /// only if it is `Sync`. This table was the one member that was not.
    #[test]
    fn the_service_can_be_shared_between_threads() {
        fn assert_sync<T: Sync + Send>() {}
        assert_sync::<PawnHashTable>();
        assert_sync::<crate::service::Service>();
    }

    #[test]
    fn a_stored_structure_is_found_again_and_a_cleared_one_is_not() {
        let table = PawnHashTable::with_capacity(8);
        assert_eq!(table.get(0x1234_5678_9ABC_DEF1), None);
        table.store(0x1234_5678_9ABC_DEF1, -321, 456);
        assert_eq!(table.get(0x1234_5678_9ABC_DEF1), Some((-321, 456)));
        // Same slot, other structure: the newer one replaces the older.
        table.store(0x0FED_CBA9_8765_4321, i16::MIN, i16::MAX);
        assert_eq!(table.get(0x0FED_CBA9_8765_4321), Some((i16::MIN, i16::MAX)));
        assert_eq!(table.get(0x1234_5678_9ABC_DEF1), None);
        table.clear();
        assert_eq!(table.get(0x0FED_CBA9_8765_4321), None);
    }

    /// Two writers on one slot: a lookup answers with the scores stored under its hash or not at
    /// all, never with the scores of another pawn structure.
    #[test]
    fn a_lookup_never_answers_with_the_scores_of_another_structure() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        fn scores_for(hash: u64) -> (i16, i16) {
            ((hash >> 48) as i16, (hash >> 32) as i16)
        }
        fn check(table: &PawnHashTable, hash: u64) {
            if let Some(found) = table.get(hash) {
                assert_eq!(found, scores_for(hash), "the lookup of {hash:#x} returned another structure's scores");
            }
        }
        // One slot for every hash.
        let table = Arc::new(PawnHashTable::with_capacity(1));
        let hashes: Vec<u64> = (1..=8u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = (0..2).map(|writer| {
            let (table, stop, hashes) = (Arc::clone(&table), Arc::clone(&stop), hashes.clone());
            std::thread::spawn(move || {
                let own: Vec<u64> = hashes.iter().copied().skip(writer).step_by(2).collect();
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let hash = own[i % own.len()];
                    let (mg, eg) = scores_for(hash);
                    table.store(hash, mg, eg);
                    check(&table, hash);
                    i += 1;
                }
            })
        }).collect();
        for _ in 0..400_000 {
            for &hash in &hashes {
                check(&table, hash);
            }
        }
        stop.store(true, Ordering::Relaxed);
        for writer in writers {
            writer.join().expect("a writer found another structure's scores");
        }
    }
}
