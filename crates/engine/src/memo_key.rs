//! 128-bit memo key (`MemoKey(u64, u64)`) and flat open-addressing `MemoTable`.
//!
//! Bit layout (all canonical states with <= 8 shells, <= 8 items/side, HP <= 31):
//! - Fast mode (`belief_id == 0`, bit 62 = 0, bit 63 = 0):
//!   - `0..16`  : `chamber.slots` (u16, 8 slots x 2 bits)
//!   - `16..24` : `dealer_knows` (u8, 8-bit mask)
//!   - `24..28` : `chamber.len` (4 bits, 0..=8)
//!   - `28..32` : `chamber.unknown_live` (4 bits, 0..=8)
//!   - `32`     : `chamber.inverted0` (1 bit)
//!   - `33`     : `turn` (1 bit)
//!   - `34`     : `sawed` (1 bit)
//!   - `35..37` : `cuffed[0]` (2 bits, 0..=2)
//!   - `37..39` : `cuffed[1]` (2 bits, 0..=2)
//!   - `39`     : `dealer_used_medicine` (1 bit)
//!   - `40..42` : `dealer_target` (2 bits, 0..=2)
//!   - `42..47` : `dealer_prev_cigs` (5 bits, 0..=31)
//!   - `47..52` : `hp[0]` (5 bits, 0..=31)
//!   - `52..57` : `hp[1]` (5 bits, 0..=31)
//!   - `57..62` : `max_hp` (5 bits, 0..=31)
//! - Belief mode (`belief_id != 0`, bit 62 = 1, bit 63 = 0):
//!   - `0..32`  : `belief_id` (32 bits)
//!   - `32`     : `turn` (1 bit)
//!   - `33`     : `sawed` (1 bit)
//!   - `34..36` : `cuffed[0]` (2 bits)
//!   - `36..38` : `cuffed[1]` (2 bits)
//!   - `38`     : `dealer_used_medicine` (1 bit)
//!   - `39..44` : `dealer_prev_cigs` (5 bits)
//!   - `44..49` : `hp[0]` (5 bits)
//!   - `49..54` : `hp[1]` (5 bits)
//!   - `54..59` : `max_hp` (5 bits)
//!   - `62`     : `1`
//! - `w1` (64 bits, both modes):
//!   - `0..32`  : `items[0].0` (player ordered rack, up to 8 items x 4 bits)
//!   - `32..64` : `items[1].0` (dealer ordered rack, up to 8 items x 4 bits)

use crate::state::{GameState, Item, ItemRack, MAX_CHAMBER_LEN, MAX_RACK_LEN};

pub const MAX_KEY_HP: u8 = 31;
pub const MAX_KEY_PREV_CIGS: u8 = 31;

/// 128-bit canonical key with 8-byte alignment so `(MemoKey, f64)` is 24 bytes (not 32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoKey(pub u64, pub u64);

/// Verify `state` and all reachable descendants fit within `MemoKey` without truncation.
pub fn validate_bounds(state: &GameState) -> Result<(), String> {
    if (state.chamber.len as usize) > MAX_CHAMBER_LEN {
        return Err(format!(
            "memo_key: chamber length {} exceeds max {}",
            state.chamber.len, MAX_CHAMBER_LEN
        ));
    }
    if state.hp[0] > MAX_KEY_HP || state.hp[1] > MAX_KEY_HP || state.max_hp > MAX_KEY_HP {
        return Err(format!(
            "memo_key: hp/max_hp ({}, {}, {}) exceeds max {}",
            state.hp[0], state.hp[1], state.max_hp, MAX_KEY_HP
        ));
    }
    if state.cuffed[0] > 3 || state.cuffed[1] > 3 {
        return Err(format!(
            "memo_key: cuffed ({}, {}) does not fit 2 bits",
            state.cuffed[0], state.cuffed[1]
        ));
    }
    if state.dealer_target > 2 {
        return Err(format!(
            "memo_key: dealer_target {} exceeds max 2",
            state.dealer_target
        ));
    }
    if state.dealer_prev_cigs > MAX_KEY_PREV_CIGS {
        return Err(format!(
            "memo_key: dealer_prev_cigs {} exceeds max {}",
            state.dealer_prev_cigs, MAX_KEY_PREV_CIGS
        ));
    }
    for side in 0..2 {
        let rlen = state.items[side].len();
        if rlen > MAX_RACK_LEN {
            return Err(format!(
                "memo_key: rack length {rlen} exceeds max {MAX_RACK_LEN}"
            ));
        }
    }
    Ok(())
}

