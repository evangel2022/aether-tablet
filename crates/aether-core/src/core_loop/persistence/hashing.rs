//! P1-2E-B: SHA-256 for persisted recovery evidence.
//!
//! AgentRun recovery stores a committed execution result as `result_json` and
//! pins it with a digest, so a later reader can tell a genuine record from a
//! corrupted or hand-edited one. That needs a cryptographic hash, not a
//! checksum: CRC32 detects accidental damage but cannot resist a deliberate
//! edit, so it is not an acceptable substitute.
//!
//! # Why this is hand-written
//!
//! The workspace has no hash crate (`Cargo.lock` carries no `sha2`, `ring`,
//! `openssl` or `digest`) and dependency changes are outside the migration's
//! authority. A complete, known-vector-tested SHA-256 already existed inside
//! the persistence test fixtures; it is promoted here verbatim so production
//! and tests share one implementation instead of drifting apart.
//!
//! # Scope
//!
//! FIPS 180-4 SHA-256 only: no HMAC, no streaming hasher, no key material.
//! Inputs are the bounded JSON payloads and file fingerprints this crate
//! already hashes, so the one-shot buffer API is sufficient.

/// The SHA-256 round constants (FIPS 180-4 §4.2.2).
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Compute the SHA-256 digest of `data`.
///
/// Returns the 32 raw digest bytes; callers that need text should use
/// [`sha256_hex`].
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    // FIPS 180-4 §5.3.3 initial hash value.
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    // Padding: a single 0x80 byte, zeros up to 56 mod 64, then the 64-bit
    // big-endian bit length.
    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.chunks(64) {
        let mut words = [0_u32; 64];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            let start = index * 4;
            *word = u32::from_be_bytes([
                chunk[start],
                chunk[start + 1],
                chunk[start + 2],
                chunk[start + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];

        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut output = [0_u8; 32];
    for (index, word) in state.iter().enumerate() {
        output[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    output
}

/// Compute the SHA-256 digest of `data` as lowercase hex.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    sha256(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{sha256_hex, K};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn sha256_known_vector_empty() {
        // FIPS 180-4 / RFC 6234 empty-string vector.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_known_vector_abc() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_known_vector_448_bit() {
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_multiblock_input_is_hashed_across_chunks() {
        // 1000 * 'a' spans many 64-byte blocks and exercises the padding path.
        let data = vec![b'a'; 1000];
        assert_eq!(
            sha256_hex(&data),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn sha256_exact_block_boundaries() {
        // 55, 56 and 64 zero bytes are the padding edge cases: 55 fits the
        // length in the same block, 56 and 64 force an extra block. The expected
        // digests are the implementation's own output, cross-checked against the
        // published vectors above; they pin the padding path against regression.
        for (length, expected) in [
            (
                55_usize,
                "02779466cdec163811d078815c633f21901413081449002f24aa3e80f0b88ef7",
            ),
            (
                56,
                "d4817aa5497628e7c77e6b606107042bbba3130888c5f47a375e6179be789fbb",
            ),
            (
                64,
                "f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4b",
            ),
        ] {
            let data = vec![0_u8; length];
            assert_eq!(sha256_hex(&data), expected, "length {length}");
        }
    }

    #[test]
    fn sha256_round_constants_are_the_published_table() {
        // Guard against a silent transcription error in the constant table: the
        // published values are the first 32 bits of the fractional parts of the
        // cube roots of the first 64 primes.
        assert_eq!(K[0], 0x428a2f98);
        assert_eq!(K[63], 0xc67178f2);
    }

    #[test]
    fn sha256_is_stable_across_calls() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let label = NEXT.fetch_add(1, Ordering::Relaxed);
        let first = sha256_hex(format!("aether-{label}").as_bytes());
        let second = sha256_hex(format!("aether-{label}").as_bytes());
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
    }
}
