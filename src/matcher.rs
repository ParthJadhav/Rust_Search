use crate::{builder::Name, filter, SearchBuilder, SearchError, SearchTarget};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::DirEntry;
use regex::{Regex, RegexBuilder};
use std::{
    collections::hash_map::DefaultHasher,
    ffi::OsStr,
    hash::{Hash, Hasher},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

/// Strip exactly the components below the root that produced this entry.
/// Choosing a root by prefix is ambiguous when roots overlap.
pub fn relative(entry: &DirEntry) -> &Path {
    let path = entry.path();
    if entry.depth() == 0 {
        return path.file_name().map_or(path, Path::new);
    }
    let mut parts = path.components();
    for _ in 0..parts.clone().count().saturating_sub(entry.depth()) {
        parts.next();
    }
    parts.as_path()
}

fn globs(patterns: &[String], insensitive: bool) -> Result<GlobSet, SearchError> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .case_insensitive(insensitive)
                .build()?,
        );
    }
    Ok(set.build()?)
}

fn expression(
    text: &str,
    insensitive: bool,
    exact: bool,
    legacy: bool,
) -> Result<Regex, SearchError> {
    let compile = |s: &str| {
        let pattern = if exact {
            format!(r"\A(?:{s})\z")
        } else {
            s.to_owned()
        };
        RegexBuilder::new(&pattern)
            .case_insensitive(insensitive)
            .build()
    };
    match compile(text) {
        Err(regex::Error::Syntax(_)) if legacy => Ok(compile(&regex::escape(text))?),
        other => Ok(other?),
    }
}

pub struct Matcher {
    query: SearchBuilder,
    name: Option<Regex>,
    extension: Option<Regex>,
    /// One per multi-part extension such as `tar.gz`, capturing the stem.
    endings: Vec<Regex>,
    includes: GlobSet,
    pub(crate) exclusions: Arc<Exclusions>,
    pub(crate) now: SystemTime,
    pub(crate) pruned_directories: bool,
}

impl Matcher {
    pub(crate) fn new(q: &SearchBuilder) -> Result<Self, SearchError> {
        let name = match &q.name {
            None => None,
            Some(Name::Literal(s)) => Some(expression(
                &regex::escape(s),
                q.insensitive,
                q.strict,
                false,
            )?),
            Some(Name::Legacy(s)) => Some(expression(s, q.insensitive, q.strict, true)?),
            Some(Name::Regex(s)) => Some(expression(s, q.insensitive, false, false)?),
        };
        let extension = if let Some(s) = &q.legacy_ext {
            Some(expression(s, q.insensitive, true, true)?)
        } else if q.insensitive && !q.extensions.is_empty() {
            let pattern = q
                .extensions
                .iter()
                .map(|s| regex::escape(s))
                .collect::<Vec<_>>()
                .join("|");
            Some(expression(&pattern, true, true, false)?)
        } else {
            None
        };
        let endings = q
            .extensions
            .iter()
            .filter(|s| s.contains('.'))
            .map(|s| {
                let pattern = format!(r"(?s)(.+)\.{}", regex::escape(s));
                expression(&pattern, q.insensitive, true, false)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            query: q.clone(),
            name,
            extension,
            endings,
            includes: globs(&q.includes, q.insensitive)?,
            exclusions: Arc::new(Exclusions::new(q)?),
            now: SystemTime::now(),
            pruned_directories: false,
        })
    }

