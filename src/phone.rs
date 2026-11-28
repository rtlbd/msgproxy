//! Recipient phone numbers.

/// Normalises a phone number to its digits (international format, no `+`).
///
/// Accepts an optional leading `+` and the separators ` `, `-`, `.`, `(`, `)`. The result has
/// 8 to 15 digits (E.164 allows at most 15) and does not start with `0`, because a national
/// number without its country code cannot be routed.
pub fn normalize(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let mut digits = String::with_capacity(rest.len());
    for c in rest.chars() {
        match c {
            '0'..='9' => digits.push(c),
            ' ' | '-' | '.' | '(' | ')' => {}
            _ => return None,
        }
    }
    if !(8..=15).contains(&digits.len()) || digits.starts_with('0') {
        return None;
    }
    Some(digits)
}

/// The OpenWA chat id of a phone number.
pub fn chat_id(digits: &str) -> String {
    format!("{digits}@c.us")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_international_numbers() {
        assert_eq!(normalize("8801712345678").as_deref(), Some("8801712345678"));
        assert_eq!(
            normalize("+880 1712-345678").as_deref(),
            Some("8801712345678")
        );
        assert_eq!(
            normalize(" +1 (415) 555.0100 ").as_deref(),
            Some("14155550100")
        );
    }

    #[test]
    fn rejects_everything_else() {
        for bad in [
            "",
            "+",
            "01712345678",
            "1234567",
            "1234567890123456",
            "8801712345678@c.us",
            "880171234567a",
            "++8801712345678",
            "88017१२३४५६७८",
        ] {
            assert_eq!(normalize(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn chat_id_format() {
        assert_eq!(chat_id("8801712345678"), "8801712345678@c.us");
    }
}
