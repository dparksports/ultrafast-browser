//! Base64 (RFC 4648, section 4), written out: the standard alphabet with
//! padding, as the WebSocket handshake needs it, plus the forgiving decoder
//! of the fetch spec that data: URLs are decoded with.

/// Encode with the standard alphabet and `=` padding.
pub(crate) fn encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let triple = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let value =
            (u32::from(triple[0]) << 16) | (u32::from(triple[1]) << 8) | u32::from(triple[2]);
        out.push(char::from(ALPHABET[(value >> 18) as usize]));
        out.push(char::from(ALPHABET[((value >> 12) & 63) as usize]));
        // the last group holds 1, 2 or 3 bytes: what is missing becomes `=`
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[((value >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[(value & 63) as usize])
        } else {
            '='
        });
    }
    out
}

/// Forgive-everything base64 (the fetch spec's): whitespace ignored, the
/// URL-safe alphabet accepted, missing or trailing padding tolerated.
pub(crate) fn decode(input: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(u32::from(c - b'A')),
        b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for (i, c) in input.bytes().enumerate() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            // padding may only be followed by padding
            let rest_is_padding = input[i..]
                .bytes()
                .all(|rest| rest == b'=' || rest.is_ascii_whitespace());
            return (rest_is_padding && bits != 6).then_some(out);
        }
        buffer = (buffer << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    // one dangling character (6 bits) cannot form a byte
    (bits != 6).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_4648_test_vectors() {
        // RFC 4648, section 10
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), encoded);
            assert_eq!(decode(encoded).as_deref(), Some(plain.as_bytes()));
        }
        // every byte value, in every alignment
        let all: Vec<u8> = (0..=255).chain(0..=255).collect();
        for cut in 0..all.len() {
            let part = &all[..cut];
            assert_eq!(decode(&encode(part)).as_deref(), Some(part));
        }
    }

    #[test]
    fn binary_bytes_encode_with_both_symbols() {
        assert_eq!(encode(&[0xFB, 0xFF]), "+/8=");
        assert_eq!(encode(&[0xFF, 0xFF, 0xFF, 0xFF]), "/////w==");
        // all 256 values in one go: 256 bytes are 86 groups, 2 bytes short
        assert_eq!(encode(&(0..=255).collect::<Vec<u8>>()).len(), 344);
    }

    #[test]
    fn the_samples_of_rfc_6455() {
        // the key of the handshake example, and the accept it leads to
        assert_eq!(encode(b"the sample nonce"), "dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(
            decode("dGhlIHNhbXBsZSBub25jZQ==").as_deref(),
            Some(&b"the sample nonce"[..])
        );
        // the digest behind the accept header, written out in hex (decoded
        // by hand from the alphabet: A-Z 0-25, a-z 26-51, 0-9 52-61)
        let digest = [
            0xb3, 0x7a, 0x4f, 0x2c, 0xc0, 0x62, 0x4f, 0x16, 0x90, 0xf6, 0x46, 0x06, 0xcf, 0x38,
            0x59, 0x45, 0xb2, 0xbe, 0xc4, 0xea,
        ];
        assert_eq!(encode(&digest), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(
            decode("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=").as_deref(),
            Some(&digest[..])
        );
    }

    #[test]
    fn decoder_forgives_what_the_fetch_spec_forgives() {
        assert_eq!(decode("QQ").as_deref(), Some(b"A".as_slice()));
        assert_eq!(decode("QQ==").as_deref(), Some(b"A".as_slice()));
        assert_eq!(decode(" Q Q\n").as_deref(), Some(b"A".as_slice()));
        assert_eq!(decode("QQ==  ").as_deref(), Some(b"A".as_slice()));
        assert_eq!(decode("_w").as_deref(), Some(&[0xFF][..]));
        assert_eq!(decode("_w==").as_deref(), Some(&[0xFF][..]));
        assert_eq!(decode("").as_deref(), Some(&[][..]));
        // short padding still gives the byte
        assert_eq!(decode("QQ=").as_deref(), Some(b"A".as_slice()));
        for malformed in ["!", "Q", "Q=", "QQ=x", "QQ=QQ"] {
            assert_eq!(decode(malformed), None, "{malformed:?}");
        }
    }
}