    pub(crate) fn matches(&self, entry: &DirEntry) -> Result<bool, SearchError> {
        let q = &self.query;
        let Some(kind) = entry.file_type() else {
            return Ok(false);
        };
        // The serial walker reports a symlinked directory root as a symlink. The
        // parallel one reports it as a directory. Omit the root in both cases.
        if entry.depth() < q.min_depth
            || (entry.depth() == 0
                && q.target.is_some()
                && (kind.is_dir() || (kind.is_symlink() && entry.path().is_dir())))
        {
            return Ok(false);
        }
        match q.target {
            Some(SearchTarget::Files) if !kind.is_file() => return Ok(false),
            Some(SearchTarget::Directories) if !kind.is_dir() => return Ok(false),
            Some(SearchTarget::FilesAndDirectories)
                if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) =>
            {
                return Ok(false)
            }
            _ => {}
        }
        let path = entry.path();
        // The walker can bypass filter_entry for explicit roots. Check every
        // file here so a supplied filename obeys the same rules as a child.
        if !kind.is_dir()
            && !q.excludes.is_empty()
            && self.exclusions.excludes(path, relative(entry), false)
        {
            return Ok(false);
        }
        let ext = self.extension.is_some() || !q.extensions.is_empty();
        let single = path.extension().map_or(false, |s| {
            self.extension.as_ref().map_or_else(
                || q.extensions.iter().any(|e| s == e.as_str()),
                |re| re.is_match(&s.to_string_lossy()),
            )
        });
        let file_name = path.file_name().map(OsStr::to_string_lossy);
        let stems: Vec<&str> = self
            .endings
            .iter()
            .filter_map(|re| re.captures(file_name.as_deref()?)?.get(1))
            .map(|stem| stem.as_str())
            .collect();
        if ext && !single && stems.is_empty() {
            return Ok(false);
        }
        if let Some(re) = &self.name {
            let legacy = matches!(q.name, Some(Name::Legacy(_)));
            let stem = ext && (legacy || (q.strict && matches!(q.name, Some(Name::Literal(_)))));
            let name_matches = if stem {
                // Each ending that matched leaves its own stem.
                stems.iter().any(|s| re.is_match(s))
                    || (single
                        && path
                            .file_stem()
                            .map_or(false, |s| re.is_match(&s.to_string_lossy())))
            } else {
                file_name.as_deref().map_or(false, |s| re.is_match(s))
            };
            let stem_matches = legacy
                && q.strict
                && !ext
                && path
                    .file_stem()
                    .map_or(false, |s| re.is_match(&s.to_string_lossy()));
            if !(name_matches || stem_matches) {
                return Ok(false);
            }
        }
        if !self.includes.is_empty() && !self.includes.is_match(relative(entry)) {
            return Ok(false);
        }
        // Pruning already ran the custom predicates on child directories.
        let skip_custom = self.pruned_directories && kind.is_dir() && entry.depth() > 0;
        filter::matches_all(entry, q, self.now, skip_custom)
    }
}