/// Pack an already-canonical `GameState` into a 128-bit `MemoKey`.
#[inline(always)]
pub fn encode_canonical(state: &GameState) -> MemoKey {
    debug_assert!(state.hp[0] <= MAX_KEY_HP && state.hp[1] <= MAX_KEY_HP && state.max_hp <= MAX_KEY_HP);
    debug_assert!(state.dealer_prev_cigs <= MAX_KEY_PREV_CIGS);

    let w0: u64 = if state.belief_id != 0 {
        (state.belief_id as u64)
            | ((state.turn as u64) << 32)
            | ((state.sawed as u64) << 33)
            | ((state.cuffed[0] as u64) << 34)
            | ((state.cuffed[1] as u64) << 36)
            | ((state.dealer_used_medicine as u64) << 38)
            | ((state.dealer_prev_cigs as u64) << 39)
            | ((state.hp[0] as u64) << 44)
            | ((state.hp[1] as u64) << 49)
            | ((state.max_hp as u64) << 54)
            | (1u64 << 62)
    } else {
        let c = &state.chamber;
        debug_assert!((c.len as usize) <= MAX_CHAMBER_LEN);
        debug_assert!((c.unknown_live as usize) <= MAX_CHAMBER_LEN);
        (c.slots as u64)
            | ((state.dealer_knows as u64) << 16)
            | ((c.len as u64) << 24)
            | ((c.unknown_live as u64) << 28)
            | ((c.inverted0 as u64) << 32)
            | ((state.turn as u64) << 33)
            | ((state.sawed as u64) << 34)
            | ((state.cuffed[0] as u64) << 35)
            | ((state.cuffed[1] as u64) << 37)
            | ((state.dealer_used_medicine as u64) << 39)
            | ((state.dealer_target as u64) << 40)
            | ((state.dealer_prev_cigs as u64) << 42)
            | ((state.hp[0] as u64) << 47)
            | ((state.hp[1] as u64) << 52)
            | ((state.max_hp as u64) << 57)
    };

    let w1: u64 = (state.items[0].0 as u64) | ((state.items[1].0 as u64) << 32);

    MemoKey(w0, w1)
}

/// Pack a reload leaf `(hp_p, hp_d, max_hp, sawed, p_rack, d_rack)` into a canonical `MemoKey`.
#[inline(always)]
pub fn encode_reload_leaf(
    hp_p: u8,
    hp_d: u8,
    max_hp: u8,
    sawed: bool,
    p_rack: ItemRack,
    d_rack: ItemRack,
) -> MemoKey {
    let d_bg = d_rack.first_precedes(Item::Beer, Item::MagnifyingGlass) as u64;
    let d_bi = d_rack.first_precedes(Item::Beer, Item::Inverter) as u64;
    let w0: u64 = (hp_p as u64)
        | ((hp_d as u64) << 8)
        | ((max_hp as u64) << 16)
        | ((sawed as u64) << 24)
        | (d_bg << 25)
        | (d_bi << 26);
    let w1: u64 = (p_rack.sorted_canonical().0 as u64)
        | ((d_rack.sorted_canonical().0 as u64) << 32);
    MemoKey(w0, w1)
}

// ---------------------------------------------------------------------------
// Flat open-addressing linear-probing memo table (24 bytes/slot, 1 cache line)
// ---------------------------------------------------------------------------

// Fast keys have bit 62 clear and belief keys have bits 59–61 clear, even
// when the live solver sets bit 63 for the carry-win objective.
const EMPTY_KEY: u64 = u64::MAX;
const INITIAL_CAP: usize = 256;
const SET_WAYS: usize = 4;

#[derive(Clone, Copy)]
struct MemoEntry {
    k0: u64,
    k1: u64,
    val: f64,
}

impl MemoEntry {
    const EMPTY: Self = MemoEntry {
        k0: EMPTY_KEY,
        k1: 0,
        val: 0.0,
    };
}

/// Fast full-avalanche 128->64 hash (`wymix` + 1 finalizer multiply-xorshift).
#[inline(always)]
fn hash_key(key: MemoKey) -> u64 {
    const K0: u64 = 0x9e37_79b9_7f4a_7c15;
    const K1: u64 = 0xbf58_476d_1ce4_e5b9;
    let p = ((key.0 ^ K0) as u128).wrapping_mul((key.1 ^ K1) as u128);
    let h = ((p as u64) ^ ((p >> 64) as u64)).wrapping_mul(K0);
    h ^ (h >> 32)
}

pub struct MemoTable {
    slots: Vec<MemoEntry>,
    len: usize,
    grow_at: usize,
    max_slots: usize,
}

impl MemoTable {
    pub fn new() -> Self {
        MemoTable {
            slots: Vec::new(),
            len: 0,
            grow_at: 0,
            max_slots: usize::MAX,
        }
    }

