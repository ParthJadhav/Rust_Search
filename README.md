# Rust Search

[![crates.io](https://img.shields.io/crates/v/rust_search.svg)](https://crates.io/crates/rust_search)
[![Documentation](https://docs.rs/rust_search/badge.svg)](https://docs.rs/rust_search)
[![CI](https://github.com/ParthJadhav/Rust_Search/actions/workflows/ci.yml/badge.svg)](https://github.com/ParthJadhav/Rust_Search/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/rust_search.svg)](https://github.com/ParthJadhav/Rust_Search/blob/master/LICENSE-MIT)

Find files by name, path or metadata in a Rust application. Stop at the first match, stream a large tree in parallel, or search a snapshot as someone types.

```sh
cargo add rust_search
```

Rust Search **2.2.2** supports Rust 1.68 with compatible dependency versions. For older toolchains, see the [tested lockfile](https://github.com/ParthJadhav/Rust_Search/blob/2.2.2/ci/msrv/Cargo.lock) and [upgrade notes](https://github.com/ParthJadhav/Rust_Search/blob/2.2.2/CHANGELOG.md).

## Find route files

Find `route.js` and `route.ts` under a project. Skip dependency and build directories before descending into them.

```rust
use rust_search::Search;

let routes = Search::in_dir(".")
    .name_exact("route")
    .extensions(["js", "ts"])
    .exclude_dirs(["node_modules", "target"]);

for entry in routes.walk()? {
    println!("{}", entry?.path().display());
}
# Ok::<(), rust_search::SearchError>(())
```

`walk()` is lazy by default. It returns native directory entries and reports errors. Use `.next().transpose()?` to get the first match, or `.sorted_paths()?` for a reproducible list.

## Pick the right filter

| I need | Method |
|---|---|
| A filename from a user, including punctuation | `.name_contains("report[1]")` |
| A full name or a stem with explicit extensions | `.name_exact("Cargo.toml")` or `.name_exact("route").extensions(["ts"])` |
| A multi-part ending | `.extensions(["tar.gz", "d.ts"])` |
| A filename regex | `.name_regex(r"^report-[0-9]+\.csv$")` |
| A pattern relative to each root | `.glob("src/**/*.rs").exclude_glob("**/generated")` |
| Recent files under a size cap | `.modified_within(Duration::from_secs(3600)).max_file_size(1_048_576_u64)` |
| Another root | `.also_in("../shared")` |
| Only entries directly inside the root | `.depth(1)` |
| A directory, including a macOS app bundle | `.directories().extensions(["app"])` |
| A custom result predicate | `.custom_filter(\|entry\| entry.depth() > 1)` |

Name methods replace the previous name filter. Extension methods replace the previous extension list. Repeated include globs are alternatives. Exclusions win. Other filters combine with AND.

### Sorting existing results

Use `similarity_sort(&mut paths, query)` for a `Vec<String>` and `similarity_sort_paths` for native paths. If you passed a slice, array or explicit generic argument to `similarity_sort` in 2.2.0, change the function name to `similarity_sort_slice` in 2.2.1.

## Search as someone types

Enable the optional matcher with `cargo add rust_search --features fuzzy` on 2.2. A snapshot reads paths once and holds them in memory. A session reuses matches while an ASCII query grows. Each edit ranks the surviving paths, including matches outside the previous top five.

```rust
# #[cfg(feature = "fuzzy")] {
use rust_search::Search;

let mut files = Search::in_dir("src").snapshot()?;
let mut picker = files.session();
for query in ["s", "se", "srch"] {
    for path in picker.top_k(query, 5) {
        println!("{}", path.display());
    }
}
files.refresh()?; // explicit rescan after filesystem changes
# }
# Ok::<(), rust_search::SearchError>(())
```

Use `limit(5)` for **any five** paths. Use `top_k(query, 5)` for the **best five**. Snapshots reject a traversal limit. Ranking uses [Nucleo](https://docs.rs/nucleo-matcher/) on relative paths with a preference for exact filenames and stems. When roots overlap, the first containing root sets the searchable text and the spelling of the returned path, even if another worker finds the file first. A failed refresh leaves the previous snapshot intact. There is no file watcher or persistent cache. For background work, pass a fresh `CancellationToken` to `snapshot_cancellable`, `refresh_cancellable` or `top_k_cancellable` and cancel it from the UI.

## Why is a file missing?

By default, searches skip hidden entries and use the [ignore](https://docs.rs/ignore/) walker's repository rules. A directory root is searched even when explicitly named with a hidden path. A file root is eligible at depth zero. Include and exclude globs match its filename. An exclude glob that matches the name of a directory root omits the root from results and still searches its children. Directory exclusions prune child directories and leave explicitly supplied directory roots traversable. Root symlinks may be followed by the walker. Below the root, symlink traversal is off unless enabled.

```rust
use rust_search::Search;

let query = Search::in_dir(".").extensions(["rs"]);
println!("{:?}", query.explain("src/lib.rs")?);
# Ok::<(), rust_search::SearchError>(())
```

- `.hidden()` includes hidden entries, even files in `.git`. Add `.exclude_dir(".git")` to skip that folder. Ignore rules still apply.
- `.git_ignore(false)` disables local `.gitignore` rules. Global Git rules, repository excludes and `.ignore` can still hide paths. A `.gitignore` only applies inside a Git repository. In an exported or unpacked copy, list the folders to skip with `.exclude_dirs([...])`.
- `.standard_filters(false)` switches off the standard hidden and ignore filters, including parent rules. It can expose sensitive paths such as `.env` and `.git`.
- `.exclude_dir("vendor")` prunes a child directory by name. `.custom_filter(...)` only decides whether to return an entry.
- `explain` diagnoses an existing relative path under the first root, independently of result limits. It can run your custom predicates.

## Streaming and errors

```rust
use rust_search::Search;

let entries = Search::in_dir("src").threads(4).walk()?;
let stop = entries.cancellation_token(); // send this handle to a UI or worker
for result in entries {
    match result {
        Ok(entry) => println!("{}", entry.path().display()),
        Err(error) => eprintln!("Search incomplete: {error}"),
    }
}
# drop(stop);
# Ok::<(), rust_search::SearchError>(())
```

- One thread walks lazily. Zero uses the walker's automatic parallelism. Explicit parallel counts range from 2 to 256. Parallel output is unordered and queues at most 256 results, in addition to traversal state and in-flight work.
- Dropping the iterator signals parallel workers to stop. Active I/O and callbacks may finish. Calling `cancel()` on the handle stops consumption with a cancellation error. It cannot interrupt a blocking system call.
- Multiple roots deduplicate matching absolute path spellings and use memory proportional to distinct hits. Symlink aliases and hard links can remain separate. Sorting and snapshots collect paths in memory.
- If several open files point to the same project directory, call `.dedup_roots()` after adding all locations. It keeps the first occurrence of each exact root spelling after `~` expansion. Later additions are unaffected. By default repeated roots are visited again, which can catch filesystem changes or recover from transient errors.
- `walk()?` validates the query. Each item can report traversal, ignore-file, metadata or filter errors. Propagate errors with `?` when partial results are unacceptable. Name regexes, literal name filters and fuzzy ranking use lossy text for non-UTF-8 names. Keep the native path for opening files and use a custom predicate for byte-exact matching.

## Coming from another API

| Starting point | Rust Search equivalent |
|---|---|
| `fd -t f -e rs` | `Search::in_dir(".").extensions(["rs"]).ignore_case()` |
| `glob("src/**/*.rs")` | `Search::in_dir(".").glob("src/**/*.rs")` |
| `walkdir` with a filename check | `Search::in_dir(".").name_exact("Cargo.toml")` |
| A parallel `ignore` visitor | `Search::in_dir(".").threads(0).walk()?` |

These recipes express the same intent. Defaults differ across tools, especially ignore sources, hidden files, links and ordering. This library searches paths and metadata. It does not read file contents.

### Existing 2.x callers

`SearchBuilder::default()` retains mixed entry types, including matching roots. `search_input` and `ext` retain regex support, including `ext("(js|ts)")`. Invalid legacy syntax falls back to literal text. Use explicit literal methods for user input. `build()` and `build_paths()` skip errors. Use `build_results()` for fallible paths. These three methods default to parallel traversal except on Linux musl, where they use a lazy walk. Set `.threads(0)` to opt in to automatic parallelism there.

**Migrating a directory blacklist?** With the legacy `SearchBuilder::default().build()` and no explicit entry type, custom predicates also prune rejected child directories. Size and date filters only check results, at every depth. With `Search::in_dir`, explicit entry types or native iterators, predicates select results only. Move any directory restrictions to `exclude_dirs` or `exclude_glob` before switching.

```rust
use rust_search::SearchBuilder;

let paths: Vec<String> = SearchBuilder::default()
    .location("src")
    .ext("rs")
    .build()
    .collect();
```

[API reference](https://docs.rs/rust_search) · [Examples](https://github.com/ParthJadhav/Rust_Search/tree/master/examples) · [Benchmarks](https://github.com/ParthJadhav/Rust_Search/blob/master/BENCHMARKS.md) · [Release notes](https://github.com/ParthJadhav/Rust_Search/blob/master/CHANGELOG.md) · [Report an issue](https://github.com/ParthJadhav/Rust_Search/issues)

Created by [Parth Jadhav](https://www.parthjadhav.com/). Released under the MIT license.
