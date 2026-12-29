use crate::{CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    chars::{normalize, to_lower_case},
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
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

impl Candidate {
    fn new(mut path: PathBuf, roots: &[(&Path, PathBuf)]) -> Result<Self, SearchError> {
        // For a single root, entries already have the configured spelling.
        let normalized = (roots.len() > 1).then(|| absolute(&path)).transpose()?;
        let key = normalized.as_deref().unwrap_or(&path);
        let mut text = None;
        for (root, prefix) in roots {
            let Ok(suffix) = key.strip_prefix(prefix) else {
                continue;
            };
            // `/a/../b` starts with `/a` lexically but is not inside it.
            if suffix.components().any(|part| part == Component::ParentDir) {
                continue;
            }
            if suffix.as_os_str().is_empty() {
                // Explicit file root, possibly also found under a parent.
                path = root.to_path_buf();
            } else {
                text = Some(suffix.to_string_lossy().into_owned());
                if normalized.is_some() {
                    path = root.join(suffix);
                }
            }
            break;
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
        let mut rows = walk
            .map(|entry| Candidate::new(entry?.into_path(), &roots))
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
            previous: None,
            matched: Vec::new(),
        }
    }
}

// Compare the actual folded grapheme heads. Appending non-ASCII text can
// change earlier units (e.g. CRLF), and a Unicode needle cannot match an
// ASCII haystack even when all its grapheme heads happen to be ASCII.
fn can_refine(previous: Utf32Str<'_>, next: Utf32Str<'_>) -> bool {
    match (previous, next) {
        (Utf32Str::Ascii(prefix), Utf32Str::Ascii(text)) => text.starts_with(prefix),
        (Utf32Str::Unicode(_), Utf32Str::Ascii(_)) => false,
        (_, Utf32Str::Unicode(_)) => {
            // Keep Smart normalization on for both atoms. With it off,
            // Nucleo's matrix and exact/greedy paths can fold lowercase
            // letters differently (e.g. final sigma). With it on and a
            // stable needle, all three require the same subsequence.
            next.chars().take(previous.len()).eq(previous.chars())
                && next
                    .chars()
                    .all(|c| normalize(c) == c && to_lower_case(c) == c)
        }
    }
}

/// Stateful fuzzy matching. Extending a query scores only the surviving
/// paths when the matcher can reuse the previous prefix. Edits that can
/// bring back rejected paths start a fresh pass.
pub struct Session<'a> {
    snapshot: &'a Snapshot,
    matcher: Matcher,
    previous: Option<Atom>,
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
            self.previous = None;
            self.matched.clear();
            return Ok(rows.iter().take(k).map(|row| row.path.as_path()).collect());
        }
        let atom = Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );
        let refine = self.previous.as_ref().map_or(false, |previous| {
            can_refine(previous.needle_text(), atom.needle_text())
        });
        let count = if refine {
            self.matched.len()
        } else {
            rows.len()
        };
        let mut matched = Vec::new();
        let mut best = BinaryHeap::new();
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
        // When every row matched, walking the rows directly is cheaper.
        self.previous = (matched.len() < rows.len()).then_some(atom);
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

    // Use in-memory rows so filesystem normalization and path length limits
    // don't change the text presented to the matcher.
    fn snapshot(texts: impl IntoIterator<Item = String>) -> Snapshot {
        let mut rows: Vec<_> = texts
            .into_iter()
            .map(|text| Candidate {
                path: PathBuf::from(&text),
                text,
            })
            .collect();
        rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Snapshot {
            query: crate::Search::in_dir("."),
            rows,
        }
    }

    #[test]
    fn unicode_edits_match_fresh_rankings() {
        #[rustfmt::skip]
        let parts = [
            "a", "A", "é", "e", "\u{301}", "e\u{301}", "Σ", "ς", "σ", "ß", "ẞ", "\u{212a}", "k",
            "請", "求書", "👩", "\u{200d}💻", "👩‍💻", "🇨", "🇦", "🇨🇦", " ", "\\ ", "!^$", "\r\n", "・",
        ];
        let index = snapshot(
            parts
                .iter()
                .flat_map(|a| parts.iter().map(move |b| format!("{a}{b}"))),
        );
        let mut session = index.session();
        for prefix in parts {
            for suffix in parts {
                let query = format!("{prefix}{suffix}");
                session.top_k(prefix, 1);
                assert_eq!(
                    session.top_k(&query, index.len()),
                    index.top_k(&query, index.len()),
                    "{prefix:?} to {query:?}"
                );
            }
        }
    }

    #[test]
    fn equal_folded_needles_still_rerank_exact_names() {
        let index = snapshot(["Σ日".to_owned(), "σ日".to_owned(), "他".to_owned()]);
        let mut session = index.session();
        for query in ["Σ日", "σ日", "Σ日"] {
            assert_eq!(session.top_k(query, 1), [Path::new(query)]);
        }
    }

    #[test]
    fn changed_matching_rules_can_recover_a_rejected_path() {
        for (text, prefix, query) in [
            // CRLF is two ASCII units but only one Unicode grapheme.
            ("\r日".to_owned(), "\r\n", "\r\n日"),
            // The Unicode needle has an ASCII head but rejects ASCII paths.
            ("ab".to_owned(), "a\u{301}", "ab"),
            // Appending é turns off Smart normalization. The path's Ⱥ
            // now folds to ⱥ instead of normalizing to A first.
            ("Ⱥé".to_owned(), "ⱥ", "ⱥé"),
            // With Smart normalization off, the matrix misses final sigma
            // but the extension uses exact or greedy matching and finds it.
            ("éςxς".to_owned(), "éσ", "éσx"),
            (format!("éςς{}z", "-".repeat(35_000)), "éσ", "éσz"),
        ] {
            let index = snapshot([text]);
            let mut session = index.session();
            assert!(session.top_k(prefix, 1).is_empty(), "{prefix:?}");
            let expected = index.top_k(query, 1);
            assert_eq!(expected.len(), 1, "{query:?}");
            assert_eq!(session.top_k(query, 1), expected);
        }
    }

    #[test]
    fn unicode_refinement_across_greedy_fallback() {
        // Nucleo 0.3.1 switches to greedy above 102,400 matrix cells.
        // 319 * 321 fits and 320 * 321 doesn't.
        let prefix = "日".repeat(319);
        let query = format!("{prefix}日");
        let index = snapshot([
            format!("{prefix}-日"),
            format!("-{query}"),
            prefix.clone(),
            format!("{prefix}--"),
            "他".to_owned(),
        ]);
        let mut session = index.session();
        session.top_k(&prefix, 1);
        let expected = index.top_k(&query, 4);
        assert_eq!(expected.len(), 2);
        assert_eq!(session.top_k(&query, 4), expected);
    }
}
