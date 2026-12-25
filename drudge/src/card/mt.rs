//! `random.Random(text).sample(population, k)` as CPython runs it: the Mersenne Twister seeded
//! from a string (the text plus its SHA-512 digest, read as one big number) and the sampling
//! rule over it.
//!
//! The morning card draws its 확인용 표본 with it, seeded by the day's date, so a second run of
//! the same day must pick the same rows the Python card picked.

use sha2::{Digest, Sha512};

const N: usize = 624;
const M: usize = 397;

pub struct Twister {
    state: [u32; N],
    index: usize,
}

impl Twister {
    /// `init_genrand`.
    fn from_word(seed: u32) -> Self {
        let mut state = [0u32; N];
        state[0] = seed;
        for i in 1..N {
            let prev = state[i - 1];
            state[i] = 1_812_433_253u32
                .wrapping_mul(prev ^ (prev >> 30))
                .wrapping_add(u32::try_from(i).unwrap_or(0));
        }
        Self { state, index: N }
    }

    /// `init_by_array`: CPython seeds an integer through its 32-bit words, least significant first.
    fn from_key(key: &[u32]) -> Self {
        let mut twister = Self::from_word(19_650_218);
        let s = &mut twister.state;
        let (mut i, mut j) = (1usize, 0usize);
        for _ in 0..N.max(key.len()) {
            let prev = s[i - 1];
            s[i] = (s[i] ^ (prev ^ (prev >> 30)).wrapping_mul(1_664_525))
                .wrapping_add(key[j])
                .wrapping_add(u32::try_from(j).unwrap_or(0));
            i += 1;
            j += 1;
            if i >= N {
                s[0] = s[N - 1];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        for _ in 0..N - 1 {
            let prev = s[i - 1];
            s[i] = (s[i] ^ (prev ^ (prev >> 30)).wrapping_mul(1_566_083_941))
                .wrapping_sub(u32::try_from(i).unwrap_or(0));
            i += 1;
            if i >= N {
                s[0] = s[N - 1];
                i = 1;
            }
        }
        s[0] = 0x8000_0000;
        twister
    }

    /// `random.Random(text)`: `int.from_bytes(text.encode() + sha512(text.encode()).digest(), "big")`.
    #[must_use]
    pub fn seeded_by(text: &str) -> Self {
        let mut bytes = text.as_bytes().to_vec();
        bytes.extend_from_slice(&Sha512::digest(text.as_bytes()));
        let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
        let significant = &bytes[first..];
        let mut key: Vec<u32> = significant
            .rchunks(4)
            .map(|chunk| {
                chunk
                    .iter()
                    .fold(0u32, |word, b| (word << 8) | u32::from(*b))
            })
            .collect();
        if key.is_empty() {
            key.push(0);
        }
        Self::from_key(&key)
    }

    fn regenerate(&mut self) {
        let s = &mut self.state;
        for k in 0..N {
            let y = (s[k] & 0x8000_0000) | (s[(k + 1) % N] & 0x7fff_ffff);
            let mut next = s[(k + M) % N] ^ (y >> 1);
            if y & 1 == 1 {
                next ^= 0x9908_b0df;
            }
            s[k] = next;
        }
        self.index = 0;
    }

    fn next_word(&mut self) -> u32 {
        if self.index >= N {
            self.regenerate();
        }
        let mut y = self.state[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^ (y >> 18)
    }

    /// `_randbelow_with_getrandbits(n)`, `n` at least 1.
    fn below(&mut self, n: usize) -> usize {
        let bits = n.bit_width();
        loop {
            let r = usize::try_from(self.next_word() >> (32 - bits)).unwrap_or(usize::MAX);
            if r < n {
                return r;
            }
        }
    }

    /// `sample(population, k)` for `k` no larger than the population: the pool is walked while
    /// it is small, a set of picked places is kept once it is not.
    #[must_use]
    pub fn sample<T: Clone>(&mut self, population: &[T], k: usize) -> Vec<T> {
        let n = population.len();
        let k = k.min(n);
        let mut setsize = 21usize;
        if k > 5 {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let exp = (((k * 3) as f64).ln() / 4f64.ln()).ceil() as u32;
            setsize += 4usize.pow(exp);
        }
        let mut picked = Vec::with_capacity(k);
        if n <= setsize {
            let mut pool = population.to_vec();
            for i in 0..k {
                let j = self.below(n - i);
                picked.push(pool[j].clone());
                pool[j] = pool[n - i - 1].clone();
            }
        } else {
            let mut seen: Vec<usize> = Vec::with_capacity(k);
            for _ in 0..k {
                let mut j = self.below(n);
                while seen.contains(&j) {
                    j = self.below(n);
                }
                seen.push(j);
                picked.push(population[j].clone());
            }
        }
        picked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What CPython 3.14 prints for `random.Random(seed).sample(list(range(n)), k)`.
    fn drawn(seed: &str, n: usize, k: usize) -> Vec<usize> {
        let population: Vec<usize> = (0..n).collect();
        Twister::seeded_by(seed).sample(&population, k)
    }

    #[test]
    fn a_date_seeds_the_same_words_python_draws() {
        let mut twister = Twister::seeded_by("2026-12-17");
        let words: Vec<u32> = (0..3).map(|_| twister.next_word()).collect();
        assert_eq!(words, [3_107_160_801, 987_757_038, 2_666_460_591]);
    }

    #[test]
    fn small_pools_are_walked_and_large_ones_use_the_picked_set() {
        assert_eq!(drawn("2026-12-17", 3, 2), [2, 0]);
        assert_eq!(drawn("2026-12-17", 21, 2), [7, 19]);
        assert_eq!(drawn("2026-12-17", 22, 2), [7, 19]);
        assert_eq!(drawn("2026-12-17", 40, 2), [14, 39]);
        assert_eq!(drawn("2026-10-06", 21, 2), [5, 0]);
        assert_eq!(drawn("2025-01-01", 40, 2), [5, 8]);
        assert_eq!(drawn("", 2, 2), [1, 0]);
        assert_eq!(drawn("한글", 21, 2), [5, 2]);
    }

    #[test]
    fn a_bigger_draw_grows_the_set_threshold_the_way_python_does() {
        assert_eq!(drawn("2026-12-17", 30, 7), [23, 7, 19, 16, 29, 27, 0]);
        assert_eq!(drawn("2026-10-06", 100, 6), [21, 2, 18, 3, 70, 85]);
        assert_eq!(drawn("2026-12-17", 100, 6), [92, 29, 79, 67, 95, 77]);
    }

    #[test]
    fn a_pool_of_one_draws_it_and_an_empty_draw_takes_nothing() {
        assert_eq!(drawn("2026-12-17", 1, 1), [0]);
        assert_eq!(drawn("2026-12-17", 0, 2).len(), 0);
    }
}
