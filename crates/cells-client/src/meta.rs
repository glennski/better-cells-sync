//! `MetaStore` values are JSON encoded strings.

use std::collections::HashMap;

use serde_json::Value;

pub(crate) fn text(meta: &HashMap<String, String>, key: &str) -> Option<String> {
    let raw = meta.get(key)?;
    let value = match serde_json::from_str::<Value>(raw) {
        Ok(Value::String(s)) => s,
        _ => raw.clone(),
    };
    (!value.is_empty()).then_some(value)
}

/// Accepts `true` and `"true"`.
pub(crate) fn flag(meta: &HashMap<String, String>, key: &str) -> bool {
    text(meta, key).as_deref() == Some("true")
}

pub(crate) fn number(meta: &HashMap<String, String>, key: &str) -> Option<u64> {
    text(meta, key)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_json_strings_and_flags() {
        let meta: HashMap<String, String> = [
            ("a", "\"Marketing\""),
            ("b", "true"),
            ("c", "\"true\""),
            ("d", "12"),
        ]
        .map(|(k, v)| (k.into(), v.into()))
        .into();
        assert_eq!(text(&meta, "a").as_deref(), Some("Marketing"));
        assert!(flag(&meta, "b") && flag(&meta, "c") && !flag(&meta, "a"));
        assert_eq!(number(&meta, "d"), Some(12));
    }
}
