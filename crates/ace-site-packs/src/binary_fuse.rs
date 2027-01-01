//! Pure-Rust 3-wise Binary Fuse 8-bit filter (Graf & Lemire, 2022).
//!
//! Used exclusively as an in-memory negative-lookup prefilter in front of
//! exact `.acep` bucketed lookups. Never serialized on disk.
//!
//! Properties:
//! - ~1.13 bytes per unique key (~2.85 MiB for 2.64M domains)
//! - 0% false negatives (every inserted key always returns `true`)
//! - ~0.39% false positives (~1/256), verified against the exact `.acep` bucket
//! - Zero `unsafe`, lock-free concurrent reads

const MAX_SEGMENT_LENGTH: u32 = 1 << 18; // 262_144
const MAX_CONSTRUCTION_ATTEMPTS: usize = 64;

#[derive(Debug, Clone)]
pub struct BinaryFuse8 {
    seed: u64,
    segment_length: usize,
    segment_length_mask: usize,
    segment_count_length: u64,
    fingerprints: Box<[u8]>,
}

impl BinaryFuse8 {
    /// Builds a 3-wise Binary Fuse 8-bit filter from a slice of **unique** `u64` keys.
    ///
    /// Returns `None` if `keys` is empty or peeling fails to converge within
    /// [`MAX_CONSTRUCTION_ATTEMPTS`] seeds. Callers must treat `None` as "no
    /// prefilter available" and fall back to exact `.acep` lookup.
    pub fn try_from_unique_keys(keys: &[u64]) -> Option<Self> {
        let size = keys.len();
        if size == 0 || size > u32::MAX as usize {
            return None;
        }
        let size_u32 = size as u32;

        let segment_length = calculate_segment_length(size_u32);
        let segment_length_mask = segment_length - 1;
        let base_factor = calculate_size_factor(size_u32);

        let mut seed_state: u64 = 0x726b_2b9d_438b_9d4d;

        for attempt in 0..MAX_CONSTRUCTION_ATTEMPTS {
            // Gently widen capacity only if earlier seeds failed to peel.
            let extra = if attempt < 8 {
                0.0
            } else {
                0.02 * ((attempt - 7) as f64)
            };
            let factor = base_factor + extra;
            let capacity = if size_u32 <= 1 {
                0
            } else {
                (size_u32 as f64 * factor).round() as u32
            };
            let raw_segments = capacity.div_ceil(segment_length);
            let segment_count = raw_segments.saturating_sub(2).max(1);
            let array_length = (segment_count + 2).checked_mul(segment_length)? as usize;
            let segment_count_length = u64::from(segment_count) * u64::from(segment_length);

            let seed = splitmix64(&mut seed_state);
            if let Some(fingerprints) = try_build_once(
                keys,
                seed,
                segment_length as usize,
                segment_length_mask as usize,
                segment_count_length,
                array_length,
            ) {
                return Some(Self {
                    seed,
                    segment_length: segment_length as usize,
                    segment_length_mask: segment_length_mask as usize,
                    segment_count_length,
                    fingerprints,
                });
            }
        }

        None
    }

    /// Returns `false` when `key` is **guaranteed absent** from the set, or
    /// `true` when `key` is present (or a ~0.39% false positive).
    #[inline]
    pub fn contains(&self, key: u64) -> bool {
        let hash = mix64(key, self.seed);
        let (h0, h1, h2) = hash_batch(
            hash,
            self.segment_length,
            self.segment_length_mask,
            self.segment_count_length,
        );
        let fp = fingerprint(hash);
        (self.fingerprints[h0] ^ self.fingerprints[h1] ^ self.fingerprints[h2]) == fp
    }

    /// Approximate heap memory usage of the filter in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.fingerprints.len()
    }
}

