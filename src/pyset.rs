//! CPython's hash and set iteration order, for output emerge builds by
//! joining a Python `set`.
//!
//! The legacy runs with `PYTHONHASHSEED=0`, so `str` hashes are SipHash-1-3
//! (`Python/pyhash.c` `siphash13`) with an all-zero key, tuple hashes are
//! the xxHash-style `tuplehash` of `Objects/tupleobject.c`, and a set
//! iterates its hash table (`Objects/setobject.c`) from slot 0 up.

const PY_HASH_XXPRIME_1: u64 = 11_400_714_785_074_694_791;
const PY_HASH_XXPRIME_2: u64 = 14_029_467_366_897_019_727;
const PY_HASH_XXPRIME_5: u64 = 2_870_177_450_012_600_261;

/// `setobject.c` LINEAR_PROBES.
const LINEAR_PROBES: usize = 9;
/// `setobject.c` PERTURB_SHIFT.
const PERTURB_SHIFT: u32 = 5;
/// `setobject.c` PySet_MINSIZE.
const SET_MINSIZE: usize = 8;

fn half_round(a: &mut u64, b: &mut u64, c: &mut u64, d: &mut u64, s: u32, t: u32) {
    *a = a.wrapping_add(*b);
    *c = c.wrapping_add(*d);
    *b = b.rotate_left(s) ^ *a;
    *d = d.rotate_left(t) ^ *c;
    *a = a.rotate_left(32);
}

fn single_round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
    half_round(v0, v1, v2, v3, 13, 16);
    half_round(v2, v1, v0, v3, 17, 21);
}

/// `pyhash.c` `siphash13` with k0 = k1 = 0 (`PYTHONHASHSEED=0`).
fn siphash13(bytes: &[u8]) -> u64 {
    let (k0, k1) = (0u64, 0u64);
    let mut b = (bytes.len() as u64) << 56;
    let mut v0 = k0 ^ 0x736f_6d65_7073_6575;
    let mut v1 = k1 ^ 0x646f_7261_6e64_6f6d;
    let mut v2 = k0 ^ 0x6c79_6765_6e65_7261;
    let mut v3 = k1 ^ 0x7465_6462_7974_6573;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let mi = u64::from_le_bytes(chunk.try_into().expect("chunk of 8"));
        v3 ^= mi;
        single_round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= mi;
    }
    let mut tail = [0u8; 8];
    let rest = chunks.remainder();
    tail[..rest.len()].copy_from_slice(rest);
    b |= u64::from_le_bytes(tail);
    v3 ^= b;
    single_round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;
    v2 ^= 0xff;
    single_round(&mut v0, &mut v1, &mut v2, &mut v3);
    single_round(&mut v0, &mut v1, &mut v2, &mut v3);
    single_round(&mut v0, &mut v1, &mut v2, &mut v3);
    (v0 ^ v1) ^ (v2 ^ v3)
}

/// `hash(s)` for a Python `str` (`_Py_HashBytes` over its latin-1 or
/// UCS buffer; the strings emerge hashes here are ASCII).
pub fn str_hash(value: &str) -> i64 {
    if value.is_empty() {
        return 0;
    }
    let hash = siphash13(value.as_bytes()) as i64;
    if hash == -1 { -2 } else { hash }
}

/// `hash(t)` for a tuple whose items hash to `items` (`tuplehash`).
pub fn tuple_hash(items: &[i64]) -> i64 {
    let mut acc = PY_HASH_XXPRIME_5;
    for &lane in items {
        acc = acc.wrapping_add((lane as u64).wrapping_mul(PY_HASH_XXPRIME_2));
        acc = acc.rotate_left(31);
        acc = acc.wrapping_mul(PY_HASH_XXPRIME_1);
    }
    acc = acc.wrapping_add((items.len() as u64) ^ (PY_HASH_XXPRIME_5 ^ 3_527_539));
    if acc == u64::MAX {
        1_546_275_796
    } else {
        acc as i64
    }
}

/// `hash(frozenset)` of a set whose members hash to `members`
/// (`frozenset_hash` in `Objects/setobject.c`): the xor of each member's
/// shuffled hash, the size, then the dispersion step. The xor of the empty
/// slots cancels out, so only the members count.
pub fn frozenset_hash(members: &[i64]) -> i64 {
    let shuffle = |hash: u64| ((hash ^ 89_869_747) ^ (hash << 16)).wrapping_mul(3_644_798_167);
    let mut hash: u64 = 0;
    for &member in members {
        hash ^= shuffle(member as u64);
    }
    hash ^= (members.len() as u64 + 1).wrapping_mul(1_927_868_237);
    hash ^= (hash >> 11) ^ (hash >> 25);
    hash = hash.wrapping_mul(69_069).wrapping_add(907_133_923);
    if hash == u64::MAX {
        590_923_713
    } else {
        hash as i64
    }
}

