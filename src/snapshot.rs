use crate::{CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    path::{Component, Path, PathBuf},
};

struct Candidate {
    path: PathBuf,
    text: String,
}

// Use the walker's lexical definition of identity. Canonicalization would
// also collapse symlink aliases and would fail for paths removed mid-scan.
fn absolute(path: &Path) -> Result<PathBuf, SearchError> {
    crate::utils::absolute(path).map_err(|source| SearchError::Resolve {
        path: path.to_owned(),
        source,
    })
}

struct Roots<'a> {
    ordered: &'a [(&'a Path, PathBuf)],
    by_path: HashMap<&'a Path, usize>,
    depths: Vec<bool>,
}

impl<'a> Roots<'a> {
    fn new(ordered: &'a [(&'a Path, PathBuf)]) -> Self {
        Self {
            ordered,
            by_path: HashMap::new(),
            depths: Vec::new(),
        }
    }

    fn build_index(&mut self) {
        self.by_path.reserve(self.ordered.len());
        for (i, (_, prefix)) in self.ordered.iter().enumerate() {
            self.by_path.entry(prefix.as_path()).or_insert(i);
            let depth = prefix.components().count();
            if depth >= self.depths.len() {
                self.depths.resize(depth + 1, false);
            }
            self.depths[depth] = true;
        }
    }

    fn containing<'p>(&mut self, key: &'p Path) -> Option<(&'a Path, &'p Path)> {
        let matching = |(root, prefix): &(&'a Path, PathBuf)| {
            let suffix = key.strip_prefix(prefix).ok()?;
            (!suffix.components().any(|part| part == Component::ParentDir))
                .then_some((*root, suffix))
        };
        if self.ordered.len() < 16 {
            return self.ordered.iter().find_map(matching);
        }
        // A common parent listed first can settle every hit without hashing.
        if let Some(found) = self.ordered.first().and_then(matching) {
            return Some(found);
        }

        if self.by_path.is_empty() {
            self.build_index();
        }

        // Only hash ancestors at configured depths, even for very deep files.
        // The earliest configured root wins, not necessarily the nearest one.
        let mut parts = key.components();
        let mut best = self.ordered.len();
        for depth in (0..=parts.clone().count()).rev() {
            if self.depths.get(depth) == Some(&true) {
                if let Some(&i) = self.by_path.get(parts.as_path()) {
                    best = best.min(i);
                }
            }
            // A root may end in .., but the suffix must never cross it.
            if parts.next_back() == Some(Component::ParentDir) {
                break;
            }
        }
        let (root, prefix) = self.ordered.get(best)?;
        Some((*root, key.strip_prefix(prefix).ok()?))
    }
}

impl Candidate {
    fn new(mut path: PathBuf, roots: &mut Roots<'_>) -> Result<Self, SearchError> {
        // For a single root, entries already have the configured spelling.
        let normalized = (roots.ordered.len() > 1)
            .then(|| absolute(&path))
            .transpose()?;
        let key = normalized.as_deref().unwrap_or(&path);
        let mut text = None;
        if let Some((root, suffix)) = roots.containing(key) {
            if suffix.as_os_str().is_empty() {
                // Explicit file root, possibly also found under a parent.
                path = root.to_path_buf();
            } else {
                text = Some(suffix.to_string_lossy().into_owned());
                if normalized.is_some() {
                    path = root.join(suffix);
                }
            }
        }
        let text = text.unwrap_or_else(|| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        });
        #[cfg(windows)]
        let text = text.replace('\\', "/");
        Ok(Self { path, text })
    }
}

/// An in-memory set of paths for repeated fuzzy queries. Requires the `fuzzy`
/// feature. Filesystem changes become visible only after [`Self::refresh`].
///
/// For overlapping roots, the first containing root determines both the
/// searchable relative text and the spelling of the returned path.
pub struct Snapshot {
    query: SearchBuilder,
    rows: Vec<Candidate>,
}

impl SearchBuilder {
    /// Scan once to prepare a reusable fuzzy search. Requires the `fuzzy` feature.
    ///
    /// # Errors
    /// Fails on the first search error or if `limit` is set. Truncating the
    /// walk first would let a good match disappear before ranking.
    pub fn snapshot(&self) -> Result<Snapshot, SearchError> {
        self.snapshot_cancellable(&CancellationToken::default())
    }

    /// As [`Self::snapshot`], with cooperative cancellation during scanning.
    /// Use a fresh token for each scan.
    ///
    /// # Errors
    /// Returns a search error or [`SearchError::Cancelled`] instead of a partial index.
    pub fn snapshot_cancellable(&self, token: &CancellationToken) -> Result<Snapshot, SearchError> {
        if self.limit.is_some() {
            return Err(SearchError::InvalidOptions(
                "remove limit before building a snapshot and pass k to top_k",
            ));
        }
        let walk = crate::Walk::with_token(self, self.threads.unwrap_or(1), false, token.clone())?;
        let roots = std::iter::once(&self.root)
            .chain(&self.extra)
            .map(|root| {
                let normalized = if self.extra.is_empty() {
                    root.clone()
                } else {
                    absolute(root)?
                };
                Ok((root.as_path(), normalized))
            })
            .collect::<Result<Vec<_>, SearchError>>()?;
        let mut roots = Roots::new(&roots);
        let mut rows = walk
            .map(|entry| Candidate::new(entry?.into_path(), &mut roots))
            .collect::<Result<Vec<_>, _>>()?;
        // Resolve the result spelling before sorting, since the row index
        // breaks score ties and also determines empty-query order.
        rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        if token.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok(Snapshot {
            query: self.clone(),
            rows,
        })
    }
}

