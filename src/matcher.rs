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
    let compile = |pattern: &str| {
        RegexBuilder::new(pattern)
            .case_insensitive(insensitive)
            .build()
    };
    let pattern = |s: &str| {
        if exact {
            compile(&format!(r"\A(?:{s})\z"))
        } else {
            compile(s)
        }
    };
    let result = if legacy && exact {
        // The anchor group can accidentally balance unmatched parentheses.
        compile(text).and_then(|_| match pattern(text) {
            // A trailing `(?x)` comment swallows the closing anchor. End it with
            // a newline, but only here: outside extended mode it is a literal.
            Err(regex::Error::Syntax(_)) => pattern(&format!("{text}\n")),
            other => other,
        })
    } else {
        pattern(text)
    };
    match result {
        Err(regex::Error::Syntax(_)) if legacy => Ok(pattern(&regex::escape(text))?),
        other => Ok(other?),
    }
}

struct ExtensionList {
    values: Vec<String>,
    insensitive: Mutex<Option<Arc<Regex>>>,
}

// Replacing the list also replaces its cache. Clones share both until then.
#[derive(Clone, Default)]
pub struct Extensions(Option<Arc<ExtensionList>>);

impl Extensions {
    pub(crate) fn new(values: Vec<String>) -> Self {
        Self((!values.is_empty()).then(|| {
            Arc::new(ExtensionList {
                values,
                insensitive: Mutex::default(),
            })
        }))
    }

    const fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    fn iter(&self) -> std::slice::Iter<'_, String> {
        self.0
            .as_ref()
            .map_or_else(|| [].iter(), |list| list.values.iter())
    }

    fn insensitive_regex(&self) -> Result<Option<Arc<Regex>>, SearchError> {
        let Some(list) = &self.0 else {
            return Ok(None);
        };
        // Serialize compilation only. Matching never takes this lock.
        let mut cached = list
            .insensitive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cached.is_none() {
            let pattern = list
                .values
                .iter()
                .map(|s| regex::escape(s))
                .collect::<Vec<_>>()
                .join("|");
            *cached = Some(Arc::new(expression(&pattern, true, true, false)?));
        }
        Ok(cached.clone())
    }
}

pub struct Matcher {
    query: SearchBuilder,
    name: Option<Regex>,
    extension: Option<Arc<Regex>>,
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
            Some(Arc::new(expression(s, q.insensitive, true, true)?))
        } else if q.insensitive {
            q.extensions.insensitive_regex()?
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
        // filter_entry admits every root and file. Check them here so a supplied
        // root obeys the same globs as a child. A directory root is only omitted
        // from results. `exclude_dir` does not apply to it, so pass false.
        if (entry.depth() == 0 || !kind.is_dir())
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

#[cfg(test)]
mod extension_tests {
    use super::{Arc, Matcher, SearchBuilder};

    #[test]
    fn clones_share_the_compiled_extension_regex() {
        let query = SearchBuilder::default()
            .ignore_case()
            .extensions(["rs", "toml"]);
        let other = query.clone();
        let compile = |q: SearchBuilder| Matcher::new(&q).unwrap().extension.unwrap();
        let worker = std::thread::spawn(move || compile(other));
        let first = compile(query);
        assert!(Arc::ptr_eq(&first, &worker.join().unwrap()));
    }
}
