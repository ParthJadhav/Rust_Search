# Measuring Rust Search

Choose lazy traversal when the first hit matters. Test parallel traversal on the actual directory structure and storage before selecting a worker count. A snapshot trades memory and initial scan time for repeated searches.

## Library comparison

```sh
cargo bench --all-features --bench bench_search -- controlled
```

The harness creates temporary trees with 10 × 100 and 500 × 200 empty files. One file in ten has the `.rs` extension. It compares each full native path set against the expected paths outside the timed region and checks first hits for membership. Each case runs twice before 11 timed runs. The median and range include query construction but exclude fixture setup. The parallel ignore baseline uses an unbounded channel and collects after traversal. Rust Search provides a bounded queue and consumes concurrently.

A local run of 2.2.1 on 17 December 2026 used an Apple M5 Pro, macOS arm64, Rust 1.99.1 and warm filesystem caches. Times in milliseconds.

| Operation | 1,000 files | 100,000 files |
|---|---:|---:|
| Rust Search, lazy | 0.61 | 51.58 |
| Rust Search, automatic parallelism | 2.73 | 38.18 |
| First result, lazy | 0.13 | 0.21 |
| First result, parallel | 0.28 | 0.49 |
| walkdir | 0.42 | 51.80 |
| glob | 0.50 | 63.96 |
| ignore, parallel | 3.93 | 37.42 |

The large parallel case varied from 36.32 to 98.23 ms. First-hit time measures when the caller gets a result, excluding completion of any cancelled I/O. The optional picker test took 4.01 ms for five edits across 100,000 already-loaded paths. It checks the same top five as five fresh rankings. It excludes the initial scan and refresh. This artificial name distribution has many similar paths, with no hidden entries, ignore files or symlinks. Results do not predict other machines or cold scans.

CI runs the controlled comparison on both GNU and musl in the same Linux job. Check the job logs for the current build. There is no performance threshold or cross-platform speed guarantee.

## Command comparison

```sh
RUNS=7 sh benchmarks/compare.sh
```

Requires Python 3, Cargo, hyperfine, fd (or fdfind), ripgrep and find. The script creates 50,000 files, compares the 5,000 matching paths byte for byte after sorting and then times each command including startup and printing with output redirected. It writes the table to `target/search-comparison.md`. This measures a CLI workload. It does not benchmark embedding a library.

### Linux musl

In the [2.2.0 development comparison](https://github.com/ParthJadhav/Rust_Search/actions/runs/50005495650/job/154141864315) with 100,000 files, the GNU build took 44.2 ms lazily and 20.0 ms in parallel. On musl it took 47.8 ms lazily and 79.3 ms in parallel. The direct parallel ignore baseline also slowed down on musl. This comparison does not isolate the cause or reproduce every workload in [issue 34](https://github.com/ParthJadhav/Rust_Search/issues/34).

The convenience iterators default to lazy traversal on Linux musl. Use `threads(0)` or an explicit worker count to measure parallel traversal for your workload. The `walk` method defaults to lazy traversal everywhere.
