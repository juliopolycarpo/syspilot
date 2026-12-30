//! UTF-16 files: Windows Installer's logs and `wevtutil`'s output.

/// The text of UTF-16LE `bytes`, with or without a byte order mark. Unpaired
/// surrogates become U+FFFD.
pub fn decode_utf16_le(bytes: &[u8]) -> String {
    let units: Vec<u16> =
        bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(units.strip_prefix(&[0xFEFF]).unwrap_or(&units))
}

/// `text` in UTF-16LE behind a byte order mark, as `msiexec /l*v` writes it.
#[cfg(test)]
pub fn encode_utf16_le(text: &str) -> Vec<u8> {
    "\u{FEFF}".encode_utf16().chain(text.encode_utf16()).flat_map(u16::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_survives_the_round_trip_without_its_mark() {
        assert_eq!(decode_utf16_le(&encode_utf16_le("já instalada")), "já instalada");
        assert_eq!(decode_utf16_le(b"a\0b\0"), "ab");
        assert_eq!(decode_utf16_le(b"a\0b"), "a", "half a unit is dropped");
    }
}
