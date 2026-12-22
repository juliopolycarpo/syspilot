//! Bytes as text, two hexadecimal digits each: how postcard documents are kept
//! in files that hold text.

/// Appends `bytes` to `text` as lowercase hexadecimal digits.
pub(crate) fn encode_into(bytes: &[u8], text: &mut String) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    text.reserve(2 * bytes.len());
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
}

/// The bytes [`encode_into`] wrote as `text`, or `None` when it is anything
/// but pairs of hexadecimal digits.
pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| char::from(byte).to_digit(16).and_then(|digit| u8::try_from(digit).ok());
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs.iter().map(|[high, low]| Some(digit(*high)? << 4 | digit(*low)?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_comes_back_from_its_two_digits() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        let mut text = String::new();
        encode_into(&bytes, &mut text);
        assert!(
            text.starts_with("000102"),
            "(digits): expected two for each byte | received: {text}"
        );
        assert_eq!(decode(&text), Some(bytes.clone()), "({text}): expected the bytes back");
        assert_eq!(decode(&text.to_uppercase()), Some(bytes), "(capitals): expected the same");
    }

    #[test]
    fn text_that_is_not_pairs_of_digits_is_refused() {
        for text in ["0", "0g", "+f", "é", "00 0"] {
            assert_eq!(decode(text), None, "({text:?}): expected a refusal");
        }
        assert_eq!(decode(""), Some(Vec::new()), "(no digits): expected no bytes");
    }
}
