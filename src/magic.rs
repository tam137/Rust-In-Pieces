use std::sync::Once;

#[derive(Clone, Copy)]
pub struct Magic {
    pub mask: u64,
    pub magic: u64,
    pub shift: u8,
    pub offset: usize,
}

static mut BISHOP_MAGICS: [Magic; 64] = [Magic { mask: 0, magic: 0, shift: 0, offset: 0 }; 64];
static mut ROOK_MAGICS: [Magic; 64] = [Magic { mask: 0, magic: 0, shift: 0, offset: 0 }; 64];
static mut BISHOP_TABLE: [u64; 5248] = [0; 5248];
static mut ROOK_TABLE: [u64; 102400] = [0; 102400];

static INIT: Once = Once::new();

pub fn init() {
    INIT.call_once(|| {
        unsafe {
            initialize_magics();
        }
    });
}

#[inline(always)]
pub fn get_bishop_attacks(square: usize, occupied: u64) -> u64 {
    unsafe {
        let magic = &BISHOP_MAGICS[square];
        let index = (((occupied & magic.mask).wrapping_mul(magic.magic)) >> magic.shift) as usize;
        BISHOP_TABLE[magic.offset + index]
    }
}

#[inline(always)]
pub fn get_rook_attacks(square: usize, occupied: u64) -> u64 {
    unsafe {
        let magic = &ROOK_MAGICS[square];
        let index = (((occupied & magic.mask).wrapping_mul(magic.magic)) >> magic.shift) as usize;
        ROOK_TABLE[magic.offset + index]
    }
}

/// Magic multipliers of the bishops, one per square. They are the numbers `find_magic` in
/// the test module finds from `MAGIC_SEARCH_SEED`; every release up to v0.64.0 ran that search at
/// each start, about 200 ms before the first command was read. As constants the attack tables keep
/// their layout bit for bit and the start costs only the table fill.
const BISHOP_MAGIC_NUMBERS: [u64; 64] = [
    0x2008410821810208, 0x043104108c084034, 0x4022008c08800c00, 0x8008204040204004,
    0x2042021102010803, 0x8201100864580000, 0x0801081802285282, 0x2006004202102251,
    0x0808400808112441, 0x0000104b2d011a00, 0x0422080801002042, 0x000004241080a080,
    0x0210108820941104, 0x0210651008041000, 0x00a12200f0041018, 0x0000004104012061,
    0x0010044810011800, 0x0a1000140c580840, 0x2420431010808030, 0x010808048200c000,
    0x8004000080a02230, 0x0008802808942004, 0x0400800200842012, 0x00020c0101010500,
    0x10b0040241080220, 0x0104235410020801, 0x1802010008004404, 0x0000822088020020,
    0x2088840014802000, 0x4891010042009180, 0x0421040812420860, 0x00206200a08a0105,
    0x1c1010a804948800, 0x0208042402020808, 0x8021440200100220, 0x0100208020080201,
    0x0010060200052008, 0x8210208202002200, 0x0510020680405400, 0x00140c0448842100,
    0x0001301024043180, 0x1002822802022000, 0x1000104028201000, 0x3000024200800801,
    0x000004009401a202, 0x02a0322040c00200, 0x01038a0404000100, 0x0001080081080080,
    0x0403008610402000, 0x1011042301088002, 0x0010821484040004, 0x82810010e2880090,
    0x0c00204208221000, 0x8004400418028000, 0x1008208400820000, 0x0c05100400408080,
    0x000c820802010400, 0x000200804b082000, 0x0041910104010400, 0x0011118800a08800,
    0x0224200020042400, 0x1008820810440860, 0x200840880848818c, 0x0010440800840410,
];