    pub(crate) fn bounded(max_slots: usize) -> Self {
        assert!(max_slots.is_power_of_two() && max_slots >= INITIAL_CAP);
        Self {
            max_slots,
            ..Self::new()
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn clear(&mut self) {
        if self.len > 0 {
            self.slots.fill(MemoEntry::EMPTY);
            self.len = 0;
        }
    }

    #[inline(always)]
    pub fn get(&self, key: MemoKey) -> Option<f64> {
        let slots = self.slots.as_slice();
        if slots.is_empty() {
            return None;
        }
        let hash = hash_key(key);
        if slots.len() == self.max_slots {
            let start = set_start(hash, slots.len());
            return slots[start..start + SET_WAYS]
                .iter()
                .find(|entry| entry.k0 == key.0 && entry.k1 == key.1)
                .map(|entry| entry.val);
        }
        let mask = slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let e = &slots[idx];
            if e.k0 == key.0 && e.k1 == key.1 {
                return Some(e.val);
            }
            if e.k0 == EMPTY_KEY {
                return None;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    pub fn insert(&mut self, key: MemoKey, val: f64) {
        debug_assert_ne!(key.0, EMPTY_KEY);
        if self.len >= self.grow_at {
            self.grow();
        }
        let slots = self.slots.as_mut_slice();
        let hash = hash_key(key);
        if slots.len() == self.max_slots {
            let entry = MemoEntry {
                k0: key.0,
                k1: key.1,
                val,
            };
            self.len += usize::from(insert_in_set(slots, hash, entry));
            return;
        }
        let mask = slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let e = &mut slots[idx];
            if e.k0 == EMPTY_KEY {
                *e = MemoEntry {
                    k0: key.0,
                    k1: key.1,
                    val,
                };
                self.len += 1;
                return;
            }
            if e.k0 == key.0 && e.k1 == key.1 {
                e.val = val;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[cold]
    fn grow(&mut self) {
        let new_cap = if self.slots.is_empty() {
            INITIAL_CAP
        } else {
            self.slots.len() * 2
        };
        let mut new_slots = vec![MemoEntry::EMPTY; new_cap];
        let bounded = new_cap == self.max_slots;
        if bounded {
            self.len = 0;
        }
        let mask = new_cap - 1;
        for &entry in &self.slots {
            if entry.k0 == EMPTY_KEY {
                continue;
            }
            let hash = hash_key(MemoKey(entry.k0, entry.k1));
            if bounded {
                self.len += usize::from(insert_in_set(&mut new_slots, hash, entry));
            } else {
                let mut idx = (hash as usize) & mask;
                while new_slots[idx].k0 != EMPTY_KEY {
                    idx = (idx + 1) & mask;
                }
                new_slots[idx] = entry;
            }
        }
        self.slots = new_slots;
        self.grow_at = if bounded { usize::MAX } else { new_cap * 2 / 3 };
    }
}

#[inline]
fn set_start(hash: u64, slots: usize) -> usize {
    (hash as usize & (slots - 1)) & !(SET_WAYS - 1)
}

/// Keep full keys and exact values. A full set replaces one entry, selected
/// using hash bits outside the set index.
#[inline]
fn insert_in_set(slots: &mut [MemoEntry], hash: u64, entry: MemoEntry) -> bool {
    let start = set_start(hash, slots.len());
    let set = &mut slots[start..start + SET_WAYS];
    for slot in set.iter_mut() {
        if slot.k0 == entry.k0 && slot.k1 == entry.k1 {
            slot.val = entry.val;
            return false;
        }
        if slot.k0 == EMPTY_KEY {
            *slot = entry;
            return true;
        }
    }
    set[(hash >> 32) as usize & (SET_WAYS - 1)] = entry;
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_memo_eviction_keeps_full_keys_and_exact_values() {
        let mut memo = MemoTable::bounded(INITIAL_CAP * 2);
        for i in 0..4096 {
            let key = MemoKey(i, i * 3);
            memo.insert(key, i as f64);
            assert_eq!(memo.get(key), Some(i as f64));
        }
        assert_eq!(memo.slots.len(), INITIAL_CAP * 2);
        assert!(memo.len() <= memo.slots.len());
        let mut misses = 0;
        for i in 0..4096 {
            match memo.get(MemoKey(i, i * 3)) {
                Some(value) => assert_eq!(value, i as f64),
                None => misses += 1,
            }
        }
        assert!(misses > 0);
        memo.clear();
        assert_eq!(memo.len(), 0);
        assert_eq!(memo.get(MemoKey(4095, 4095 * 3)), None);
    }
}
