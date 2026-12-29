use crate::{
    filter::FilterType, utils::replace_tilde_with_home_dir, Search, SearchError, SearchPaths,
    SearchResults, Walk,
};
use ignore::DirEntry;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

/// Which entries are eligible. Explicit directory searches omit the directory roots.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum SearchTarget {
    /// Regular files. Links are classified by target only when following links.
    #[default]
    Files,
    /// Directories, including macOS application bundles.
    Directories,
    /// Regular files, directories and symbolic links.
    FilesAndDirectories,
}

#[derive(Clone)]
pub enum Name {
    Legacy(String),
    Literal(String),
    Regex(String),
}

/// A reusable query. Start with [`Search::in_dir`] for regular files.
///
/// The 2.x [`Default`] constructor retains mixed entry types, including the root,
/// for existing callers. Select [`Self::files`] or [`Self::directories`] explicitly.
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct SearchBuilder {
    pub(crate) root: PathBuf,
    pub(crate) extra: Vec<PathBuf>,
    pub(crate) name: Option<Name>,
    pub(crate) strict: bool,
    legacy_strict: bool,
    pub(crate) legacy_ext: Option<String>,
    pub(crate) extensions: Vec<String>,
    pub(crate) includes: Vec<String>,
    pub(crate) excludes: Vec<String>,
    pub(crate) insensitive: bool,
    pub(crate) target: Option<SearchTarget>,
    pub(crate) min_depth: usize,
    pub(crate) depth: Option<usize>,
    pub(crate) limit: Option<usize>,
    pub(crate) filters: Vec<FilterType>,
    pub(crate) max_bytes: Option<u64>,
    pub(crate) recent: Option<Duration>,
    pub(crate) hidden: bool,
    pub(crate) git_ignore: bool,
    pub(crate) standard: bool,
    pub(crate) follow: bool,
    pub(crate) same_fs: bool,
    pub(crate) threads: Option<usize>,
    pub(crate) excluded_dirs: Vec<PathBuf>,
}

impl Default for SearchBuilder {
    fn default() -> Self {
        Self {
            root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            extra: vec![],
            name: None,
            strict: false,
            legacy_strict: false,
            legacy_ext: None,
            extensions: vec![],
            includes: vec![],
            excludes: vec![],
            insensitive: false,
            target: None,
            min_depth: 0,
            depth: None,
            limit: None,
            filters: vec![],
            max_bytes: None,
            recent: None,
            hidden: false,
            git_ignore: true,
            standard: true,
            follow: false,
            same_fs: false,
            threads: None,
            excluded_dirs: vec![],
        }
    }
}

impl SearchBuilder {
    /// Stream entries with native paths, file types and per-entry errors.
    /// By default traversal is lazy and runs on the calling thread. Set
    /// [`Self::threads`] above one for bounded, unordered parallel delivery.
    ///
    /// # Errors
    /// Returns invalid patterns, invalid depth ranges and worker startup failures.
    pub fn walk(&self) -> Result<Walk, SearchError> {
        Walk::new(self, self.threads.unwrap_or(1), false)
    }

    /// Collect and sort by native path in ascending order.
    /// A configured limit selects an arbitrary subset **before** sorting.
    ///
    /// # Errors
    /// Returns the first configuration, traversal or filter error.
    pub fn sorted_paths(&self) -> Result<Vec<PathBuf>, SearchError> {
        let mut paths = self
            .walk()?
            .map(|entry| entry.map(DirEntry::into_path))
            .collect::<Result<Vec<_>, _>>()?;
        paths.sort_unstable();
        Ok(paths)
    }

    /// Stream display strings, skipping errors and replacing invalid UTF-8.
    /// Like [`Self::build_paths`] and [`Self::build_results`], defaults to a
    /// parallel walk except on Linux musl, where the default is lazy.
    /// With no explicit entry type, a child directory rejected by a custom
    /// predicate is not searched. Size and date filters only check results, at
    /// every depth. Use [`Self::walk`] for native entries and result-only predicates.
    pub fn build(&self) -> Search {
        Search(SearchPaths(SearchResults::new(self, self.target.is_none())))
    }

    /// Stream native paths, skipping errors including invalid query patterns.
    pub fn build_paths(&self) -> SearchPaths {
        SearchPaths(self.build_results())
    }

    /// Stream native paths and errors. Setup failures are the first and only item.
    pub fn build_results(&self) -> SearchResults {
        SearchResults::new(self, false)
    }

    /// Replace the primary root. A leading standalone `~` expands to the home directory.
    pub fn location(mut self, root: impl AsRef<Path>) -> Self {
        self.root = replace_tilde_with_home_dir(root);
        self
    }