/// A CPython set of keys (with their hashes), kept as its hash table so its
/// iteration order is the one Python prints.
#[derive(Debug, Clone)]
pub struct PySet<K> {
    table: Vec<Option<(i64, K)>>,
    fill: usize,
}

impl<K: PartialEq + Clone> Default for PySet<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: PartialEq + Clone> PySet<K> {
    /// An empty set (`set()`, PySet_MINSIZE slots).
    pub fn new() -> Self {
        Self {
            table: vec![None; SET_MINSIZE],
            fill: 0,
        }
    }

    fn mask(&self) -> usize {
        self.table.len() - 1
    }

    /// `set.add` (`set_add_entry`; the sets built here never hold dummies,
    /// so fill equals used).
    pub fn add(&mut self, hash: i64, key: K) {
        let mask = self.mask();
        let mut i = (hash as u64 as usize) & mask;
        let mut perturb = hash as u64;
        loop {
            let probes = if i + LINEAR_PROBES <= mask {
                LINEAR_PROBES
            } else {
                0
            };
            for offset in 0..=probes {
                match &self.table[i + offset] {
                    None => {
                        self.table[i + offset] = Some((hash, key));
                        self.fill += 1;
                        if self.fill * 5 >= mask * 3 {
                            let used = self.fill;
                            self.resize(if used > 50_000 { used * 2 } else { used * 4 });
                        }
                        return;
                    }
                    Some((entry_hash, entry_key)) if *entry_hash == hash && *entry_key == key => {
                        return;
                    }
                    Some(_) => {}
                }
            }
            perturb >>= PERTURB_SHIFT;
            i = (i
                .wrapping_mul(5)
                .wrapping_add(1)
                .wrapping_add(perturb as usize))
                & mask;
        }
    }

    /// `set_table_resize`: the smallest power of two above `minused`, then
    /// every entry reinserted in table order with `set_insert_clean`.
    fn resize(&mut self, minused: usize) {
        let mut size = SET_MINSIZE;
        while size <= minused {
            size <<= 1;
        }
        let old = std::mem::replace(&mut self.table, vec![None; size]);
        let mask = size - 1;
        for (hash, key) in old.into_iter().flatten() {
            let mut i = (hash as u64 as usize) & mask;
            let mut perturb = hash as u64;
            'probe: loop {
                if self.table[i].is_none() {
                    self.table[i] = Some((hash, key));
                    break 'probe;
                }
                if i + LINEAR_PROBES <= mask {
                    for offset in 1..=LINEAR_PROBES {
                        if self.table[i + offset].is_none() {
                            self.table[i + offset] = Some((hash, key));
                            break 'probe;
                        }
                    }
                }
                perturb >>= PERTURB_SHIFT;
                i = (i
                    .wrapping_mul(5)
                    .wrapping_add(1)
                    .wrapping_add(perturb as usize))
                    & mask;
            }
        }
    }

    /// The keys in iteration order.
    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.table.iter().flatten().map(|(_, key)| key)
    }

    /// The number of keys.
    pub fn len(&self) -> usize {
        self.fill
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.fill == 0
    }

    /// The iteration order of `self - other` (`set_difference`), where
    /// `other` is a set of `other_len` keys and `in_other` tests membership.
    ///
    /// `set_difference` copies `self` and discards the common keys when
    /// `(PySet_GET_SIZE(so) >> 2) > other_size` (`set_copy_and_difference`);
    /// otherwise it adds each key of `self` not in `other`, in table order,
    /// to a new set. The copy goes through `set_merge` into an empty set: one
    /// resize to `(so->used + other->used)*2` when `(so->fill +
    /// other->used)*5 >= so->mask*3`, then the slots are copied as they are
    /// (same mask) or reinserted with `set_insert_clean` in table order.
    /// Discarding leaves dummies, which iteration skips.
    pub fn difference_order(
        &self,
        other_len: usize,
        mut in_other: impl FnMut(&K) -> bool,
    ) -> Vec<K> {
        if (self.len() >> 2) > other_len {
            let mut copy = PySet {
                table: vec![None; SET_MINSIZE],
                fill: 0,
            };
            if self.fill * 5 >= copy.mask() * 3 {
                copy.resize(self.fill * 2);
            }
            if copy.mask() == self.mask() {
                copy.table = self.table.clone();
                copy.fill = self.fill;
            } else {
                // resize() reinserts the current entries with
                // set_insert_clean; seed them in self's table order.
                let size = copy.table.len();
                copy.table = self.table.iter().flatten().cloned().map(Some).collect();
                copy.fill = self.fill;
                copy.resize(size - 1);
            }
            copy.iter().filter(|key| !in_other(key)).cloned().collect()
        } else {
            let mut result = PySet::new();
            for (hash, key) in self.table.iter().flatten() {
                if !in_other(key) {
                    result.add(*hash, key.clone());
                }
            }
            result.iter().cloned().collect()
        }
    }
}

