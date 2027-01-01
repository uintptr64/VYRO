//! Removes this machine's names from text that goes into the report.

/// Replaces every private value (ignoring ASCII case) with its placeholder.
/// Values shorter than three characters are left alone.
pub fn scrub(text: &str, private: &[(String, &str)]) -> String {
    let mut out = text.to_string();
    for (value, placeholder) in private {
        if value.len() < 3 {
            continue;
        }
        let needle = value.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = out.to_ascii_lowercase()[from..].find(&needle) {
            let at = from + at;
            out.replace_range(at..at + needle.len(), placeholder);
            from = at + placeholder.len();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_names_are_replaced_in_any_case() {
        let private = [
            (r"C:\Users\Sam Doe".to_string(), "<home>"),
            ("Sam Doe".to_string(), "<user>"),
            ("PC-1".to_string(), "<computer>"),
            ("ab".to_string(), "<short>"),
        ];
        let text = r"at c:\users\sam doe\x on pc-1 by SAM DOE, ab";
        assert_eq!(scrub(text, &private), r"at <home>\x on <computer> by <user>, ab");
    }
}