/// Magic multipliers of the rooks, found by the same search right after the bishops' numbers.
const ROOK_MAGIC_NUMBERS: [u64; 64] = [
    0x0080041120804000, 0x4140001000200048, 0x5900200040085300, 0x00800800100080a4,
    0x0180024801802400, 0x0900150002040088, 0x8200008200040928, 0x8880004020801100,
    0x0001800082400868, 0x02084000d0032000, 0x0081002000c01501, 0x00030009e1001000,
    0x4002000804120060, 0x0002000448020011, 0x2802000422008801, 0x0400800042800100,
    0x0c40008000208048, 0x0400424000201000, 0x0000190020010040, 0x0410008008018110,
    0x5138010010087500, 0x810280800e003400, 0x0180040018825001, 0x0429420002408904,
    0xa80040008003a084, 0x8003200440100044, 0x031541010010a000, 0x2010012100110900,
    0x2000a40080080080, 0x0000402801108420, 0x00c018040081100a, 0x4020204200009411,
    0x4001400081800060, 0x002100208100400c, 0x0600102082004200, 0x0000805002804800,
    0x0004344801001100, 0x0910808200800400, 0x0100080304000210, 0x42c0011982000054,
    0x1840006041828002, 0x1010500020014000, 0x400e200105310040, 0x4302001008220040,
    0x1801480051010005, 0x108a201040080104, 0x804010c801040002, 0x01802400804a0013,
    0x0000800022400480, 0x04104004201000c0, 0x8002044030208200, 0x0028800800100080,
    0x2000080080840080, 0x0009000288040100, 0x0100800200410080, 0x4000404409009200,
    0x0601021540800423, 0x16001068c0018101, 0x0008724102200029, 0x0011000608201001,
    0x2102001048202c42, 0x0003000864000241, 0x0101000e00008401, 0x0200410400218a42,
];

unsafe fn initialize_magics() {
    unsafe {
        fill_attack_table(
            std::ptr::addr_of_mut!(BISHOP_MAGICS) as *mut Magic,
            std::ptr::addr_of_mut!(BISHOP_TABLE) as *mut u64,
            &BISHOP_MAGIC_NUMBERS,
            bishop_mask,
            classical_bishop_attacks,
        );
        fill_attack_table(
            std::ptr::addr_of_mut!(ROOK_MAGICS) as *mut Magic,
            std::ptr::addr_of_mut!(ROOK_TABLE) as *mut u64,
            &ROOK_MAGIC_NUMBERS,
            rook_mask,
            classical_rook_attacks,
        );
    }
}

/// Writes the 64 `Magic` entries of one slider type and its attack table: for every square the
/// attacks of each blocker subset of its mask, stored at the index its magic number maps it to.
///
/// # Safety
/// `magics` must point to 64 entries and `table` to one slot per blocker subset of all squares
/// (5248 for bishops, 102400 for rooks); nothing else may read or write them during the call.
unsafe fn fill_attack_table(
    magics: *mut Magic,
    table: *mut u64,
    numbers: &[u64; 64],
    mask_of: fn(usize) -> u64,
    attacks_of: fn(usize, u64) -> u64,
) {
    let mut offset = 0;
    for (sq, &magic) in numbers.iter().enumerate() {
        let mask = mask_of(sq);
        let num_bits = mask.count_ones();
        let num_configs = 1usize << num_bits;
        let shift = (64 - num_bits) as u8;
        unsafe { magics.add(sq).write(Magic { mask, magic, shift, offset }) };

        for i in 0..num_configs {
            let occupancy = index_to_occupancy(i, num_bits, mask);
            let idx = (occupancy.wrapping_mul(magic) >> shift) as usize;
            unsafe { table.add(offset + idx).write(attacks_of(sq, occupancy)) };
        }
        offset += num_configs;
    }
}

