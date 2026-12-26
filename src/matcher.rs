use crate::{builder::Name, filter, SearchBuilder, SearchError, SearchTarget};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::DirEntry;
use regex::{Regex, RegexBuilder};
use std::{
    ffi::OsStr,
    path::Path,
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

type CompiledGlobs = Result<Arc<GlobSet>, globset::Error>;

#[derive(Default)]
struct GlobPatterns {
    patterns: Vec<String>,
    // Only ignore_case affects compilation. Lock during setup, never while matching.
    compiled: Mutex<[Option<CompiledGlobs>; 2]>,
}

// Arc::make_mut detaches a shared list only when appending a pattern.
impl Clone for GlobPatterns {
    fn clone(&self) -> Self {
        Self {
            patterns: self.patterns.clone(),
            compiled: Mutex::default(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Globs(Option<Arc<GlobPatterns>>);

impl Globs {
    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn push(&mut self, pattern: String) {
        let list = Arc::make_mut(self.0.get_or_insert_with(Arc::default));
        list.patterns.push(pattern);
        list.compiled = Mutex::default();
    }

    fn compile(&self, insensitive: bool) -> Result<Option<Arc<GlobSet>>, globset::Error> {
        let Some(list) = &self.0 else {
            return Ok(None);
        };
        let mut compiled = list
            .compiled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        compiled[usize::from(insensitive)]
            .get_or_insert_with(|| globs(&list.patterns, insensitive).map(Arc::new))
            .clone()
            .map(Some)
    }
}

fn globs(patterns: &[String], insensitive: bool) -> Result<GlobSet, globset::Error> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .case_insensitive(insensitive)
                .build()?,
        );
    }
    set.build()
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
    includes: Option<Arc<GlobSet>>,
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
            includes: q.includes.compile(q.insensitive)?,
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
        if self
            .includes
            .as_ref()
            .map_or(false, |set| !set.is_match(relative(entry)))
        {
            return Ok(false);
        }
        // Pruning already ran the custom predicates on child directories.
        let skip_custom = self.pruned_directories && kind.is_dir() && entry.depth() > 0;
        filter::matches_all(entry, q, self.now, skip_custom)
    }
}

pub struct Exclusions {
    dirs: Vec<std::path::PathBuf>,
    patterns: Option<Arc<GlobSet>>,
}
impl Exclusions {
    fn new(q: &SearchBuilder) -> Result<Self, SearchError> {
        Ok(Self {
            dirs: q.excluded_dirs.clone(),
            patterns: q.excludes.compile(q.insensitive)?,
        })
    }
    pub(crate) fn excludes(&self, path: &Path, relative: &Path, is_dir: bool) -> bool {
        (is_dir
            && self
                .dirs
                .iter()
                .any(|d| !d.as_os_str().is_empty() && path.ends_with(d)))
            || self
                .patterns
                .as_ref()
                .map_or(false, |set| set.is_match(relative))
    }
}

#[cfg(test)]
mod glob_tests {
    use super::{Arc, Matcher, SearchBuilder};
    use crate::Search;

    #[test]
    fn compiled_globs_are_shared_only_for_the_same_list_and_case() {
        let query = || Search::in_dir(".").glob("*.rs").exclude_glob("skip*");
        let sets = |q: &SearchBuilder| {
            let m = Matcher::new(q).unwrap();
            (m.includes.unwrap(), m.exclusions.patterns.clone().unwrap())
        };
        let original = query();
        let copy = original.clone();
        let (include, exclude) = sets(&original);
        let (i, e) = sets(&copy);
        assert!(Arc::ptr_eq(&include, &i) && Arc::ptr_eq(&exclude, &e));
        for other in [query(), copy.clone().ignore_case()] {
            let (i, e) = sets(&other);
            assert!(!Arc::ptr_eq(&include, &i) && !Arc::ptr_eq(&exclude, &e));
        }
        let (i, e) = sets(&copy.glob("*.md"));
        assert!(!Arc::ptr_eq(&include, &i) && Arc::ptr_eq(&exclude, &e));
        let (i, e) = sets(&original.exclude_glob("test*"));
        assert!(Arc::ptr_eq(&include, &i) && !Arc::ptr_eq(&exclude, &e));
    }
}
