use crate::{matcher::Matcher, search::walker, SearchBuilder, SearchError};
use ignore::{DirEntry, WalkState};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

/// Why a particular path is or is not eligible for a search.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Explanation {
    /// Eligible, independent of delivery order and result limits.
    Match,
    /// Outside the requested depth interval.
    Depth,
    /// A directory suffix or exclusion glob prunes this component.
    Excluded(PathBuf),
    /// Hidden or ignored by a standard rule at this component.
    Ignored(PathBuf),
    /// An ancestor is a symbolic link and link following is off.
    Symlink(PathBuf),
    /// Rejected by entry type, name, include globs or a result filter.
    Filtered,
    /// The walker did not visit this entry, for example at a filesystem boundary
    /// or when the path is spelled with different case from the one on disk.
    Unvisited,
}

impl SearchBuilder {
    /// Diagnose an existing path relative to the primary root. This checks
    /// ancestors and runs result predicates on the requested entry only.
    /// Additional roots and the result limit are ignored.
    ///
    /// On Unix, a nested path in a wide directory may use one worker to
    /// avoid opening sibling directories. Use [`threads(1)`](Self::threads) to
    /// keep traversal on the calling thread. Custom predicates always run
    /// on the calling thread.
    ///
    /// # Errors
    /// Returns errors for invalid input, unreadable paths or failed predicates.
    pub fn explain(&self, relative: impl AsRef<Path>) -> Result<Explanation, SearchError> {
        let relative = relative.as_ref();
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|p| !matches!(p, Component::Normal(_)))
        {
            return Err(SearchError::InvalidOptions(
                "expected a relative path below the primary root",
            ));
        }
        let mut q = self.clone();
        q.extra.clear();
        let matcher = Matcher::new(&q)?;
        let depth = relative.components().count();
        if depth < q.min_depth || q.depth.map_or(false, |max| depth > max) {
            return Ok(Explanation::Depth);
        }
        // Walk only the path being diagnosed. This keeps the ignore rules
        // identical to search, including on older versions of the walker.
        let target = q.root.join(relative);
        let mut entries = on_path(&q, &target, depth, Some(&matcher));
        // The root itself is never an ignored component.
        if let Some(root) = entries.next() {
            let root = root?;
            if let Some(error) = root.error() {
                return Err(error.clone().into());
            }
        }
        let mut part = PathBuf::new();
        for component in relative.components() {
            part.push(component);
            let path = q.root.join(&part);
            let metadata = if q.follow {
                path.metadata()
            } else {
                path.symlink_metadata()
            }
            .map_err(|source| SearchError::Metadata {
                path: path.clone(),
                source,
            })?;
            if part != relative && metadata.is_symlink() {
                return Ok(Explanation::Symlink(part));
            }
            if matcher.exclusions.excludes(&path, &part, metadata.is_dir()) {
                return Ok(Explanation::Excluded(part));
            }
            let Some(entry) = entries.next().transpose()? else {
                // A filesystem boundary, or a path spelled with different case
                // from the one on disk, can prevent a visit even when all
                // ignores are disabled.
                let all = on_path(&q, &path, part.components().count(), None);
                // Skip errors: the first walk reports those on visible entries,
                // and the rest belong to unrelated hidden or ignored ones, such
                // as broken symlinks.
                if !all.flatten().any(|entry| entry.path() == path) {
                    return Ok(Explanation::Unvisited);
                }
                return Ok(Explanation::Ignored(part));
            };
            if let Some(error) = entry.error() {
                return Err(error.clone().into());
            }
            if entry.path() != path {
                return Ok(Explanation::Unvisited);
            }
            if path == target {
                return Ok(if matcher.matches(&entry)? {
                    Explanation::Match
                } else {
                    Explanation::Filtered
                });
            }
        }
        Ok(Explanation::Unvisited)
    }
}

/// A high link count can indicate many immediate subdirectories (each has
/// a `..` link). It's only a performance hint. Probe at most the root and
/// the first component, so the cost is bounded even on very deep paths.
#[cfg(unix)]
fn wide_directory(root: &Path, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    const MIN_LINKS: u64 = 32 + 2;
    let Ok(metadata) = root.symlink_metadata() else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }
    if metadata.nlink() >= MIN_LINKS {
        return true;
    }
    let Some(first) = path.strip_prefix(root).ok().and_then(|p| p.iter().next()) else {
        return false;
    };
    root.join(first)
        .symlink_metadata()
        .map_or(false, |m| m.is_dir() && m.nlink() >= MIN_LINKS)
}

#[cfg(not(unix))]
const fn wide_directory(_root: &Path, _path: &Path) -> bool {
    false
}

/// The serial walker opens sibling directories before checking the filter.
/// The parallel walker filters first. With only one accepted path, each parent
/// is visited before its child, and a single worker never waits for other work.
fn on_path(
    query: &SearchBuilder,
    path: &Path,
    depth: usize,
    matcher: Option<&Matcher>,
) -> Box<dyn Iterator<Item = Result<DirEntry, ignore::Error>>> {
    let mut builder = walker(query);
    if matcher.is_none() {
        builder.standard_filters(false);
    }
    let check = path.to_owned();
    // Stay lazy unless there is evidence that skipping sibling opens will
    // pay for the worker and the full listing. Keep the serial entry type
    // for custom predicates and its error order for loops and device checks.
    if depth == 1
        || query.follow
        || query.same_fs
        || query.threads == Some(1)
        || !query.filters.is_empty()
        || !wide_directory(&query.root, path)
    {
        return Box::new(
            builder
                .max_depth(Some(depth))
                .filter_entry(move |entry| check.starts_with(entry.path()))
                .build(),
        );
    }
    let exclusions = matcher
        .filter(|_| !query.excluded_dirs.is_empty() || !query.excludes.is_empty())
        .map(|m| m.exclusions.clone());
    builder.max_depth(Some(depth)).filter_entry(move |entry| {
        // An eager walk must not open an excluded directory before the
        // component loop above has a chance to return Excluded.
        check.starts_with(entry.path())
            && !exclusions.as_ref().map_or(false, |rules| {
                entry.depth() > 0
                    && rules.excludes(
                        entry.path(),
                        crate::matcher::relative(entry),
                        entry.file_type().map_or(false, |t| t.is_dir()),
                    )
            })
    });

    let entries = Mutex::new(Vec::new());
    // Starting the worker can panic. Fall back to the lazy walk in that case.
    let walked = catch_unwind(AssertUnwindSafe(|| {
        builder.threads(1).build_parallel().run(|| {
            Box::new(|entry| {
                let failed = entry.as_ref().map_or(true, |e| e.error().is_some());
                entries.lock().unwrap().push(entry);
                if failed {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            })
        });
    }));
    let (Ok(()), Ok(found)) = (walked, entries.into_inner()) else {
        return Box::new(builder.build());
    };
    if matches!(found.last(), Some(Ok(entry)) if entry.error().is_none()) {
        return Box::new(found.into_iter());
    }

    // A sibling error may come after the target, and partial errors may
    // attach to different entries. Replay serially for the original order.
    // If the connection dropped after we visited the root, keep that visit
    // so a new root error cannot mask the failing component's metadata error.
    let mut serial = builder.build().peekable();
    if matches!(found.first(), Some(Ok(root)) if root.error().is_none())
        && matches!(serial.peek(), Some(Err(err)) if err.is_io())
    {
        return Box::new(found.into_iter());
    }
    Box::new(serial)
}
