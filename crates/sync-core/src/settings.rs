use serde::{Deserialize, Serialize};

/// Architecture section 11.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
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
        let read: Settings =
            serde_json::from_str(r#"{"language":"xx","stream_root":"","future":1,"notify":false}"#)
                .unwrap();
        let read = read.validated();
        assert_eq!(read.language, "system");
        assert!(!read.notify);
        assert_eq!(read.stream_root, Settings::default().stream_root);
    }
}
