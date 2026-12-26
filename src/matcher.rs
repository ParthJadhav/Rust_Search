use crate::{builder::Name, filter, SearchBuilder, SearchError, SearchTarget};
use globset::{Candidate, GlobBuilder, GlobSet, GlobSetBuilder};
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
    defer_file_exclusions: bool,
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
            .collect::<Result<Vec<_>, _>>()?;
        // Move at most one positive check ahead of a large set. Short lists
        // were cheap in the walk benchmarks. Even in large sets, globset can
        // check a blanket extension like **/*.rs before expensive patterns.
        let defer_file_exclusions = q.excludes.len() >= 16
            && q.legacy_ext.is_none()
            && endings.is_empty()
            && matches!(
                (&q.name, q.extensions.as_slice(), q.includes.as_slice()),
                (Some(Name::Literal(_)), [], []) | (None, [_], []) | (None, [], [_])
            )
            && !q.excludes.iter().any(|pattern| {
                let name = pattern.strip_prefix("**/").unwrap_or(pattern);
                matches!(name, "*" | "**") || name.starts_with("*.")
            });
        Ok(Self {
            defer_file_exclusions,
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
        let check_file = !kind.is_dir() && !q.excludes.is_empty();
        if check_file
            && !self.defer_file_exclusions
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
        let check_exclusions = check_file && self.defer_file_exclusions;
        if !self.includes.is_empty() || check_exclusions {
            // Resolve the root-relative path once when both sets need it.
            let candidate = Candidate::new(relative(entry));
            if !self.includes.is_empty() && !self.includes.is_match_candidate(&candidate) {
                return Ok(false);
            }
            if check_exclusions && self.exclusions.patterns.is_match_candidate(&candidate) {
                return Ok(false);
            }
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
mod tests {
    use super::{Matcher, SearchError};
    use crate::Search;

    fn many_exclusions() -> crate::SearchBuilder {
        (0..32).fold(Search::in_dir("."), |q, i| {
            q.exclude_glob(format!("**/*{i}*draft*"))
        })
    }

    #[test]
    fn cheap_exclusions_still_run_before_an_include() {
        let small = Search::in_dir(".").exclude_glob("a*").exclude_glob("b*");
        for query in [
            small,
            many_exclusions().exclude_glob("*.rs"),
            many_exclusions().exclude_glob("**/*.rs"),
        ] {
            let matcher = Matcher::new(&query.glob("tenant-*-*")).unwrap();
            assert!(!matcher.defer_file_exclusions);
        }
    }

    #[test]
    fn file_exclusions_can_short_circuit_alternative_lists() {
        let query = many_exclusions();
        let deferred = |q| Matcher::new(&q).unwrap().defer_file_exclusions;
        let include = query.clone().glob("src/*.rs");
        assert!(deferred(include.clone()));
        assert!(!deferred(include.glob("tests/*.rs")));
        assert!(deferred(query.clone().extensions(["rs"])));
        assert!(!deferred(query.extensions(["rs", "txt"])));
    }

    #[test]
    fn excluded_file_root_skips_metadata_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.rs");
        std::fs::write(&path, []).unwrap();
        let entry = ignore::Walk::new(&path).next().unwrap().unwrap();
        std::fs::remove_file(&path).unwrap();

        let query = many_exclusions()
            .location(&path)
            .extensions(["rs"])
            .max_file_size(10_u64);
        assert!(matches!(
            Matcher::new(&query).unwrap().matches(&entry),
            Err(SearchError::Metadata { .. })
        ));
        let excluded = Matcher::new(&query.exclude_glob("secret.*")).unwrap();
        assert!(!excluded.matches(&entry).unwrap());
    }
}
