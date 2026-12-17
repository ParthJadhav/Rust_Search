# Release notes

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