    /// Replace additional roots. Overlapping roots yield each matching path once.
    pub fn more_locations(mut self, roots: Vec<impl AsRef<Path>>) -> Self {
        self.extra = roots.into_iter().map(replace_tilde_with_home_dir).collect();
        self
    }

    /// Add a root without replacing existing ones.
    pub fn also_in(mut self, root: impl AsRef<Path>) -> Self {
        self.extra.push(replace_tilde_with_home_dir(root));
        self
    }

    /// Remove repeated roots already configured, keeping the first occurrence.
    ///
    /// Compares exact native spellings after `~` expansion. Different spellings,
    /// aliases and nested roots stay separate. Roots added later are unaffected.
    /// Apply this after adding all roots if each should be searched only once.
    /// Removed visits cannot retry transient errors or pick up later changes.
    /// This also removes any callbacks and errors those visits would produce.
    ///
    /// ```
    /// use rust_search::Search;
    /// let query = Search::in_dir("src").also_in("src").dedup_roots();
    /// let files = query.build_paths();
    /// ```
    pub fn dedup_roots(mut self) -> Self {
        let mut seen = HashSet::new();
        self.extra.retain(|root| {
            root.as_os_str() != self.root.as_os_str() && seen.insert(root.as_os_str().to_owned())
        });
        self
    }

    /// Legacy regex search. Invalid expressions are treated as literal text.
    /// Replaces the previous name filter and matches substrings unless
    /// [`Self::strict`] was explicitly called.
    /// Prefer [`Self::name_contains`] for user input or [`Self::name_regex`] for validation.
    pub fn search_input(mut self, input: impl Into<String>) -> Self {
        self.name = Some(Name::Legacy(input.into()));
        self.strict = self.legacy_strict;
        self
    }

    /// Match a literal substring of the filename, including the extension.
    pub fn name_contains(mut self, text: impl Into<String>) -> Self {
        self.name = Some(Name::Literal(text.into()));
        self.strict = false;
        self
    }

    /// Match a literal filename. With an extension filter, match the stem instead.
    /// The stem excludes the whole matched extension: `types` for `types.d.ts`
    /// with [`Self::extensions`] set to `["d.ts"]`.
    pub fn name_exact(mut self, text: impl Into<String>) -> Self {
        self.name = Some(Name::Literal(text.into()));
        self.strict = true;
        self
    }

    /// Match a regular expression against the complete filename, including extension.
    /// Use anchors for a whole-name match. Invalid expressions produce an error.
    pub fn name_regex(mut self, pattern: impl Into<String>) -> Self {
        self.name = Some(Name::Regex(pattern.into()));
        self.strict = false;
        self
    }