// Distinguish project/src/build rules without hashing an arbitrarily long
// path. A longer suffix still gets checked in full after a key match.
fn trailing_names(path: &Path) -> impl Iterator<Item = &OsStr> {
    path.components()
        .rev()
        .take(8)
        .map_while(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
}

pub struct Exclusions {
    dirs: Vec<PathBuf>,
    scoped: Vec<(u64, PathBuf)>,
    // Entry i indicates whether any key uses i + 1 trailing names.
    depths: Vec<bool>,
    patterns: GlobSet,
}
impl Exclusions {
    fn new(q: &SearchBuilder) -> Result<Self, SearchError> {
        let mut dirs = Vec::new();
        let mut scoped = Vec::new();
        let mut depths = Vec::new();
        for dir in &q.excluded_dirs {
            if dir.as_os_str().is_empty() {
                continue;
            }
            // Scan short lists directly to avoid index setup and lookup costs.
            if q.excluded_dirs.len() >= 8 {
                let mut hash = DefaultHasher::new();
                let mut depth = 0;
                for name in trailing_names(dir) {
                    name.hash(&mut hash);
                    depth += 1;
                }
                if depth >= 2 {
                    if depth > depths.len() {
                        depths.resize(depth, false);
                    }
                    depths[depth - 1] = true;
                    scoped.push((hash.finish(), dir.clone()));
                    continue;
                }
            }
            dirs.push(dir.clone());
        }
        scoped.sort_unstable_by_key(|(key, _)| *key);
        Ok(Self {
            dirs,
            scoped,
            depths,
            patterns: globs(&q.excludes, q.insensitive)?,
        })
    }

    fn excludes_dir(&self, path: &Path) -> bool {
        if self.dirs.iter().any(|dir| path.ends_with(dir)) {
            return true;
        }
        if self.scoped.is_empty() {
            return false;
        }
        // Stop at the longest indexed key and only probe lengths in use.
        let mut hash = DefaultHasher::new();
        for (&probe, name) in self.depths.iter().zip(trailing_names(path)) {
            name.hash(&mut hash);
            if probe && self.matches_key(hash.finish(), path) {
                return true;
            }
        }
        false
    }

    fn matches_key(&self, key: u64, path: &Path) -> bool {
        // A shared ending or hash collision is only a candidate.
        let first = self.scoped.partition_point(|&(k, _)| k < key);
        self.scoped[first..]
            .iter()
            .take_while(|(k, _)| *k == key)
            .any(|(_, dir)| path.ends_with(dir))
    }

    pub(crate) fn excludes(&self, path: &Path, relative: &Path, is_dir: bool) -> bool {
        (is_dir && self.excludes_dir(path))
            || (!self.patterns.is_empty() && self.patterns.is_match(relative))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_suffixes_agree_with_path_ends_with() {
        let paths = [
            "",
            ".",
            "..",
            "build",
            "a/build",
            "a//./build/",
            "a/../build",
            "./a/build",
            "../a/build",
            "x/a/build",
            "x//./a/./build/",
            "z/../x/a/build",
            "z/x/a/build",
            "x/a/b/c/d/e/f/g/build",
            "y/a/b/c/d/e/f/g/build",
            "/x/a/build",
            "y/a/build",
            r"C:\x\a\build",
            r"C:/x/a/build",
            r"D:\x\a\build",
            r"\\server\share\a\build",
            r"\\?\C:\x\a\build",
        ];
        for suffix in paths {
            let q = crate::Search::in_dir(".")
                .exclude_dirs((0..16).map(|i| format!("unused-{i}/build")))
                .exclude_dir(suffix);
            let exclusions = Exclusions::new(&q).unwrap();
            for path in paths.map(Path::new) {
                assert_eq!(
                    exclusions.excludes_dir(path),
                    !suffix.is_empty() && path.ends_with(suffix),
                    "{path:?} against {suffix:?}"
                );
            }
        }
    }

    #[test]
    fn scoped_rules_bound_the_work_for_unrelated_deep_paths() {
        let prefix = "unrelated/".repeat(4096);
        let q = crate::Search::in_dir(".")
            .exclude_dirs((0..16).map(|i| format!("{prefix}project-{i}/src/build")))
            .exclude_dir("other/build")
            .exclude_dir("root/src/build");
        let exclusions = Exclusions::new(&q).unwrap();
        assert_eq!(exclusions.depths.len(), 8);
        assert!(!exclusions.excludes_dir(Path::new(&format!("{prefix}missing/src/build"))));
        assert!(exclusions.excludes_dir(Path::new(&format!("{prefix}project-3/src/build"))));
        assert!(exclusions.excludes_dir(Path::new("dir/other/build")));
        assert!(exclusions.excludes_dir(Path::new("dir/root/src/build")));
    }

    #[cfg(unix)]
    #[test]
    fn indexed_suffixes_preserve_non_utf8_components() {
        use std::os::unix::ffi::OsStrExt;

        let q = crate::Search::in_dir(".")
            .exclude_dirs((0..16).map(|i| format!("unused-{i}/build")))
            .exclude_dir(OsStr::from_bytes(b"p\xfd/a\xfe/b\xff"));
        let exclusions = Exclusions::new(&q).unwrap();
        let matches = |bytes: &[u8]| exclusions.excludes_dir(Path::new(OsStr::from_bytes(bytes)));
        assert!(matches(b"root/p\xfd/a\xfe/b\xff"));
        assert!(!matches(b"root/p\xfe/a\xfe/b\xff"));
        assert!(!matches(b"root/p\xfd/a\xff/b\xff"));
        assert!(!matches(b"root/p\xfd/a\xfe/b\xfe"));
    }
}