/// The order Python iterates a set of `str` built by adding `values` one at
/// a time (`set(list)`, `set.update(list)`).
pub fn str_set_order<S: AsRef<str>>(values: &[S]) -> Vec<String> {
    let mut set = PySet::new();
    for value in values {
        set.add(str_hash(value.as_ref()), value.as_ref().to_string());
    }
    set.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_tuple_hashes_match_cpython() {
        // hash("") == 0 and hash(()) == 5740354900026072187 in CPython 3.8+.
        assert_eq!(str_hash(""), 0);
        assert_eq!(tuple_hash(&[]), 5_740_354_900_026_072_187);
    }

    fn str_set(values: &[&str]) -> PySet<String> {
        let mut set = PySet::new();
        for value in values {
            set.add(str_hash(value), (*value).to_string());
        }
        set
    }

    /// `set_difference`'s `set_copy_and_difference` branch (len(so) >> 2 >
    /// len(other)); the copy is a 16-slot table where `set(list)` grew to 32.
    /// Order from emerge's `--sync zz aa mm bb qq` ("were not found").
    #[test]
    fn difference_copies_when_other_is_small() {
        let set = str_set(&["zz", "aa", "mm", "bb", "qq"]);
        assert_eq!(
            set.difference_order(0, |_| false),
            ["zz", "mm", "bb", "qq", "aa"]
        );
    }

    /// `set_difference`'s new-set branch (len(so) >> 2 == len(other)). Order
    /// from emerge's `--sync synced zz aa mm qq` with repository `synced`.
    #[test]
    fn difference_builds_a_new_set_when_other_is_large() {
        let set = str_set(&["synced", "zz", "aa", "mm", "qq"]);
        let order = set.difference_order(1, |key| key == "synced");
        assert_eq!(order, ["qq", "zz", "mm", "aa"]);
    }

    /// `hash(frozenset(...))` under PYTHONHASHSEED=0 (CPython 3.13).
    #[test]
    fn frozenset_hashes_match_cpython() {
        let change = |flag: &str, state: i64| tuple_hash(&[str_hash(flag), state]);
        assert_eq!(
            tuple_hash(&[str_hash("test"), 0]),
            1_388_689_465_118_564_374
        );
        assert_eq!(frozenset_hash(&[]), 133_146_708_735_736);
        assert_eq!(
            frozenset_hash(&[change("test", 0)]),
            -6_465_813_665_851_122_949
        );
        assert_eq!(
            frozenset_hash(&[change("bar", 1)]),
            3_588_184_808_648_012_892
        );
        assert_eq!(
            frozenset_hash(&[change("doc", 0), change("test", 0)]),
            -5_460_261_900_629_079_845
        );
    }

    #[test]
    fn duplicates_are_kept_once() {
        let order = str_set_order(&["a/b-1", "c/d-2", "a/b-1"]);
        assert_eq!(order.len(), 2);
    }

    // Orders of legacy pretend-unmerge "All selected packages" lines (seed 0).
    #[test]
    fn matches_measured_unmerge_selection_orders() {
        assert_eq!(
            str_set_order(&["x11-libs/qq-1", "x11-libs/qq-1.10-r1", "x11-libs/qq-2"]),
            ["x11-libs/qq-1", "x11-libs/qq-2", "x11-libs/qq-1.10-r1"]
        );
        assert_eq!(
            str_set_order(&[
                "media-gfx/pix-1",
                "media-gfx/pix-3",
                "x11-libs/qq-1",
                "x11-libs/qq-1.10-r1",
                "x11-libs/qq-2"
            ]),
            [
                "media-gfx/pix-1",
                "media-gfx/pix-3",
                "x11-libs/qq-1",
                "x11-libs/qq-1.10-r1",
                "x11-libs/qq-2"
            ]
        );
    }
}
