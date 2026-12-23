//! Base64 with padding and without line breaks.

use std::io;

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Appends the base64 of `data` to `out`.
pub fn encode(out: &mut Vec<u8>, data: &[u8]) {
    for group in data.chunks(3) {
        let byte = |i| u32::from(*group.get(i).unwrap_or(&0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            out.push(if i > group.len() {
                b'='
            } else {
                DIGITS[(bits >> (18 - 6 * i) & 63) as usize]
            });
        }
    }
}

/// Decodes the base64 in `text` and appends the bytes to `out`.
pub fn decode(out: &mut Vec<u8>, text: &[u8]) -> io::Result<()> {
    let bad = || io::Error::other("psql did not return base64");
    let (groups, rest) = text.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(bad());
    }
    for (n, group) in groups.iter().enumerate() {
        let pad = match group {
            [_, _, b'=', b'='] => 2,
            [_, _, _, b'='] => 1,
            _ => 0,
        };
        if pad > 0 && n + 1 < groups.len() {
            return Err(bad());
        }
        let mut bits = 0;
        for &b in &group[..4 - pad] {
            let digit = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(bad()),
            };
            bits = bits << 6 | u32::from(digit);
        }
        bits <<= 6 * pad;
        out.extend(&bits.to_be_bytes()[1..4 - pad]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for (data, text) in [
            (&b""[..], &b""[..]),
            (b"f", b"Zg=="),
            (b"fo", b"Zm8="),
            (b"foo", b"Zm9v"),
            (b"foob", b"Zm9vYg=="),
            (&[0xfb, 0xff, 0x00], b"+/8A"),
        ] {
            let (mut encoded, mut decoded) = (Vec::new(), Vec::new());
            encode(&mut encoded, data);
            assert_eq!(encoded, text);
            decode(&mut decoded, text).unwrap();
            assert_eq!(decoded, data);
        }
        let all: Vec<u8> = (0..=255).collect();
        let (mut text, mut data) = (Vec::new(), Vec::new());
        encode(&mut text, &all);
        decode(&mut data, &text).unwrap();
        assert_eq!(data, all);
    }

    #[test]
    fn garbage_is_rejected() {
        for text in [
            &b"Zg"[..],
            b"Zg==Zg==",
            b"Z===",
            b"====",
            b"Zm9\n",
            b"\\x00",
        ] {
            assert!(decode(&mut Vec::new(), text).is_err());
        }
    }
}
