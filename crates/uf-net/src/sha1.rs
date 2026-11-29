//! SHA-1 (FIPS 180-4), written out: the WebSocket handshake hashes the
//! client's key with it to check the server's `Sec-WebSocket-Accept`. That is
//! all it is for — SHA-1 is fine as a checksum and broken as a signature.

const BLOCK: usize = 64;

/// Streaming SHA-1: feed it any number of byte slices, then `finish`.
#[derive(Debug, Clone)]
pub(crate) struct Sha1 {
    state: [u32; 5],
    /// the block being filled, byte by byte
    block: [u8; BLOCK],
    /// bytes of `block` that hold input or padding so far
    filled: usize,
    /// input bytes so far
    length: u64,
}

impl Sha1 {
    pub(crate) fn new() -> Self {
        Self {
            // section 5.3.1
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            block: [0; BLOCK],
            filled: 0,
            length: 0,
        }
    }

    pub(crate) fn update(&mut self, mut bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len() as u64);
        // top up the block an earlier call left half filled
        if self.filled > 0 {
            let take = (BLOCK - self.filled).min(bytes.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
            if self.filled < BLOCK {
                // still short of a block, and nothing left to add
                return;
            }
            self.digest_block();
        }
        let (blocks, rest) = bytes.as_chunks::<BLOCK>();
        for block in blocks {
            self.block = *block;
            self.digest_block();
        }
        self.block[..rest.len()].copy_from_slice(rest);
        self.filled = rest.len();
    }

    /// The 20-byte digest. Consumes the hash: its state is padded.
    pub(crate) fn finish(mut self) -> [u8; 20] {
        // section 5.1.1: a single 1 bit, zeros up to 56 bytes of the block,
        // then the message length as a 64-bit big-endian count of bits
        self.pad(0x80);
        while self.filled != 56 {
            self.pad(0);
        }
        for byte in self.length.wrapping_mul(8).to_be_bytes() {
            self.pad(byte);
        }
        let mut digest = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    /// One byte of padding; a full block is digested at once.
    fn pad(&mut self, byte: u8) {
        self.block[self.filled] = byte;
        self.filled += 1;
        if self.filled == BLOCK {
            self.digest_block();
            self.filled = 0;
        }
    }

    /// Sections 6.1 and 6.2 for the block in `self.block`.
    fn digest_block(&mut self) {
        let mut schedule = [0u32; 80];
        let (words, _) = self.block.as_chunks::<4>();
        for (word, bytes) in schedule.iter_mut().take(16).zip(words) {
            *word = u32::from_be_bytes(*bytes);
        }
        for t in 16..80 {
            schedule[t] = (schedule[t - 3] ^ schedule[t - 8] ^ schedule[t - 14] ^ schedule[t - 16])
                .rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (t, word) in schedule.iter().enumerate() {
            // the four rounds of 20 steps: their f and K (sections 6.1, 6.2)
            let (f, k) = match t {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let sum = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (a, b, c, d, e) = (sum, a, b.rotate_left(30), c, d);
        }
        for (state, word) in self.state.iter_mut().zip([a, b, c, d, e]) {
            *state = state.wrapping_add(word);
        }
    }
}

/// SHA-1 of `data` in one go.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut hash = Sha1::new();
    hash.update(data);
    hash.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(digest: &[u8]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn fips_180_4_and_rfc_3174_vectors() {
        // "abc", "" and the 56-byte message of FIPS 180-4 / NIST CAVP;
        // the 1,000,000 a's and the 112-byte repeated-alphabet message of RFC 3174
        let million_as = vec![b'a'; 1_000_000];
        for (message, expected) in [
            (&b"abc"[..], "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (&b""[..], "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
            (
                &b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"[..],
                "84983e441c3bd26ebaae4aa1f95129e5e54670f1",
            ),
            (&million_as[..], "34aa973cd4c4daa4f61eeb2bdbad27316534016f"),
            (
                &b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmno\
                  ijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"[..],
                "a49b2446a02c645bf419f995b67091253a04a259",
            ),
        ] {
            assert_eq!(hex(&sha1(message)), expected, "{} bytes", message.len());
        }
    }

    #[test]
    fn well_known_digests() {
        for (message, expected) in [
            (
                "The quick brown fox jumps over the lazy dog",
                "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12",
            ),
            (
                "The quick brown fox jumps over the lazy cog",
                "de9f2c7fd25e1b3afad3e85a0bd17d9b100db4b3",
            ),
        ] {
            assert_eq!(hex(&sha1(message.as_bytes())), expected);
        }
        // the RFC 6455 handshake: key, then the GUID
        assert_eq!(
            base64_of(&sha1(
                b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            )),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    fn base64_of(bytes: &[u8]) -> String {
        crate::base64::encode(bytes)
    }

    #[test]
    fn feeding_in_pieces_gives_the_same_digest() {
        let message: Vec<u8> = (0..1000).map(|i| (i * 7 % 256) as u8).collect();
        let whole = sha1(&message);
        for size in [
            1, 2, 3, 7, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 999,
        ] {
            let mut hash = Sha1::new();
            for chunk in message.chunks(size) {
                hash.update(chunk);
            }
            assert_eq!(hash.finish(), whole, "pieces of {size} bytes");
        }
    }
}
