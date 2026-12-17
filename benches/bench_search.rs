//! Controlled release-mode comparison. See BENCHMARKS.md.
use rust_search::Search;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn measure<T>(label: &str, mut run: impl FnMut() -> T, verify: impl Fn(T)) {
    let mut times = Vec::new();
    for trial in 0..13 {
        let start = Instant::now();
        let result = run();
        let elapsed = start.elapsed();
        verify(result);
        if trial >= 2 {
            times.push(elapsed);
        }
    }
    times.sort_unstable();
    println!(
        "{label:32} median {:>11.3?}  range {:>11.3?} .. {:>11.3?}",
        times[5], times[0], times[10]
    );
}

fn suite(dirs: usize, files: usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut expected = Vec::new();
    for i in 0..dirs {
        let sub = root.join(format!("project_{i:04}"));
        fs::create_dir(&sub).unwrap();
        for j in 0..files {
            let path = if j % 10 == 0 {
                sub.join(format!("user_{j:04}.rs"))
            } else {
                sub.join(format!("other_{j:04}.txt"))
            };
            fs::write(&path, []).unwrap();
            if j % 10 == 0 {
                expected.push(path);
            }
        }
    }
    expected.sort_unstable();
    let verify = |mut results: Vec<PathBuf>| {
        results.sort_unstable();
        assert_eq!(results, expected);
    };
    let rs = |p: &Path| p.extension().is_some_and(|s| s == "rs");
    println!("{} files / {} matches", dirs * files, expected.len());
    for n in [1, 0] {
        let q = || Search::in_dir(root).extensions(["rs"]).threads(n);
        let mode = if n == 1 { "lazy" } else { "parallel" };
        measure(
            &format!("rust_search {mode}"),
            || {
                q().walk()
                    .unwrap()
                    .map(|e| e.unwrap().into_path())
                    .collect()
            },
            verify,
        );
        measure(
            &format!("first hit {mode}"),
            || q().walk().unwrap().next().unwrap().unwrap().into_path(),
            |p| assert!(expected.binary_search(&p).is_ok()),
        );
    }
    measure(
        "walkdir",
        || {
            walkdir::WalkDir::new(root)
                .into_iter()
                .map(Result::unwrap)
                .filter(|e| e.file_type().is_file() && rs(e.path()))
                .map(walkdir::DirEntry::into_path)
                .collect()
        },
        verify,
    );
    measure(
        "glob",
        || {
            glob::glob(&format!(
                "{}/**/*.rs",
                glob::Pattern::escape(root.to_str().unwrap())
            ))
            .unwrap()
            .map(Result::unwrap)
            .collect()
        },
        verify,
    );
    measure(
        "ignore parallel",
        || {
            let (tx, rx) = crossbeam_channel::unbounded();
            ignore::WalkBuilder::new(root).build_parallel().run(|| {
                Box::new(|entry| {
                    let e = entry.unwrap();
                    if e.file_type().unwrap().is_file() && rs(e.path()) {
                        tx.send(e.into_path()).unwrap();
                    }
                    ignore::WalkState::Continue
                })
            });
            drop(tx);
            rx.into_iter().collect()
        },
        verify,
    );
    #[cfg(feature = "fuzzy")]
    {
        let snapshot = Search::in_dir(root).threads(0).snapshot().unwrap();
        assert_eq!(snapshot.len(), dirs * files);
        let queries = ["u", "us", "use", "user", "user_0"];
        let reference = queries.map(|q| snapshot.top_k(q, 5));
        measure(
            "five edits, warm snapshot",
            || {
                let mut session = snapshot.session();
                queries.map(|q| session.top_k(q, 5))
            },
            |v| assert_eq!(v, reference),
        );
    }
    // Let cancelled background walkers finish before the fixture disappears.
    std::thread::sleep(Duration::from_millis(25));
}
fn main() {
    if !std::env::args().any(|arg| arg == "controlled") {
        eprintln!("cargo bench --all-features --bench bench_search -- controlled");
        return;
    }
    suite(10, 100);
    suite(500, 200);
}
