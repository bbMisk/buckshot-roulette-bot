//! GameState, ChamberState, BeliefState interner, ordered ItemRack, and canonicalization,
//! compactly packed for <= 8 shells and <= 8 items per side into a 128-bit `MemoKey`.

use std::collections::HashMap;

use crate::rules::Rules;

pub const CUFF_FREE: u8 = 0;
pub const CUFF_ACTIVE: u8 = 1;
pub const CUFF_SPENT: u8 = 2;

pub const DEALER_TARGET_NONE: u8 = 0;
pub const DEALER_TARGET_SELF: u8 = 1;
pub const DEALER_TARGET_PLAYER: u8 = 2;

/// Maximum chamber length (16-bit slot packing at 2 bits/slot, 8-bit `dealer_knows`).
/// Matches Buckshot Roulette's hard cap of 8 shells (`RoundManager.gd:148`).
pub const MAX_CHAMBER_LEN: usize = 8;

/// Maximum items per side (32-bit nibble-packed `ItemRack` at 4 bits/slot).
/// Matches Buckshot Roulette's 8-slot table grid (`ItemManager.gd:258,279,347`).
pub const MAX_RACK_LEN: usize = 8;

pub const NUM_ITEMS: usize = 10;

/// Exact binomial coefficients `C(n, k)` for `n, k <= 8`.
const COMB: [[usize; 9]; 9] = [
    [1, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 1, 0, 0, 0, 0, 0, 0],
    [1, 3, 3, 1, 0, 0, 0, 0, 0],
    [1, 4, 6, 4, 1, 0, 0, 0, 0],
    [1, 5, 10, 10, 5, 1, 0, 0, 0],
    [1, 6, 15, 20, 15, 6, 1, 0, 0],
    [1, 7, 21, 35, 35, 21, 7, 1, 0],
    [1, 8, 28, 56, 70, 56, 28, 8, 1],
];