fn bishop_mask(square: usize) -> u64 {
    let mut mask = 0u64;
    let r = (square / 8) as i32;
    let f = (square % 8) as i32;
    
    let (mut tr, mut tf) = (r + 1, f + 1);
    while tr < 7 && tf < 7 {
        mask |= 1u64 << (tr * 8 + tf);
        tr += 1;
        tf += 1;
    }
    let (mut tr, mut tf) = (r + 1, f - 1);
    while tr < 7 && tf > 0 {
        mask |= 1u64 << (tr * 8 + tf);
        tr += 1;
        tf -= 1;
    }
    let (mut tr, mut tf) = (r - 1, f + 1);
    while tr > 0 && tf < 7 {
        mask |= 1u64 << (tr * 8 + tf);
        tr -= 1;
        tf += 1;
    }
    let (mut tr, mut tf) = (r - 1, f - 1);
    while tr > 0 && tf > 0 {
        mask |= 1u64 << (tr * 8 + tf);
        tr -= 1;
        tf -= 1;
    }
    mask
}

fn rook_mask(square: usize) -> u64 {
    let mut mask = 0u64;
    let r = (square / 8) as i32;
    let f = (square % 8) as i32;
    
    for tr in (r + 1)..7 {
        mask |= 1u64 << (tr * 8 + f);
    }
    for tr in 1..r {
        mask |= 1u64 << (tr * 8 + f);
    }
    for tf in (f + 1)..7 {
        mask |= 1u64 << (r * 8 + tf);
    }
    for tf in 1..f {
        mask |= 1u64 << (r * 8 + tf);
    }
    mask
}

fn index_to_occupancy(index: usize, num_bits: u32, mask: u64) -> u64 {
    let mut occupancy = 0u64;
    let mut temp_mask = mask;
    for i in 0..num_bits {
        let sq = temp_mask.trailing_zeros() as u8;
        temp_mask &= temp_mask - 1;
        if (index & (1 << i)) != 0 {
            occupancy |= 1u64 << sq;
        }
    }
    occupancy
}

fn classical_bishop_attacks(square: usize, occupied: u64) -> u64 {
    let mut attacks = 0u64;
    let r = (square / 8) as i32;
    let f = (square % 8) as i32;
    
    let (mut tr, mut tf) = (r + 1, f + 1);
    while tr < 8 && tf < 8 {
        let sq = tr * 8 + tf;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
        tr += 1;
        tf += 1;
    }
    let (mut tr, mut tf) = (r + 1, f - 1);
    while tr < 8 && tf >= 0 {
        let sq = tr * 8 + tf;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
        tr += 1;
        tf -= 1;
    }
    let (mut tr, mut tf) = (r - 1, f + 1);
    while tr >= 0 && tf < 8 {
        let sq = tr * 8 + tf;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
        tr -= 1;
        tf += 1;
    }
    let (mut tr, mut tf) = (r - 1, f - 1);
    while tr >= 0 && tf >= 0 {
        let sq = tr * 8 + tf;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
        tr -= 1;
        tf -= 1;
    }
    attacks
}

