use crate::{builder::Name, filter, SearchBuilder, SearchError, SearchTarget};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::DirEntry;
use regex::{Regex, RegexBuilder};
use std::{
    ffi::OsStr,
    path::{is_separator, Path},
    sync::{Arc, Mutex},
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
            includes: globs(q.includes.patterns(), q.insensitive)?,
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

pub struct Exclusions {
    dirs: Vec<std::path::PathBuf>,
    patterns: GlobSet,
}
impl Exclusions {
    fn new(q: &SearchBuilder) -> Result<Self, SearchError> {
        Ok(Self {
            dirs: q.excluded_dirs.clone(),
            patterns: globs(&q.excludes, q.insensitive)?,
        })
    }
    pub(crate) fn excludes(&self, path: &Path, relative: &Path, is_dir: bool) -> bool {
        (is_dir
            && self
                .dirs
                .iter()
                .any(|d| !d.as_os_str().is_empty() && path.ends_with(d)))
            || (!self.patterns.is_empty() && self.patterns.is_match(relative))
    }
}

#[derive(Default)]
struct IncludePatterns {
    patterns: Vec<String>,
    // Prefixes depend only on case mode and whether directories can be results.
    reach: Mutex<[Option<Arc<Reach>>; 4]>,
}

impl Clone for IncludePatterns {
    fn clone(&self) -> Self {
        Self {
            patterns: self.patterns.clone(),
            reach: Mutex::default(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Includes(Option<Arc<IncludePatterns>>);

impl Includes {
    fn patterns(&self) -> &[String] {
        self.0.as_ref().map_or(&[], |list| list.patterns.as_slice())
    }

    pub(crate) fn push(&mut self, pattern: String) {
        let list = Arc::make_mut(self.0.get_or_insert_with(Arc::default));
        list.patterns.push(pattern);
        list.reach = Mutex::default();
    }
}

/// The part of a tree where include globs can match, so a walk can skip the rest.
pub struct Reach {
    /// Child directories that match or contain the next component of a pattern.
    dirs: GlobSet,
    /// Directories below which a match can be anywhere.
    open: GlobSet,
    /// The most components in an `open` pattern.
    open_depth: usize,
    /// Depth of the deepest possible match, unless a pattern is unbounded.
    pub(crate) depth: Option<usize>,
}
impl Reach {
    /// `None` when a match can be anywhere. Expects patterns that compile.
    pub(crate) fn cached(q: &SearchBuilder) -> Option<Arc<Self>> {
        let list = q.includes.0.as_ref()?;
        let mode =
            usize::from(q.insensitive) * 2 + usize::from(q.target == Some(SearchTarget::Files));
        // Lock only during walk setup. Each worker uses the immutable result.
        let mut cache = list
            .reach
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache[mode].is_none() {
            cache[mode] = Self::compile(q).map(Arc::new);
        }
        cache[mode].clone()
    }

    fn compile(q: &SearchBuilder) -> Option<Self> {
        let (mut dirs, mut open) = (vec![], vec![]);
        let (mut open_depth, mut depth) = (0, Some(0));
        for pattern in q.includes.patterns() {
            let parts: Vec<_> = pattern.split(is_separator).collect();
            let known = parts
                .iter()
                .take(MAX_PARTS)
                .take_while(|part| is_single_component(part))
                .count();
            if known == 0 {
                return None;
            }
            dirs.extend((1..known).map(|n| parts[..n].join("/")));
            if known < parts.len() {
                open.push(parts[..known].join("/"));
                open_depth = open_depth.max(known);
                depth = None;
            } else {
                depth = depth.map(|depth| depth.max(known));
                if q.target != Some(SearchTarget::Files) {
                    dirs.push(pattern.clone());
                }
            }
        }
        // Leave the matching to globset so its rules for case, bytes and
        // alternates stay the same as for whole patterns. The extra globs can
        // exceed its size limit. Search everything then.
        let compile = |mut patterns: Vec<String>| {
            patterns.sort_unstable();
            patterns.dedup();
            globs(&patterns, q.insensitive).ok()
        };
        Some(Self {
            dirs: compile(dirs)?,
            open: compile(open)?,
            open_depth,
            depth,
        })
    }

    /// Whether a child directory can match or contain a match. Compares the
    /// start of the path instead of using `prefix/**`, because `**` does not
    /// match line breaks in names in old globset versions.
    pub(crate) fn allows(&self, relative: &Path, depth: usize) -> bool {
        self.dirs.is_match(relative)
            || (!self.open.is_empty()
                && relative
                    .ancestors()
                    .skip(depth.saturating_sub(self.open_depth))
                    .any(|dir| self.open.is_match(dir)))
    }
}

/// Bounds the prefixes compiled for one pattern.
const MAX_PARTS: usize = 16;

/// Whether this text between two separators of a valid glob matches within one
/// path component and means the same on its own. Conservative: classes match
/// `/` in some globset versions, a backslash can escape the separator, and
/// alternates can span separators. Old globset versions also see no extension
/// in names that end with a dot, which affects patterns that end with one.
fn is_single_component(part: &str) -> bool {
    !part.contains("**")
        && !part.contains(['[', '\\'])
        && !part.ends_with('.')
        && part.matches('{').count() == part.matches('}').count()
}

#[cfg(test)]
mod reach_tests {
    use super::*;

    #[test]
    fn derived_globs_compile_only_compatible_prefixes_once() {
        let files = crate::Search::in_dir(".").glob("src/*.rs");
        let a = Reach::cached(&files).unwrap();
        let b = Reach::cached(&files.clone().location("elsewhere")).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!a.allows(Path::new("SRC"), 1));
        let folded = Reach::cached(&files.clone().ignore_case()).unwrap();
        assert!(folded.allows(Path::new("SRC"), 1));
        let dirs = Reach::cached(&files.clone().directories()).unwrap();
        assert!(dirs.allows(Path::new("src/file.rs"), 2));
        assert!(!a.allows(Path::new("src/file.rs"), 2));
        let expanded = Reach::cached(&files.clone().glob("tests/*.rs")).unwrap();
        assert!(expanded.allows(Path::new("tests"), 1));
        assert!(!a.allows(Path::new("tests"), 1));
        let grown = Reach::cached(&files.glob("examples/*.rs")).unwrap();
        assert!(grown.allows(Path::new("examples"), 1));
    }
}
