use std::fmt;
use std::str::FromStr;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};

pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_SEGMENT_BYTES: usize = 255;
/// Deepest path, in segments. The byte limit alone allows ~2000 one-letter segments, and
/// `ancestors` builds a string per level, so a hostile path would cost quadratic memory.
pub const MAX_PATH_DEPTH: usize = 128;

/// Characters escaped inside one URL path segment.
const SEGMENT_ESCAPES: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'[')
    .add(b']')
    .add(b'\\')
    .add(b'^')
    .add(b'|');

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "openapi", schema(value_type = String))]
pub struct FsPath(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path must start with '/'")]
    NotAbsolute,
    #[error("path is longer than {MAX_PATH_BYTES} bytes")]
    TooLong,
    #[error("path is deeper than {MAX_PATH_DEPTH} segments")]
    TooDeep,
    #[error("a path segment is longer than {MAX_SEGMENT_BYTES} bytes")]
    SegmentTooLong,
    #[error("path contains an empty segment")]
    EmptySegment,
    #[error("path contains a '.' or '..' segment")]
    DotSegment,
    #[error("path contains a NUL byte")]
    Nul,
    #[error("path must not end with '/'")]
    TrailingSlash,
    #[error("path is not valid percent-encoded UTF-8")]
    BadEncoding,
    #[error("a path segment must not contain '/'")]
    SlashInSegment,
}

impl FsPath {
    pub fn root() -> Self {
        Self("/".to_owned())
    }

    pub fn parse(raw: &str) -> Result<Self, PathError> {
        Self::validate(raw)?;
        Ok(Self(raw.to_owned()))
    }

    /// The rules of `parse`, without building the path: `TryFrom<String>` checks, then wraps
    /// the string it was given.
    pub(crate) fn validate(raw: &str) -> Result<(), PathError> {
        if !raw.starts_with('/') {
            return Err(PathError::NotAbsolute);
        }
        if raw.len() > MAX_PATH_BYTES {
            return Err(PathError::TooLong);
        }
        if raw.contains('\0') {
            return Err(PathError::Nul);
        }
        if raw == "/" {
            return Ok(());
        }
        if raw.ends_with('/') {
            return Err(PathError::TrailingSlash);
        }
        let mut depth = 0;
        for segment in raw[1..].split('/') {
            validate_segment(segment)?;
            depth += 1;
        }
        if depth > MAX_PATH_DEPTH {
            return Err(PathError::TooDeep);
        }
        Ok(())
    }

    /// Decodes the URL tail after `/v1/files/` (no leading slash), once per segment, so an
    /// encoded `%2F` can never create a segment boundary.
    pub fn from_url_tail(tail: &str) -> Result<Self, PathError> {
        if tail.is_empty() {
            return Ok(Self::root());
        }
        let mut decoded = Vec::new();
        for raw_segment in tail.split('/') {
            let segment = percent_decode_str(raw_segment)
                .decode_utf8()
                .map_err(|_| PathError::BadEncoding)?;
            if segment.contains('/') {
                return Err(PathError::SlashInSegment);
            }
            decoded.push(segment.into_owned());
        }
        Self::parse(&format!("/{}", decoded.join("/")))
    }

    pub fn to_url_tail(&self) -> String {
        self.segments()
            .map(|segment| utf8_percent_encode(segment, SEGMENT_ESCAPES).to_string())
            .collect::<Vec<_>>()
            .join("/")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or("")
    }

