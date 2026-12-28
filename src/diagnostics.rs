use crate::{
    matcher::Matcher,
    search::{validate_options, walker},
    SearchBuilder, SearchError,
};
use std::path::{Component, Path, PathBuf};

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
    /// # Errors
    /// Returns errors for invalid relative paths, invalid search configuration,
    /// unreadable paths or failed predicates.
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
        validate_options(&q, q.threads.unwrap_or(1))?;
        let matcher = Matcher::new(&q)?;
        let depth = relative.components().count();
        if depth < q.min_depth || q.depth.map_or(false, |max| depth > max) {
            return Ok(Explanation::Depth);
        }
        // Walk only the path being diagnosed. This keeps the ignore rules
        // identical to search, including on older versions of the walker.
        let target = q.root.join(relative);
        let check = target.clone();
        let mut entries = walker(&q)
            .max_depth(Some(depth))
            .filter_entry(move |entry| check.starts_with(entry.path()))
            .build();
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
                if !reachable_without_ignores(&q, &path, part.components().count()) {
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

fn reachable_without_ignores(query: &SearchBuilder, path: &Path, depth: usize) -> bool {
    let check = path.to_owned();
    let mut builder = walker(query);
    builder
        .standard_filters(false)
        .max_depth(Some(depth))
        .filter_entry(move |entry| check.starts_with(entry.path()));
    // Skip errors: the first walk reports those on visible entries, and the rest
    // belong to unrelated hidden or ignored ones, such as broken symlinks.
    builder.build().flatten().any(|entry| entry.path() == path)
}
