//! Bytes as hexadecimal digits.

pub fn encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `None` unless there are only digits, two for each byte.
pub fn decode(digits: &str) -> Option<Vec<u8>> {
    if digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).ok())
        .collect()
}

#[test]
fn there_and_back() {
    assert_eq!(encode(&[0x0f, 0xa0]), "0fa0");
    assert_eq!(decode("0fA0"), Some(vec![0x0f, 0xa0]));
    for bad in ["0", "zz", "+1", "ä"] {
        assert_eq!(decode(bad), None, "{bad}");
    }
}