    /// The number of segments; the root has none.
    pub fn depth(&self) -> usize {
        self.segments().count()
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|segment| !segment.is_empty())
    }

    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        let cut = self.0.rfind('/').unwrap_or(0);
        Some(if cut == 0 {
            Self::root()
        } else {
            Self(self.0[..cut].to_owned())
        })
    }

    pub fn ancestors(&self) -> Vec<Self> {
        let mut chain = Vec::new();
        let mut current = self.parent();
        while let Some(path) = current {
            current = path.parent();
            chain.push(path);
        }
        chain.reverse();
        chain
    }

    pub fn ancestors_and_self(&self) -> Vec<Self> {
        let mut chain = self.ancestors();
        chain.push(self.clone());
        chain
    }

    pub fn join(&self, segment: &str) -> Result<Self, PathError> {
        if segment.is_empty() {
            return Err(PathError::EmptySegment);
        }
        if segment.contains('/') {
            return Err(PathError::SlashInSegment);
        }
        Self::parse(&format!("{}{}", self.child_prefix(), segment))
    }

    pub fn child_prefix(&self) -> String {
        if self.is_root() {
            "/".to_owned()
        } else {
            format!("{}/", self.0)
        }
    }

    /// Descendants are exactly the paths with `lo < path < hi` in byte order.
    /// `'0'` is the byte after `'/'`, so `p + "0"` is above every `p + "/…"`.
    pub fn descendant_bounds(&self) -> (String, String) {
        if self.is_root() {
            return ("/".to_owned(), "0".to_owned());
        }
        (format!("{}/", self.0), format!("{}0", self.0))
    }

    pub fn is_same_or_descendant_of(&self, other: &FsPath) -> bool {
        other.is_root() || self.0 == other.0 || self.0.starts_with(&other.child_prefix())
    }

    /// Replaces the `from` prefix with `to`. The caller guarantees `self` is within `from`.
    pub fn rebase(&self, from: &FsPath, to: &FsPath) -> FsPath {
        // Checked first: the root's rest is "/", not empty, and would end the result in "/".
        if self == from {
            return to.clone();
        }
        let rest = if from.is_root() {
            &self.0[..]
        } else {
            &self.0[from.0.len()..]
        };
        let base = if to.is_root() { "" } else { to.as_str() };
        FsPath(format!("{base}{rest}"))
    }

    /// `rebase`, refused when the result would exceed `MAX_PATH_BYTES` or `MAX_PATH_DEPTH`. A
    /// short path reached through a link to a deep folder can rebase past either limit, and a
    /// path over them could not be read back from the database (`parse` refuses it).
    pub fn try_rebase(&self, from: &FsPath, to: &FsPath) -> Result<FsPath, PathError> {
        let rebased = self.rebase(from, to);
        if rebased.0.len() > MAX_PATH_BYTES {
            return Err(PathError::TooLong);
        }
        if rebased.depth() > MAX_PATH_DEPTH {
            return Err(PathError::TooDeep);
        }
        Ok(rebased)
    }

    /// Appends a relative path ("a/b/c.md"); `None` if any segment is invalid.
    pub fn join_relative(&self, relative: &str) -> Option<FsPath> {
        if relative.is_empty() {
            return Some(self.clone());
        }
        FsPath::parse(&format!("{}{}", self.child_prefix(), relative)).ok()
    }
}

fn validate_segment(segment: &str) -> Result<(), PathError> {
    if segment.is_empty() {
        return Err(PathError::EmptySegment);
    }
    if segment == "." || segment == ".." {
        return Err(PathError::DotSegment);
    }
    if segment.len() > MAX_SEGMENT_BYTES {
        return Err(PathError::SegmentTooLong);
    }
    Ok(())
}

impl fmt::Display for FsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for FsPath {
    type Err = PathError;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for FsPath {
    type Error = PathError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::validate(&value)?;
        Ok(Self(value))
    }
}

impl AsRef<str> for FsPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<FsPath> for String {
    fn from(value: FsPath) -> Self {
        value.0
    }
}

/// A stored path decodes straight into `FsPath`, so a row holds a parsed path. A stored path
/// that breaks the rules is a broken invariant: decoding fails, and sqlx names the column.
#[cfg(feature = "sqlx")]
mod sql {
    use sqlx::error::BoxDynError;
    use sqlx::{Database, Decode, Type};

    use super::FsPath;

    impl<DB: Database> Type<DB> for FsPath
    where
        String: Type<DB>,
    {
        fn type_info() -> DB::TypeInfo {
            <String as Type<DB>>::type_info()
        }

        fn compatible(ty: &DB::TypeInfo) -> bool {
            <String as Type<DB>>::compatible(ty)
        }
    }

