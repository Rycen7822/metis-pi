pub fn json_escaped_length_utf16(units: &[u16]) -> usize {
    let mut len = 2usize;
    let mut i = 0usize;
    while i < units.len() {
        let u = units[i];
        match u {
            0x08 | 0x09 | 0x0a | 0x0c | 0x0d | 0x22 | 0x5c => {
                len += 2;
                i += 1;
            }
            0x00..=0x1f => {
                len += 6;
                i += 1;
            }
            0xd800..=0xdbff => {
                if i + 1 < units.len() && (0xdc00..=0xdfff).contains(&units[i + 1]) {
                    len += 2;
                    i += 2;
                } else {
                    len += 6;
                    i += 1;
                }
            }
            0xdc00..=0xdfff => {
                len += 6;
                i += 1;
            }
            _ => {
                len += 1;
                i += 1;
            }
        }
    }
    len
}

#[cfg(test)]
mod tests {
    use super::json_escaped_length_utf16;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn matches_js_json_stringify_length_across_ascii_unicode_controls_and_surrogates() {
        assert_eq!(json_escaped_length_utf16(&utf16("")), 2);
        assert_eq!(json_escaped_length_utf16(&utf16("hello")), 7);
        assert_eq!(json_escaped_length_utf16(&utf16("a\"b\\c\n\t\r\x08\x0c")), 2 + 3 + 14);
        assert_eq!(json_escaped_length_utf16(&utf16("\x00\x1f")), 2 + 12);
        assert_eq!(json_escaped_length_utf16(&utf16("你好🙂")), 2 + 2 + 2);
        assert_eq!(json_escaped_length_utf16(&[0xd83d]), 2 + 6);
        assert_eq!(json_escaped_length_utf16(&[0xdc00]), 2 + 6);
        assert_eq!(json_escaped_length_utf16(&[0xd83d, 0xde42]), 2 + 2);
        assert_eq!(json_escaped_length_utf16(&[0xd83d, 0x0041]), 2 + 6 + 1);
    }
}
