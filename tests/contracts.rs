use rust_search::{
    similarity_sort, Explanation, FileSize, FilterExt, Search, SearchBuilder, SearchError,
};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use tempfile::{tempdir, TempDir};

fn tree(names: &[&str]) -> TempDir {
    let dir = tempdir().unwrap();
    for name in names {
        let p = dir.path().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "hello").unwrap();
    }
    dir
}

fn paths(q: &SearchBuilder, root: &Path) -> Vec<String> {
    let results = |n| {
        q.clone()
            .threads(n)
            .sorted_paths()
            .unwrap()
            .into_iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect::<Vec<_>>()
    };
    let serial = results(1);
    assert_eq!(serial, results(3));
    serial
}

#[test]
fn compatibility_routes_and_mac_bundles() {
    let d = tree(&[
        "route.js",
        "route.ts",
        "myroute.ts",
        "route.txt",
        "Some.app/Contents/Info.plist",
        "other.RS",
    ]);
    let root = d.path();
    let legacy = SearchBuilder::default().location(root);
    assert_eq!(
        paths(
            &legacy.clone().search_input("route").ext("(js|ts)").strict(),
            root
        ),
        ["route.js", "route.ts"]
    );
    assert_eq!(
        paths(&legacy.clone().ext("rs").ignore_case(), root),
        ["other.RS"]
    );
    assert_eq!(paths(&legacy.ext(".app").ignore_case(), root), ["Some.app"]);
    assert_eq!(
        paths(
            &Search::in_dir(root).directories().extensions(["app"]),
            root
        ),
        ["Some.app"]
    );
}

#[test]
fn similarity_matches_reference_for_all_orders() {
    let words = ["zzz", "foo", "food", "abc", "bar"];
    fn verify(items: &mut [String], start: usize) {
        if start == items.len() {
            let mut actual = items.to_owned();
            similarity_sort(&mut actual, "foo");
            let mut expected = items.to_owned();
            expected.sort_by(|a, b| {
                strsim::jaro_winkler(b, "foo").total_cmp(&strsim::jaro_winkler(a, "foo"))
            });
            assert_eq!(actual, expected);
        } else {
            for i in start..items.len() {
                items.swap(start, i);
                verify(items, start + 1);
                items.swap(start, i);
            }
        }
    }
    verify(&mut words.map(str::to_owned), 0);
}

#[test]
fn literals_patterns_and_failures() {
    let d = tree(&[
        "[draft].rs",
        "draft.rs",
        "foo.rs",
        "myfoo.rs",
        "file[1].txt",
        "name.[",
        "foo",
        "a.b.rs",
    ]);
    let root = d.path();
    let q = Search::in_dir(root);
    assert_eq!(
        paths(&q.clone().name_contains("file[1]"), root),
        ["file[1].txt"]
    );
    assert_eq!(paths(&q.clone().name_exact("foo"), root), ["foo"]);
    assert_eq!(
        paths(&q.clone().name_exact("foo").extensions([".rs"]), root),
        ["foo.rs"]
    );
    assert_eq!(
        paths(&q.clone().name_regex(r"^a\.b\.rs$"), root),
        ["a.b.rs"]
    );
    assert_eq!(paths(&q.clone().extensions(["["]), root), ["name.["]);
    assert!(matches!(
        q.clone().name_regex("[").walk(),
        Err(SearchError::Regex(_))
    ));
    assert!(matches!(
        q.clone().glob("[").walk(),
        Err(SearchError::Glob(_))
    ));
    assert!(matches!(
        q.clone().min_depth(3).depth(1).walk(),
        Err(SearchError::InvalidOptions(_))
    ));
    assert_eq!(q.clone().name_regex("[").build_results().count(), 1);
    assert!(q.name_regex("[").build().next().is_none());
}

#[test]
fn multi_part_extensions_match_the_end_of_the_filename() {
    let d = tree(&[
        ".tar.gz",
        "UPPER.TAR.GZ",
        "app.test.ts",
        "backup.tar.gz",
        "backup.tar.gz.bak",
        "backup.tarxgz",
        "footar.gz",
        "plain.gz",
        "tar.gz",
        "types.d.ts",
        "v1.2.tar.gz",
    ]);
    let root = d.path();
    let q = Search::in_dir(root).hidden();
    for value in ["tar.gz", ".tar.gz"] {
        assert_eq!(
            paths(&q.clone().extensions([value]), root),
            ["backup.tar.gz", "v1.2.tar.gz"]
        );
    }
    assert_eq!(
        paths(&q.clone().extensions(["Tar.gz"]).ignore_case(), root),
        ["UPPER.TAR.GZ", "backup.tar.gz", "v1.2.tar.gz"]
    );
    assert_eq!(
        paths(&q.clone().extensions(["d.ts", "test.ts", "bak"]), root),
        ["app.test.ts", "backup.tar.gz.bak", "types.d.ts"]
    );
    // Other name filters still see the complete filename.
    assert_eq!(
        paths(&q.clone().name_contains("s.d.t").extensions(["d.ts"]), root),
        ["types.d.ts"]
    );
    // Single endings and the legacy expression keep comparing the last suffix.
    assert_eq!(
        paths(&q.clone().extensions(["ts"]), root),
        ["app.test.ts", "types.d.ts"]
    );
    assert!(paths(&q.ext("d.ts"), root).is_empty());
}

