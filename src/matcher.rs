use crate::{builder::Name, filter, SearchBuilder, SearchError, SearchTarget};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::DirEntry;
use regex::{Regex, RegexBuilder};
use std::{ffi::OsStr, path::Path, sync::Arc, time::SystemTime};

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

#[cfg(unix)]
#[test]
fn indexed_directory_names_preserve_raw_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let skip = OsStr::from_bytes(b"dir\xfe");
    let keep = OsStr::from_bytes(b"dir\xff");
    let query = crate::Search::in_dir(".")
        .exclude_dirs((0..16).map(|i| i.to_string()))
        .exclude_dir(skip);
    let exclusions = Exclusions::new(&query).unwrap();
    assert!(exclusions.excludes_dir(&Path::new("src").join(skip)));
    assert!(!exclusions.excludes_dir(&Path::new("src").join(keep)));
}

pub struct Exclusions {
    names: std::collections::HashSet<std::ffi::OsString>,
    suffixes: Vec<std::path::PathBuf>,
    patterns: GlobSet,
}
impl Exclusions {
    fn new(q: &SearchBuilder) -> Result<Self, SearchError> {
        use std::path::Component;

        let mut exclusions = Self {
            names: std::collections::HashSet::new(),
            suffixes: Vec::new(),
            patterns: globs(&q.excludes, q.insensitive)?,
        };
        for dir in &q.excluded_dirs {
            if dir.as_os_str().is_empty() {
                continue;
            }
            // Avoid building a hash table for short lists. Only a single
            // normal component makes ends_with equivalent to file_name.
            if q.excluded_dirs.len() >= 8 {
                let mut parts = dir.components();
                if let (Some(Component::Normal(name)), None) = (parts.next(), parts.next()) {
                    exclusions.names.insert(name.to_owned());
                    continue;
                }
            }
            exclusions.suffixes.push(dir.clone());
        }
        Ok(exclusions)
    }

    fn excludes_dir(&self, path: &Path) -> bool {
        (!self.names.is_empty() && path.file_name().map_or(false, |n| self.names.contains(n)))
            || self.suffixes.iter().any(|d| path.ends_with(d))
    }

    pub(crate) fn excludes(&self, path: &Path, relative: &Path, is_dir: bool) -> bool {
        (is_dir && self.excludes_dir(path))
            || (!self.patterns.is_empty() && self.patterns.is_match(relative))
    }
}