impl Snapshot {
    /// Number of searchable paths.
    #[rustversion::attr(since(1.87), const)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    /// True when the scan yielded no paths.
    #[rustversion::attr(since(1.87), const)]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Repeat the original query. The old snapshot survives a failed refresh.
    ///
    /// # Errors
    /// Returns the first failure from [`SearchBuilder::snapshot`].
    pub fn refresh(&mut self) -> Result<(), SearchError> {
        self.refresh_cancellable(&CancellationToken::default())
    }

    /// Refresh using a fresh cancellation token. Failure keeps the old snapshot.
    ///
    /// # Errors
    /// Returns the first failure from [`SearchBuilder::snapshot_cancellable`].
    pub fn refresh_cancellable(&mut self, token: &CancellationToken) -> Result<(), SearchError> {
        *self = self.query.snapshot_cancellable(token)?;
        Ok(())
    }

    /// Rank relative paths by fuzzy subsequence match. Matching ignores case.
    /// Exact ASCII-case-insensitive filenames and stems get priority. Ties
    /// use shorter relative text, then ascending native path. Empty input
    /// returns the first `k` paths in native order.
    pub fn top_k(&self, query: &str, k: usize) -> Vec<&Path> {
        self.session().top_k(query, k)
    }

    /// Start a sequence of related edits. Each session has independent state.
    pub fn session(&self) -> Session<'_> {
        Session {
            snapshot: self,
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            previous: String::new(),
            matched: Vec::new(),
        }
    }
}

/// Stateful fuzzy matching. Extending an ASCII query only scores paths that
/// survived the previous query. Deleting or replacing text starts a fresh pass.
pub struct Session<'a> {
    snapshot: &'a Snapshot,
    matcher: Matcher,
    previous: String,
    matched: Vec<usize>,
}

impl<'a> Session<'a> {
    /// Return up to `k` best paths across the whole snapshot.
    pub fn top_k(&mut self, query: &str, k: usize) -> Vec<&'a Path> {
        self.rank(query, k, None).unwrap_or_default()
    }

    /// Rank while checking a token that can be signalled from another thread.
    ///
    /// # Errors
    /// Returns [`SearchError::Cancelled`] without committing partial results.
    pub fn top_k_cancellable(
        &mut self,
        query: &str,
        k: usize,
        token: &CancellationToken,
    ) -> Result<Vec<&'a Path>, SearchError> {
        self.rank(query, k, Some(token))
    }

    fn rank(
        &mut self,
        query: &str,
        k: usize,
        token: Option<&CancellationToken>,
    ) -> Result<Vec<&'a Path>, SearchError> {
        let cancelled = || token.map_or(false, CancellationToken::is_cancelled);
        if cancelled() {
            return Err(SearchError::Cancelled);
        }
        let rows = &self.snapshot.rows;
        if query.is_empty() || k == 0 {
            self.previous.clear();
            self.matched.clear();
            return Ok(rows.iter().take(k).map(|row| row.path.as_path()).collect());
        }
        let refine =
            !self.previous.is_empty() && query.is_ascii() && query.starts_with(&self.previous);
        let count = if refine {
            self.matched.len()
        } else {
            rows.len()
        };
        let mut matched = Vec::new();
        let mut best = BinaryHeap::new();
        let atom = Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );
        let mut buf = Vec::new();
        for pos in 0..count {
            if cancelled() {
                return Err(SearchError::Cancelled);
            }
            let i = if refine { self.matched[pos] } else { pos };
            let row = &rows[i];
            let Some(score) = atom.score(Utf32Str::new(&row.text, &mut buf), &mut self.matcher)
            else {
                continue;
            };
            matched.push(i);
            let exact =
                |s: &std::ffi::OsStr| s.to_str().map_or(false, |s| s.eq_ignore_ascii_case(query));
            let key = (
                !row.path.file_name().map_or(false, exact),
                !row.path.file_stem().map_or(false, exact),
                Reverse(score),
                row.text.len(),
                i,
            );
            if best.len() < k {
                best.push(key);
            } else if let Some(mut worst) = best.peek_mut() {
                if key < *worst {
                    *worst = key;
                }
            }
        }
        if cancelled() {
            return Err(SearchError::Cancelled);
        }
        query.clone_into(&mut self.previous);
        self.matched = matched;
        Ok(best
            .into_sorted_vec()
            .into_iter()
            .map(|key| rows[key.4].path.as_path())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_roots_match_ordered_scan() {
        let mut paths = [
            "project/./src",
            "project/src",
            "project",
            "project/src/lib.rs",
            "project/src/..",
            "project/src/../tests",
        ];
        for _ in 0..paths.len() {
            let mut roots: Vec<_> = paths
                .iter()
                .map(|path| (Path::new(path), PathBuf::from(path)))
                .collect();
            roots.resize(32, (Path::new("other"), PathBuf::from("other")));
            let mut scan = Roots::new(&roots[..paths.len()]);
            let mut index = Roots::new(&roots);
            assert!(index.containing(Path::new(paths[0])).is_some());
            assert!(index.by_path.is_empty());
            for path in [
                "project/src/lib.rs",
                "project/src/./nested/mod.rs",
                "project/src/../tests/case.rs",
                "project/src/../file.rs",
                "project/../unrelated.rs",
                "project-copy/src/lib.rs",
            ] {
                // Path equality alone would miss changes to the spelling.
                let spelling = |(root, suffix): (&Path, &Path)| {
                    (root.as_os_str().to_owned(), suffix.as_os_str().to_owned())
                };
                assert_eq!(
                    index.containing(Path::new(path)).map(spelling),
                    scan.containing(Path::new(path)).map(spelling),
                    "{paths:?} with {path}"
                );
            }
            assert!(!index.by_path.is_empty());
            paths.rotate_left(1);
        }
    }
}