#[test]
fn exact_names_exclude_the_whole_multi_part_extension() {
    let d = tree(&["types.d.ts", "types.ts", "other.d.ts"]);
    let root = d.path();
    let q = Search::in_dir(root);
    let exact = |name: &str, extensions: &[&str]| {
        paths(
            &q.clone()
                .name_exact(name)
                .extensions(extensions.iter().copied()),
            root,
        )
    };
    assert_eq!(exact("types", &["d.ts"]), ["types.d.ts"]);
    assert!(exact("types.d", &["d.ts"]).is_empty());
    assert_eq!(exact("types", &["ts"]), ["types.ts"]);
    assert_eq!(exact("types.d", &["ts"]), ["types.d.ts"]);
    // Every ending that matches offers its own stem, in any order.
    for both in [["ts", "d.ts"], ["d.ts", "ts"]] {
        assert_eq!(exact("types", &both), ["types.d.ts", "types.ts"]);
        assert_eq!(exact("types.d", &both), ["types.d.ts"]);
    }
    let folded = q.clone().name_exact("TYPES").extensions(["D.TS"]);
    assert!(paths(&folded, root).is_empty());
    assert_eq!(paths(&folded.ignore_case(), root), ["types.d.ts"]);
}

#[test]
fn glob_relative_to_each_root_and_overlapping_paths() {
    let d = tree(&[
        "source/one.rs",
        "source/tests/two.rs",
        "docs/readme.md",
        "gen/test.rs",
        "ignore.rs",
    ]);
    let root = d.path();
    let q = Search::in_dir(root)
        .also_in(root.join("source"))
        .glob("source/*.rs")
        .glob("tests/**")
        .glob("docs/*.md");
    assert_eq!(
        paths(&q.clone(), root),
        ["docs/readme.md", "source/one.rs", "source/tests/two.rs"]
    );
    assert_eq!(
        paths(&q.exclude_glob("**/tests"), root),
        ["docs/readme.md", "source/one.rs"]
    );
    let q = Search::in_dir(root)
        .also_in(root)
        .also_in(root.join("source"))
        .extensions(["rs"])
        .limit(4);
    assert_eq!(
        paths(&q, root),
        [
            "gen/test.rs",
            "ignore.rs",
            "source/one.rs",
            "source/tests/two.rs"
        ]
    );
}

#[test]
fn why_is_a_file_missing() {
    let d = tree(&[
        ".git/HEAD",
        ".private",
        "out/x.rs",
        "generated/a.rs",
        "lib.rs",
        "a.txt",
        "sub/x.rs",
    ]);
    let root = d.path();
    fs::write(root.join(".gitignore"), "out/\n").unwrap();
    fs::write(root.join(".ignore"), "sub/\n").unwrap();
    let q = Search::in_dir(root)
        .exclude_dir("generated")
        .extensions(["rs"]);
    assert_eq!(q.explain("lib.rs").unwrap(), Explanation::Match);
    assert_eq!(q.explain("a.txt").unwrap(), Explanation::Filtered);
    assert_eq!(
        q.explain("out/x.rs").unwrap(),
        Explanation::Ignored("out".into())
    );
    assert_eq!(
        q.explain("generated/a.rs").unwrap(),
        Explanation::Excluded("generated".into())
    );
    assert_eq!(
        q.explain(".private").unwrap(),
        Explanation::Ignored(".private".into())
    );
    assert!(q.explain("../x").is_err());
    assert!(q.explain("missing").is_err());
    assert_eq!(paths(&q.clone(), root), ["lib.rs"]);
    assert_eq!(
        paths(&q.clone().git_ignore(false), root),
        ["lib.rs", "out/x.rs"]
    );
    assert_eq!(
        paths(&q.standard_filters(false), root),
        ["lib.rs", "out/x.rs", "sub/x.rs"]
    );
}

