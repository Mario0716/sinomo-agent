//! The text form of an id: 26 characters of lowercase Crockford base32.

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// The 26 ASCII characters of a 16-byte id.
pub fn id_text_bytes(id: &[u8; 16]) -> [u8; 26] {
    let value = u128::from_be_bytes(*id);
    let mut text = [0_u8; 26];
    for (index, slot) in text.iter_mut().enumerate() {
        let shift = 125 - 5 * index as u32;
        *slot = ALPHABET[((value >> shift) & 31) as usize];
    }
    text
}

/// The 26-character text of a 16-byte id.
pub fn id_to_text(id: &[u8; 16]) -> String {
    // The alphabet is ASCII.
    String::from_utf8(id_text_bytes(id).to_vec()).expect("base32 text is ASCII")
}

/// The text of a timestamp: its instant in UTC as RFC 3339 writes it, with
/// nine fractional digits when it has a fraction of a second.
pub fn timestamp_to_text(nanoseconds: i64) -> String {
    let seconds = nanoseconds.div_euclid(1_000_000_000);
    let fraction = nanoseconds.rem_euclid(1_000_000_000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    // The civil date of a day number, by eras of 400 years that begin in March.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let mut text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        second_of_day / 3_600,
        second_of_day / 60 % 60,
        second_of_day % 60
    );
    if fraction != 0 {
        text.push_str(&format!(".{fraction:09}"));
    }
    text.push('Z');
    text
}

/// The id a canonical text names, or `None` for any other text.
pub fn id_from_text(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 26 {
        return None;
    }
    let mut value = 0_u128;
    for (index, byte) in bytes.iter().enumerate() {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'h' => byte - b'a' + 10,
            b'j' | b'k' => byte - b'j' + 18,
            b'm' | b'n' => byte - b'm' + 20,
            b'p'..=b't' => byte - b'p' + 22,
            b'v'..=b'z' => byte - b'v' + 27,
            _ => return None,
        };
        // 26 digits hold 130 bits; the first carries only three.
        if index == 0 && digit > 7 {
            return None;
        }
        value = (value << 5) | u128::from(digit);
    }
    Some(value.to_be_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_bytes_name_the_same_id() {
        for text in [
            "00000000000000000000000000",
            "7zzzzzzzzzzzzzzzzzzzzzzzzz",
            "01m8mgn63y8qrt6f39pxyenb3s",
            "3m3x1ehfwt2cca4jkz8r1jwq9g",
        ] {
            let id = id_from_text(text).expect("canonical id text");
            assert_eq!(id_to_text(&id), text);
        }
        assert_eq!(id_from_text("00000000000000000000000001").unwrap()[15], 1);
    }

    #[test]
    fn a_timestamp_reads_as_its_instant_in_utc() {
        assert_eq!(timestamp_to_text(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp_to_text(-1), "1969-12-31T23:59:59.999999999Z");
        assert_eq!(
            timestamp_to_text(951_782_400_000_000_000),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            timestamp_to_text(1_785_542_400_123_000_000),
            "2026-08-01T00:00:00.123000000Z"
        );
        assert_eq!(
            timestamp_to_text(i64::MAX),
            "2262-04-11T23:47:16.854775807Z"
        );
        assert_eq!(
            timestamp_to_text(i64::MIN),
            "1677-09-21T00:12:43.145224192Z"
        );
    }

    #[test]
    fn other_text_is_not_an_id() {
        for text in [
            "",
            "01M8MGN63Y8QRT6F39PXYENB3S",
            "80000000000000000000000000",
            "0000000000000000000000000i",
            "0000000000000000000000000",
            "000000000000000000000000000",
        ] {
            assert!(id_from_text(text).is_none(), "{text}");
        }
    }
}