fn classical_rook_attacks(square: usize, occupied: u64) -> u64 {
    let mut attacks = 0u64;
    let r = (square / 8) as i32;
    let f = (square % 8) as i32;
    
    for tr in (r + 1)..8 {
        let sq = tr * 8 + f;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
    }
    for tr in (0..r).rev() {
        let sq = tr * 8 + f;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
    }
    for tf in (f + 1)..8 {
        let sq = r * 8 + tf;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
    }
    for tf in (0..f).rev() {
        let sq = r * 8 + tf;
        attacks |= 1u64 << sq;
        if (occupied & (1u64 << sq)) != 0 { break; }
    }
    attacks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seed of the search that found `BISHOP_MAGIC_NUMBERS` and `ROOK_MAGIC_NUMBERS`.
    const MAGIC_SEARCH_SEED: u64 = 1804289383;

    struct Prng {
        state: u64,
    }

    impl Prng {
        fn new(seed: u64) -> Self {
            Self { state: seed }
        }

        fn next(&mut self) -> u64 {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            self.state
        }
    }

    /// The search the engine ran at every start up to v0.64.0: sparse random candidates until one
    /// maps every blocker subset of a square to a slot that holds its attacks or is still free.
    fn find_magic(num_bits: u32, occupancies: &[u64], attacks: &[u64], prng: &mut Prng) -> u64 {
        let num_configs = 1 << num_bits;
        let shift = 64 - num_bits;
        let mut used = vec![0u64; num_configs];
        let mut epoch_map = vec![0u32; num_configs];
        let mut epoch = 0u32;

        loop {
            let magic = prng.next() & prng.next() & prng.next();
            if magic.count_ones() < 6 {
                continue;
            }

            epoch += 1;
            let collides = (0..num_configs).any(|i| {
                let idx = (occupancies[i].wrapping_mul(magic) >> shift) as usize;
                if epoch_map[idx] == epoch {
                    used[idx] != attacks[i]
                } else {
                    epoch_map[idx] = epoch;
                    used[idx] = attacks[i];
                    false
                }
            });
            if !collides {
                return magic;
            }
        }
    }

    /// The magic numbers of one slider type as that search finds them, square by square.
    fn searched_magic_numbers(
        mask_of: fn(usize) -> u64,
        attacks_of: fn(usize, u64) -> u64,
        prng: &mut Prng,
    ) -> [u64; 64] {
        std::array::from_fn(|sq| {
            let mask = mask_of(sq);
            let num_bits = mask.count_ones();
            let occupancies: Vec<u64> = (0..1usize << num_bits).map(|i| index_to_occupancy(i, num_bits, mask)).collect();
            let attacks: Vec<u64> = occupancies.iter().map(|&occupancy| attacks_of(sq, occupancy)).collect();
            find_magic(num_bits, &occupancies, &attacks, prng)
        })
    }

    #[test]
    fn the_magic_constants_are_the_numbers_the_seeded_search_finds() {
        let mut prng = Prng::new(MAGIC_SEARCH_SEED);
        let bishops = searched_magic_numbers(bishop_mask, classical_bishop_attacks, &mut prng);
        let rooks = searched_magic_numbers(rook_mask, classical_rook_attacks, &mut prng);
        assert_eq!(BISHOP_MAGIC_NUMBERS, bishops, "bishops");
        assert_eq!(ROOK_MAGIC_NUMBERS, rooks, "rooks");
    }

    #[test]
    fn every_blocker_subset_of_every_square_yields_the_classical_attacks() {
        init();
        let mut subsets = 0;
        for sq in 0..64 {
            let (bishop, rook) = (bishop_mask(sq), rook_mask(sq));
            for i in 0..1usize << bishop.count_ones() {
                let occupied = index_to_occupancy(i, bishop.count_ones(), bishop);
                assert_eq!(get_bishop_attacks(sq, occupied), classical_bishop_attacks(sq, occupied), "bishop on {sq}, blockers {occupied:#x}");
                subsets += 1;
            }
            for i in 0..1usize << rook.count_ones() {
                let occupied = index_to_occupancy(i, rook.count_ones(), rook);
                assert_eq!(get_rook_attacks(sq, occupied), classical_rook_attacks(sq, occupied), "rook on {sq}, blockers {occupied:#x}");
                subsets += 1;
            }
        }
        assert_eq!(subsets, 5248 + 102400);
    }

    #[test]
    fn test_magic_attacks_match_classical() {
        init();
        let mut prng = Prng::new(123456789);
        for sq in 0..64 {
            // Generate some random occupancies and compare
            for _ in 0..100 {
                let occupied = prng.next();
                
                let magic_bishop = get_bishop_attacks(sq, occupied);
                let classical_bishop = classical_bishop_attacks(sq, occupied);
                assert_eq!(magic_bishop, classical_bishop, "Bishop mismatch at square {} with occupied {}", sq, occupied);

                let magic_rook = get_rook_attacks(sq, occupied);
                let classical_rook = classical_rook_attacks(sq, occupied);
                assert_eq!(magic_rook, classical_rook, "Rook mismatch at square {} with occupied {}", sq, occupied);
            }
        }
    }
}
