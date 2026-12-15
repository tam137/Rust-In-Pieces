use crate::model::Board;

const NUM_PIECES: usize = 12;
const BOARD_SIZE: usize = 64;

/// Compile-time key material for the Zobrist hash.
///
/// The keys used to be drawn from `StdRng` behind four `once_cell::sync::Lazy` statics. That put a
/// `OnceCell` guard on *every* key access, and because the never-taken initialisation call still
/// clobbers the caller-saved registers, `Board::do_move` carried thirteen such call sites together
/// with the register spills around them. Generating the keys with a `const fn` moves the whole
/// table into `.rodata`: no atomic guard, no branch, no spills, and one copy instead of two.
struct ZobristKeys {
    pieces: [[u64; NUM_PIECES]; BOARD_SIZE],
    white_to_move: u64,
    castling: [u64; 16],
    en_passant: [u64; 8],
}

/// SplitMix64. Chosen over the previous `StdRng` because it is expressible as a `const fn` while
/// still passing BigCrush; the exact key values are irrelevant as long as they are well spread.
/// Returns the advanced state alongside the drawn value.
const fn next_key(state: u64) -> (u64, u64) {
    let state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (state, z ^ (z >> 31))
}

const fn generate_keys() -> ZobristKeys {
    let mut state = 137;

    let mut pieces = [[0u64; NUM_PIECES]; BOARD_SIZE];
    let mut square = 0;
    while square < BOARD_SIZE {
        let mut piece = 0;
        while piece < NUM_PIECES {
            let (next_state, key) = next_key(state);
            state = next_state;
            pieces[square][piece] = key;
            piece += 1;
        }
        square += 1;
    }

    let (next_state, white_to_move) = next_key(state);
    state = next_state;

    let mut castling = [0u64; 16];
    let mut i = 0;
    while i < 16 {
        let (next_state, key) = next_key(state);
        state = next_state;
        castling[i] = key;
        i += 1;
    }

    let mut en_passant = [0u64; 8];
    let mut i = 0;
    while i < 8 {
        let (next_state, key) = next_key(state);
        state = next_state;
        en_passant[i] = key;
        i += 1;
    }

    ZobristKeys { pieces, white_to_move, castling, en_passant }
}

const ZOBRIST_KEYS: ZobristKeys = generate_keys();

pub static ZOBRIST_TABLE: [[u64; NUM_PIECES]; BOARD_SIZE] = ZOBRIST_KEYS.pieces;
pub const WHITE_TO_MOVE: u64 = ZOBRIST_KEYS.white_to_move;
pub static CASTLING_RIGHTS: [u64; 16] = ZOBRIST_KEYS.castling;
pub static EN_PASSANT_FILE: [u64; 8] = ZOBRIST_KEYS.en_passant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TranspositionType {
    Exact,      // PV Node (Exact score)
    LowerBound, // Cut Node (Beta cutoff - score is at least this)
    UpperBound, // All Node (Alpha cutoff - score is at most this)
}

/// The `static_eval` of an entry that carries none. A static evaluation is hundreds of times
/// smaller in practice; one that came out at exactly this value would simply not be stored.
pub const NO_STATIC_EVAL: i16 = i16::MIN;

#[derive(Debug, Clone, Copy)]
pub struct TranspositionEntry {
    pub key: u64, // Full 64-bit Zobrist key to prevent index collisions
    pub eval: i16,
    pub best_move: u16,
    pub depth: i8,
    pub entry_type: TranspositionType,
    /// The position's full static evaluation, White-positive, or [`NO_STATIC_EVAL`]. It lives in
    /// the 16 bits of the data word the four fields above leave free, so the entry stays 16 bytes.
    /// Only a full evaluation may be stored: a lazy return is a bound for the window that produced
    /// it, not a value of the position (`task.md` 25.3).
    pub static_eval: i16,
}

impl Default for TranspositionEntry {
    fn default() -> Self {
        Self {
            key: 0,
            eval: 0,
            best_move: 0,
            depth: -1, // -1 signals empty slot
            entry_type: TranspositionType::Exact,
            static_eval: NO_STATIC_EVAL,
        }
    }
}

impl TranspositionEntry {
    #[inline(always)]
    pub fn pack(self) -> u64 {
        let mut val = 0u64;
        val |= (self.eval as u16 as u64) & 0xFFFF;
        val |= ((self.best_move as u64) & 0xFFFF) << 16;
        val |= ((self.depth as u8 as u64) & 0xFF) << 32;
        let type_val = match self.entry_type {
            TranspositionType::Exact => 0,
            TranspositionType::LowerBound => 1,
            TranspositionType::UpperBound => 2,
        } as u64;
        val |= (type_val & 0x3) << 40;
        val |= (self.static_eval as u16 as u64) << 48;
        val
    }

    #[inline(always)]
    pub fn unpack(key: u64, data: u64) -> Self {
        let eval = (data & 0xFFFF) as u16 as i16;
        let best_move = ((data >> 16) & 0xFFFF) as u16;
        let depth = ((data >> 32) & 0xFF) as u8 as i8;
        // Two bits: bits 42-47 hold the search generation of the store (`GENERATION_SHIFT`).
        let entry_type = match (data >> 40) & 0x3 {
            1 => TranspositionType::LowerBound,
            2 => TranspositionType::UpperBound,
            _ => TranspositionType::Exact,
        };
        let static_eval = (data >> 48) as u16 as i16;
        Self {
            key,
            eval,
            best_move,
            depth,
            entry_type,
            static_eval,
        }
    }

    #[inline(always)]
    pub fn compress_move(turn: Option<crate::model::Turn>) -> u16 {
        if let Some(t) = turn {
            let from = t.from as u16;
            let to = t.to as u16;
            let promo_type = match t.promotion % 10 {
                4 => 1, // Queen
                1 => 2, // Rook
                3 => 3, // Bishop
                2 => 4, // Knight
                _ => 0,
            } as u16;
            
            let mut val = 0u16;
            val |= to & 0x3F;
            val |= (from & 0x3F) << 6;
            val |= (promo_type & 0x07) << 12;
            val |= 1 << 15;
            val
        } else {
            0
        }
    }

    #[inline(always)]
    pub fn decompress_move(&self, board: &crate::model::Board) -> Option<crate::model::Turn> {
        let val = self.best_move;
        if val == 0 || (val & (1 << 15)) == 0 {
            return None;
        }
        let to = (val & 0x3F) as u8;
        let from = ((val >> 6) & 0x3F) as u8;
        let promo_type = ((val >> 12) & 0x07) as u8;
        
        let promotion = if promo_type != 0 {
            let offset = if board.white_to_move { 10 } else { 20 };
            match promo_type {
                1 => offset + 4, // Queen
                2 => offset + 1, // Rook
                3 => offset + 3, // Bishop
                4 => offset + 2, // Knight
                _ => 0,
            }
        } else {
            0
        };

        let mut capture = board.mailbox[to as usize];
        if capture == 0 {
            let moved_piece = board.mailbox[from as usize];
            if (moved_piece == 10 || moved_piece == 20) && (to as i8 == board.field_for_en_passante) {
                capture = if board.white_to_move { 20 } else { 10 };
            }
        }

        Some(crate::model::Turn {
            from,
            to,
            capture,
            promotion,
            order: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
            rank: 0,
        })
    }
}