fn try_build_once(
    keys: &[u64],
    seed: u64,
    segment_length: usize,
    segment_length_mask: usize,
    segment_count_length: u64,
    array_length: usize,
) -> Option<Box<[u8]>> {
    let mut t2count = vec![0u8; array_length];
    let mut t2hash = vec![0u64; array_length];

    for &key in keys {
        let hash = mix64(key, seed);
        let (h0, h1, h2) = hash_batch(hash, segment_length, segment_length_mask, segment_count_length);
        // Reject seed cleanly on improbable u8 counter overflow.
        t2count[h0] = t2count[h0].checked_add(1)?;
        t2count[h1] = t2count[h1].checked_add(1)?;
        t2count[h2] = t2count[h2].checked_add(1)?;
        t2hash[h0] ^= hash;
        t2hash[h1] ^= hash;
        t2hash[h2] ^= hash;
    }

    let mut alone: Vec<u32> = Vec::with_capacity(array_length / 4);
    for (idx, &count) in t2count.iter().enumerate() {
        if count == 1 {
            alone.push(idx as u32);
        }
    }

    let mut reverse_order: Vec<u64> = Vec::with_capacity(keys.len());
    let mut reverse_h: Vec<u8> = Vec::with_capacity(keys.len());

    while let Some(slot_index) = alone.pop() {
        let slot_index = slot_index as usize;
        if t2count[slot_index] != 1 {
            continue;
        }
        let hash = t2hash[slot_index];
        let (h0, h1, h2) = hash_batch(hash, segment_length, segment_length_mask, segment_count_length);
        let found = if slot_index == h0 {
            0u8
        } else if slot_index == h1 {
            1u8
        } else {
            2u8
        };

        reverse_order.push(hash);
        reverse_h.push(found);

        for slot in [h0, h1, h2] {
            t2hash[slot] ^= hash;
            t2count[slot] -= 1;
            if t2count[slot] == 1 {
                alone.push(slot as u32);
            }
        }
    }

    if reverse_order.len() != keys.len() {
        return None;
    }

    drop(t2count);
    drop(t2hash);
    drop(alone);

    let mut fingerprints = vec![0u8; array_length];
    for (&hash, &found) in reverse_order.iter().rev().zip(reverse_h.iter().rev()) {
        let (h0, h1, h2) = hash_batch(hash, segment_length, segment_length_mask, segment_count_length);
        let fp = fingerprint(hash);
        match found {
            0 => fingerprints[h0] = fp ^ fingerprints[h1] ^ fingerprints[h2],
            1 => fingerprints[h1] = fp ^ fingerprints[h0] ^ fingerprints[h2],
            _ => fingerprints[h2] = fp ^ fingerprints[h0] ^ fingerprints[h1],
        }
    }

    Some(fingerprints.into_boxed_slice())
}

#[inline]
fn calculate_segment_length(size: u32) -> u32 {
    if size == 0 {
        return 4;
    }
    let exp = ((size as f64).ln() / 3.33_f64.ln() + 2.25).floor();
    let shift = (exp.max(2.0) as u32).min(18);
    (1u32 << shift).clamp(4, MAX_SEGMENT_LENGTH)
}

#[inline]
fn calculate_size_factor(size: u32) -> f64 {
    if size <= 1 {
        return 1.125;
    }
    (0.875 + 0.25 * (1_000_000.0_f64).ln() / (size as f64).ln()).max(1.125)
}

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut mixed = *state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

#[inline]
fn mix64(key: u64, seed: u64) -> u64 {
    let mut hash = key.wrapping_add(seed);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

#[inline]
fn hash_batch(
    hash: u64,
    segment_length: usize,
    segment_length_mask: usize,
    segment_count_length: u64,
) -> (usize, usize, usize) {
    let hi = ((u128::from(hash) * u128::from(segment_count_length)) >> 64) as usize;
    let h0 = hi;
    let h1 = (h0 + segment_length) ^ (((hash >> 18) as usize) & segment_length_mask);
    let h2 = (h0 + 2 * segment_length) ^ ((hash as usize) & segment_length_mask);
    (h0, h1, h2)
}

#[inline]
fn fingerprint(hash: u64) -> u8 {
    (hash ^ (hash >> 32)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_key_set_returns_none() {
        assert!(BinaryFuse8::try_from_unique_keys(&[]).is_none());
    }

    #[test]
    fn duplicate_keys_fail_gracefully_without_panicking() {
        assert!(BinaryFuse8::try_from_unique_keys(&[42, 42]).is_none());
    }

    #[test]
    fn zero_false_negatives_across_sizes() {
        for &size in &[1usize, 2, 10, 128, 1_000, 32_768, 100_000] {
            let mut state = 0x1234_5678_9abc_def0_u64 ^ (size as u64);
            let mut keys: Vec<u64> = (0..size).map(|_| splitmix64(&mut state)).collect();
            keys.sort_unstable();
            keys.dedup();

            let filter = BinaryFuse8::try_from_unique_keys(&keys)
                .unwrap_or_else(|| panic!("filter build failed for size={size}"));

            for &key in &keys {
                assert!(
                    filter.contains(key),
                    "false negative for size={size}, key={key:#x}"
                );
            }
        }
    }

    #[test]
    fn false_positive_rate_is_near_one_in_256() {
        let mut state = 0xfeed_face_cafe_babe_u64;
        let mut keys: Vec<u64> = (0..100_000).map(|_| splitmix64(&mut state)).collect();
        keys.sort_unstable();
        keys.dedup();

        let filter = BinaryFuse8::try_from_unique_keys(&keys).expect("build filter");
        // Compactness: ~1.13–1.25 bytes per key for 100k keys.
        assert!(
            filter.memory_bytes() < 135_000,
            "unexpectedly large filter: {} bytes",
            filter.memory_bytes()
        );

        let probes = 100_000usize;
        let mut false_positives = 0usize;
        for _ in 0..probes {
            let candidate = splitmix64(&mut state);
            if keys.binary_search(&candidate).is_err() && filter.contains(candidate) {
                false_positives += 1;
            }
        }
        // Expected ~390 false positives (~0.39%); allow generous statistical margin.
        assert!(
            (250..=550).contains(&false_positives),
            "false positive count {false_positives}/{probes} outside expected 8-bit band"
        );
    }
}
