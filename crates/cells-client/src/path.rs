/// A validated path below a workspace root, separated by `/`, in Unicode as received.
/// The empty path is the workspace root itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct RelPath(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid path")]
pub struct PathError;

impl RelPath {
    pub fn root() -> Self {
        Self::default()
    }

    pub fn new(path: impl Into<String>) -> Result<Self, PathError> {
        let path = path.into();
        let valid = path.is_empty()
            || path
                .split('/')
                .all(|s| !s.is_empty() && s != "." && s != ".." && !s.contains(['\\', '\0']));
        if valid {
            Ok(Self(path))
        } else {
            Err(PathError)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|s| !s.is_empty())
    }

    pub fn depth(&self) -> usize {
        self.segments().count()
    }

    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or_default()
    }

    pub fn parent(&self) -> Option<RelPath> {
        if self.is_root() {
            return None;
        }
        Some(match self.0.rsplit_once('/') {
            Some((parent, _)) => Self(parent.to_string()),
            None => Self::root(),
        })
    }

    pub fn join(&self, name: &str) -> Result<RelPath, PathError> {
        if name.contains('/') || name.is_empty() {
            return Err(PathError);
        }
        Self::new(if self.is_root() {
            name.to_string()
        } else {
            format!("{}/{name}", self.0)
        })
    }

    /// True if `self` is `other` or lies below it.
    pub fn starts_with(&self, other: &RelPath) -> bool {
        other.is_root()
            || self.0 == other.0
            || self
                .0
                .strip_prefix(&other.0)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    /// Replaces the prefix `from` with `to`; `None` if `self` is not below `from`.
    pub fn rebase(&self, from: &RelPath, to: &RelPath) -> Option<RelPath> {
        if from.is_root() || !self.starts_with(from) {
            return None;
        }
        let rest = &self.0[from.0.len()..];
        Some(Self(
            format!("{}{rest}", to.0)
                .trim_start_matches('/')
                .to_string(),
        ))
    }
}

impl std::fmt::Display for RelPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A node address on the server. The only place that joins workspace slug and path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemotePath {
    pub slug: String,
    pub rel: RelPath,
}

impl RemotePath {
    pub fn new(slug: impl Into<String>, rel: RelPath) -> Self {
        Self {
            slug: slug.into(),
            rel,
        }
    }

    pub fn server_path(&self) -> String {
        if self.rel.is_root() {
            self.slug.clone()
        } else {
            format!("{}/{}", self.slug, self.rel)
        }
    }

    /// Parses a server path. `None` for the server root or invalid segments.
    pub fn parse(path: &str) -> Option<Self> {
        let path = path.trim_matches('/');
        let (slug, rel) = path.split_once('/').unwrap_or((path, ""));
        if slug.is_empty() || slug == ".." || slug == "." || slug.contains(['\\', '\0']) {
            return None;
        }
        Some(Self::new(slug, RelPath::new(rel).ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        for bad in ["/a", "a/", "a//b", "..", "a/../b", ".", "a\\b", "a\0"] {
            assert!(RelPath::new(bad).is_err(), "{bad:?}");
        }
        assert!(RelPath::new("a/b c/ü.txt").is_ok());
    }

    #[test]
    fn prefixes() {
        let p = |s: &str| RelPath::new(s).unwrap();
        assert!(p("a/b").starts_with(&p("a")));
        assert!(!p("ab").starts_with(&p("a")));
        assert_eq!(p("a/b/c").rebase(&p("a/b"), &p("x")), Some(p("x/c")));
        assert_eq!(p("a/bc").rebase(&p("a/b"), &p("x")), None);
        assert_eq!(p("a/b").rebase(&p("a"), &RelPath::root()), Some(p("b")));
    }
}
