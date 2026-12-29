use rust_search::{
    relative_path, similarity_sort, Explanation, FileSize, FilterExt, Search, SearchBuilder,
    SearchError,
};
use std::{
    fs,
    path::{Path, PathBuf},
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
fn search_input_preserves_only_explicit_strict_mode() {
    let d = tree(&["foo.rs", "myfoo.rs"]);
    let root = d.path();
    let q = SearchBuilder::default().location(root).files();
    let fresh = paths(&q.clone().search_input("foo"), root);
    assert_eq!(fresh, ["foo.rs", "myfoo.rs"]);
    let replaced = q.clone().name_exact("old").search_input("foo");
    assert_eq!(paths(&replaced, root), fresh);
    assert_eq!(paths(&replaced.strict(), root), ["foo.rs"]);

    let strict = q.strict().name_contains("old").search_input("foo");
    assert_eq!(paths(&strict, root), ["foo.rs"]);
}

#[test]
fn strict_leaves_literal_name_searches_unchanged() {
    let d = tree(&["hello.rs", "ell.rs", "world.txt"]);
    let root = d.path();
    let plain = SearchBuilder::default().location(root).files();
    for q in [plain.clone(), plain.clone().extensions(["rs"])] {
        let contains = ["ell.rs", "hello.rs"];
        let after = q.clone().name_contains("ell").strict();
        assert_eq!(paths(&after, root), contains);
        let before = q.clone().strict().name_contains("ell");
        assert_eq!(paths(&before, root), contains);
        assert_eq!(paths(&q.name_contains("ell"), root), contains);
    }

    let stem = plain.clone().extensions(["rs"]);
    for (q, name) in [(plain.clone(), "ell.rs"), (stem.clone(), "ell")] {
        let after = q.clone().name_exact(name).strict();
        assert_eq!(paths(&after, root), ["ell.rs"]);
        assert_eq!(paths(&q.strict().name_exact(name), root), ["ell.rs"]);
    }

    // The explicit choice still applies to a later legacy search.
    let legacy = stem.name_contains("old").strict().search_input("ell");
    assert_eq!(paths(&legacy, root), ["ell.rs"]);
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
fn explain_validates_threads() {
    let d = tree(&["lib.rs"]);
    let q = Search::in_dir(d.path()).threads(257);
    assert!(matches!(q.walk(), Err(SearchError::InvalidOptions(_))));
    assert!(matches!(
        q.explain("lib.rs"),
        Err(SearchError::InvalidOptions(_))
    ));
    for threads in [0, 256] {
        assert_eq!(
            q.clone().threads(threads).explain("lib.rs").unwrap(),
            Explanation::Match
        );
    }
}

#[test]
fn explain_validates_depth_before_reporting_exclusions() {
    let d = tree(&["lib.rs", "src/lib.rs"]);
    let q = Search::in_dir(d.path()).min_depth(3).depth(1);
    assert!(matches!(q.walk(), Err(SearchError::InvalidOptions(_))));
    assert!(matches!(
        q.explain("lib.rs"),
        Err(SearchError::InvalidOptions(_))
    ));
    let q = q.min_depth(1);
    assert_eq!(q.explain("lib.rs").unwrap(), Explanation::Match);
    assert_eq!(q.explain("src/lib.rs").unwrap(), Explanation::Depth);
}

#[test]
fn explain_validates_only_the_primary_root_and_ignores_limits() {
    let d = tree(&["lib.rs"]);
    let q = Search::in_dir(d.path()).more_locations(vec!["-"]).limit(0);
    assert!(matches!(q.walk(), Err(SearchError::InvalidOptions(_))));
    assert_eq!(q.explain("lib.rs").unwrap(), Explanation::Match);
    assert!(matches!(
        Search::in_dir("-").explain("lib.rs"),
        Err(SearchError::InvalidOptions(_))
    ));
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

#[test]
fn exclusion_globs_apply_to_directory_roots_in_results_only() {
    let dir = tree(&["skip/one.rs", "skip/nested/two.rs"]);
    let root = dir.path().join("skip");
    let children = [
        root.join("nested"),
        root.join("nested/two.rs"),
        root.join("one.rs"),
    ];
    let mut with_root = vec![root.clone()];
    with_root.extend_from_slice(&children);

    for threads in [1, 2] {
        let fixtures = SearchBuilder::default()
            .location("tests/fixtures")
            .glob("fixtures")
            .exclude_glob("fixtures")
            .threads(threads);
        assert!(fixtures.sorted_paths().unwrap().is_empty());

        // Omitting the root still searches its children.
        let query = SearchBuilder::default().location(&root).threads(threads);
        let results = |q: SearchBuilder| q.sorted_paths().unwrap();
        assert_eq!(results(query.clone().exclude_glob("skip")), children);

        // Other exclusions keep the root. `exclude_dir` only prunes children.
        assert_eq!(results(query.clone().exclude_glob("other")), with_root);
        assert_eq!(results(query.exclude_dir("skip")), with_root);
    }
}

#[cfg(unix)]
#[test]
fn exclusion_globs_apply_to_symlinked_directory_roots() {
    let dir = tree(&["real/one.rs", "real/nested/two.rs"]);
    let root = dir.path().join("link");
    std::os::unix::fs::symlink(dir.path().join("real"), &root).unwrap();

    for threads in [1, 2] {
        let query = SearchBuilder::default()
            .location(&root)
            .exclude_glob("link")
            .threads(threads);
        assert_eq!(
            query.sorted_paths().unwrap(),
            [
                root.join("nested"),
                root.join("nested/two.rs"),
                root.join("one.rs"),
            ],
            "{threads} threads"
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

#[test]
fn ext_keeps_a_leading_dot_that_a_quantifier_applies_to() {
    let d = tree(&["main.rs", "app.js", "notes.txt", "x.c", "README", "x.{foo"]);
    let root = d.path();
    let q = Search::in_dir(root);
    let found = |ext: &str| paths(&q.clone().ext(ext), root);

    for ext in [".*s", ".+s", ".?s", ".{2}"] {
        assert_eq!(found(ext), ["app.js", "main.rs"], "{ext}");
    }
    assert_eq!(found(".*s|txt"), ["app.js", "main.rs", "notes.txt"]);

    // The dot still belongs to the pattern alongside a name filter or ignore_case.
    let strict = q.clone().search_input("main").strict().ext(".*s");
    assert_eq!(paths(&strict, root), ["main.rs"]);
    let insensitive = q.clone().ext(".*S");
    assert!(paths(&insensitive, root).is_empty());
    assert_eq!(
        paths(&insensitive.ignore_case(), root),
        ["app.js", "main.rs"]
    );
}

#[test]
fn ext_still_drops_a_shorthand_leading_dot() {
    let d = tree(&[
        "main.rs",
        "app.js",
        "mod.ts",
        "notes.txt",
        "a.lnk",
        "b.exe",
        "x.crs",
        "README",
        "x.{foo",
    ]);
    let root = d.path();
    let q = Search::in_dir(root);
    for (ext, expected) in [
        (".rs", &["main.rs"][..]),
        (".lnk|.exe", &["a.lnk", "b.exe"]),
        (".(js|ts)", &["app.js", "mod.ts"]),
        (".[jt]s", &["app.js", "mod.ts"]),
        (".rs|txt", &["main.rs", "notes.txt"]),
        // Not shorthand: only the first dot can be dropped.
        ("txt|.rs", &["notes.txt", "x.crs"]),
        // Invalid as a regex, so matched literally.
        (".{foo", &["x.{foo"]),
    ] {
        assert_eq!(paths(&q.clone().ext(ext), root), expected, "{ext}");
    }
    for ext in ["*", ".*"] {
        assert_eq!(paths(&q.clone().ext(ext), root).len(), 9, "{ext}");
    }
}

/// Sorted pairs of full and root-relative paths, the same at 1 and 3 threads.
fn relative_paths(q: &SearchBuilder) -> Vec<(PathBuf, PathBuf)> {
    let results = |n| {
        let mut found: Vec<_> = q
            .clone()
            .threads(n)
            .walk()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.path().to_owned(), relative_path(&entry).to_owned())
            })
            .collect();
        found.sort();
        found
    };
    let serial = results(1);
    assert_eq!(serial, results(3));
    serial
}

#[test]
fn relative_path_uses_the_root_that_satisfied_the_glob() {
    let d = tree(&[
        "notes.md",
        "source/one.rs",
        "source/tests/deep/three.rs",
        "source/tests/two.rs",
    ]);
    let root = d.path();
    let source = root.join("source");
    let notes = root.join("notes.md");
    let expected = [
        (notes.clone(), "notes.md".into()),
        (source.join("one.rs"), "source/one.rs".into()),
        (
            source.join("tests/deep/three.rs"),
            "tests/deep/three.rs".into(),
        ),
        (source.join("tests/two.rs"), "source/tests/two.rs".into()),
    ];
    // Only the outer root satisfies `source/...` and only the inner one
    // satisfies `tests/...`, whichever of them comes first.
    for (first, second) in [(root, source.as_path()), (source.as_path(), root)] {
        let q = Search::in_dir(first)
            .also_in(second)
            .also_in(&notes)
            .glob("source/*.rs")
            .glob("source/tests/*.rs")
            .glob("tests/deep/*.rs")
            .glob("notes.md");
        assert_eq!(relative_paths(&q), expected);
    }
}

#[test]
fn relative_path_of_a_root_is_its_filename() {
    let d = tree(&["project/src/lib.rs"]);
    let project = d.path().join("project");
    let file = project.join("src/lib.rs");
    assert_eq!(
        relative_paths(&Search::in_dir(&file)),
        [(file.clone(), "lib.rs".into())]
    );
    assert_eq!(
        relative_paths(&SearchBuilder::default().location(&project)),
        [
            (project.clone(), "project".into()),
            (project.join("src"), "src".into()),
            (file, "src/lib.rs".into()),
        ]
    );
}

#[test]
fn relative_path_of_a_root_without_a_filename_is_unchanged() {
    for root in [".", "..", "/"] {
        let q = SearchBuilder::default().location(root).depth(0);
        assert_eq!(relative_paths(&q), [(root.into(), root.into())]);
    }
    let q = Search::in_dir(".").depth(2).glob("src/lib.rs");
    assert_eq!(
        relative_paths(&q),
        [(Path::new(".").join("src/lib.rs"), "src/lib.rs".into())]
    );
}
