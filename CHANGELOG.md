# Release notes

## 2.2.2

- Searches with long `exclude_dirs` lists now look up folder names in a set. Multi-component suffixes such as `vendor/build` still use path comparisons.
- With no explicit entry type, size and date filters no longer stop `SearchBuilder::build()` from searching child directories. They check results only, at every depth, so large files in subdirectories and files edited in place inside older directories are now found. Directories are still returned only when they pass every filter. Custom predicates still prune the directories they reject. **Existing callers that combine an untyped `build()` with size or date filters get more results and visit more directories.** To keep a search shallow, set `depth`. To skip specific directories, use `exclude_dirs`, `exclude_glob` or a custom predicate.
- Size and date filters in searches with more than one thread now check the target when a search root is a link to a file, as single-threaded searches already did. They used to check the link itself on macOS and Linux. **Some results change there for callers that combine a linked file root with these filters.**
- `.extensions(["tar.gz", "d.ts"])` now matches multi-part endings. With `.name_exact("types")`, the second ending matches `types.d.ts`. The legacy `.ext(".*")` wildcard also matches files without an extension.
- Reaching a result limit, dropping a parallel walk or encountering a search error no longer cancels the caller’s token. Other searches can keep using it.
- Fuzzy snapshots keep sibling roots separate when a path reaches one through `..`.
- Searches with an explicit entry type now omit a symlinked directory root itself, just as they omit a regular directory root.
- `explain` no longer blames ignore rules when a path differs from the on-disk name only in case.

## 2.2.1

- Restored the 2.1 `similarity_sort(&mut Vec<String>, &str)` signature. This lets Rust infer the type of a preceding `.collect()`. If you used the generic 2.2.0 function with a slice or array, call `similarity_sort_slice` instead. For a vector, remove any explicit type argument on the function.
- Fixed `.ext(".lnk|.exe")` so both suffixes match and both respect the name filter. The shorthand applies when every alternative starts with a dot and contains only letters, digits, underscores or hyphens. For literal lists prefer `.extensions(["lnk", "exe"])`.
- Restored `UnwindSafe` and `RefUnwindSafe` on `SearchBuilder`. Custom predicate panics still become `SearchError::FilterPanicked` in fallible searches with unwinding enabled. Predicates remain responsible for the consistency of their captured state.
- Removed the direct dependency on `crossbeam-channel`. Applications can update Rust Search independently of their existing channel version.
- The library now builds on Rust 1.68 with compatible dependencies. The default and fuzzy features are tested on Rust 1.68.2 with a [locked example](https://github.com/ParthJadhav/Rust_Search/tree/2.2.1/ci/msrv). Recent releases of some dependencies require newer Cargo or Rust. Keep a compatible lockfile and run `cargo build --locked` on older toolchains. For a fresh resolution on an older project, use a current Cargo to select compatible versions before building with the old compiler. The example uses `ignore` 0.4.18, `globset` 0.4.9 and `unicode-segmentation` 1.12.0.

## 2.2.0

Rust Search now supports lazy traversal, bounded parallel results and optional in-memory fuzzy search. The minimum supported Rust version is 1.88.

### New

- Start with `Search::in_dir(root)` for regular files. Select directories or mixed entries explicitly. Search additional roots with `also_in`.
- Match literal filenames, regular expressions, multiple literal extensions and root-relative include and exclude globs.
- Control hidden files, Git and standard ignore rules, directory pruning, depth, symlink following, filesystem boundaries, metadata and thread count. Diagnose exclusions with `explain`.
- Use `walk` for fallible native entries, `sorted_paths` for ordered output and `build_results` or `build_paths` for native paths. Drop the iterator or signal cancellation to stop a parallel walk.
- Enable `fuzzy` for ranked snapshots, incremental query sessions, cancellable ranking and explicit refresh.

### Upgrading from 2.1

- Existing string iterators retain mixed entry types. Linux musl defaults to lazy traversal. On other targets a call to `build` may return while work is still in progress. Consume the iterator before relying on filter side effects. Errors are skipped by `build` and `build_paths`.
- Existing name and extension expressions support regex syntax. Invalid syntax falls back to a literal. Strict mode checks the entire name or stem. Use `name_contains`, `name_exact` and `extensions` for literal user input. Use `name_regex` and `walk` to reject malformed patterns.
- Unfiltered searches can now return names with only punctuation. Overlapping roots suppress repeated matching paths. Limits count successful unique matches.
- The legacy untyped `build()` retains directory pruning by predicates. Native iterators and explicit entry types use result-only filters. Move directory restrictions to `exclude_dirs` or `exclude_glob` before migrating to those APIs.
- Similarity sorting computes each score once and preserves ties. `similarity_sort_paths` accepts native paths.
