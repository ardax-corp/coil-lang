//! The process's hash seed and the mix that spreads a hash over a table.
//!
//! Hash tables (`map_table`, `key_index`) place a key at the low bits of
//! [`mix`]`(h, seed)`, not of its hash `h`: a folded 64×64→128 multiply
//! of `h ^ seed`, so keys whose hashes share their low bits (small tuples,
//! strides of a power of two) still spread, and nobody who does not know
//! the seed can pick keys that land in one cell chain.
//!
//! The seed is drawn once per process from the OS (through the standard
//! library's `RandomState`), or read from `COIL_HASH_SEED` (a decimal or
//! `0x` hex `u64`) to repeat a run exactly. Each map table keeps the seed it
//! was built with in its header (`map_table::SEED`), so a table always
//! probes the way it was filled. See `docs/internals/key-index.md`, "Seeds".

use std::sync::OnceLock;

/// The odd multiplier of [`mix`]: 2^64 / φ.
pub const MIX_K: u64 = 0x9E37_79B9_7F4A_7C15;

/// The folded multiply of `a` and `b`: the low and high words of their
/// 128-bit product, xored.
#[inline(always)]
#[must_use]
pub fn fold_mul(a: u64, b: u64) -> u64 {
    let r = u128::from(a) * u128::from(b);
    (r as u64) ^ ((r >> 64) as u64)
}

/// `h` spread under `seed`: every bit of `h` reaches the low bits a table
/// masks.
#[inline(always)]
#[must_use]
pub fn mix(h: i64, seed: u64) -> u64 {
    fold_mul(h as u64 ^ seed, MIX_K)
}

/// The process's hash seed.
#[must_use]
pub fn seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| from_env(std::env::var("COIL_HASH_SEED").ok().as_deref()).unwrap_or_else(random))
}

fn from_env(text: Option<&str>) -> Option<u64> {
    let text = text?.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn random() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(0x5EED_u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_env_seed_reads_decimal_and_hex() {
        assert_eq!(from_env(Some("42")), Some(42));
        assert_eq!(from_env(Some(" 0x2a ")), Some(42));
        assert_eq!(from_env(Some("nope")), None);
        assert_eq!(from_env(None), None);
    }

    #[test]
    fn the_seed_is_fixed_for_the_process() {
        assert_eq!(seed(), seed());
    }

    /// Keys whose hashes differ only in high bits, or only in a few low
    /// ones, still reach many cells of a small table.
    #[test]
    fn mix_spreads_high_and_low_bits() {
        let mask = 1023u64;
        for seed in [0, 1, 0xDEAD_BEEF, u64::MAX] {
            let high: std::collections::HashSet<u64> = (0..1024i64).map(|i| mix(i << 40, seed) & mask).collect();
            let low: std::collections::HashSet<u64> = (0..1024i64).map(|i| mix(i * 31, seed) & mask).collect();
            assert!(high.len() > 500, "{}", high.len());
            assert!(low.len() > 500, "{}", low.len());
        }
    }
}