/// Asks the kernel to back `len` bytes at `ptr` with transparent huge pages. It has to happen
/// before the first write faults the pages in.
///
/// A table far larger than the TLB's reach otherwise pays a page-table walk on nearly every
/// probe before its DRAM access can even start: 64 MB of Transposition Table span 16,384 pages
/// of 4 KiB against a second-level TLB that covers a few MB. Advisory only - on a host whose
/// transparent huge pages are disabled the call changes nothing, and nothing depends on it.
pub fn advise_huge_pages(ptr: *const u8, len: usize) {
    #[cfg(target_os = "linux")]
    {
        const MADV_HUGEPAGE: i32 = 14;
        const PAGE: usize = 4096;
        unsafe extern "C" {
            fn madvise(addr: *mut std::ffi::c_void, len: usize, advice: i32) -> i32;
        }
        let start = (ptr as usize).next_multiple_of(PAGE);
        let end = (ptr as usize + len) & !(PAGE - 1);
        if end > start {
            // SAFETY: the range lies inside one live allocation and `madvise` with
            // `MADV_HUGEPAGE` changes how it is backed, never its contents.
            unsafe {
                madvise(start as *mut std::ffi::c_void, end - start, MADV_HUGEPAGE);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (ptr, len);
    }
}

/// One slot of the table: two words that several search threads read and write without a lock.
///
/// The first word is not the key but `key ^ data` (Lazy SMP, Matt-Magie step 133). Two threads
/// that store into one slot at the same time can leave the first word of one store beside the
/// data word of the other; decoded, such a pair yields a key that is neither position's, so no
/// probe accepts it. Storing the plain key, guarded by writing `!key` first, was safe against one
/// writer only: with two, key A could end up beside the data of B, and a probe of A read B's
/// bound and move. With one thread both schemes hold exactly the same entries.
#[derive(Debug)]
pub struct AtomicEntry {
    keyed: std::sync::atomic::AtomicU64,
    data: std::sync::atomic::AtomicU64,
}

impl AtomicEntry {
    fn new(key: u64, data: u64) -> Self {
        Self {
            keyed: std::sync::atomic::AtomicU64::new(key ^ data),
            data: std::sync::atomic::AtomicU64::new(data),
        }
    }

    /// The key and the data word of the slot. A pair two stores were mixed into decodes to a key
    /// nobody stored.
    #[inline(always)]
    fn load(&self) -> (u64, u64) {
        let data = self.data.load(std::sync::atomic::Ordering::Relaxed);
        (self.keyed.load(std::sync::atomic::Ordering::Relaxed) ^ data, data)
    }

    #[inline(always)]
    fn store(&self, key: u64, data: u64) {
        self.data.store(data, std::sync::atomic::Ordering::Relaxed);
        self.keyed.store(key ^ data, std::sync::atomic::Ordering::Relaxed);
    }

    /// The data word alone, for what reads the depth or the generation of a slot whatever its key.
    #[inline(always)]
    fn data(&self) -> u64 {
        self.data.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Where `insert_entry` writes the search generation into an entry's data word: the six bits above
/// the two-bit bound type, unused before (Matt-Magie step 81). Only `hashfull` reads them; the
/// search and the replacement rule never do, so they cannot move a search tree.
const GENERATION_SHIFT: u32 = 42;
const GENERATION_MASK: u64 = 0x3F;

/// Slots per cluster when the table runs clustered (Matt-Magie step 89): four 16-byte entries, one
/// 64-byte cache line, so a probe of all four costs the same memory access as a probe of one.
pub const CLUSTER_SLOTS: usize = 4;

/// The number of ways a new table starts with, the default of `Config::tt_cluster_size`: 1 is the
/// table up to v0.50.1, one slot per key; 4 probes and replaces within a cluster. Clustered since
/// Matt-Magie step 89 on master (ported in step 90): at 512 MB and 600 s + 2 s the main-search hit
/// rate rose from 24.3% to 32.1% over six replayed HCE games; at 64 MB and depth 10 the tree is about
/// 3% larger.
pub const DEFAULT_TT_WAYS: usize = CLUSTER_SLOTS;

/// Four slots on one cache line.
#[repr(C, align(64))]
#[derive(Debug)]
struct Cluster([AtomicEntry; CLUSTER_SLOTS]);

#[derive(Debug)]
pub struct ZobristTable {
    clusters: Vec<Cluster>,
    /// The number of slots asked for. With one way the keys map onto exactly these, as they always
    /// did; the slots past it that round the last cluster up are used by the clustered table only.
    len: usize,
    /// 1 or [`CLUSTER_SLOTS`], see [`Self::set_ways`].
    ways: std::sync::atomic::AtomicUsize,
    /// The current search generation, 0 to 63, advanced once per `go` (`new_search`).
    generation: std::sync::atomic::AtomicU64,
    /// The search generation each slot was last written in; only in the `search-diag` build,
    /// which measures the table and is never timed (master step 50, here Matt-Magie step 81).
    #[cfg(feature = "search-diag")]
    written: Vec<std::sync::atomic::AtomicU64>,
}

impl ZobristTable {

    pub fn with_capacity(capacity: usize) -> Self {
        let len = capacity.max(1);
        let cluster_count = len.div_ceil(CLUSTER_SLOTS);
        let mut clusters: Vec<Cluster> = Vec::with_capacity(cluster_count);
        advise_huge_pages(clusters.as_ptr() as *const u8, clusters.capacity() * std::mem::size_of::<Cluster>());
        let default_entry = TranspositionEntry::default();
        let default_key = default_entry.key;
        let default_data = default_entry.pack();
        for _ in 0..cluster_count {
            clusters.push(Cluster(std::array::from_fn(|_| AtomicEntry::new(default_key, default_data))));
        }
        Self {
            clusters,
            len,
            ways: std::sync::atomic::AtomicUsize::new(DEFAULT_TT_WAYS),
            generation: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "search-diag")]
            written: (0..cluster_count * CLUSTER_SLOTS).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
        }
    }

    /// Every slot, cluster after cluster.
    #[inline(always)]
    fn slots(&self) -> &[AtomicEntry] {
        // SAFETY: `Cluster` is `repr(C)` around an array of `CLUSTER_SLOTS` entries, 64 bytes with no
        // padding, so the clusters are that many entries laid out back to back.
        unsafe {
            std::slice::from_raw_parts(self.clusters.as_ptr() as *const AtomicEntry,
                self.clusters.len() * CLUSTER_SLOTS)
        }
    }

    /// The number of slots asked for.
    pub fn len(&self) -> usize {
        self.len
    }

    /// One slot per key (`1`, the table up to v0.50.1) or probe and replace within a cluster of
    /// [`CLUSTER_SLOTS`] (any other value). Set from `Config::tt_cluster_size` at every `go`. A
    /// change leaves the entries where they are: they are found again where both mappings agree
    /// and are simply missed elsewhere, which costs hits and never correctness.
    pub fn set_ways(&self, ways: usize) {
        let ways = if ways <= 1 { 1 } else { CLUSTER_SLOTS };
        self.ways.store(ways, std::sync::atomic::Ordering::Relaxed);
    }

    #[inline(always)]
    fn clustered(&self) -> bool {
        self.ways.load(std::sync::atomic::Ordering::Relaxed) != 1
    }

    /// Over every `step`-th slot: how many are empty, and how many hold an entry written this
    /// search, one, two, or three and more searches ago (`search-diag` only).
    #[cfg(feature = "search-diag")]
    pub fn diag_occupancy(&self, generation: u64, step: usize) -> (u64, [u64; 4]) {
        let (mut empty, mut by_age) = (0u64, [0u64; 4]);
        let slots = self.slots();
        let used = if self.clustered() { slots.len() } else { self.len };
        for i in (0..used).step_by(step.max(1)) {
            let (key, data) = slots[i].load();
            let entry = TranspositionEntry::unpack(key, data);
            if entry.depth == -1 {
                empty += 1;
            } else {
                let age = generation.saturating_sub(self.written[i].load(std::sync::atomic::Ordering::Relaxed));
                by_age[age.min(3) as usize] += 1;
            }
        }
        (empty, by_age)
    }

    /// Maps a Zobrist key onto a slot without a hardware division.
    ///
    /// `hash % len` compiled to a real 64-bit `div`, which sits on the dependency chain *ahead* of
    /// the slot load and therefore delays the start of what is almost always a DRAM miss. The
    /// multiply-shift (Lemire) reduction below is a single widening multiply, keeps arbitrary
    /// (non-power-of-two) table sizes so the UCI `Hash` option is unaffected, and consumes the high
    /// key bits - which are as well distributed as the low ones for a Zobrist hash.
    #[inline(always)]
    pub fn slot_index(&self, hash: u64) -> usize {
        ((hash as u128 * self.len as u128) >> 64) as usize
    }

    /// The first slot of the cluster `hash` maps onto, by the same reduction as [`Self::slot_index`].
    #[inline(always)]
    pub fn cluster_start(&self, hash: u64) -> usize {
        (((hash as u128 * self.clusters.len() as u128) >> 64) as usize) * CLUSTER_SLOTS
    }

    /// The first slot a probe of `hash` reads: its slot, or its cluster's first.
    #[inline(always)]
    fn probe_start(&self, hash: u64) -> usize {
        if self.clustered() { self.cluster_start(hash) } else { self.slot_index(hash) }
    }

    /// Pulls the slot for `hash` into L1 ahead of the probe.
    ///
    /// A default-sized table is far larger than the last-level cache, so nearly every probe misses
    /// to DRAM. Issuing the request as soon as the child key is known - `do_move` computes it
    /// before it touches the board - overlaps that latency with move generation and evaluation.
    /// A cluster is one cache line, so the same request covers all of its slots.
    #[inline(always)]
    pub fn prefetch(&self, hash: u64) {
        #[cfg(target_arch = "x86_64")]
        {
            let slot = unsafe { self.slots().as_ptr().add(self.probe_start(hash)) };
            unsafe { std::arch::x86_64::_mm_prefetch(slot as *const i8, std::arch::x86_64::_MM_HINT_T0) };
        }
        #[cfg(target_arch = "aarch64")]
        {
            let slot = unsafe { self.slots().as_ptr().add(self.probe_start(hash)) };
            // `std::arch::aarch64::_prefetch` is still unstable (rust-lang#117217), so the
            // intrinsic would pin the whole engine to a nightly toolchain. `prfm` under
            // `asm!` is stable, and `pldl1keep` is exactly what the intrinsic emits for
            // `_PREFETCH_READ` with `_PREFETCH_LOCALITY3`.
            unsafe { std::arch::asm!("prfm pldl1keep, [{0}]", in(reg) slot, options(nostack, readonly, preserves_flags)) };
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = hash;
        }
    }

    #[inline]
    pub fn get_entry(&self, hash: u64) -> Option<TranspositionEntry> {
        let slots = self.slots();
        let start = self.probe_start(hash);
        let ways = if self.clustered() { CLUSTER_SLOTS } else { 1 };
        slots[start..start + ways].iter().find_map(|slot| Self::read_slot(slot, hash))
    }

    /// The entry in `slot` if it holds `hash`. A slot two threads stored into at once decodes to
    /// neither key and is passed over, see [`AtomicEntry`].
    #[inline(always)]
    fn read_slot(slot: &AtomicEntry, hash: u64) -> Option<TranspositionEntry> {
        let (key, data) = slot.load();
        if key != hash {
            return None;
        }
        let entry = TranspositionEntry::unpack(key, data);
        (entry.depth != -1).then_some(entry)
    }

    /// Searches since the entry `data` was stored, from the 6-bit generation, across its wrap.
    #[inline(always)]
    fn age(&self, data: u64) -> u64 {
        let current = self.generation.load(std::sync::atomic::Ordering::Relaxed) & GENERATION_MASK;
        (current + GENERATION_MASK + 1 - ((data >> GENERATION_SHIFT) & GENERATION_MASK)) & GENERATION_MASK
    }

    pub fn insert_entry(&self, hash: u64, entry: TranspositionEntry) {
        if self.clustered() {
            self.insert_clustered(hash, entry);
            return;
        }
        let index = self.slot_index(hash);
        let slot = &self.slots()[index];

        let (key1, data1) = slot.load();
        let existing = TranspositionEntry::unpack(key1, data1);

        // Replacement policy:
        // 1. existing.depth == -1: The slot is empty, always store the new entry.
        // 2. existing.key == hash: Same position. Overwrite if new search is at least as deep.
        // 3. existing.key != hash: Hash collision (slot contention).
        //    - If new entry is QS (entry.depth <= 0) and existing is Main Search (existing.depth >= 1):
        //      REJECT write to protect deep PV/interior search tree nodes from TT cache pollution.
        //    - Otherwise: replace (standard collision aging / main search overwrites).
        let should_replace = if existing.depth == -1 {
            true
        } else if existing.key == hash {
            entry.depth >= existing.depth
        } else {
            !(entry.depth <= 0 && existing.depth >= 1)
        };

        #[cfg(feature = "search-diag")]
        self.diag_store(index, &existing, &entry, hash, should_replace);

        if should_replace {
            self.write_slot(index, &existing, entry, hash);
        }
    }

    /// Matt-Magie step 89: the store into a cluster.
    ///
    /// * The same position in the cluster is overwritten when the new search is at least as deep,
    ///   as before, or when the entry is from an earlier search - an old bound is not worth more
    ///   than the new one because it once went deeper.
    /// * Otherwise an empty slot, else the slot of least worth `depth - 8 * age`, Stockfish's rule:
    ///   every search since it was written costs an entry eight plies of standing, so a deep entry
    ///   outlives a shallow current one only for a move or two.
    /// * The old collision guard stays: a Quiescence Search entry never displaces a main-search
    ///   entry of the running search; if every slot is one, the store is dropped.
    fn insert_clustered(&self, hash: u64, entry: TranspositionEntry) {
        let start = self.cluster_start(hash);
        let slots = &self.slots()[start..start + CLUSTER_SLOTS];

        for (offset, slot) in slots.iter().enumerate() {
            let (key, data) = slot.load();
            let existing = TranspositionEntry::unpack(key, data);
            if existing.depth != -1 && existing.key == hash {
                let should_replace = entry.depth >= existing.depth || self.age(data) != 0;
                #[cfg(feature = "search-diag")]
                self.diag_store(start + offset, &existing, &entry, hash, should_replace);
                if should_replace {
                    self.write_slot(start + offset, &existing, entry, hash);
                }
                return;
            }
        }

        let mut victim: Option<(usize, i32)> = None;
        for (offset, slot) in slots.iter().enumerate() {
            let data = slot.data();
            let depth = ((data >> 32) & 0xFF) as u8 as i8;
            let worth = if depth == -1 {
                i32::MIN
            } else {
                let age = self.age(data);
                if entry.depth <= 0 && depth >= 1 && age == 0 {
                    continue;
                }
                depth as i32 - 8 * age as i32
            };
            if victim.is_none_or(|(_, best)| worth < best) {
                victim = Some((offset, worth));
            }
        }

        #[cfg(feature = "search-diag")]
        if victim.is_none() {
            let (key, data) = slots[0].load();
            let existing = TranspositionEntry::unpack(key, data);
            self.diag_store(start, &existing, &entry, hash, false);
        }

        if let Some((offset, _)) = victim {
            let (key, data) = slots[offset].load();
            let existing = TranspositionEntry::unpack(key, data);
            #[cfg(feature = "search-diag")]
            self.diag_store(start + offset, &existing, &entry, hash, true);
            self.write_slot(start + offset, &existing, entry, hash);
        }
    }

    #[cfg(feature = "search-diag")]
    fn diag_store(&self, index: usize, existing: &TranspositionEntry, entry: &TranspositionEntry, hash: u64,
        should_replace: bool) {
        let generation = crate::search_diag::generation();
        let outcome = match (existing.depth == -1, existing.key == hash, should_replace) {
            (true, _, _) => 0,
            (false, true, true) => 1,
            (false, true, false) => 2,
            (false, false, true) => 3,
            (false, false, false) => 4,
        };
        let age = generation.saturating_sub(self.written[index].load(std::sync::atomic::Ordering::Relaxed));
        crate::search_diag::record_tt_store(outcome, age, existing.depth > entry.depth);
        if should_replace {
            self.written[index].store(generation, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Writes `entry` into the slot at `index`, which held `existing`.
    #[inline(always)]
    fn write_slot(&self, index: usize, existing: &TranspositionEntry, entry: TranspositionEntry, hash: u64) {
        let slot = &self.slots()[index];
        // A node that fails low has no best move of its own - a fail-hard all-node ends with
        // none, and a stand pat stores none - and writing that over the move an earlier search
        // of the same position found threw away the refutation the next visit would have tried
        // first; the next iteration overwrote 8% of same-key entries that way. The move only
        // ever orders moves, so keeping it cannot make a stored bound wrong.
        // The static evaluation is a property of the position alone, whatever search stored
        // the entry, so a store that carries none keeps the one the slot already holds.
        let mut entry = entry;
        if existing.key == hash && existing.depth != -1 {
            if entry.best_move == 0 {
                entry.best_move = existing.best_move;
            }
            if entry.static_eval == NO_STATIC_EVAL {
                entry.static_eval = existing.static_eval;
            }
        }
        let generation = self.generation.load(std::sync::atomic::Ordering::Relaxed) & GENERATION_MASK;
        slot.store(hash, entry.pack() | (generation << GENERATION_SHIFT));
    }

    /// Starts the next search generation; called once per `go`.
    pub fn new_search(&self) {
        let next = (self.generation.load(std::sync::atomic::Ordering::Relaxed) + 1) & GENERATION_MASK;
        self.generation.store(next, std::sync::atomic::Ordering::Relaxed);
    }

    /// UCI `hashfull`: per mille of the first 1000 slots holding an entry this search wrote, as
    /// Stockfish counts it. An entry from an earlier search no longer counts, so the figure says how
    /// much of the table the current search uses, not how much was ever written.
    pub fn hashfull(&self) -> u16 {
        let sample = self.len.min(1000);
        let current = self.generation.load(std::sync::atomic::Ordering::Relaxed) & GENERATION_MASK;
        let used = self.slots()[..sample].iter()
            .filter(|slot| {
                let data = slot.data();
                let depth = ((data >> 32) & 0xFF) as u8 as i8;
                depth != -1 && (data >> GENERATION_SHIFT) & GENERATION_MASK == current
            })
            .count();
        (used * 1000 / sample.max(1)) as u16
    }

    pub fn _size(&self) -> usize {
        self.slots().iter()
            .map(|slot| {
                let (key, data) = slot.load();
                TranspositionEntry::unpack(key, data)
            })
            .filter(|e| e.depth != -1)
            .count()
    }

    /// Returns every slot to the empty state.
    ///
    /// Both words have to be reset. `insert_entry` recognises an empty slot by `depth == -1`, which
    /// lives in `data`; resetting only `key` left the previous depth behind, so after `ucinewgame`
    /// every slot that had held a `depth >= 1` entry kept rejecting quiescence writes under the
    /// collision rule until a main-search store happened to land on it. A stale `data` also let a
    /// probe for the (reserved) key `0` read back the evicted entry.
    pub fn clear(&self) {
        let default_entry = TranspositionEntry::default();
        let default_key = default_entry.key;
        let default_data = default_entry.pack();
        for slot in self.slots() {
            slot.store(default_key, default_data);
        }
    }
}

pub fn gen_hash(board: &Board) -> u64 {
    let mut hash = 0u64;
    if board.white_to_move {
        hash ^= WHITE_TO_MOVE;
    }
    let castle_index = (if board.white_possible_to_castle_short { 1 } else { 0 })
        | (if board.white_possible_to_castle_long { 2 } else { 0 })
        | (if board.black_possible_to_castle_short { 4 } else { 0 })
        | (if board.black_possible_to_castle_long { 8 } else { 0 });
    hash ^= CASTLING_RIGHTS[castle_index];
    if board.field_for_en_passante >= 0 {
        let file = (board.field_for_en_passante % 8) as usize;
        hash ^= EN_PASSANT_FILE[file];
    }
    for piece_idx in 0..12 {
        let mut bb = board.bitboards[piece_idx];
        while bb != 0 {
            let square = bb.trailing_zeros() as usize;
            hash ^= ZOBRIST_TABLE[square][piece_idx];
            bb &= bb - 1; // Clear least significant set bit
        }
    }
    hash
}

/// Hash of the position produced by a null move: the side to move flips and the en passant square
/// is given up. Must be called on the position *before* the null move is applied.
///
/// Kept here rather than inline in the search so that it can never drift apart from [`gen_hash`]
/// and [`calc_incremental_hash`]. A mismatch would not corrupt the board - the search restores the
/// hash wholesale - but it would make the entire subtree below the null move probe and store under
/// a key that belongs to no position.
#[inline(always)]
pub fn null_move_hash(board: &Board) -> u64 {
    let mut hash = board.cached_hash ^ WHITE_TO_MOVE;
    if board.field_for_en_passante >= 0 {
        hash ^= EN_PASSANT_FILE[(board.field_for_en_passante % 8) as usize];
    }
    hash
}

pub fn gen_pawn_hash(board: &Board) -> u64 {
    let mut hash = 0u64;
    let mut wp = board.bitboards[crate::model::WHITE_PAWN];
    while wp != 0 {
        let square = wp.trailing_zeros() as usize;
        hash ^= ZOBRIST_TABLE[square][crate::model::WHITE_PAWN];
        wp &= wp - 1;
    }
    let mut bp = board.bitboards[crate::model::BLACK_PAWN];
    while bp != 0 {
        let square = bp.trailing_zeros() as usize;
        hash ^= ZOBRIST_TABLE[square][crate::model::BLACK_PAWN];
        bp &= bp - 1;
    }
    hash
}

#[inline(always)]
/// The key of every non-pawn piece of one colour, the king included (Matt-Magie step 66): what the
/// non-pawn Correction History tables are indexed by. Kept incrementally in `Board::non_pawn_key`.
pub fn gen_non_pawn_hash(board: &Board, white: bool) -> u64 {
    use crate::model::{BLACK_BISHOP, BLACK_KING, BLACK_KNIGHT, BLACK_QUEEN, BLACK_ROOK,
        WHITE_BISHOP, WHITE_KING, WHITE_KNIGHT, WHITE_QUEEN, WHITE_ROOK};
    let pieces = if white {
        [WHITE_ROOK, WHITE_KNIGHT, WHITE_BISHOP, WHITE_QUEEN, WHITE_KING]
    } else {
        [BLACK_ROOK, BLACK_KNIGHT, BLACK_BISHOP, BLACK_QUEEN, BLACK_KING]
    };
    let mut hash = 0u64;
    for piece in pieces {
        let mut bb = board.bitboards[piece];
        while bb != 0 {
            let square = bb.trailing_zeros() as usize;
            hash ^= ZOBRIST_TABLE[square][piece];
            bb &= bb - 1;
        }
    }
    hash
}

pub fn get_zobrist_val(square: usize, piece_idx: usize) -> u64 {
    ZOBRIST_TABLE[square][piece_idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Matt-Magie step 81: the generation bits a store adds are invisible to `unpack` - every field
    /// comes back as packed, a mate score, a negative static evaluation and each bound included.
    #[test]
    fn the_generation_bits_never_reach_an_unpacked_entry() {
        for entry_type in [TranspositionType::Exact, TranspositionType::LowerBound, TranspositionType::UpperBound] {
            let entry = TranspositionEntry { key: 0xABCD, eval: -29_990, best_move: 0xBEEF, depth: 17,
                entry_type, static_eval: -321 };
            for generation in [0u64, 1, 37, 63] {
                let data = entry.pack() | (generation << GENERATION_SHIFT);
                let back = TranspositionEntry::unpack(0xABCD, data);
                assert_eq!((back.key, back.eval, back.best_move, back.depth, back.entry_type, back.static_eval),
                    (entry.key, entry.eval, entry.best_move, entry.depth, entry.entry_type, entry.static_eval),
                    "generation {generation}");
            }
        }
    }

    /// Matt-Magie step 81: `hashfull` counts the slots among the first 1000 that this search
    /// wrote - 0 when empty, rising with stores, back to 0 after `new_search` until the new search
    /// stores again, and 0 after `clear`.
    #[test]
    fn hashfull_counts_only_what_the_current_search_wrote() {
        let table = ZobristTable::with_capacity(2000);
        assert_eq!(table.hashfull(), 0);
        let store = |key: u64| table.insert_entry(key, TranspositionEntry { key, eval: 1, best_move: 0, depth: 3,
            entry_type: TranspositionType::Exact, static_eval: NO_STATIC_EVAL });
        // Keys below 2^63 land in the first half of a 2000-slot table, the slots `hashfull` samples.
        let keys: Vec<u64> = (1..=600u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 1).collect();
        keys.iter().for_each(|&k| store(k));
        let full = table.hashfull();
        assert!(full > 300 && full <= 600, "600 stores into 1000 sampled slots, got {full}");
        table.new_search();
        assert_eq!(table.hashfull(), 0, "the previous search's entries no longer count");
        store(keys[0]);
        assert_eq!(table.hashfull(), 1, "one slot rewritten by the new search");
        assert!(table.get_entry(keys[1]).is_some(), "older entries stay and still answer probes");
        table.clear();
        assert_eq!(table.hashfull(), 0);
    }

    #[test]
    fn zobrist_entry_size_test() {
        assert_eq!(std::mem::size_of::<AtomicEntry>(), 16, "AtomicEntry must be exactly 16 bytes");
        assert_eq!(std::mem::size_of::<TranspositionEntry>(), 16, "TranspositionEntry must be exactly 16 bytes");

        let entries_count: usize = 100_000_000;
        let total_bytes = entries_count * std::mem::size_of::<AtomicEntry>();
        assert_eq!(total_bytes, 1_600_000_000, "100M entries must equal 1.6 GB (1,600,000,000 bytes)");
    }

    /// Two keys that land in the same slot of a two-entry table, and two that land in the other.
    /// The values are asserted rather than assumed so that the collision tests below keep testing
    /// collisions if the index function is ever changed again.
    const SLOT_A_1: u64 = 0;
    const SLOT_A_2: u64 = 2;
    const SLOT_A_3: u64 = 4;
    const SLOT_B_1: u64 = 1 << 63;
    const SLOT_B_2: u64 = (1 << 63) | 1;

    fn assert_slot_layout(table: &ZobristTable) {
        assert_eq!(table.slot_index(SLOT_A_1), table.slot_index(SLOT_A_2));
        assert_eq!(table.slot_index(SLOT_A_1), table.slot_index(SLOT_A_3));
        assert_eq!(table.slot_index(SLOT_B_1), table.slot_index(SLOT_B_2));
        assert_ne!(table.slot_index(SLOT_A_1), table.slot_index(SLOT_B_1));
    }

    fn entry(key: u64, eval: i16, depth: i8, entry_type: TranspositionType) -> TranspositionEntry {
        TranspositionEntry { key, eval, depth, entry_type, best_move: 0, static_eval: NO_STATIC_EVAL }
    }

    #[test]
    fn zobrist_replacement_policy_test() {
        let table = ZobristTable::with_capacity(2);
        // The one-slot table these rules were written for (`TtClusterSize` 1).
        table.set_ways(1);
        assert_slot_layout(&table);

        table.insert_entry(SLOT_A_1, entry(SLOT_A_1, 100, 3, TranspositionType::Exact));
        let ret = table.get_entry(SLOT_A_1).unwrap();
        assert_eq!(ret.eval, 100);
        assert_eq!(ret.depth, 3);

        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 200, 5, TranspositionType::Exact));
        assert!(table.get_entry(SLOT_A_1).is_none());
        let ret2 = table.get_entry(SLOT_A_2).unwrap();
        assert_eq!(ret2.eval, 200);
        assert_eq!(ret2.depth, 5);

        table.insert_entry(SLOT_A_3, entry(SLOT_A_3, 400, 2, TranspositionType::Exact));
        let ret3 = table.get_entry(SLOT_A_3).unwrap();
        assert_eq!(ret3.eval, 400);
        assert_eq!(ret3.depth, 2);
        assert!(table.get_entry(SLOT_A_2).is_none());

        // Same position, shallower search: the deeper entry stands.
        table.insert_entry(SLOT_A_3, entry(SLOT_A_3, 150, 1, TranspositionType::Exact));
        let kept = table.get_entry(SLOT_A_3).unwrap();
        assert_eq!(kept.eval, 400);
        assert_eq!(kept.depth, 2);
    }

    #[test]
    fn a_store_without_a_move_keeps_the_move_of_the_same_position() {
        let table = ZobristTable::with_capacity(2);
        assert_slot_layout(&table);
        let with_move = |key, eval, depth, best_move| TranspositionEntry {
            key, eval, depth, entry_type: TranspositionType::LowerBound, best_move, static_eval: NO_STATIC_EVAL
        };
        let refutation = 0x8000 | (12 << 6) | 28;

        // A deeper fail low of the same position replaces the bound and keeps the move.
        table.insert_entry(SLOT_A_1, with_move(SLOT_A_1, 40, 5, refutation));
        table.insert_entry(SLOT_A_1, entry(SLOT_A_1, -20, 6, TranspositionType::UpperBound));
        let kept = table.get_entry(SLOT_A_1).unwrap();
        assert_eq!((kept.eval, kept.depth, kept.best_move), (-20, 6, refutation));

        // A move of its own wins over the old one.
        let other = 0x8000 | (6 << 6) | 21;
        table.insert_entry(SLOT_A_1, with_move(SLOT_A_1, 10, 7, other));
        assert_eq!(table.get_entry(SLOT_A_1).unwrap().best_move, other);

        // A different position in the same slot inherits nothing.
        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 0, 8, TranspositionType::UpperBound));
        assert_eq!(table.get_entry(SLOT_A_2).unwrap().best_move, 0);
    }

    #[test]
    fn the_static_evaluation_survives_pack_and_unpack() {
        for static_eval in [0, 1, -1, 437, -1290, i16::MAX, i16::MIN + 1, NO_STATIC_EVAL] {
            let stored = TranspositionEntry {
                key: SLOT_A_1, eval: -31_000, depth: -2, entry_type: TranspositionType::UpperBound,
                best_move: 0x8000 | (12 << 6) | 28, static_eval,
            };
            let back = TranspositionEntry::unpack(SLOT_A_1, stored.pack());
            assert_eq!((back.eval, back.depth, back.entry_type, back.best_move, back.static_eval),
                (-31_000, -2, TranspositionType::UpperBound, stored.best_move, static_eval));
        }
        assert_eq!(TranspositionEntry::default().static_eval, NO_STATIC_EVAL);
        assert_eq!(TranspositionEntry::unpack(0, TranspositionEntry::default().pack()).static_eval,
            NO_STATIC_EVAL, "an empty slot carries no evaluation");
    }

    #[test]
    fn a_store_without_a_static_evaluation_keeps_the_one_of_the_same_position() {
        let table = ZobristTable::with_capacity(2);
        assert_slot_layout(&table);
        let evaluated = |key, depth, static_eval| TranspositionEntry {
            static_eval, ..entry(key, 0, depth, TranspositionType::Exact)
        };

        // A deeper store of the same position without an evaluation keeps the stored one.
        table.insert_entry(SLOT_A_1, evaluated(SLOT_A_1, 3, 57));
        table.insert_entry(SLOT_A_1, entry(SLOT_A_1, 12, 4, TranspositionType::LowerBound));
        let kept = table.get_entry(SLOT_A_1).unwrap();
        assert_eq!((kept.eval, kept.depth, kept.static_eval), (12, 4, 57));

        // An evaluation of its own wins over the old one.
        table.insert_entry(SLOT_A_1, evaluated(SLOT_A_1, 5, -8));
        assert_eq!(table.get_entry(SLOT_A_1).unwrap().static_eval, -8);

        // A different position in the same slot inherits nothing.
        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 0, 6, TranspositionType::UpperBound));
        assert_eq!(table.get_entry(SLOT_A_2).unwrap().static_eval, NO_STATIC_EVAL);

        // `clear` forgets it.
        table.insert_entry(SLOT_A_2, evaluated(SLOT_A_2, 7, 99));
        table.clear();
        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 0, 1, TranspositionType::Exact));
        assert_eq!(table.get_entry(SLOT_A_2).unwrap().static_eval, NO_STATIC_EVAL);
    }

    #[test]
    fn zobrist_qs_tt_collision_protection_test() {
        let table = ZobristTable::with_capacity(2);
        // The one-slot table these rules were written for (`TtClusterSize` 1).
        table.set_ways(1);
        assert_slot_layout(&table);

        // 1. Store a deep main-search entry (depth = 6).
        table.insert_entry(SLOT_A_1, entry(SLOT_A_1, 250, 6, TranspositionType::Exact));
        assert_eq!(table.get_entry(SLOT_A_1).unwrap().depth, 6);

        // 2. A quiescence entry (depth = 0) colliding on the same slot must be rejected.
        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 50, 0, TranspositionType::LowerBound));

        let preserved = table.get_entry(SLOT_A_1);
        assert!(preserved.is_some(), "Deep main search entry must not be evicted by QS collision");
        assert_eq!(preserved.unwrap().depth, 6);
        assert_eq!(preserved.unwrap().eval, 250);
        assert!(table.get_entry(SLOT_A_2).is_none(), "Colliding QS entry must not be present");

        // 3. A main-search entry (depth = 8) may take the slot.
        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 300, 8, TranspositionType::Exact));
        assert!(table.get_entry(SLOT_A_1).is_none(), "Deeper main search entry replaces collision");
        assert_eq!(table.get_entry(SLOT_A_2).unwrap().depth, 8);

        // 4. A quiescence entry fits into an empty slot.
        table.insert_entry(SLOT_B_1, entry(SLOT_B_1, 75, 0, TranspositionType::UpperBound));
        assert_eq!(table.get_entry(SLOT_B_1).unwrap().depth, 0);

        // 5. Another quiescence entry colliding there may replace it - the rule only protects
        //    main-search depth.
        table.insert_entry(SLOT_B_2, entry(SLOT_B_2, 80, 0, TranspositionType::Exact));
        assert!(table.get_entry(SLOT_B_1).is_none());
        assert_eq!(table.get_entry(SLOT_B_2).unwrap().depth, 0);
    }

    #[test]
    fn zobrist_move_compression_test() {
        let board = crate::service::Service::new().fen.set_init_board();

        let original_move = crate::model::Turn {
            from: 12,
            to: 28,
            capture: 0,
            promotion: 0,
            order: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
            rank: 0,
        };
        let compressed = TranspositionEntry::compress_move(Some(original_move));
        assert_ne!(compressed, 0);

        let entry = TranspositionEntry {
            key: 12345,
            eval: 0,
            best_move: compressed,
            depth: 3,
            entry_type: TranspositionType::Exact,
            static_eval: NO_STATIC_EVAL,
        };
        let decompressed = entry.decompress_move(&board).unwrap();
        assert_eq!(decompressed.from, original_move.from);
        assert_eq!(decompressed.to, original_move.to);
        assert_eq!(decompressed.promotion, original_move.promotion);
        assert_eq!(decompressed.capture, original_move.capture);
        assert_eq!(decompressed, original_move);

        let board_promo = crate::service::Service::new().fen.set_fen("7k/P7/8/8/8/8/8/7K w - - 0 1");
        let original_promo = crate::model::Turn {
            from: 48,
            to: 56,
            capture: 0,
            promotion: 14,
            order: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
            rank: 0,
        };
        let compressed_promo = TranspositionEntry::compress_move(Some(original_promo));
        let entry_promo = TranspositionEntry {
            key: 12345,
            eval: 0,
            best_move: compressed_promo,
            depth: 3,
            entry_type: TranspositionType::Exact,
            static_eval: NO_STATIC_EVAL,
        };
        let decompressed_promo = entry_promo.decompress_move(&board_promo).unwrap();
        assert_eq!(decompressed_promo.from, original_promo.from);
        assert_eq!(decompressed_promo.to, original_promo.to);
        assert_eq!(decompressed_promo.promotion, original_promo.promotion);
        assert_eq!(decompressed_promo, original_promo);

        let board_ep = crate::service::Service::new().fen.set_fen("rnbqkbnr/ppp1pp1p/6p1/3pP3/8/8/PPPP1PPP/RNBQKBNR w KQkq d6 0 3");
        let original_ep = crate::model::Turn {
            from: 36,
            to: 43,
            capture: 20,
            promotion: 0,
            order: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
            rank: 0,
        };
        let compressed_ep = TranspositionEntry::compress_move(Some(original_ep));
        let entry_ep = TranspositionEntry {
            key: 12345,
            eval: 0,
            best_move: compressed_ep,
            depth: 3,
            entry_type: TranspositionType::Exact,
            static_eval: NO_STATIC_EVAL,
        };
        let decompressed_ep = entry_ep.decompress_move(&board_ep).unwrap();
        assert_eq!(decompressed_ep.from, original_ep.from);
        assert_eq!(decompressed_ep.to, original_ep.to);
        assert_eq!(decompressed_ep.capture, original_ep.capture);
        assert_eq!(decompressed_ep, original_ep);

        let compressed_none = TranspositionEntry::compress_move(None);
        assert_eq!(compressed_none, 0);
        let entry_none = TranspositionEntry {
            key: 12345,
            eval: 0,
            best_move: compressed_none,
            depth: 3,
            entry_type: TranspositionType::Exact,
            static_eval: NO_STATIC_EVAL,
        };
        assert!(entry_none.decompress_move(&board).is_none());
    }

    #[test]
    fn zobrist_lock_free_concurrency_test() {
        use std::sync::Arc;
        use std::thread;

        let table = Arc::new(ZobristTable::with_capacity(100));
        let mut handles = vec![];

        for _ in 0..8 {
            let table_clone = Arc::clone(&table);
            handles.push(thread::spawn(move || {
                for i in 0..1000 {
                    // Spread over the table: the reduction consumes the high bits, so small
                    // consecutive keys would all share slot 0.
                    let key = ((i % 10) as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    let depth = (i % 10) as i8;
                    let entry = TranspositionEntry {
                        key,
                        eval: i as i16,
                        best_move: 0,
                        depth,
                        entry_type: TranspositionType::Exact,
                        static_eval: NO_STATIC_EVAL,
                    };
                    table_clone.insert_entry(key, entry);
                    if let Some(ret) = table_clone.get_entry(key) {
                        assert_eq!(ret.key, key);
                    }
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
    }


    /// Lazy SMP (Matt-Magie step 133): several search threads store into one table. Whatever two
    /// writers do to one slot, a probe answers with the data that was stored under the probed key,
    /// or not at all - never with the bound, the move or the depth of another position.
    #[test]
    fn a_probe_never_answers_with_the_data_of_another_key() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;

        // Everything in the entry is a function of the key, so a mixed entry shows.
        fn entry_for(key: u64) -> TranspositionEntry {
            TranspositionEntry {
                key,
                eval: (key >> 48) as i16,
                best_move: (key >> 32) as u16 | 1,
                depth: 1 + (key & 0x3F) as i8,
                entry_type: TranspositionType::LowerBound,
                static_eval: ((key >> 16) as i16).max(NO_STATIC_EVAL + 1),
            }
        }
        fn check(table: &ZobristTable, key: u64) {
            if let Some(found) = table.get_entry(key) {
                let stored = entry_for(key);
                assert_eq!((found.key, found.eval, found.best_move, found.depth, found.static_eval),
                    (stored.key, stored.eval, stored.best_move, stored.depth, stored.static_eval),
                    "the probe of {key:#x} returned another key's data");
            }
        }
        let keys: Vec<u64> = (1..=8u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).collect();

        for ways in [1, CLUSTER_SLOTS] {
            // One slot, or one cluster: every store of every writer lands in the same place.
            let table = Arc::new(ZobristTable::with_capacity(1));
            table.set_ways(ways);
            let stop = Arc::new(AtomicBool::new(false));
            let writers: Vec<_> = (0..2).map(|writer| {
                let (table, stop, keys) = (Arc::clone(&table), Arc::clone(&stop), keys.clone());
                thread::spawn(move || {
                    let own: Vec<u64> = keys.iter().copied().skip(writer).step_by(2).collect();
                    let mut i = 0;
                    while !stop.load(Ordering::Relaxed) {
                        let key = own[i % own.len()];
                        table.insert_entry(key, entry_for(key));
                        check(&table, key);
                        i += 1;
                    }
                })
            }).collect();
            for _ in 0..400_000 {
                for &key in &keys {
                    check(&table, key);
                }
            }
            stop.store(true, Ordering::Relaxed);
            for writer in writers {
                writer.join().expect("a writer found another key's data");
            }
        }
    }

    #[test]
    fn zobrist_clear_resets_key_and_data_test() {
        let table = ZobristTable::with_capacity(2);
        assert_slot_layout(&table);

        table.insert_entry(SLOT_A_1, entry(SLOT_A_1, 250, 6, TranspositionType::Exact));
        table.insert_entry(SLOT_B_1, entry(SLOT_B_1, 120, 4, TranspositionType::Exact));
        assert_eq!(table.get_entry(SLOT_A_1).unwrap().depth, 6);
        assert_eq!(table._size(), 2);

        table.clear();

        // `SLOT_A_1` is the reserved empty key, so a stale `data` word would hand the evicted
        // entry straight back to the next probe.
        assert!(table.get_entry(SLOT_A_1).is_none(), "a cleared slot must not answer a probe");
        assert!(table.get_entry(SLOT_B_1).is_none(), "a cleared slot must not answer a probe");
        assert_eq!(table._size(), 0, "no slot may count as occupied after clear()");

        // A cleared slot counts as empty, so a quiescence entry has to fit even though the slot
        // previously held a deep main-search entry.
        table.insert_entry(SLOT_A_2, entry(SLOT_A_2, 50, 0, TranspositionType::LowerBound));
        assert!(
            table.get_entry(SLOT_A_2).is_some(),
            "a QS write into a cleared slot must not be blocked by a depth left behind by clear()"
        );
    }

    #[test]
    fn zobrist_slot_index_is_in_range_test() {
        for capacity in [1usize, 2, 3, 17, 64, 1000, 4096] {
            let table = ZobristTable::with_capacity(capacity);
            assert_eq!(table.len(), capacity);
            for hash in [0u64, 1, 2, 3, u64::MAX, u64::MAX - 1, u64::MAX / 2, 1 << 63, 0x9E37_79B9_7F4A_7C15] {
                let index = table.slot_index(hash);
                assert!(index < capacity, "slot_index({hash}) = {index} is out of range for {capacity}");
            }
        }
    }

    #[test]
    fn zobrist_slot_index_spreads_over_the_table_test() {
        // The reduction consumes the high key bits, so a run of well-mixed keys has to reach every
        // slot instead of piling up in one region.
        let table = ZobristTable::with_capacity(256);
        let mut seen = [false; 256];
        let mut state = 1u64;
        for _ in 0..20_000 {
            let (next_state, key) = next_key(state);
            state = next_state;
            seen[table.slot_index(key)] = true;
        }
        assert!(seen.iter().all(|&hit| hit), "every slot must be reachable by the reduction");
    }

    #[test]
    fn zobrist_const_keys_are_distinct_and_non_zero_test() {
        let mut keys = Vec::with_capacity(BOARD_SIZE * NUM_PIECES + 1 + 16 + 8);
        for square in 0..BOARD_SIZE {
            for piece in 0..NUM_PIECES {
                keys.push(ZOBRIST_TABLE[square][piece]);
            }
        }
        keys.push(WHITE_TO_MOVE);
        keys.extend_from_slice(&CASTLING_RIGHTS);
        keys.extend_from_slice(&EN_PASSANT_FILE);

        assert!(keys.iter().all(|&key| key != 0), "a zero key would be invisible to the hash");

        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), total, "all Zobrist keys must be pairwise distinct");
    }

    #[test]
    fn zobrist_prefetch_is_safe_test() {
        // The prefetch computes a raw slot pointer, so the smallest table and a non-power-of-two
        // size are the cases worth pinning down.
        for capacity in [1usize, 2, 3, 1000] {
            let table = ZobristTable::with_capacity(capacity);
            for hash in [0u64, 1, u64::MAX, u64::MAX / 3, 1 << 63] {
                table.prefetch(hash);
            }
        }
    }

    #[test]
    fn zobrist_incremental_double_push_matches_full_hash_test() {
        use crate::notation_util::NotationUtil;
        let fen_service = crate::fen_service::FenService;

        // A double push is the only move that creates an en passant square, so it is the one case
        // where the incremental update has to add a key that no piece placement accounts for.
        // Checked for both colours, with the undo restoring the previous hash exactly.
        let e2e4 = NotationUtil::get_turn_from_notation("e2e4");
        let d7d5 = NotationUtil::get_turn_from_notation("d7d5");

        let cases: [(crate::model::Board, &crate::model::Turn, i8); 3] = [
            (fen_service.set_init_board(), &e2e4, 20),
            (fen_service.set_fen("rnbqkbnr/ppp1pppp/8/8/3p4/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"), &e2e4, 20),
            (fen_service.set_fen("rnbqkbnr/pppppppp/8/4P3/8/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1"), &d7d5, 43),
        ];

        for (mut board, turn, expected_ep) in cases {
            let before = board.cached_hash;
            assert_eq!(before, gen_hash(&board));

            let move_information = board.do_move(turn);
            assert_eq!(board.field_for_en_passante, expected_ep);
            assert_eq!(
                board.cached_hash, gen_hash(&board),
                "incremental hash must match the full hash after a double push"
            );

            // The key really is part of the hash, so dropping the square has to change it.
            let mut ep_stripped = board.clone();
            ep_stripped.field_for_en_passante = -1;
            assert_ne!(gen_hash(&board), gen_hash(&ep_stripped));

            board.undo_move(turn, move_information);
            assert_eq!(board.cached_hash, before, "undo must restore the hash bit for bit");
            assert_eq!(board.cached_hash, gen_hash(&board));
        }
    }

    #[test]
    fn zobrist_null_move_hash_matches_full_hash_test() {
        let fen_service = crate::fen_service::FenService;

        for position in [
            // Usable en passant square: the key is in the hash, so the null move has to remove it.
            "rnbqkbnr/ppp1pp1p/6p1/3pP3/8/8/PPPP1PPP/RNBQKBNR w KQkq d6 0 3",
            // Unusable one: the key was never mixed in, so the null move must leave it alone.
            "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1",
            // No en passant square at all.
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
        ] {
            let mut board = fen_service.set_fen(position);
            assert_eq!(board.cached_hash, gen_hash(&board));

            // Exactly the sequence `SearchService::minimax` performs for a null move.
            board.cached_hash = null_move_hash(&board);
            board.white_to_move = !board.white_to_move;
            board.field_for_en_passante = -1;

            assert_eq!(
                board.cached_hash, gen_hash(&board),
                "the null move hash must agree with the full hash for '{position}'"
            );
        }
    }

    #[test]
    fn zobrist_castling_rights_hash_test() {
        let fen_service = crate::fen_service::FenService;
        let board1 = fen_service.set_init_board();
        let mut board2 = fen_service.set_init_board();

        let hash1 = gen_hash(&board1);

        // Remove White Kingside castling right
        board2.white_possible_to_castle_short = false;
        let hash2 = gen_hash(&board2);

        assert_ne!(hash1, hash2, "Positions differing in castling rights must have distinct Zobrist hashes");
    }

    #[test]
    fn zobrist_en_passant_hash_test() {
        let fen_service = crate::fen_service::FenService;
        let board1 = fen_service.set_fen("rnbqkbnr/ppp1pp1p/6p1/3pP3/8/8/PPPP1PPP/RNBQKBNR w KQkq d6 0 3");
        let mut board2 = board1.clone();

        let hash1 = gen_hash(&board1);

        // Clear en passant square
        board2.field_for_en_passante = -1;
        let hash2 = gen_hash(&board2);

        assert_ne!(hash1, hash2, "Positions differing in en passant target field must have distinct Zobrist hashes");
    }

    // Matt-Magie step 89: the clustered table.

    /// A table of two clusters: keys below 2^63 land in the first, keys from 2^63 in the second.
    fn clustered_table() -> ZobristTable {
        let table = ZobristTable::with_capacity(2 * CLUSTER_SLOTS);
        table.set_ways(CLUSTER_SLOTS);
        table
    }

    /// Five distinct keys of the first cluster.
    const C1: [u64; 5] = [11, 22, 33, 44, 55];

    fn depth_of(table: &ZobristTable, key: u64) -> Option<i8> {
        table.get_entry(key).map(|e| e.depth)
    }

    #[test]
    fn a_cluster_holds_four_keys_that_one_slot_could_not() {
        let table = clustered_table();
        assert_eq!(table.cluster_start(C1[0]), table.cluster_start(C1[3]));
        assert_ne!(table.cluster_start(C1[0]), table.cluster_start(1 << 63));
        for (n, &key) in C1[..4].iter().enumerate() {
            table.insert_entry(key, entry(key, n as i16, 5, TranspositionType::Exact));
        }
        for (n, &key) in C1[..4].iter().enumerate() {
            assert_eq!(table.get_entry(key).map(|e| e.eval), Some(n as i16), "key {} is in its cluster", key);
        }

        // The same keys in a one-way table of the same size: they share a slot and evict each other.
        let single = ZobristTable::with_capacity(2 * CLUSTER_SLOTS);
        single.set_ways(1);
        for &key in &C1[..4] {
            single.insert_entry(key, entry(key, 0, 5, TranspositionType::Exact));
        }
        assert_eq!(C1[..4].iter().filter(|&&k| single.get_entry(k).is_some()).count(), 1);
    }

    #[test]
    fn a_full_cluster_gives_up_its_shallowest_current_entry() {
        let table = clustered_table();
        for (&key, depth) in C1[..4].iter().zip([6, 2, 6, 6]) {
            table.insert_entry(key, entry(key, 0, depth, TranspositionType::Exact));
        }
        table.insert_entry(C1[4], entry(C1[4], 0, 4, TranspositionType::Exact));
        assert_eq!(depth_of(&table, C1[4]), Some(4));
        assert_eq!(depth_of(&table, C1[1]), None, "the depth-2 entry made room");
        for &key in &[C1[0], C1[2], C1[3]] {
            assert_eq!(depth_of(&table, key), Some(6));
        }
    }

    #[test]
    fn an_entry_from_an_earlier_search_goes_before_a_shallow_current_one() {
        let table = clustered_table();
        table.insert_entry(C1[0], entry(C1[0], 0, 9, TranspositionType::Exact));
        table.new_search();
        for &key in &C1[1..4] {
            table.insert_entry(key, entry(key, 0, 2, TranspositionType::Exact));
        }
        // worth 9 - 8 * 1 = 1 against 2 for each current entry
        table.insert_entry(C1[4], entry(C1[4], 0, 3, TranspositionType::Exact));
        assert_eq!(depth_of(&table, C1[0]), None, "the deep entry of the previous search made room");
        assert_eq!(depth_of(&table, C1[4]), Some(3));
    }

    #[test]
    fn the_same_key_keeps_a_deeper_current_entry_and_replaces_an_old_one() {
        let table = clustered_table();
        let key = C1[0];
        table.insert_entry(key, entry(key, 1, 6, TranspositionType::Exact));
        table.insert_entry(key, entry(key, 2, 3, TranspositionType::Exact));
        assert_eq!(table.get_entry(key).map(|e| (e.eval, e.depth)), Some((1, 6)), "shallower, same search: kept");
        table.insert_entry(key, entry(key, 3, 6, TranspositionType::Exact));
        assert_eq!(table.get_entry(key).map(|e| e.eval), Some(3), "as deep: replaced");
        table.new_search();
        table.insert_entry(key, entry(key, 4, 2, TranspositionType::Exact));
        assert_eq!(table.get_entry(key).map(|e| (e.eval, e.depth)), Some((4, 2)), "earlier search: replaced");
        let occupied = C1.iter().filter(|&&k| table.get_entry(k).is_some()).count();
        assert_eq!(occupied, 1, "one slot per key, never two");
    }

    #[test]
    fn a_quiescence_entry_never_displaces_a_current_main_search_entry() {
        let table = clustered_table();
        for &key in &C1[..4] {
            table.insert_entry(key, entry(key, 0, 1, TranspositionType::Exact));
        }
        table.insert_entry(C1[4], entry(C1[4], 0, 0, TranspositionType::Exact));
        assert_eq!(depth_of(&table, C1[4]), None, "dropped: every slot holds a current main-search entry");
        table.new_search();
        table.insert_entry(C1[4], entry(C1[4], 0, 0, TranspositionType::Exact));
        assert_eq!(depth_of(&table, C1[4]), Some(0), "an entry of an earlier search may go");
    }

    #[test]
    fn the_age_survives_the_generation_wrap() {
        let table = clustered_table();
        for _ in 0..63 {
            table.new_search();
        }
        table.insert_entry(C1[0], entry(C1[0], 0, 9, TranspositionType::Exact));
        let data = table.slots()[table.cluster_start(C1[0])].data();
        assert_eq!(table.age(data), 0);
        table.new_search();
        assert_eq!(table.age(data), 1, "generation 63, then 0: one search ago");
    }

    #[test]
    fn one_way_is_the_old_table_and_hashfull_reads_both() {
        let table = ZobristTable::with_capacity(2 * CLUSTER_SLOTS);
        table.set_ways(1);
        table.insert_entry(C1[0], entry(C1[0], 0, 3, TranspositionType::Exact));
        let slot = &table.slots()[table.slot_index(C1[0])];
        assert_eq!(slot.load().0, C1[0], "stored in its own slot");
        let clustered = clustered_table();
        for &key in &C1[..4] {
            clustered.insert_entry(key, entry(key, 0, 3, TranspositionType::Exact));
        }
        assert_eq!(clustered.hashfull(), 500, "4 of 8 slots written this search");
    }

}


#[inline(always)]
pub fn calc_incremental_hash(board: &Board, turn: &crate::model::Turn) -> u64 {
    let mut hash = board.cached_hash;
    let from = turn.from as usize;
    let to = turn.to as usize;
    let moved_piece = board.mailbox[from];
    let moved_bb_idx = Board::piece_to_bb_idx(moved_piece);

    // 1. Swap turn
    hash ^= WHITE_TO_MOVE;

    // 2. Remove the old en passant file if any
    if board.field_for_en_passante >= 0 {
        let file = (board.field_for_en_passante % 8) as usize;
        hash ^= EN_PASSANT_FILE[file];
    }
    // Set the new en passant file if the move is a double push. `new_ep` is the skipped square, so
    // its file is the file the pawn moved along.
    let double_push = (moved_piece == 10 && from / 8 == 1 && to / 8 == 3)
        || (moved_piece == 20 && from / 8 == 6 && to / 8 == 4);
    if double_push {
        let new_ep = if moved_piece == 10 { from + 8 } else { from - 8 };
        hash ^= EN_PASSANT_FILE[new_ep % 8];
    }

    // 3. Remove old castling rights
    let old_castle_index = (if board.white_possible_to_castle_short { 1 } else { 0 })
        | (if board.white_possible_to_castle_long { 2 } else { 0 })
        | (if board.black_possible_to_castle_short { 4 } else { 0 })
        | (if board.black_possible_to_castle_long { 8 } else { 0 });
    hash ^= CASTLING_RIGHTS[old_castle_index];

    // Compute new castling rights based on from/to
    let mut w_short = board.white_possible_to_castle_short;
    let mut w_long = board.white_possible_to_castle_long;
    let mut b_short = board.black_possible_to_castle_short;
    let mut b_long = board.black_possible_to_castle_long;
    
    match from {
        56 => b_long = false,
        63 => b_short = false,
        60 => { b_long = false; b_short = false; }
        0 => w_long = false,
        7 => w_short = false,
        4 => { w_long = false; w_short = false; }
        _ => {}
    }
    match to {
        56 => b_long = false,
        63 => b_short = false,
        0 => w_long = false,
        7 => w_short = false,
        _ => {}
    }
    let new_castle_index = (if w_short { 1 } else { 0 })
        | (if w_long { 2 } else { 0 })
        | (if b_short { 4 } else { 0 })
        | (if b_long { 8 } else { 0 });
    hash ^= CASTLING_RIGHTS[new_castle_index];

    // 4. Move piece
    hash ^= ZOBRIST_TABLE[from][moved_bb_idx]; // remove from 'from'
    if turn.is_promotion() {
        let promo_bb_idx = Board::piece_to_bb_idx(turn.promotion);
        hash ^= ZOBRIST_TABLE[to][promo_bb_idx]; // add promotion piece to 'to'
    } else {
        hash ^= ZOBRIST_TABLE[to][moved_bb_idx]; // add moved piece to 'to'
    }

    // 5. Handle capture
    let mut actual_capture = turn.capture;
    if actual_capture == 0 {
        let piece_at_to = board.mailbox[to];
        if piece_at_to != 0 && (10..=15).contains(&piece_at_to) != board.white_to_move {
            actual_capture = piece_at_to;
        } else if (moved_piece == 10 || moved_piece == 20) && (to as i8 == board.field_for_en_passante) {
            actual_capture = if board.white_to_move { 20 } else { 10 };
        }
    }
    if actual_capture != 0 {
        let is_en_passant = (moved_piece == 10 || moved_piece == 20) && (to as i8 == board.field_for_en_passante);
        let capture_sq = if is_en_passant {
            if board.white_to_move { to - 8 } else { to + 8 }
        } else {
            to
        };
        let capture_bb_idx = Board::piece_to_bb_idx(actual_capture);
        hash ^= ZOBRIST_TABLE[capture_sq][capture_bb_idx];
    }

    // 6. Handle rook movement in castling
    if moved_piece == 15 || moved_piece == 25 {
        let is_castling = (to as i8 - from as i8).abs() == 2;
        if is_castling {
            match to {
                6 => {
                    hash ^= ZOBRIST_TABLE[7][crate::model::WHITE_ROOK];
                    hash ^= ZOBRIST_TABLE[5][crate::model::WHITE_ROOK];
                }
                2 => {
                    hash ^= ZOBRIST_TABLE[0][crate::model::WHITE_ROOK];
                    hash ^= ZOBRIST_TABLE[3][crate::model::WHITE_ROOK];
                }
                62 => {
                    hash ^= ZOBRIST_TABLE[63][crate::model::BLACK_ROOK];
                    hash ^= ZOBRIST_TABLE[61][crate::model::BLACK_ROOK];
                }
                58 => {
                    hash ^= ZOBRIST_TABLE[56][crate::model::BLACK_ROOK];
                    hash ^= ZOBRIST_TABLE[59][crate::model::BLACK_ROOK];
                }
                _ => {}
            }
        }
    }

    hash
}