#[inline(always)]
pub const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[inline(always)]
pub const fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[inline(always)]
pub const fn lcm_u128(a: u128, b: u128) -> u128 {
    if a == 0 || b == 0 {
        0
    } else {
        (a / gcd_u128(a, b)) * b
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shell {
    Blank = 0,
    Live = 1,
}

impl Shell {
    #[inline(always)]
    pub const fn other(self) -> Shell {
        match self {
            Shell::Blank => Shell::Live,
            Shell::Live => Shell::Blank,
        }
    }

    #[inline(always)]
    pub const fn to_slot_bits(self) -> u16 {
        match self {
            Shell::Blank => 0b01,
            Shell::Live => 0b10,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    Unresolved = 0,
    Blank = 1,
    Live = 2,
}

impl Slot {
    #[inline(always)]
    pub const fn from_bits(bits: u16) -> Slot {
        match bits & 0b11 {
            0b01 => Slot::Blank,
            0b10 => Slot::Live,
            _ => Slot::Unresolved,
        }
    }

    #[inline(always)]
    pub const fn as_shell(self) -> Option<Shell> {
        match self {
            Slot::Unresolved => None,
            Slot::Blank => Some(Shell::Blank),
            Slot::Live => Some(Shell::Live),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Player {
    Player = 0,
    Dealer = 1,
}

impl Player {
    #[inline(always)]
    pub const fn other(self) -> Player {
        match self {
            Player::Player => Player::Dealer,
            Player::Dealer => Player::Player,
        }
    }

    #[inline(always)]
    pub const fn idx(self) -> usize {
        self as usize
    }

    #[inline(always)]
    pub const fn from_u8(v: u8) -> Option<Player> {
        match v {
            0 => Some(Player::Player),
            1 => Some(Player::Dealer),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Item {
    Cigarettes = 0,
    Handcuffs = 1,
    Beer = 2,
    Handsaw = 3,
    MagnifyingGlass = 4,
    Adrenaline = 5,
    ExpiredMedicine = 6,
    BurnerPhone = 7,
    Inverter = 8,
    Remote = 9,
}

impl Item {
    #[inline(always)]
    pub const fn from_u8(v: u8) -> Option<Item> {
        match v {
            0 => Some(Item::Cigarettes),
            1 => Some(Item::Handcuffs),
            2 => Some(Item::Beer),
            3 => Some(Item::Handsaw),
            4 => Some(Item::MagnifyingGlass),
            5 => Some(Item::Adrenaline),
            6 => Some(Item::ExpiredMedicine),
            7 => Some(Item::BurnerPhone),
            8 => Some(Item::Inverter),
            9 => Some(Item::Remote),
            _ => None,
        }
    }
}

/// Ordered sequence of up to 8 held items, nibble-packed into a `u32`.
///
/// Nibble `i` (bits `4*i .. 4*i+4`) stores `(Item as u8) + 1` (`1..=10`) for
/// occupied slots `0..len`, and `0` for trailing empty slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ItemRack(pub u32);

impl ItemRack {
    pub fn from_raw(raw: &[u8]) -> Result<Self, String> {
        if raw.len() > MAX_RACK_LEN {
            return Err(format!(
                "ItemRack: length {} exceeds supported maximum {}",
                raw.len(),
                MAX_RACK_LEN
            ));
        }
        let mut bits: u32 = 0;
        for (i, &code) in raw.iter().enumerate() {
            if (code as usize) >= NUM_ITEMS {
                return Err(format!("ItemRack: invalid item code {code} at index {i}"));
            }
            bits |= ((code as u32) + 1) << (4 * i);
        }
        Ok(ItemRack(bits))
    }

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline(always)]
    pub const fn len(self) -> usize {
        if self.0 == 0 {
            0
        } else {
            (32 - self.0.leading_zeros() as usize + 3) / 4
        }
    }

    #[inline(always)]
    const fn match_mask(self, item: Item) -> u32 {
        let target = ((item as u32) + 1) * 0x1111_1111u32;
        let x = self.0 ^ target;
        let a = x | (x >> 1);
        let b = a | (a >> 2);
        (!b) & 0x1111_1111u32
    }

    #[inline(always)]
    pub const fn contains(self, item: Item) -> bool {
        self.match_mask(item) != 0
    }

    #[inline(always)]
    pub const fn count(self, item: Item) -> u8 {
        self.match_mask(item).count_ones() as u8
    }

    /// True iff both `first` and `second` are held and first occurrence of `first` precedes `second`.
    #[inline(always)]
    pub const fn first_precedes(self, first: Item, second: Item) -> bool {
        let f_code = (first as u8) + 1;
        let s_code = (second as u8) + 1;
        let mut x = self.0;
        let mut seen_first = false;
        while x != 0 {
            let code = (x & 0xF) as u8;
            if code == f_code {
                seen_first = true;
            } else if code == s_code {
                return seen_first;
            }
            x >>= 4;
        }
        false
    }

    /// 10-bit presence mask: bit `item as u8` is 1 iff `item` is held.
    #[inline(always)]
    pub const fn present_mask(self) -> u16 {
        let mut mask = 0u16;
        let mut x = self.0;
        while x != 0 {
            let code = ((x & 0xF) as u8) - 1;
            mask |= 1u16 << code;
            x >>= 4;
        }
        mask
    }

    /// Return the first item in rack order whose bit is set in `mask`.
    #[inline(always)]
    pub const fn first_in_mask(self, mask: u16) -> Option<Item> {
        let mut x = self.0;
        while x != 0 {
            let code = ((x & 0xF) as u8) - 1;
            if (mask & (1u16 << code)) != 0 {
                return Item::from_u8(code);
            }
            x >>= 4;
        }
        None
    }

    /// Remove the first occurrence of `item`, preserving relative order of the rest.
    #[inline(always)]
    pub fn remove_first(self, item: Item) -> Self {
        let m = self.match_mask(item);
        debug_assert!(m != 0, "ItemRack::remove_first: rack does not hold {item:?}");
        let shift = m.trailing_zeros();
        let low_mask = (1u32 << shift) - 1;
        ItemRack((self.0 & low_mask) | ((self.0 >> 4) & !low_mask))
    }

    /// Sort items by `Item as u8` ascending (used when Dealer holds no Adrenaline).
    #[inline]
    pub fn sorted_canonical(self) -> Self {
        if self.0 <= 0xF {
            return self;
        }
        let mut x = self.0;
        let mut prev = (x & 0xF) as u8;
        x >>= 4;
        let mut sorted = true;
        while x != 0 {
            let cur = (x & 0xF) as u8;
            if cur < prev {
                sorted = false;
                break;
            }
            prev = cur;
            x >>= 4;
        }
        if sorted {
            return self;
        }

        let mut counts = 0u64;
        let mut y = self.0;
        while y != 0 {
            let idx = ((y & 0xF) as u32) - 1;
            counts += 1u64 << (idx * 4);
            y >>= 4;
        }
        let mut out = 0u32;
        let mut shift = 0u32;
        while counts != 0 {
            let tz = counts.trailing_zeros() & !3;
            let mut c = ((counts >> tz) & 0xF) as u32;
            counts &= !(0xFu64 << tz);
            let code = (tz >> 2) + 1;
            while c > 0 {
                out |= code << shift;
                shift += 4;
                c -= 1;
            }
        }
        ItemRack(out)
    }

    /// Extract item counts for DoN items `0..9`.
    #[inline(always)]
    pub const fn don_counts(self) -> [u8; 9] {
        let mut c = [0u8; 9];
        let mut x = self.0;
        while x != 0 {
            let code = ((x & 0xF) as usize) - 1;
            if code < 9 {
                c[code] += 1;
            }
            x >>= 4;
        }
        c
    }
}

/// Bit-packed partial knowledge of the remaining shell sequence (up to 8 shells).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChamberState {
    pub slots: u16,
    pub len: u8,
    pub unknown_live: u8,
    pub unknown_blank: u8,
    pub inverted0: bool,
}

impl ChamberState {
    #[inline(always)]
    pub fn new_unknown(live: u8, blank: u8) -> Self {
        ChamberState {
            slots: 0,
            len: live + blank,
            unknown_live: live,
            unknown_blank: blank,
            inverted0: false,
        }
        .deduce()
    }

    #[inline(always)]
    pub const fn placeholder(len: u8) -> Self {
        let slots = if len == 0 {
            0
        } else {
            // `len` Blank slots (`0b01` each): 0x5555 masked to 2*len bits
            (0x5555u16) & (((1u32 << (2 * len as u32)) - 1) as u16)
        };
        ChamberState {
            slots,
            len,
            unknown_live: 0,
            unknown_blank: 0,
            inverted0: false,
        }
    }

    pub fn from_raw(
        raw_slots: &[i8],
        unknown_live: u8,
        unknown_blank: u8,
        inverted0: bool,
    ) -> Result<Self, String> {
        if raw_slots.len() > MAX_CHAMBER_LEN {
            return Err(format!(
                "ChamberState: length {} exceeds supported maximum {}",
                raw_slots.len(),
                MAX_CHAMBER_LEN
            ));
        }
        let mut slots: u16 = 0;
        let mut none_count: u16 = 0;
        for (i, &code) in raw_slots.iter().enumerate() {
            let bits = match code {
                -1 => {
                    none_count += 1;
                    0b00u16
                }
                0 => 0b01u16,
                1 => 0b10u16,
                other => {
                    return Err(format!(
                        "ChamberState: invalid slot code {other} at index {i}"
                    ));
                }
            };
            slots |= bits << (2 * i);
        }
        let pool = unknown_live as u16 + unknown_blank as u16;
        if none_count != pool {
            return Err(format!(
                "ChamberState invariant violated: slots.count(None) == {none_count} \
                 but unknown_live + unknown_blank == {pool}"
            ));
        }
        if inverted0 && (raw_slots.is_empty() || raw_slots[0] != -1) {
            return Err("ChamberState: inverted0 requires an unresolved slot 0".to_string());
        }
        Ok(ChamberState {
            slots,
            len: raw_slots.len() as u8,
            unknown_live,
            unknown_blank,
            inverted0,
        })
    }

    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub const fn slot(&self, index: u8) -> Slot {
        Slot::from_bits(self.slots >> (2 * index as u32))
    }

    #[inline(always)]
    pub fn p_live(&self) -> f64 {
        match self.slot(0) {
            Slot::Live => 1.0,
            Slot::Blank => 0.0,
            Slot::Unresolved => {
                let total = (self.unknown_live + self.unknown_blank) as f64;
                let num = if self.inverted0 {
                    self.unknown_blank as f64
                } else {
                    self.unknown_live as f64
                };
                num / total
            }
        }
    }

    #[inline(always)]
    pub const fn total_live(&self) -> u8 {
        ((self.slots & 0xAAAAu16).count_ones() as u8) + self.unknown_live
    }

    #[inline(always)]
    pub const fn total_blank(&self) -> u8 {
        ((self.slots & 0x5555u16).count_ones() as u8) + self.unknown_blank
    }

    #[inline]
    pub fn resolve(self, index: u8, shell: Shell) -> Self {
        debug_assert!(index < self.len && self.slot(index) == Slot::Unresolved);
        let drawn = if index == 0 && self.inverted0 {
            shell.other()
        } else {
            shell
        };
        let (unknown_live, unknown_blank) = match drawn {
            Shell::Live => {
                debug_assert!(self.unknown_live > 0);
                (self.unknown_live - 1, self.unknown_blank)
            }
            Shell::Blank => {
                debug_assert!(self.unknown_blank > 0);
                (self.unknown_live, self.unknown_blank - 1)
            }
        };
        ChamberState {
            slots: self.slots | (shell.to_slot_bits() << (2 * index as u32)),
            len: self.len,
            unknown_live,
            unknown_blank,
            inverted0: self.inverted0 && index != 0,
        }
        .deduce()
    }

    #[inline]
    pub fn resolve_and_pop(self, shell: Shell) -> Self {
        debug_assert!(self.len > 0);
        if self.slot(0) != Slot::Unresolved {
            let out = ChamberState {
                slots: self.slots >> 2,
                len: self.len - 1,
                unknown_live: self.unknown_live,
                unknown_blank: self.unknown_blank,
                inverted0: false,
            };
            debug_assert_eq!(out, out.deduce());
            return out;
        }
        let drawn = if self.inverted0 { shell.other() } else { shell };
        let (unknown_live, unknown_blank) = match drawn {
            Shell::Live => {
                debug_assert!(self.unknown_live > 0);
                (self.unknown_live - 1, self.unknown_blank)
            }
            Shell::Blank => {
                debug_assert!(self.unknown_blank > 0);
                (self.unknown_live, self.unknown_blank - 1)
            }
        };
        ChamberState {
            slots: self.slots >> 2,
            len: self.len - 1,
            unknown_live,
            unknown_blank,
            inverted0: false,
        }
        .deduce()
    }

    #[inline]
    pub fn set_slot0(self, shell: Shell, unknown_live: u8, unknown_blank: u8) -> Self {
        debug_assert!(self.len > 0);
        ChamberState {
            slots: (self.slots & !0b11u16) | shell.to_slot_bits(),
            len: self.len,
            unknown_live,
            unknown_blank,
            inverted0: false,
        }
        .deduce()
    }

    #[inline]
    pub fn deduce(self) -> Self {
        if (self.unknown_live == 0) == (self.unknown_blank == 0) {
            return self;
        }
        let pair_mask = ((1u32 << (2 * self.len as u32)) - 1) as u16;
        let occ_lo = (self.slots | (self.slots >> 1)) & 0x5555u16;
        let empty_lo = (pair_mask & 0x5555u16) & !occ_lo;

        let new_slots = if self.inverted0 {
            let rest_empty_lo = empty_lo & !1u16;
            if self.unknown_live == 0 {
                self.slots | 0b10 | rest_empty_lo
            } else {
                self.slots | 0b01 | (rest_empty_lo << 1)
            }
        } else if self.unknown_live == 0 {
            self.slots | empty_lo
        } else {
            self.slots | (empty_lo << 1)
        };

        ChamberState {
            slots: new_slots,
            len: self.len,
            unknown_live: 0,
            unknown_blank: 0,
            inverted0: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Exact belief state interner (v4)
// ---------------------------------------------------------------------------

#[inline(always)]
pub const fn pack_particle(seq: u8, mask: u8, knows_shell: bool, dealer_target: u8) -> u32 {
    (seq as u32)
        | ((mask as u32) << 8)
        | ((knows_shell as u32) << 16)
        | (((dealer_target & 0x3) as u32) << 17)
}

#[inline(always)]
pub const fn particle_seq(p: u32) -> u8 {
    (p & 0xFF) as u8
}

#[inline(always)]
pub const fn particle_mask(p: u32) -> u8 {
    ((p >> 8) & 0xFF) as u8
}

#[inline(always)]
pub const fn particle_knows_shell(p: u32) -> bool {
    ((p >> 16) & 1) != 0
}

#[inline(always)]
pub const fn particle_dealer_target(p: u32) -> u8 {
    ((p >> 17) & 0x3) as u8
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BeliefData {
    pub n: u8,
    pub particles: Vec<(u32, u64)>, // sorted ascending by particle_code, gcd(weights) == 1
}

const TRANSIENT_BELIEF: u32 = 1 << 31;

// Allow for both copies of the key, spare vector/hash capacity, and map
// bookkeeping. The particle allocations themselves are charged separately.
const BELIEF_ENTRY_OVERHEAD: usize = 192;

pub struct BeliefInterner {
    by_id: Vec<BeliefData>, // index 0 is unused placeholder; valid belief_id >= 1
    by_data: HashMap<BeliefData, u32>,
    persistent_bytes: usize,
    max_persistent_bytes: usize,
    transient: Vec<BeliefData>,
    transient_ids: HashMap<BeliefData, u32>,
}

impl BeliefInterner {
    pub fn new() -> Self {
        Self::bounded(usize::MAX)
    }

    pub(crate) fn bounded(max_persistent_bytes: usize) -> Self {
        Self {
            by_id: vec![BeliefData {
                n: 0,
                particles: Vec::new(),
            }],
            by_data: HashMap::new(),
            persistent_bytes: 0,
            max_persistent_bytes,
            transient: Vec::new(),
            transient_ids: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.by_id.truncate(1);
        self.by_data.clear();
        self.persistent_bytes = 0;
        self.restore(0);
    }

    #[inline(always)]
    pub(crate) fn is_transient(id: u32) -> bool {
        id & TRANSIENT_BELIEF != 0
    }

    /// All transient IDs allocated before this mark remain valid until their
    /// enclosing search scope ends. Persistent IDs survive until a load reset.
    pub fn checkpoint(&self) -> usize {
        self.transient.len()
    }

    pub fn restore(&mut self, mark: usize) {
        while self.transient.len() > mark {
            let data = self.transient.pop().unwrap();
            self.transient_ids.remove(&data);
        }
    }

    #[inline(always)]
    pub fn get(&self, id: u32) -> &BeliefData {
        if Self::is_transient(id) {
            &self.transient[(id & !TRANSIENT_BELIEF) as usize]
        } else {
            &self.by_id[id as usize]
        }
    }

    pub fn intern(&mut self, data: BeliefData) -> u32 {
        if let Some(&id) = self.by_data.get(&data) {
            return id;
        }
        if let Some(&id) = self.transient_ids.get(&data) {
            return id;
        }
        let bytes = BELIEF_ENTRY_OVERHEAD
            + (data.particles.capacity() + data.particles.len()) * std::mem::size_of::<(u32, u64)>();
        if bytes <= self.max_persistent_bytes - self.persistent_bytes {
            let id = self.by_id.len() as u32;
            assert!(!Self::is_transient(id));
            self.by_data.insert(data.clone(), id);
            self.by_id.push(data);
            self.persistent_bytes += bytes;
            id
        } else {
            let id = TRANSIENT_BELIEF | self.transient.len() as u32;
            self.transient_ids.insert(data.clone(), id);
            self.transient.push(data);
            id
        }
    }
}

/// Enumerate all concrete `seq` bitmasks (bit i = 1 iff slot i is Live) for `chamber`.
pub fn expand_chamber_seqs(chamber: &ChamberState) -> Vec<u8> {
    let n = chamber.len;
    let mut base_live: u8 = 0;
    let mut unk_indices = [0u8; MAX_CHAMBER_LEN];
    let mut u_total: usize = 0;
    for i in 0..n {
        match chamber.slot(i) {
            Slot::Live => base_live |= 1u8 << i,
            Slot::Unresolved => {
                unk_indices[u_total] = i;
                u_total += 1;
            }
            Slot::Blank => {}
        }
    }
    let u_live = chamber.unknown_live;
    let mut seqs = Vec::with_capacity(COMB[u_total][u_live as usize]);
    let limit = 1u16 << u_total;
    for sub in 0..limit {
        if sub.count_ones() as u8 == u_live {
            let mut seq = base_live;
            let mut bits = sub;
            while bits != 0 {
                let j = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                seq |= 1u8 << unk_indices[j];
            }
            if chamber.inverted0 {
                seq ^= 1;
            }
            seqs.push(seq);
        }
    }
    seqs
}

fn try_collapse_uniform_seqs(n: u8, particles: &[(u32, u64)], inverted0: bool) -> Option<ChamberState> {
    let n_mask: u8 = ((1u16 << (n as u32)) - 1) as u8;
    let mut and_live = n_mask;
    let mut or_live: u8 = 0;
    let mut first_pop: u8 = 255;

    for &(p, _) in particles {
        let raw_seq = (p & 0xFF) as u8 & n_mask;
        let s = if inverted0 { raw_seq ^ 1 } else { raw_seq };
        and_live &= s;
        or_live |= s;
        let pop = s.count_ones() as u8;
        if first_pop == 255 {
            first_pop = pop;
        } else if pop != first_pop {
            return None;
        }
    }

    let unk_mask = or_live & (!and_live & n_mask);
    if inverted0 && (unk_mask & 1) == 0 {
        return None;
    }
    let u_total = unk_mask.count_ones() as usize;
    let fixed_live = and_live.count_ones() as u8;
    if first_pop < fixed_live {
        return None;
    }
    let u_live = first_pop - fixed_live;
    if (u_live as usize) > u_total {
        return None;
    }
    let u_blank = (u_total as u8) - u_live;
    if particles.len() != COMB[u_total][u_live as usize] {
        return None;
    }

    let mut slots: u16 = 0;
    for i in 0..n {
        let bits = if ((and_live >> i) & 1) != 0 {
            0b10u16
        } else if ((or_live >> i) & 1) == 0 {
            0b01u16
        } else {
            0b00u16
        };
        slots |= bits << (2 * i as u32);
    }
    Some(
        ChamberState {
            slots,
            len: n,
            unknown_live: u_live,
            unknown_blank: u_blank,
            inverted0,
        }
        .deduce(),
    )
}

/// Normalize weighted particles (`u128` accumulation for overflow safety) and either
/// collapse to a compact `ChamberState` (`belief_id = 0`) or intern into `beliefs`.
pub fn normalize_particles_u128(
    n: u8,
    raw: &[(u32, u128)],
    turn: Player,
    is_endless: bool,
    knows_one: bool,
    all_retain: bool,
    beliefs: &mut BeliefInterner,
) -> (ChamberState, u32) {
    if n == 0 {
        return (ChamberState::placeholder(0), 0);
    }
    let n_mask: u8 = ((1u16 << (n as u32)) - 1) as u8;

    let mut pairs: Vec<(u32, u128)> = Vec::with_capacity(raw.len());
    for &(pcode, w) in raw {
        if w == 0 {
            continue;
        }
        let seq = particle_seq(pcode) & n_mask;
        let mut mask = particle_mask(pcode) & n_mask;
        let mut ks;
        let mut dt;
        if turn == Player::Player {
            ks = false;
            dt = DEALER_TARGET_NONE;
            if all_retain {
                mask &= !1u8;
                if knows_one && n <= 2 {
                    mask = 0;
                }
            }
        } else {
            ks = particle_knows_shell(pcode);
            dt = particle_dealer_target(pcode);
            if ks {
                dt = if (seq & 1) != 0 {
                    DEALER_TARGET_PLAYER
                } else {
                    DEALER_TARGET_SELF
                };
            }
            if knows_one && n <= 1 {
                mask = 0;
                ks = false;
                dt = DEALER_TARGET_NONE;
            }
        }
        if is_endless && all_retain && (seq == 0 || seq == n_mask) {
            mask = 0;
        }
        pairs.push((pack_particle(seq, mask, ks, dt), w));
    }

    debug_assert!(!pairs.is_empty(), "normalize_particles: empty particle support");
    pairs.sort_unstable_by_key(|&(p, _)| p);

    // Merge adjacent identical particle codes and compute GCD in one pass.
    let mut merged: Vec<(u32, u128)> = Vec::with_capacity(pairs.len());
    for (p, w) in pairs {
        if let Some(last) = merged.last_mut() {
            if last.0 == p {
                last.1 += w;
                continue;
            }
        }
        merged.push((p, w));
    }

    let mut g: u128 = 0;
    for &(_, w) in &merged {
        g = gcd_u128(g, w);
        if g == 1 {
            break;
        }
    }

    let mut out: Vec<(u32, u64)> = Vec::with_capacity(merged.len());
    let mut can_collapse = true;
    for (p, w) in merged {
        let w_red = (if g > 1 { w / g } else { w }) as u64;
        if (p >> 8) != 0 || w_red != 1 {
            can_collapse = false;
        }
        out.push((p, w_red));
    }

    if can_collapse {
        if let Some(ch) = try_collapse_uniform_seqs(n, &out, false) {
            return (ch, 0);
        }
        if let Some(ch) = try_collapse_uniform_seqs(n, &out, true) {
            return (ch, 0);
        }
    }

    let id = beliefs.intern(BeliefData { n, particles: out });
    (ChamberState::placeholder(n), id)
}

/// Convenience wrapper for `(u32, u64)` slices.
pub fn normalize_particles_u64(
    n: u8,
    raw: &[(u32, u64)],
    turn: Player,
    is_endless: bool,
    knows_one: bool,
    all_retain: bool,
    beliefs: &mut BeliefInterner,
) -> (ChamberState, u32) {
    let widened: Vec<(u32, u128)> = raw.iter().map(|&(p, w)| (p, w as u128)).collect();
    normalize_particles_u128(n, &widened, turn, is_endless, knows_one, all_retain, beliefs)
}

/// Full v4 game state (`Copy`, 32 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GameState {
    pub chamber: ChamberState,
    pub dealer_knows: u8, // fast path only: 0 or 1 (bit 0)
    pub hp: [u8; 2],      // [player, dealer]
    pub max_hp: u8,
    pub sawed: bool,
    pub cuffed: [u8; 2], // 0 = free, 1 = active, 2 = CUFF_SPENT
    pub turn: Player,
    pub dealer_used_medicine: bool,
    pub dealer_target: u8, // 0 = none, 1 = self, 2 = player (fast path only)
    pub dealer_prev_cigs: u8,
    pub items: [ItemRack; 2], // [player, dealer]
    pub belief_id: u32,       // 0 = fast path (`chamber`), >0 = interned `BeliefData`
}

impl GameState {
    pub const DUMMY: Self = GameState {
        chamber: ChamberState {
            slots: 0,
            len: 0,
            unknown_live: 0,
            unknown_blank: 0,
            inverted0: false,
        },
        dealer_knows: 0,
        hp: [0, 0],
        max_hp: 0,
        sawed: false,
        cuffed: [0, 0],
        turn: Player::Player,
        dealer_used_medicine: false,
        dealer_target: DEALER_TARGET_NONE,
        dealer_prev_cigs: 0,
        items: [ItemRack(0), ItemRack(0)],
        belief_id: 0,
    };

    #[inline(always)]
    pub const fn items_of(&self, player: Player) -> ItemRack {
        self.items[player.idx()]
    }

    #[inline(always)]
    pub const fn is_cuffed(&self, player: Player) -> bool {
        self.cuffed[player.idx()] != CUFF_FREE
    }

    #[inline(always)]
    pub const fn winner(&self) -> Option<Player> {
        if self.hp[Player::Dealer.idx()] == 0 {
            Some(Player::Player)
        } else if self.hp[Player::Player.idx()] == 0 {
            Some(Player::Dealer)
        } else {
            None
        }
    }

    /// Rule-independent canonicalization (fast path and already-normalized belief states).
    #[inline]
    pub fn canonical(mut self) -> Self {
        let n = if self.belief_id != 0 {
            self.dealer_knows = 0;
            self.dealer_target = DEALER_TARGET_NONE;
            self.chamber.len
        } else {
            self.chamber = self.chamber.deduce();
            let n = self.chamber.len;
            let mask = ((1u16 << (n as u32)) - 1) as u8;
            self.dealer_knows &= mask;
            n
        };

        let d_rack = self.items[Player::Dealer.idx()];
        let dealer_has_adren = d_rack.contains(Item::Adrenaline);
        if !dealer_has_adren {
            self.items[Player::Player.idx()] = self.items[Player::Player.idx()].sorted_canonical();
        }
        let p_rack = self.items[Player::Player.idx()];

        let med_reachable = d_rack.contains(Item::ExpiredMedicine)
            || (dealer_has_adren && p_rack.contains(Item::ExpiredMedicine));

        if self.turn == Player::Player || n == 0 {
            self.dealer_used_medicine = false;
            self.dealer_target = DEALER_TARGET_NONE;
        } else {
            if !med_reachable {
                self.dealer_used_medicine = false;
            }
            if self.belief_id != 0 || n <= 1 || (self.dealer_knows & 1) != 0 {
                self.dealer_target = DEALER_TARGET_NONE;
            }
        }

        if n == 0 || !med_reachable {
            self.dealer_prev_cigs = 0;
        }

        self
    }

    /// Full canonicalization including rule-dependent belief collapses and non-zero `dealer_knows` promotion.
    #[inline]
    pub fn normalize_for_rules(mut self, rules: &Rules, beliefs: &mut BeliefInterner) -> Self {
        if self.belief_id != 0 {
            let n = self.chamber.len;
            let raw = beliefs.get(self.belief_id).particles.clone();
            let (ch, bid) = normalize_particles_u64(
                n,
                &raw,
                self.turn,
                rules.is_endless,
                rules.dealer.knows_shell_when_one_remains,
                rules.items.all_retain_turn,
                beliefs,
            );
            self.chamber = ch;
            self.belief_id = bid;
            self.dealer_knows = 0;
            self.dealer_target = DEALER_TARGET_NONE;
            return self.canonical();
        }

        self = self.canonical();
        if self.chamber.len > 0 && (self.dealer_knows & !1u8) != 0 {
            // Promote non-slot-0 dealer_knows to exact BeliefState.
            let seqs = expand_chamber_seqs(&self.chamber);
            let ks = (self.dealer_knows & 1) != 0 && self.turn == Player::Dealer;
            let dt = if self.turn == Player::Dealer {
                self.dealer_target
            } else {
                DEALER_TARGET_NONE
            };
            let raw: Vec<(u32, u128)> = seqs
                .into_iter()
                .map(|seq| (pack_particle(seq, self.dealer_knows, ks, dt), 1u128))
                .collect();
            let (ch, bid) = normalize_particles_u128(
                self.chamber.len,
                &raw,
                self.turn,
                rules.is_endless,
                rules.dealer.knows_shell_when_one_remains,
                rules.items.all_retain_turn,
                beliefs,
            );
            self.chamber = ch;
            self.belief_id = bid;
            self.dealer_knows = 0;
            self.dealer_target = DEALER_TARGET_NONE;
            return self.canonical();
        }

        if rules.items.all_retain_turn && self.turn == Player::Player && self.dealer_knows != 0 {
            self.dealer_knows = 0;
            return self.canonical();
        }

        self
    }
}