    /// Legacy extension expression. Supports `(js|ts)`, dotted lists like
    /// `.lnk|.exe`, and `*` or `.*` (any extension or none). A leading dot is
    /// optional shorthand unless a quantifier follows it, as in `.*s`. Use
    /// [`Self::extensions`] for literal values.
    pub fn ext(mut self, ext: impl Into<String>) -> Self {
        self.extensions.clear();
        let ext = ext.into();
        // Only strip a dot from each arm of a plain dotted list. A dot in
        // an arbitrary regex (including an escaped pipe) keeps its meaning.
        let dotted_list = ext.contains('|')
            && ext.split('|').all(|arm| {
                matches!(arm.strip_prefix('.'), Some(s) if !s.is_empty()
                && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')))
            });
        self.legacy_ext = match ext.as_str() {
            "*" | ".*" => None,
            _ if dotted_list => Some(ext[1..].replace("|.", "|")),
            // The dot is the operand of a quantifier, as in `.*s`. Malformed
            // input such as `.{foo` stays shorthand for a literal extension.
            _ if matches!(ext.as_bytes(), [b'.', b'*' | b'+' | b'?' | b'{', ..])
                && regex::Regex::new(&ext).is_ok() =>
            {
                Some(ext)
            }
            _ => Some(strip_dot(ext)),
        };
        self
    }

    /// Replace the extension filter with literal final suffixes. Leading dots
    /// are optional. A value containing another dot, such as `tar.gz`, matches
    /// the end of the filename. An empty list removes the filter.
    pub fn extensions(mut self, extensions: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.legacy_ext = None;
        self.extensions = extensions
            .into_iter()
            .map(|s| strip_dot(s.into()))
            .collect();
        self
    }

    /// Add an alternative root-relative glob. Use `**/*.rs` to cross directories.
    pub fn glob(mut self, pattern: impl Into<String>) -> Self {
        self.includes.push(pattern.into());
        self
    }

    /// Exclude a root-relative glob, pruning matched child directories.
    /// Explicit roots match by name. A matched directory root is omitted from
    /// results but still traversed. Exclusions win over includes.
    pub fn exclude_glob(mut self, pattern: impl Into<String>) -> Self {
        self.excludes.push(pattern.into());
        self
    }

    /// Match the whole legacy name or stem. For literal matching prefer [`Self::name_exact`].
    pub const fn strict(mut self) -> Self {
        self.legacy_strict = true;
        self.strict = true;
        self
    }

    /// Use case-insensitive name, extension and glob matching. Ignore files and
    /// [`Self::exclude_dir`] keep their own case semantics.
    pub const fn ignore_case(mut self) -> Self {
        self.insensitive = true;
        self
    }

    /// Choose the entry kind programmatically.
    pub const fn target(mut self, target: SearchTarget) -> Self {
        self.target = Some(target);
        self
    }

    /// Keep regular files only.
    pub const fn files(self) -> Self {
        self.target(SearchTarget::Files)
    }

    /// Keep child directories only.
    pub const fn directories(self) -> Self {
        self.target(SearchTarget::Directories)
    }

    /// Keep files, symbolic links and child directories.
    pub const fn files_and_directories(self) -> Self {
        self.target(SearchTarget::FilesAndDirectories)
    }

    /// Maximum depth, with the root at zero and immediate children at one.
    pub const fn depth(mut self, depth: usize) -> Self {
        self.depth = Some(depth);
        self
    }

    /// Minimum result depth. Shallower directories can still be traversed.
    pub const fn min_depth(mut self, depth: usize) -> Self {
        self.min_depth = depth;
        self
    }

    /// Stop after any `limit` distinct matches. Errors do not count toward the limit.
    pub const fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Skip regular files larger than this many bytes. Accepts a u64 or [`crate::FileSize`].
    pub fn max_file_size(mut self, size: impl Into<u64>) -> Self {
        self.max_bytes = Some(size.into());
        self
    }

    /// Match modification times in the inclusive interval ending at traversal start.
    /// Older directories are still searched for recent entries.
    pub const fn modified_within(mut self, age: Duration) -> Self {
        self.recent = Some(age);
        self
    }

    /// Add a metadata or custom result filter. See [`crate::FilterExt`].
    pub fn filter(mut self, filter: FilterType) -> Self {
        self.filters.push(filter);
        self
    }

    /// Keep entries that satisfy this predicate. The legacy untyped [`Self::build`] also prunes rejected directories.
    pub fn custom_filter<F>(self, f: F) -> Self
    where
        F: Fn(&DirEntry) -> bool + Send + Sync + 'static,
    {
        self.filter(FilterType::custom(f))
    }

    /// Include hidden entries. Ignore files still apply.
    pub const fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    /// Toggle local `.gitignore` files. Other ignore sources remain active.
    pub const fn git_ignore(mut self, enabled: bool) -> Self {
        self.git_ignore = enabled;
        self
    }

    /// Turn off hidden, Git, global, parent and `.ignore` filtering, or restore
    /// the repository defaults. Explicit exclusions still apply.
    pub const fn standard_filters(mut self, enabled: bool) -> Self {
        self.standard = enabled;
        self.hidden = !enabled;
        self.git_ignore = enabled;
        self
    }

    /// Follow symbolic links below the root. Loops are reported as traversal errors.
    pub const fn follow_links(mut self, enabled: bool) -> Self {
        self.follow = enabled;
        self
    }

    /// Stay on each root's filesystem where supported by the underlying walker.
    pub const fn same_file_system(mut self, enabled: bool) -> Self {
        self.same_fs = enabled;
        self
    }

    /// One selects a lazy walk. Zero lets the parallel walker choose its worker count.
    /// Explicit parallel counts must be between 2 and 256.
    pub const fn threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads);
        self
    }

    /// Prune child directories by exact name or path suffix, e.g. `vendor/build`.
    pub fn exclude_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.excluded_dirs.push(dir.as_ref().to_owned());
        self
    }

    /// Prune several child directories as in [`Self::exclude_dir`].
    pub fn exclude_dirs(mut self, dirs: impl IntoIterator<Item = impl AsRef<Path>>) -> Self {
        self.excluded_dirs
            .extend(dirs.into_iter().map(|p| p.as_ref().to_owned()));
        self
    }
}

fn strip_dot(mut text: String) -> String {
    if text.starts_with('.') {
        text.remove(0);
    }
    text
}
