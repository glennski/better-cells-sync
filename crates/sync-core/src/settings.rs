use serde::{Deserialize, Serialize};

/// Architecture section 11.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Settings {
    pub stream_root: String,
    /// Bytes per second, 0 = unlimited.
    pub download_limit: u64,
    pub upload_limit: u64,
    pub autostart: bool,
    pub notify: bool,
    /// `system`, `de` or `en`.
    pub language: String,
    /// `system`, `light` or `dark`.
    pub theme: String,
}

impl Default for Settings {
    fn default() -> Self {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        Self {
            stream_root: std::path::Path::new(&home)
                .join("Better Cells")
                .to_string_lossy()
                .into_owned(),
            download_limit: 0,
            upload_limit: 0,
            autostart: true,
            notify: true,
            language: "system".into(),
            theme: "system".into(),
        }
    }
}

impl Settings {
    /// Reads stored settings. One unusable value must not reset the others, above all not the
    /// folder the files are in.
    pub fn read(json: &str) -> Self {
        let stored: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(json).unwrap_or_default();
        let mut merged = serde_json::Map::new();
        for (key, value) in stored {
            let mut candidate = merged.clone();
            candidate.insert(key, value);
            if serde_json::from_value::<Self>(candidate.clone().into()).is_ok() {
                merged = candidate;
            }
        }
        serde_json::from_value::<Self>(merged.into())
            .unwrap_or_default()
            .validated()
    }

    /// Replaces values that make no sense with their defaults.
    pub fn validated(mut self) -> Self {
        let default = Self::default();
        if !std::path::Path::new(&self.stream_root).is_absolute() {
            self.stream_root = default.stream_root;
        }
        if !["system", "de", "en"].contains(&self.language.as_str()) {
            self.language = default.language;
        }
        if !["system", "light", "dark"].contains(&self.theme.as_str()) {
            self.theme = default.theme;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_are_ignored_and_bad_values_replaced() {
        let read = Settings::read(
            r#"{"language":"xx","streamRoot":"","future":1,"notify":false,"theme":5}"#,
        );
        assert_eq!(read.theme, "system");
        assert_eq!(read.language, "system");
        assert!(!read.notify);
        assert_eq!(read.stream_root, Settings::default().stream_root);
    }
}