#[test]
fn explain_does_not_blame_ignore_rules_for_different_case() {
    let d = tree(&["README.md", "src/lib.rs"]);
    let root = d.path();
    let ignores_case = root.join("readme.md").exists();
    for same_fs in [false, true] {
        let q = Search::in_dir(root).same_file_system(same_fs);
        assert_eq!(q.explain("README.md").unwrap(), Explanation::Match);
        for path in ["readme.md", "SRC/lib.rs"] {
            let result = q.explain(path);
            if ignores_case {
                assert_eq!(result.unwrap(), Explanation::Unvisited);
            } else {
                assert!(matches!(result, Err(SearchError::Metadata { .. })));
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn explain_ignored_path_beside_hidden_broken_symlinks() {
    let d = tree(&["out/x.rs"]);
    let root = d.path();
    fs::write(root.join(".ignore"), "out/\n").unwrap();
    // Directory order varies, so use enough links for one to come before `out`.
    for i in 0..10 {
        std::os::unix::fs::symlink("missing", root.join(format!(".broken{i}"))).unwrap();
    }
    for same_fs in [false, true] {
        let q = Search::in_dir(root)
            .follow_links(true)
            .same_file_system(same_fs);
        assert_eq!(
            q.explain("out/x.rs").unwrap(),
            Explanation::Ignored("out".into())
        );
    }
}

#[test]
fn lazy_limit_and_error_accounting() {
    let d = tree(&["one", "two", "three"]);
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let q = Search::in_dir(d.path()).custom_filter(move |_| {
        n.fetch_add(1, Ordering::SeqCst);
        true
    });
    let mut iter = q.clone().limit(1).walk().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(iter.next().unwrap().is_ok());
    assert!(iter.next().is_none());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(q.clone().limit(0).build().count(), 0);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let mut it = Search::in_dir(d.path().join("missing"))
        .also_in(d.path())
        .limit(1)
        .walk()
        .unwrap();
    assert!(it.next().unwrap().is_err());
    assert!(it.next().unwrap().is_ok());
    assert!(it.next().is_none());
    let mut it = q.threads(2).walk().unwrap();
    it.cancellation_token().cancel();
    assert!(matches!(it.next(), Some(Err(SearchError::Cancelled))));
    assert!(it.next().is_none());
}

#[test]
fn internal_shutdown_does_not_signal_cancellation() {
    let d = tree(&["one", "two", "three"]);
    for threads in [1, 4] {
        let q = Search::in_dir(d.path()).threads(threads);
        let mut walk = q.clone().limit(1).walk().unwrap();
        let token = walk.cancellation_token();
        assert!(walk.next().unwrap().is_ok());
        assert!(!token.is_cancelled(), "limit with {threads} threads");
        assert!(walk.next().is_none());
        assert!(!token.is_cancelled());
        drop(walk);
        assert!(!token.is_cancelled());

        let walk = q.clone().walk().unwrap();
        let token = walk.cancellation_token();
        drop(walk);
        assert!(!token.is_cancelled(), "early drop with {threads} threads");

        let mut walk = q
            .custom_filter(|_| panic!("intentional test panic"))
            .walk()
            .unwrap();
        let token = walk.cancellation_token();
        assert!(matches!(
            walk.next(),
            Some(Err(SearchError::FilterPanicked))
        ));
        assert!(!token.is_cancelled(), "panic with {threads} threads");
    }
}

#[cfg(feature = "fuzzy")]
#[test]
fn failed_parallel_snapshot_does_not_cancel_the_callers_token() {
    let d = tree(&["one", "two"]);
    let token = rust_search::CancellationToken::default();
    let result = Search::in_dir(d.path().join("missing"))
        .threads(4)
        .snapshot_cancellable(&token);
    assert!(!matches!(result, Ok(_) | Err(SearchError::Cancelled)));
    assert!(!token.is_cancelled());

    let snapshot = Search::in_dir(d.path())
        .threads(4)
        .snapshot_cancellable(&token)
        .unwrap();
    assert_eq!(snapshot.len(), 2);
    assert!(!token.is_cancelled());
}

#[test]
fn dropping_parallel_no_match_stops_visits() {
    let d = tempdir().unwrap();
    for i in 0..1000 {
        fs::write(d.path().join(i.to_string()), "x").unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    let (tx, rx) = mpsc::channel();
    let (release, wait) = flume::bounded::<()>(0);
    let walk = Search::in_dir(d.path())
        .threads(2)
        .custom_filter(move |_| {
            n.fetch_add(1, Ordering::SeqCst);
            tx.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
            false
        })
        .walk()
        .unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(walk);
    drop(release);
    while let Ok(()) = rx.recv_timeout(Duration::from_secs(5)) {}
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    assert!(calls.load(Ordering::SeqCst) <= 2);
}

#[test]
fn recent_size_and_file_root() {
    let d = tree(&["a", "nested/b"]);
    let q = Search::in_dir(d.path())
        .modified_within(Duration::from_secs(60))
        .max_file_size(5_u64);
    assert_eq!(paths(&q, d.path()), ["a", "nested/b"]);
    assert_eq!(paths(&Search::in_dir(d.path().join("a")), d.path()), ["a"]);
}

#[cfg(unix)]
#[test]
fn symlink_cycle_is_visible() {
    let d = tree(&["dir/foo"]);
    std::os::unix::fs::symlink(d.path(), d.path().join("dir/loop")).unwrap();
    for threads in [1, 2] {
        let q = Search::in_dir(d.path()).threads(threads);
        assert_eq!(q.sorted_paths().unwrap().len(), 1);
        assert!(q.follow_links(true).walk().unwrap().any(|e| e.is_err()));
    }
}

#[cfg(feature = "fuzzy")]
#[test]
fn snapshot_rank_edit_cancel_refresh() {
    use rust_search::CancellationToken;
    let d = tree(&[
        "other/foo.rs",
        "foo.rs",
        "food.rs",
        "src/user_controller.rs",
        "components/users/route.ts",
        "ui/route.ts",
        "café.txt",
        "readme.md",
    ]);
    let q = Search::in_dir(d.path()).threads(2);
    assert!(q.clone().limit(2).snapshot().is_err());
    let mut index = q.snapshot().unwrap();
    assert_eq!(index.len(), 8);
    assert!(index.top_k("foo", 1)[0].ends_with("foo.rs"));
    assert!(index.top_k("usrctl", 1)[0].ends_with("user_controller.rs"));
    assert!(index.top_k("users/route", 1)[0].ends_with("users/route.ts"));
    assert_eq!(index.top_k("café", 5).len(), 1);
    let mut session = index.session();
    for text in [
        "", "u", "us", "use", "user", "users", "us", "x", "fo", "foo", "f", "FO", "food", "café",
        "!",
    ] {
        assert_eq!(session.top_k(text, 2), index.top_k(text, 2));
    }
    let token = CancellationToken::default();
    token.cancel();
    assert!(matches!(
        session.top_k_cancellable("foo", 3, &token),
        Err(SearchError::Cancelled)
    ));
    fs::write(d.path().join("new.rs"), "").unwrap();
    assert!(index.top_k("new", 1).is_empty());
    assert!(matches!(
        index.refresh_cancellable(&token),
        Err(SearchError::Cancelled)
    ));
    assert_eq!(index.len(), 8);
    index.refresh().unwrap();
    assert_eq!(index.len(), 9);
    drop(d);
    assert!(index.refresh().is_err());
    assert_eq!(index.len(), 9);
}

#[test]
fn legacy_signature_and_pattern_operators() {
    let sort: fn(&mut Vec<String>, &str) = similarity_sort;
    let mut names = vec!["foo".to_owned(), "bar".to_owned()];
    sort(&mut names, "bar");
    assert_eq!(names[0], "bar");
    let dir = tree(&["a.x", "b.y", "README", "a.rs"]);
    let q = Search::in_dir(dir.path());
    assert_eq!(paths(&q.clone().ext("?"), dir.path()), Vec::<String>::new());
    assert!(paths(&q.clone().extensions(["*"]), dir.path()).is_empty());
    assert!(paths(&q.clone().extensions([".*"]), dir.path()).is_empty());
    assert_eq!(paths(&q.clone().ext("*"), dir.path()).len(), 4);
    assert_eq!(
        paths(&q.ext(".*"), dir.path()),
        ["README", "a.rs", "a.x", "b.y"]
    );
}

#[test]
fn stalled_consumers_do_not_queue_the_whole_tree() {
    let dir = tempdir().unwrap();
    for i in 0..600 {
        fs::write(dir.path().join(i.to_string()), "").unwrap();
    }
    let (tx, rx) = mpsc::channel();
    let walk = Search::in_dir(dir.path())
        .threads(2)
        .custom_filter(move |_| {
            tx.send(()).unwrap();
            true
        })
        .walk()
        .unwrap();
    for _ in 0..257 {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    // At most two producers can be blocked in addition to the 256 queued hits.
    let mut count = 257;
    while rx.recv_timeout(Duration::from_millis(50)).is_ok() {
        count += 1;
    }
    assert!(count <= 258);
    drop(walk);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn legacy_directory_deny_rules_still_protect_descendants() {
    let d = tree(&[".ssh/key", "dist/nested/bundle", "src/main.rs"]);
    for n in [1, 2] {
        let q = SearchBuilder::default()
            .location(d.path())
            .hidden()
            .threads(n)
            .custom_filter(|entry| entry.file_name() != ".ssh" && entry.file_name() != "dist");
        let paths = q.clone().build().collect::<Vec<_>>();
        assert!(paths.iter().any(|p| p.ends_with("main.rs")));
        assert!(!paths
            .iter()
            .any(|p| p.ends_with("key") || p.ends_with("bundle")));
        assert_eq!(
            q.files()
                .exclude_dirs([".ssh", "dist"])
                .sorted_paths()
                .unwrap(),
            [d.path().join("src/main.rs")]
        );
    }
}

#[test]
fn size_filters_search_small_directories_in_untyped_builds() {
    let d = tree(&["small.txt", "a/small.txt", "a/b/large.bin"]);
    let large = d.path().join("a/b/large.bin");
    fs::write(&large, vec![0; 1_048_577]).unwrap();
    for threads in [1, 2] {
        // Directories are searched, but still have to pass the filter themselves.
        let paths = SearchBuilder::default()
            .location(d.path())
            .file_size_greater(FileSize::Megabyte(1.0))
            .threads(threads)
            .build()
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>();
        assert_eq!(paths, std::slice::from_ref(&large));
    }
}

#[test]
fn custom_denials_prune_on_either_side_of_a_size_filter() {
    let d = tree(&["src/nested/large.bin", "denied/nested/large.bin"]);
    let large = d.path().join("src/nested/large.bin");
    for path in [&large, &d.path().join("denied/nested/large.bin")] {
        fs::write(path, vec![0; 1_048_577]).unwrap();
    }
    for threads in [1, 2] {
        for custom_first in [true, false] {
            let seen = Arc::new(Mutex::new(vec![]));
            let log = seen.clone();
            let deny = move |q: SearchBuilder| {
                q.custom_filter(move |entry| {
                    log.lock().unwrap().push(entry.path().to_owned());
                    entry.file_name() != "denied"
                })
            };
            let size = |q: SearchBuilder| q.file_size_greater(FileSize::Megabyte(1.0));
            let q = SearchBuilder::default().location(d.path()).threads(threads);
            let q = if custom_first {
                size(deny(q))
            } else {
                deny(size(q))
            };
            let paths = q.build().map(std::path::PathBuf::from).collect::<Vec<_>>();
            assert_eq!(paths, std::slice::from_ref(&large));

            // The predicate runs once per entry and never below a denied directory.
            let mut seen = seen.lock().unwrap().clone();
            seen.sort_unstable();
            let mut expected = ["denied", "src", "src/nested", "src/nested/large.bin"]
                .map(|name| d.path().join(name))
                .to_vec();
            if custom_first {
                expected.insert(0, d.path().to_owned());
            }
            assert_eq!(seen, expected);
        }
    }
}

// Opening a directory to backdate it only works on Unix.
#[cfg(unix)]
#[test]
fn modified_after_searches_old_directories_in_untyped_builds() {
    let d = tree(&["old/nested/fresh.txt"]);
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    let old = d.path().join("old");
    for dir in [&old, &old.join("nested")] {
        fs::File::open(dir)
            .unwrap()
            .set_modified(hour_ago - Duration::from_secs(86_400))
            .unwrap();
    }
    for threads in [1, 2] {
        let q = SearchBuilder::default()
            .location(d.path())
            .modified_after(hour_ago)
            .threads(threads);
        // A custom predicate turns pruning on. It must not let old directories through.
        for q in [q.clone(), q.custom_filter(|_| true)] {
            let mut paths = q.build().map(std::path::PathBuf::from).collect::<Vec<_>>();
            paths.sort_unstable();
            assert_eq!(paths, [d.path().to_owned(), old.join("nested/fresh.txt")]);
        }
    }
}

// Opening a directory to backdate it only works on Unix.
#[cfg(unix)]
#[test]
fn modified_within_searches_old_directories_with_and_without_filters() {
    let d = tree(&["old/fresh.txt", "new/other.txt"]);
    let old = d.path().join("old");
    fs::File::open(&old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(86_400))
        .unwrap();
    for threads in [1, 2] {
        let recent = SearchBuilder::default()
            .location(d.path())
            .modified_within(Duration::from_secs(3600))
            .threads(threads);
        let results = |q: &SearchBuilder| {
            let mut paths = q.build().map(std::path::PathBuf::from).collect::<Vec<_>>();
            paths.sort_unstable();
            paths
        };
        let plain = results(&recent);
        assert!(plain.contains(&old.join("fresh.txt")));
        assert!(plain.contains(&d.path().join("new")));
        assert!(!plain.contains(&old));
        assert_eq!(results(&recent.custom_filter(|_| true)), plain);
    }
}

#[cfg(feature = "fuzzy")]
#[test]
fn snapshot_uses_first_containing_root_for_mixed_path_spellings() {
    // Force the outer root to supply the hit, then let both walkers race.
    // Use the existing fixture so the test never changes the process cwd.
    let outer = std::env::current_dir().unwrap().join("tests/fixtures");
    let inner = Path::new("tests/fixtures/subdir");
    let file = inner.join("nested.rs");
    for threads in [1, 2] {
        for min_depth in [2, 0] {
            let mut snapshot = Search::in_dir(inner)
                .also_in(&outer)
                .name_exact("nested.rs")
                .min_depth(min_depth)
                .threads(threads)
                .snapshot()
                .unwrap();
            for _ in 0..2 {
                assert_eq!(snapshot.len(), 1);
                assert!(snapshot.top_k("subdir/", 5).is_empty());
                assert_eq!(snapshot.top_k("nested", 5), [file.as_path()]);
                snapshot.refresh().unwrap();
            }
        }
        let explicit = Search::in_dir(&file)
            .also_in(&outer)
            .name_exact("nested.rs")
            .min_depth(1)
            .threads(threads)
            .snapshot()
            .unwrap();
        assert_eq!(explicit.top_k("", 1), [file.as_path()]);
        assert_eq!(explicit.top_k("nested", 1), [file.as_path()]);
        assert!(explicit.top_k("subdir/", 1).is_empty());

        let reversed = Search::in_dir(&outer)
            .also_in(inner)
            .name_exact("nested.rs")
            .threads(threads)
            .snapshot()
            .unwrap();
        assert_eq!(
            reversed.top_k("subdir/", 5),
            [outer.join("subdir/nested.rs")]
        );
    }
}

#[cfg(feature = "fuzzy")]
#[test]
fn snapshot_keeps_sibling_root_reached_through_parent_dir_separate() {
    // The second root lexically starts with the first one, but leaves it again.
    let first = std::env::current_dir()
        .unwrap()
        .join("tests/fixtures/subdir");
    let sibling = Path::new("tests/fixtures/subdir/../vendor_pkg");
    let file = sibling.join("ignored.rs");
    for threads in [1, 2] {
        // The sibling as a directory root, then as an explicit file root.
        for second in [sibling, file.as_path()] {
            let snapshot = Search::in_dir(&first)
                .also_in(second)
                .threads(threads)
                .snapshot()
                .unwrap();
            assert!(snapshot.top_k("vendor", 5).is_empty());
            assert_eq!(snapshot.top_k("ignored", 5), [file.as_path()]);
            assert_eq!(snapshot.top_k("nested", 5), [first.join("nested.rs")]);
        }
    }
}

#[test]
fn exclusion_globs_apply_to_explicit_file_roots() {
    let dir = tree(&["secret.txt", "also.TXT", "visible.rs", "folder.txt/keep.rs"]);
    let root = dir.path();
    let secret = root.join("secret.txt");

    assert!(Search::in_dir(&secret)
        .exclude_glob("*.txt")
        .sorted_paths()
        .unwrap()
        .is_empty());

    for threads in [1, 2] {
        let query = Search::in_dir(&secret)
            .also_in(root.join("also.TXT"))
            .also_in(root.join("visible.rs"))
            .glob("*")
            .exclude_glob("*.txt")
            .ignore_case()
            .threads(threads);
        let visible = root.join("visible.rs");
        assert_eq!(
            query.sorted_paths().unwrap(),
            std::slice::from_ref(&visible)
        );
        assert_eq!(
            query.clone().limit(1).build_paths().next(),
            Some(visible.clone())
        );
        #[cfg(feature = "fuzzy")]
        assert_eq!(query.snapshot().unwrap().top_k("", 5), [visible.as_path()]);

        // Naming a directory as a root still searches its children.
        let folder = Search::in_dir(root.join("folder.txt"))
            .exclude_glob("*.txt")
            .threads(threads);
        assert_eq!(
            folder.sorted_paths().unwrap(),
            [root.join("folder.txt/keep.rs")]
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_directory_roots_are_omitted_from_explicit_searches() {
    use std::os::unix::fs::symlink;
    let d = tree(&["real/file", "real/sub/nested"]);
    let root = d.path().join("link");
    symlink(d.path().join("real"), &root).unwrap();
    symlink(d.path().join("real/sub"), root.join("alias")).unwrap();
    let file = d.path().join("file-link");
    symlink(d.path().join("real/file"), &file).unwrap();

    for threads in [1, 2] {
        let q = Search::in_dir(&root)
            .files_and_directories()
            .threads(threads);
        assert_eq!(
            q.sorted_paths().unwrap(),
            ["alias", "file", "sub", "sub/nested"].map(|name| root.join(name))
        );
        let first = q.clone().limit(1).walk().unwrap();
        let first = first.map(|e| e.unwrap().into_path()).collect::<Vec<_>>();
        assert_eq!(first.len(), 1);
        assert_ne!(first[0], root);
        #[cfg(feature = "fuzzy")]
        {
            let snapshot = q.snapshot().unwrap();
            assert_eq!(snapshot.len(), 4);
            assert!(!snapshot.top_k("", 5).contains(&root.as_path()));
        }

        // Links to files and untyped searches keep their roots.
        assert_eq!(
            Search::in_dir(&file)
                .files_and_directories()
                .threads(threads)
                .sorted_paths()
                .unwrap(),
            std::slice::from_ref(&file)
        );
        assert!(SearchBuilder::default()
            .location(&root)
            .threads(threads)
            .sorted_paths()
            .unwrap()
            .contains(&root));
    }
}

#[cfg(unix)]
#[test]
fn filters_check_the_target_of_a_linked_file_root() {
    use std::time::SystemTime;
    let d = tempdir().unwrap();
    let (target, link) = (d.path().join("real.txt"), d.path().join("link.txt"));
    fs::write(&target, vec![0; 8 * 1024]).unwrap();
    let hour = Duration::from_secs(3600);
    let hour_ago = SystemTime::now() - hour;
    fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(hour_ago - Duration::from_secs(86_400))
        .unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let kb = FileSize::Kilobyte;

    for threads in [1, 2] {
        let q = Search::in_dir(&link).threads(threads);
        let mut found = vec![
            ("no filter", q.clone()),
            ("max_file_size", q.clone().max_file_size(kb(8.0))),
            ("larger", q.clone().file_size_greater(kb(4.0))),
            ("equal", q.clone().file_size_equal(kb(8.0))),
            ("modified_before", q.clone().modified_before(hour_ago)),
        ];
        // Some filesystems do not record creation times.
        if let Ok(created) = fs::metadata(&target).unwrap().created() {
            found.push(("created_at", q.clone().created_at(created)));
        }
        for (name, q) in found {
            assert_eq!(
                q.sorted_paths().unwrap(),
                std::slice::from_ref(&link),
                "{name} with {threads} threads"
            );
        }
        for (name, q) in [
            ("max_file_size", q.clone().max_file_size(kb(4.0))),
            ("smaller", q.clone().file_size_smaller(kb(4.0))),
            ("modified_within", q.clone().modified_within(hour)),
            ("modified_after", q.clone().modified_after(hour_ago)),
        ] {
            assert!(
                q.sorted_paths().unwrap().is_empty(),
                "{name} with {threads} threads"
            );
        }
    }
}

// `threads(0)` keeps the automatic worker count, so it is the reference for
// searches that leave `threads` unset. Those are lazy on musl.
fn assert_same_as_automatic_threads(name: &str, query: &SearchBuilder) -> Vec<String> {
    let reference = if cfg!(all(target_os = "linux", target_env = "musl")) {
        1
    } else {
        0
    };
    let run = |q: SearchBuilder| {
        let mut items: Vec<_> = q
            .build_results()
            .map(|r| match r {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(error) => format!("error: {error}"),
            })
            .collect();
        items.sort_unstable();
        items
    };
    let items = run(query.clone());
    assert_eq!(items, run(query.clone().threads(reference)), "{name}");
    items
}

#[test]
fn file_roots_give_the_same_results_with_default_threads() {
    let d = tree(&["a.rs", "b.txt", ".hidden", "ignored.log", "dir/child.rs"]);
    let root = d.path();
    fs::write(root.join(".ignore"), "*.log\n").unwrap();
    let at = |name: &str| root.join(name);
    let show = |name: &str| at(name).to_string_lossy().into_owned();
    let same = assert_same_as_automatic_threads;

    let one = Search::in_dir(at("a.rs"));
    assert_eq!(same("one file", &one), [show("a.rs")]);
    for name in [".hidden", "ignored.log"] {
        assert_eq!(same(name, &Search::in_dir(at(name))), [show(name)]);
    }

    let several = one.clone().also_in(at("b.txt")).also_in(at("ignored.log"));
    assert_eq!(same("several files", &several).len(), 3);
    assert_eq!(
        same("extension", &several.clone().extensions(["rs"])).len(),
        1
    );
    assert_eq!(same("size", &several.clone().max_file_size(4_u64)).len(), 0);
    assert_eq!(same("limit 0", &several.clone().limit(0)).len(), 0);
    assert_eq!(several.clone().limit(1).build_results().count(), 1);
    assert_eq!(same("depth 0", &several.clone().depth(0)).len(), 3);
    assert_eq!(same("min depth", &several.clone().min_depth(1)).len(), 0);
    assert_eq!(same("directories", &several.directories()).len(), 0);

    // Repeats keep one result, in whichever spelling arrives first. On Unix a
    // spelling with `..` counts as another path.
    let repeats = one.clone().also_in(at("a.rs")).also_in(at("./a.rs"));
    assert_eq!(repeats.build().count(), 1);
    let parent = one.clone().also_in(at("dir/../a.rs"));
    assert_eq!(parent.build().count(), if cfg!(windows) { 1 } else { 2 });

    let mixed = one.clone().also_in(at("dir"));
    assert_eq!(
        same("file and directory", &mixed),
        [
            show("a.rs"),
            at("dir").join("child.rs").to_string_lossy().into_owned()
        ]
    );
    assert_eq!(same("directory", &Search::in_dir(at("dir"))).len(), 1);

    let missing = same("missing", &Search::in_dir(at("missing")));
    assert_eq!(missing.len(), 1);
    assert!(missing[0].starts_with("error: "));
    let partly = same("file and missing", &one.also_in(at("missing")));
    assert_eq!(partly, [show("a.rs"), missing[0].clone()]);

    let mut limited = Search::in_dir(at("missing"))
        .also_in(at("a.rs"))
        .also_in(at("b.txt"))
        .limit(1)
        .build_results();
    assert!(matches!(limited.next(), Some(Err(SearchError::Walk(_)))));
    assert!(limited.next().unwrap().is_ok());
    assert!(limited.next().is_none());

    let untyped = SearchBuilder::default().location(at("a.rs"));
    assert_eq!(same("untyped", &untyped), [show("a.rs")]);
    assert_eq!(untyped.build().collect::<Vec<_>>(), [show("a.rs")]);
}

#[test]
fn file_roots_finish_after_all_callbacks_even_when_results_are_deduplicated() {
    let d = tree(&["keep", "skip"]);
    let keep = d.path().join("keep");
    let skip = d.path().join("skip");
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    // More matches than fit in the result queue. Each root is visited, even
    // when its result is filtered out or duplicates an earlier result.
    let q = Search::in_dir(&keep)
        .more_locations(vec![keep.clone(); 300])
        .also_in(&skip)
        .custom_filter(move |entry| {
            count.fetch_add(1, Ordering::Relaxed);
            entry.path() != skip
        });
    assert_eq!(q.clone().limit(0).build_paths().count(), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(q.build_paths().collect::<Vec<_>>(), [keep]);
    assert_eq!(calls.load(Ordering::Relaxed), 302);
}

#[test]
fn child_files_do_not_finish_a_mixed_root_search() {
    let d = tree(&["root", "dir/a", "dir/b", "dir/c", "dir/sub/last"]);
    let q = Search::in_dir(d.path().join("root")).also_in(d.path().join("dir"));
    assert_eq!(assert_same_as_automatic_threads("mixed", &q).len(), 5);
    let q = q.also_in(d.path().join("missing"));
    let items = assert_same_as_automatic_threads("missing and mixed", &q);
    assert_eq!(items.len(), 6);
    assert_eq!(items.iter().filter(|s| s.starts_with("error: ")).count(), 1);
}

#[cfg(unix)]
#[test]
fn linked_file_roots_give_the_same_results_with_default_threads() {
    use std::os::unix::fs::symlink;
    let d = tree(&["dir/child.rs"]);
    let at = |name: &str| d.path().join(name);
    fs::write(at("big.txt"), vec![0; 8 * 1024]).unwrap();
    for (target, link) in [
        ("big.txt", "to-file"),
        ("to-file", "to-link"),
        ("dir", "to-dir"),
        ("missing", "broken"),
    ] {
        symlink(at(target), at(link)).unwrap();
    }
    let kb = FileSize::Kilobyte;
    for follow in [false, true] {
        for name in ["to-file", "to-link", "to-dir", "broken"] {
            let q = Search::in_dir(at(name)).follow_links(follow);
            let items = assert_same_as_automatic_threads(name, &q);
            if name != "broken" {
                assert_eq!(items.len(), 1, "{name}");
                assert!(!items[0].starts_with("error: "), "{name}");
            }
            assert_same_as_automatic_threads(name, &q.clone().files_and_directories());
            assert_same_as_automatic_threads(name, &q.also_in(at("big.txt")));
        }
        // Size filters see the target, not the link.
        let q = Search::in_dir(at("to-file")).follow_links(follow);
        for (q, found) in [
            (q.clone().file_size_equal(kb(8.0)), 1),
            (q.clone().max_file_size(kb(4.0)), 0),
            (q.clone().modified_within(Duration::from_secs(3600)), 1),
        ] {
            assert_eq!(assert_same_as_automatic_threads("filter", &q).len(), found);
        }
    }
}

#[test]
fn file_root_filters_stay_in_the_background_and_catch_panics() {
    let d = tree(&["a.rs", "b.rs"]);
    let q = Search::in_dir(d.path().join("a.rs"));
    let threads = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&threads);
    let logged = q.clone().custom_filter(move |_| {
        log.lock().unwrap().push(std::thread::current().id());
        true
    });
    assert_eq!(logged.build().count(), 1);
    let threads = threads.lock().unwrap();
    assert_eq!(threads.len(), 1);
    let lazy = cfg!(all(target_os = "linux", target_env = "musl"));
    assert_eq!(threads[0] == std::thread::current().id(), lazy);

    for q in [q.clone(), q.also_in(d.path().join("b.rs"))] {
        let q = q.custom_filter(|_| panic!("expected test panic"));
        let mut results = q.build_results();
        assert!(matches!(
            results.next(),
            Some(Err(SearchError::FilterPanicked))
        ));
        assert!(results.next().is_none());
        assert_eq!(q.build().count(), 0);
    }
}

// Two predicates that each wait for the other finish only when they overlap.
#[cfg(not(all(target_os = "linux", target_env = "musl")))]
#[test]
fn slow_filters_on_several_file_roots_run_in_parallel() {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }
    let d = tree(&["a.rs", "b.rs"]);
    let started = AtomicUsize::new(0);
    let q = Search::in_dir(d.path().join("a.rs"))
        .also_in(d.path().join("b.rs"))
        .custom_filter(move |_| {
            started.fetch_add(1, Ordering::SeqCst);
            let begin = std::time::Instant::now();
            while started.load(Ordering::SeqCst) < 2 {
                if begin.elapsed() > Duration::from_secs(10) {
                    return false;
                }
                std::thread::yield_now();
            }
            true
        });
    assert_eq!(q.build().count(), 2);
}
