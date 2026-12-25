use crate::{CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    chars::{normalize, to_lower_case},
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

struct Candidate {
    path: PathBuf,
    text: String,
    /// Characters of `text`, and above [`HASH_SHIFT`] the hash of the file stem.
    traits: u64,
}

const NON_ASCII: u64 = 1 << 39;
const HASH_SHIFT: u32 = 40;

/// The set of characters in `text`, folded as Nucleo folds them. Letters,
/// digits, `-`, `.` and `/` get a bit each modulo 39. Others share one, which
/// can only let a row through that Nucleo then rejects.
fn char_set(text: &str) -> u64 {
    text.chars().fold(0, |set, c| {
        if c.is_ascii() {
            set | 1 << (c.to_ascii_lowercase() as u32 % 39)
        } else {
            set | NON_ASCII | 1 << (to_lower_case(normalize(c)) as u32 % 39)
        }
    })
}

/// 24-bit hash that is equal for names equal up to ASCII case.
fn name_hash(name: Option<&OsStr>) -> u64 {
    let name = name.and_then(OsStr::to_str).unwrap_or_default();
    let hash = name.bytes().fold(0, |hash: u32, byte| {
        (hash ^ u32::from(byte.to_ascii_lowercase())).wrapping_mul(0x0100_0193)
    });
    u64::from(hash >> 8)
}

/// The highest score Nucleo can give a query of `len` characters. Its path
/// configuration scores 16 per matched character plus a bonus of at most 9
/// (the one after `/`, which a run of matches keeps), counts the first bonus
/// twice and only subtracts for gaps.
fn max_score(len: usize) -> u16 {
    u16::try_from(len.saturating_mul(16 + 9).saturating_add(9)).unwrap_or(u16::MAX)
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
        let traits = char_set(&text) | name_hash(path.file_stem()) << HASH_SHIFT;
        Ok(Self { path, text, traits })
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
    ///
    /// Paths that cannot reach the first `k` are not scored, so a small `k` is
    /// cheaper than ranking everything.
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
        // An ASCII text never matches a query with other characters.
        let needed = if query.is_ascii() {
            char_set(query)
        } else {
            NON_ASCII
        };
        // A file named exactly like the query shares one of these stem hashes.
        let names = [Some(OsStr::new(query)), Path::new(query).file_stem()].map(name_hash);
        let ceiling = max_score(atom.needle_text().len());
        let mut buf = Vec::new();
        for pos in 0..count {
            if cancelled() {
                return Err(SearchError::Cancelled);
            }
            let i = if refine { self.matched[pos] } else { pos };
            let row = &rows[i];
            if row.traits & needed != needed {
                continue;
            }
            let exact = |s: Option<&OsStr>| {
                s.and_then(OsStr::to_str)
                    .map_or(false, |s| s.eq_ignore_ascii_case(query))
            };
            let possible_exact = names.contains(&(row.traits >> HASH_SHIFT));
            let misses = (
                !(possible_exact && exact(row.path.file_name())),
                !(possible_exact && exact(row.path.file_stem())),
            );
            let key = |score| (misses.0, misses.1, Reverse(score), row.text.len(), i);
            // Rows that cannot enter the top `k` stay unscored, so `matched`
            // may hold rows that a longer query will still rule out.
            if best.len() == k && best.peek().map_or(false, |worst| key(ceiling) > *worst) {
                matched.push(i);
                continue;
            }
            let Some(score) = atom.score(Utf32Str::new(&row.text, &mut buf), &mut self.matcher)
            else {
                continue;
            };
            debug_assert!(score <= ceiling);
            matched.push(i);
            let key = key(score);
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

    const PARTS: [&str; 23] = [
        "a", "b", "s", "r", "S", "R", "ab", "Rs", "1", "20", "/", "/", "_", "-", ".", ".rs", " ",
        "é", "É", "e\u{301}", "\u{212a}", "日", "~",
    ];

    /// Joins up to `max` parts picked by a fixed xorshift sequence.
    fn text(state: &mut u64, max: u64) -> String {
        let mut next = |below: u64| {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            (*state >> 11) % below
        };
        (0..=next(max))
            .map(|_| PARTS[next(PARTS.len() as u64) as usize])
            .collect()
    }

    fn score(query: &str, text: &str) -> Option<u16> {
        let (case, normalization) = (CaseMatching::Ignore, Normalization::Smart);
        Atom::new(query, case, normalization, AtomKind::Fuzzy, false).score(
            Utf32Str::new(text, &mut Vec::new()),
            &mut Matcher::new(Config::DEFAULT.match_paths()),
        )
    }

    // A failure after a Nucleo update means `max_score` no longer fits its
    // scoring, and `rank` could skip rows that belong in the results.
    #[test]
    fn max_score_bounds_nucleo() {
        for query in ["a", "ab", "users", "a1b2"] {
            let best = score(query, &format!("x/{query}.rs"));
            assert_eq!(best, Some(max_score(query.len())));
        }
        assert_eq!(max_score(usize::MAX), u16::MAX);
    }

    #[test]
    fn ranking_equals_scoring_every_row() {
        let state = &mut 7;
        let root = Path::new("root");
        let mut texts: Vec<_> = (0..150)
            .map(|_| text(state, 9).trim_matches('/').replace("//", "/"))
            .filter(|text| !text.is_empty())
            .chain(["s/rs", "s/rs.rs", "b/a/RS", "a/rs.a", "rs/é/a", "ſ20/R"].map(String::from))
            .chain([format!("{}rs", "ab/".repeat(900)), "s".repeat(5000)])
            .collect();
        texts.sort();
        texts.dedup();
        let mut rows: Vec<_> = texts
            .iter()
            .map(|text| Candidate::new(root.join(text), &[(root, root.to_owned())]).unwrap())
            .collect();
        rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let snapshot = Snapshot {
            query: crate::Search::in_dir(root),
            rows,
        };
        let mut queries: Vec<_> = (0..150).map(|_| text(state, 3)).collect();
        queries.extend(["rs", "RS.rs", "a b", "s/rs"].map(String::from));
        // Debug builds of Nucleo overflow from about 2,600 characters.
        queries.extend(["ab/".repeat(800), "s".repeat(2500), "s".repeat(5001)]);
        for query in &queries {
            let mut all: Vec<_> = snapshot
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    let score = score(query, &row.text)?;
                    assert!(score <= max_score(query.chars().count()), "{query:?}");
                    let exact = |name: Option<&OsStr>| {
                        name.map_or(false, |name| name.eq_ignore_ascii_case(query))
                    };
                    let (name, stem) = (row.path.file_name(), row.path.file_stem());
                    let key = (!exact(name), !exact(stem), Reverse(score), row.text.len());
                    Some((key, i))
                })
                .collect();
            all.sort_unstable();
            let all: Vec<_> = all
                .iter()
                .map(|(_, i)| snapshot.rows[*i].path.as_path())
                .collect();
            for k in [0, 1, 3, 10, usize::MAX] {
                let expected = &all[..k.min(all.len())];
                assert_eq!(snapshot.top_k(query, k), expected, "{query:?} {k}");
                let mut session = snapshot.session();
                for (end, c) in query.char_indices().take(20) {
                    session.top_k(&query[..end + c.len_utf8()], k);
                }
                assert_eq!(session.top_k(query, k), expected, "{query:?} {k}");
            }
        }
    }
}