    impl<'r, DB: Database> Decode<'r, DB> for FsPath
    where
        String: Decode<'r, DB>,
    {
        fn decode(value: <DB as Database>::ValueRef<'r>) -> Result<Self, BoxDynError> {
            let raw = <String as Decode<'r, DB>>::decode(value)?;
            Ok(FsPath::parse(&raw)?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn a_path_built_from_an_owned_string_keeps_that_string() {
        let owned = String::from("/a/b");
        let pointer = owned.as_ptr();
        let path = FsPath::try_from(owned).unwrap();
        assert_eq!(path.as_str().as_ptr(), pointer, "no second allocation");
        let as_ref: &str = path.as_ref();
        assert_eq!(as_ref, "/a/b");
    }

    #[test]
    fn try_rebase_refuses_a_result_over_the_limit() {
        // Segments are capped at 255 bytes, so a deep path is many short segments (4,020 bytes).
        let deep = p(&format!("/{}", vec!["d".repeat(200); 20].join("/")));
        assert_eq!(p("/l/abc").try_rebase(&p("/l"), &p("/z")), Ok(p("/z/abc")));
        assert_eq!(
            p(&format!("/l/{}", "n".repeat(100))).try_rebase(&p("/l"), &deep),
            Err(PathError::TooLong)
        );
    }

    #[test]
    fn try_rebase_refuses_a_result_deeper_than_the_limit() {
        let deep = |depth: usize| p(&format!("/{}", vec!["d"; depth].join("/")));
        // "/l/x" has one segment below the link; the target has `MAX_PATH_DEPTH - 1` or more.
        let linked = p("/l/x");
        assert_eq!(
            linked
                .try_rebase(&p("/l"), &deep(MAX_PATH_DEPTH - 1))
                .map(|path| path.depth()),
            Ok(MAX_PATH_DEPTH)
        );
        assert_eq!(
            linked.try_rebase(&p("/l"), &deep(MAX_PATH_DEPTH)),
            Err(PathError::TooDeep)
        );
    }

    #[test]
    fn parses_valid_paths() {
        assert_eq!(p("/").as_str(), "/");
        assert_eq!(p("/a/b.md").as_str(), "/a/b.md");
        assert_eq!(p("/ünï cödé/x").as_str(), "/ünï cödé/x");
    }

    #[test]
    fn rejects_invalid_paths() {
        assert_eq!(FsPath::parse("a/b"), Err(PathError::NotAbsolute));
        assert_eq!(FsPath::parse("/a//b"), Err(PathError::EmptySegment));
        assert_eq!(FsPath::parse("/a/./b"), Err(PathError::DotSegment));
        assert_eq!(FsPath::parse("/a/../b"), Err(PathError::DotSegment));
        assert_eq!(FsPath::parse("/a/"), Err(PathError::TrailingSlash));
        assert_eq!(FsPath::parse("/a\0b"), Err(PathError::Nul));
        assert_eq!(
            FsPath::parse(&format!("/{}", "x".repeat(256))),
            Err(PathError::SegmentTooLong)
        );
        let long = format!("/{}", vec!["y".repeat(200); 25].join("/"));
        assert_eq!(FsPath::parse(&long), Err(PathError::TooLong));
    }

    #[test]
    fn depth_limit_is_inclusive() {
        let at_limit = format!("/{}", vec!["a"; MAX_PATH_DEPTH].join("/"));
        let over = format!("/{}", vec!["a"; MAX_PATH_DEPTH + 1].join("/"));
        assert!(FsPath::parse(&at_limit).is_ok());
        assert_eq!(FsPath::parse(&over), Err(PathError::TooDeep));
        assert_eq!(FsPath::try_from(over), Err(PathError::TooDeep));
    }

    #[test]
    fn from_str_validates_like_parse() {
        assert_eq!("/a/b".parse::<FsPath>(), FsPath::parse("/a/b"));
        assert_eq!("a/b".parse::<FsPath>(), Err(PathError::NotAbsolute));
        assert_eq!("/a/../b".parse::<FsPath>(), FsPath::parse("/a/../b"));
    }

    #[test]
    fn decodes_url_tail_exactly_once() {
        assert_eq!(
            FsPath::from_url_tail("reports/q3%20final.md")
                .unwrap()
                .as_str(),
            "/reports/q3 final.md"
        );
        assert_eq!(
            FsPath::from_url_tail("a/100%2525").unwrap().as_str(),
            "/a/100%25"
        );
        assert_eq!(FsPath::from_url_tail("").unwrap(), FsPath::root());
        assert_eq!(
            FsPath::from_url_tail("a%2Fb"),
            Err(PathError::SlashInSegment)
        );
        assert_eq!(FsPath::from_url_tail("a/%FF"), Err(PathError::BadEncoding));
    }

    #[test]
    fn url_tail_round_trips_every_valid_path() {
        for raw in [
            "/",
            "/a",
            "/a b/c#d?e%f/ü.md",
            "/100%25",
            "/%2F",
            "/a+b",
            "/x[1]{2}|^`\"<>\\",
            "/tab\there",
        ] {
            let path = p(raw);
            assert_eq!(
                FsPath::from_url_tail(&path.to_url_tail()),
                Ok(path),
                "{raw}"
            );
        }
        assert_eq!(FsPath::root().to_url_tail(), "");
    }

    #[test]
    fn navigates_ancestors() {
        let path = p("/a/b/c.md");
        assert_eq!(path.name(), "c.md");
        assert_eq!(path.parent(), Some(p("/a/b")));
        assert_eq!(FsPath::root().parent(), None);
        assert_eq!(path.ancestors(), vec![p("/"), p("/a"), p("/a/b")]);
        assert_eq!(path.ancestors_and_self().last(), Some(&path));
        assert_eq!(p("/a").join("b").unwrap(), p("/a/b"));
        assert_eq!(FsPath::root().join("a").unwrap(), p("/a"));
        assert_eq!(FsPath::root().join("a/b"), Err(PathError::SlashInSegment));
    }

    #[test]
    fn joining_an_empty_name_is_an_empty_segment_for_every_base() {
        assert_eq!(FsPath::root().join(""), Err(PathError::EmptySegment));
        assert_eq!(p("/a").join(""), Err(PathError::EmptySegment));
    }

    #[test]
    fn computes_descendant_bounds() {
        assert_eq!(
            p("/a").descendant_bounds(),
            ("/a/".to_string(), "/a0".to_string())
        );
        assert_eq!(
            FsPath::root().descendant_bounds(),
            ("/".to_string(), "0".to_string())
        );
        assert_eq!(p("/a").child_prefix(), "/a/");
        assert_eq!(FsPath::root().child_prefix(), "/");
    }

    /// The server's subtree queries select `lo < path < hi` in byte order (`COLLATE "C"`), so
    /// the bounds must hold exactly the descendants, never the base itself.
    #[test]
    fn descendant_bounds_hold_exactly_the_descendants() {
        let candidates = [
            "/", "/0", "/a", "/a-", "/a.md", "/a/b", "/a/b/c", "/a0", "/ab", "/a b", "/a b/x",
            "/b", "/~",
        ];
        for base in ["/", "/a", "/a b"] {
            let base = p(base);
            let (lo, hi) = base.descendant_bounds();
            for raw in candidates {
                let inside = lo.as_str() < raw && raw < hi.as_str();
                let descendant = raw != base.as_str() && p(raw).is_same_or_descendant_of(&base);
                assert_eq!(inside, descendant, "{raw} under {base}");
            }
        }
    }

    #[test]
    fn rebases_and_compares_subtrees() {
        assert!(p("/a/b").is_same_or_descendant_of(&p("/a")));
        assert!(p("/a").is_same_or_descendant_of(&p("/a")));
        assert!(!p("/ab").is_same_or_descendant_of(&p("/a")));
        assert!(p("/x").is_same_or_descendant_of(&FsPath::root()));
        assert_eq!(p("/a/b/c").rebase(&p("/a"), &p("/z")), p("/z/b/c"));
        assert_eq!(p("/a").rebase(&p("/a"), &p("/z/y")), p("/z/y"));
    }

    #[test]
    fn rebases_onto_and_from_the_root() {
        let root = FsPath::root();
        // A link to `/`: the resolver rebases from the link onto the root.
        assert_eq!(p("/l/x").rebase(&p("/l"), &root), p("/x"));
        assert_eq!(p("/l").rebase(&p("/l"), &root), root);
        // A read-batch whose prefix resolves to `/`: rows are rebased from the root.
        assert_eq!(p("/a/b").rebase(&root, &p("/z")), p("/z/a/b"));
        assert_eq!(p("/a").rebase(&root, &root), p("/a"));
    }

    /// A path rebased from itself is the target, the root included: the root's rest is "/",
    /// which must not be appended to the target.
    #[test]
    fn the_root_rebased_from_itself_is_the_target() {
        let root = FsPath::root();
        assert_eq!(root.rebase(&root, &p("/z")), p("/z"));
        assert_eq!(root.try_rebase(&root, &p("/z")), Ok(p("/z")));
        assert_eq!(root.rebase(&root, &root), root);
        assert_eq!(p("/a").rebase(&p("/a"), &p("/z")), p("/z"));
    }

    #[test]
    fn joins_relative_paths() {
        assert_eq!(p("/a").join_relative("b/c.md"), Some(p("/a/b/c.md")));
        assert_eq!(FsPath::root().join_relative("b"), Some(p("/b")));
        assert_eq!(p("/a").join_relative(""), Some(p("/a")));
        assert_eq!(p("/a").join_relative("../b"), None);
        assert_eq!(p("/a").join_relative("b//c"), None);
    }
}
