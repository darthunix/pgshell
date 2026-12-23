//! Hex notation of bytea: `\x00ff`.

use std::io;

/// Decodes the hex notation in `text` and appends the bytes to `out`.
pub fn decode(out: &mut Vec<u8>, text: &[u8]) -> io::Result<()> {
    let bad = || io::Error::other("psql did not return bytea in hex format");
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8).ok_or_else(bad);
    let (pairs, rest) = text.strip_prefix(b"\\x").ok_or_else(bad)?.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(bad());
    }
    for pair in pairs {
        out.push(digit(pair[0])? << 4 | digit(pair[1])?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_is_decoded() {
        let mut data = Vec::new();
        decode(&mut data, b"\\x005cff").unwrap();
        assert_eq!(data, [0x00, 0x5c, 0xff]);
    }

    #[test]
    fn garbage_is_rejected() {
        for text in [&b""[..], b"00", b"\\xabc", b"\\xzz"] {
            assert!(decode(&mut Vec::new(), text).is_err());
        }
    }
}
