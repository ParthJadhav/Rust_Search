use crate::{
    matcher::{Exclusions, Matcher},
    search::walker,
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
    /// The walker did not visit this entry, for example at a filesystem boundary.
    Unvisited,
}

impl SearchBuilder {
    /// Diagnose an existing path relative to the primary root. This checks
    /// ancestors and runs result predicates on the requested entry only.
    /// Additional roots and the result limit are ignored.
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
        let rules = Exclusions::new(&q)?;
        let matcher = Matcher::new(&q)?;
        let depth = relative.components().count();
        if depth < q.min_depth || q.depth.is_some_and(|max| depth > max) {
            return Ok(Explanation::Depth);
        }
        let mut builder = walker(&q);
        let mut ignores = builder.build_matchers().remove(0);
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
            if rules.excludes(&path, &part, metadata.is_dir()) {
                return Ok(Explanation::Excluded(part));
            }
            let (hit, error) = ignores.matched_with_errors(&part, metadata.is_dir());
            if let Some(e) = error {
                return Err(e.into());
            }
            if hit.is_ignore() {
                return Ok(Explanation::Ignored(part));
            }
        }
        let target = q.root.join(relative);
        let check = target.clone();
        builder
            .max_depth(Some(depth))
            .filter_entry(move |e| check.starts_with(e.path()));
        for entry in builder.build() {
            let entry = entry?;
            if entry.path() == target {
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
