#![cfg(test)]

//! Unit tests for the crate and its related test suites.

#![allow(clippy::unwrap_used)]

use super::*;
use pretty_assertions::assert_eq;
use std::fs;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tempfile::TempDir;

#[test]
fn verify_score_is_none_for_non_match() {
    let mut utf32buf = Vec::<char>::new();
    let line = "hello";
    let mut matcher = Matcher::new(Config::DEFAULT);
    let haystack: Utf32Str<'_> = Utf32Str::new(line, &mut utf32buf);
    let pattern = create_pattern("zzz");
    let score = pattern.score(haystack, &mut matcher);
    assert_eq!(score, None);
}

#[test]
fn tie_breakers_sort_by_path_when_scores_equal() {
    let mut matches = vec![
        (100, "b_path".to_string()),
        (100, "a_path".to_string()),
        (90, "zzz".to_string()),
    ];

    sort_matches(&mut matches);

    // Highest score first; ties broken alphabetically.
    let expected = vec![
        (100, "a_path".to_string()),
        (100, "b_path".to_string()),
        (90, "zzz".to_string()),
    ];

    assert_eq!(matches, expected);
}

#[test]
fn matching_filenames_survive_the_path_result_limit() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("viewmodel");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("build.gradle.kts"), "").unwrap();
    let source = Path::new("feature").join("src");
    fs::create_dir_all(root.path().join(&source)).unwrap();
    let filename = source.join("ChatViewModel.kt");
    fs::write(root.path().join(&filename), "").unwrap();

    let search = |query, limit| {
        run(
            query,
            vec![root.path().to_path_buf()],
            FileSearchOptions {
                limit: NonZero::new(limit).unwrap(),
                ..Default::default()
            },
            /*cancel_flag*/ None,
        )
        .unwrap()
        .matches
    };
    for i in 0..80 {
        fs::create_dir_all(root.path().join(format!("parent-{i}/viewmodel"))).unwrap();
    }
    let hits = search("ViewModel", 2);
    assert_eq!(hits[0].match_type, MatchType::Directory);
    assert_eq!(hits[1].path, filename);
    assert_eq!(search("VM", 1)[0].path, filename);
    fs::create_dir(root.path().join("src")).unwrap();
    for i in 0..80 {
        fs::write(root.path().join(format!("source-{i}.rs")), "").unwrap();
    }
    assert_eq!(search("src", 1)[0].path, Path::new("src"));
    fs::write(root.path().join(&source).join("src"), "").unwrap();
    assert_eq!(search("src", 1)[0].path, source.join("src"));
    assert_eq!(
        search(&format!("viewmodel{}", std::path::MAIN_SEPARATOR), 1)[0].path,
        Path::new("viewmodel").join("build.gradle.kts")
    );
}

#[test]
fn highlights_use_scalar_offsets_for_basename_and_full_path_matches() {
    let root = TempDir::new().unwrap();
    let parent = Path::new("e\u{301}");
    let path = parent.join("👩‍💻target.txt");
    fs::create_dir(root.path().join(parent)).unwrap();
    fs::write(root.path().join(&path), "").unwrap();

    for (query, expected) in [
        ("target", vec![6, 7, 8, 9, 10, 11]),
        ("e👩t", vec![0, 1, 3, 4, 5, 6]),
    ] {
        let result = run(
            query,
            vec![root.path().to_path_buf()],
            FileSearchOptions {
                index_unit: Some(IndexUnit::Scalar),
                ..Default::default()
            },
            /*cancel_flag*/ None,
        )
        .unwrap();
        let [matched] = result.matches.as_slice() else {
            panic!("expected one match for {query}");
        };
        assert_eq!((&matched.path, &matched.indices), (&path, &Some(expected)));
    }
}

#[test]
fn overlapping_roots_share_result_slots_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().to_path_buf();
    let child = parent.join("sub");
    fs::create_dir(&child).unwrap();
    let expected = [parent.clone(), child.clone()].map(|root| (root, PathBuf::from("target.txt")));
    for (root, path) in &expected {
        fs::write(root.join(path), "").unwrap();
    }

    for roots in [
        vec![parent.clone(), child.clone(), parent.clone()],
        vec![child.clone(), parent, child],
    ] {
        let result = run(
            "target",
            roots,
            FileSearchOptions {
                limit: NonZero::new(2).unwrap(),
                ..Default::default()
            },
            /*cancel_flag*/ None,
        )
        .unwrap();
        let mut paths: Vec<_> = result
            .matches
            .into_iter()
            .map(|m| (m.root, m.path))
            .collect();
        paths.sort();
        assert_eq!(result.total_match_count, expected.len());
        assert_eq!(paths, expected);
    }
}

#[test]
fn file_name_from_path_uses_basename() {
    assert_eq!(file_name_from_path("foo/bar.txt"), "bar.txt");
}

#[test]
fn file_name_from_path_falls_back_to_full_path() {
    assert_eq!(file_name_from_path(""), "");
}

#[derive(Default)]
pub(super) struct RecordingReporter {
    updates: Mutex<Vec<FileSearchSnapshot>>,
    complete_times: Mutex<Vec<Instant>>,
    complete_cv: Condvar,
    update_cv: Condvar,
}

impl RecordingReporter {
    fn wait_until<T, F>(
        &self,
        mutex: &Mutex<T>,
        cv: &Condvar,
        timeout: Duration,
        mut predicate: F,
    ) -> bool
    where
        F: FnMut(&T) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut state = mutex.lock().unwrap();
        loop {
            if predicate(&state) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next_state, wait_result) = cv.wait_timeout(state, remaining).unwrap();
            state = next_state;
            if wait_result.timed_out() {
                return predicate(&state);
            }
        }
    }

    fn wait_for_complete(&self, timeout: Duration) -> bool {
        self.wait_until(
            &self.complete_times,
            &self.complete_cv,
            timeout,
            |completes| !completes.is_empty(),
        )
    }
    fn clear(&self) {
        self.updates.lock().unwrap().clear();
        self.complete_times.lock().unwrap().clear();
    }

    fn updates(&self) -> Vec<FileSearchSnapshot> {
        self.updates.lock().unwrap().clone()
    }

    fn wait_for_updates_at_least(&self, min_len: usize, timeout: Duration) -> bool {
        self.wait_until(&self.updates, &self.update_cv, timeout, |updates| {
            updates.len() >= min_len
        })
    }

    fn snapshot(&self) -> FileSearchSnapshot {
        self.updates
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

impl SessionReporter for RecordingReporter {
    fn on_update(&self, snapshot: &FileSearchSnapshot) {
        let mut updates = self.updates.lock().unwrap();
        updates.push(snapshot.clone());
        self.update_cv.notify_all();
    }

    fn on_complete(&self) {
        {
            let mut complete_times = self.complete_times.lock().unwrap();
            complete_times.push(Instant::now());
        }
        self.complete_cv.notify_all();
    }
}

fn create_temp_tree(file_count: usize) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..file_count {
        let path = dir.path().join(format!("file-{i:04}.txt"));
        fs::write(path, format!("contents {i}")).unwrap();
    }
    dir
}

#[test]
fn session_scanned_file_count_is_monotonic_across_queries() {
    let dir = create_temp_tree(/*file_count*/ 200);
    let reporter = Arc::new(RecordingReporter::default());
    let session = create_session(
        vec![dir.path().to_path_buf()],
        FileSearchOptions::default(),
        reporter.clone(),
        /*cancel_flag*/ None,
    )
    .expect("session");

    session.update_query("file-00");
    thread::sleep(Duration::from_millis(20));
    let first_snapshot = reporter.snapshot();
    session.update_query("file-01");
    thread::sleep(Duration::from_millis(20));
    let second_snapshot = reporter.snapshot();
    let _ = reporter.wait_for_complete(Duration::from_secs(5));
    let completed_snapshot = reporter.snapshot();

    assert!(second_snapshot.scanned_file_count >= first_snapshot.scanned_file_count);
    assert!(completed_snapshot.scanned_file_count >= second_snapshot.scanned_file_count);
}

#[test]
fn session_streams_updates_before_walk_complete() {
    let dir = tempfile::tempdir().unwrap();
    let reporter = Arc::new(RecordingReporter::default());
    let (work_tx, work_rx) = unbounded();
    let notify_tx = work_tx.clone();
    let nucleo = Nucleo::new(
        Config::DEFAULT.match_paths(),
        Arc::new(move || {
            let _ = notify_tx.send(WorkSignal::NucleoNotify);
        }),
        /*num_threads*/ Some(1),
        /*columns*/ 1,
    );
    let injector = nucleo.injector();
    let inner = Arc::new(SessionInner {
        search_directories: vec![dir.path().to_path_buf()],
        limit: 50,
        threads: 1,
        index_unit: None,
        respect_gitignore: true,
        cancelled: Arc::new(AtomicBool::new(false)),
        shutdown: Arc::new(AtomicBool::new(false)),
        reporter: reporter.clone(),
        work_tx,
    });
    let session = FileSearchSession {
        inner: inner.clone(),
    };
    let worker = thread::spawn(move || matcher_worker(inner, work_rx, nucleo));

    // Feed a walk result directly so a fast filesystem cannot finish the walk
    // before the matcher has a chance to publish a streaming update.
    injector.push(
        IndexedEntry::Ascii {
            root_idx: 0,
            match_type: MatchType::File,
        },
        |_, columns| columns[0] = Utf32String::from("file-0000.txt"),
    );
    session.update_query("file-0");
    assert!(reporter.wait_until(
        &reporter.updates,
        &reporter.update_cv,
        Duration::from_secs(5),
        |updates| updates.iter().any(|snapshot| {
            !snapshot.walk_complete
                && snapshot.query == "file-0"
                && snapshot
                    .matches
                    .iter()
                    .any(|matched| matched.path == Path::new("file-0000.txt"))
        }),
    ));
    session
        .inner
        .work_tx
        .send(WorkSignal::WalkComplete)
        .unwrap();
    assert!(reporter.wait_for_complete(Duration::from_secs(5)));
    drop(session);
    worker.join().unwrap().unwrap();
}

#[test]
fn session_accepts_query_updates_after_walk_complete() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("alpha.txt"), "alpha").unwrap();
    fs::write(dir.path().join("beta.txt"), "beta").unwrap();
    let reporter = Arc::new(RecordingReporter::default());
    let session = create_session(
        vec![dir.path().to_path_buf()],
        FileSearchOptions::default(),
        reporter.clone(),
        /*cancel_flag*/ None,
    )
    .expect("session");

    session.update_query("alpha");
    assert!(reporter.wait_for_complete(Duration::from_secs(5)));
    let updates_before = reporter.updates().len();

    session.update_query("beta");
    assert!(reporter.wait_for_updates_at_least(updates_before + 1, Duration::from_secs(5),));

    let updates = reporter.updates();
    let last_update = updates.last().cloned().expect("update");
    assert!(
        last_update
            .matches
            .iter()
            .any(|file_match| file_match.path.to_string_lossy().contains("beta.txt"))
    );
}

#[test]
fn session_emits_complete_when_query_changes_with_no_matches() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("alpha.txt"), "alpha").unwrap();
    fs::write(dir.path().join("beta.txt"), "beta").unwrap();
    let reporter = Arc::new(RecordingReporter::default());
    let session = create_session(
        vec![dir.path().to_path_buf()],
        FileSearchOptions::default(),
        reporter.clone(),
        /*cancel_flag*/ None,
    )
    .expect("session");

    session.update_query("asdf");
    assert!(reporter.wait_for_complete(Duration::from_secs(5)));

    let completed_snapshot = reporter.snapshot();
    assert_eq!(completed_snapshot.matches, Vec::new());
    assert_eq!(completed_snapshot.total_match_count, 0);

    reporter.clear();

    session.update_query("asdfa");
    assert!(reporter.wait_for_complete(Duration::from_secs(5)));
    assert!(!reporter.updates().is_empty());
}

#[test]
fn dropping_session_does_not_cancel_siblings_with_shared_cancel_flag() {
    let root_a = create_temp_tree(/*file_count*/ 200);
    let root_b = create_temp_tree(/*file_count*/ 4_000);
    let cancel_flag = Arc::new(AtomicBool::new(false));

    let reporter_a = Arc::new(RecordingReporter::default());
    let session_a = create_session(
        vec![root_a.path().to_path_buf()],
        FileSearchOptions::default(),
        reporter_a,
        Some(cancel_flag.clone()),
    )
    .expect("session_a");

    let reporter_b = Arc::new(RecordingReporter::default());
    let session_b = create_session(
        vec![root_b.path().to_path_buf()],
        FileSearchOptions::default(),
        reporter_b.clone(),
        Some(cancel_flag),
    )
    .expect("session_b");

    session_a.update_query("file-0");
    session_b.update_query("file-1");

    thread::sleep(Duration::from_millis(5));
    drop(session_a);

    let completed = reporter_b.wait_for_complete(Duration::from_secs(5));
    assert_eq!(completed, true);
}

#[test]
fn session_emits_updates_when_query_changes() {
    let dir = create_temp_tree(/*file_count*/ 200);
    let reporter = Arc::new(RecordingReporter::default());
    let session = create_session(
        vec![dir.path().to_path_buf()],
        FileSearchOptions::default(),
        reporter.clone(),
        /*cancel_flag*/ None,
    )
    .expect("session");

    session.update_query("zzzzzzzz");
    let completed = reporter.wait_for_complete(Duration::from_secs(5));
    assert!(completed);

    reporter.clear();

    session.update_query("zzzzzzzzq");
    let completed = reporter.wait_for_complete(Duration::from_secs(5));
    assert!(completed);

    let updates = reporter.updates();
    assert_eq!(updates.len(), 1);
}

#[test]
fn run_returns_matches_for_query() {
    let dir = create_temp_tree(/*file_count*/ 40);
    let options = FileSearchOptions {
        limit: NonZero::new(20).unwrap(),
        exclude: Vec::new(),
        threads: NonZero::new(2).unwrap(),
        index_unit: None,
        respect_gitignore: true,
    };
    let results = run(
        "file-000",
        vec![dir.path().to_path_buf()],
        options,
        /*cancel_flag*/ None,
    )
    .expect("run ok");

    assert!(!results.matches.is_empty());
    assert!(results.total_match_count >= results.matches.len());
    assert!(
        results
            .matches
            .iter()
            .any(|m| m.path.to_string_lossy().contains("file-0000.txt"))
    );
}

#[test]
fn run_returns_directory_matches_for_query() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("docs/guides")).unwrap();
    fs::write(dir.path().join("docs/guides/intro.md"), "intro").unwrap();
    fs::write(dir.path().join("docs/readme.md"), "readme").unwrap();

    let results = run(
        "guides",
        vec![dir.path().to_path_buf()],
        FileSearchOptions {
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            threads: NonZero::new(2).unwrap(),
            index_unit: None,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )
    .expect("run ok");

    assert!(results.matches.iter().any(|m| {
        m.path == std::path::Path::new("docs").join("guides")
            && m.match_type == MatchType::Directory
    }));
}

#[cfg(unix)]
#[test]
fn run_classifies_followed_directory_symlink_as_directory() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("guides")).unwrap();
    symlink(dir.path().join("guides"), dir.path().join("guides-link")).unwrap();

    let results = run(
        "guides-link",
        vec![dir.path().to_path_buf()],
        FileSearchOptions::default(),
        /*cancel_flag*/ None,
    )
    .expect("run ok");

    assert!(results.matches.iter().any(|file_match| {
        file_match.path == Path::new("guides-link") && file_match.match_type == MatchType::Directory
    }));
}

/// Ignored files can make an expensive walk produce very few visitor callbacks.
#[test]
fn cancellation_stops_an_active_walk_with_ignored_files() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".gitignore"), "*.tmp\n").unwrap();
    for name in ["a", "b", "c"] {
        let child = dir.path().join(name);
        fs::create_dir(&child).unwrap();
        fs::write(child.join("ignored.tmp"), "").unwrap();
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let inner = Arc::new(SessionInner {
        search_directories: vec![dir.path().to_path_buf()],
        limit: 50,
        threads: 1,
        index_unit: None,
        respect_gitignore: true,
        cancelled: cancelled.clone(),
        shutdown: Arc::new(AtomicBool::new(false)),
        reporter: Arc::new(RecordingReporter::default()),
        work_tx: unbounded().0,
    });
    // The injector calls notify when it adds an entry, so cancellation cannot
    // race ahead of the walk or arrive after it has already finished.
    let nucleo = Nucleo::new(
        Config::DEFAULT.match_paths(),
        Arc::new(move || cancelled.store(true, Ordering::Relaxed)),
        /*num_threads*/ Some(1),
        /*columns*/ 1,
    );
    let injector = nucleo.injector();
    walker_worker(inner, /*override_matcher*/ None, injector.clone());
    // With one walker, cancellation on the root should prevent further indexing.
    assert_eq!(injector.injected_items(), 1);
}

#[test]
fn cancel_exits_run() {
    let dir = create_temp_tree(/*file_count*/ 200);
    let cancel_flag = Arc::new(AtomicBool::new(true));
    let search_dir = dir.path().to_path_buf();
    let options = FileSearchOptions {
        index_unit: None,
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();

    let handle = thread::spawn(move || {
        let result = run("file-", vec![search_dir], options, Some(cancel_flag));
        let _ = tx.send(result);
    });

    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("run should exit after cancellation");
    handle.join().unwrap();

    let results = result.expect("run ok");
    assert_eq!(results.matches, Vec::new());
    assert_eq!(results.total_match_count, 0);
}

/// Regression test for #3493: a parent directory's `.gitignore` with `*`
/// must not suppress files discovered inside a child "repo" directory.
///
/// The fixture intentionally omits `git init` so that no `.git` directory
/// exists. With `require_git(true)`, the walker skips all gitignore
/// processing, making the parent's broad ignore harmless.
#[test]
fn parent_gitignore_outside_repo_does_not_hide_repo_files() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("home");
    let repo = parent.join("repo");
    fs::create_dir_all(repo.join(".vscode")).unwrap();

    fs::write(parent.join(".gitignore"), "*\n!.gitignore\n").unwrap();
    fs::write(
        repo.join(".gitignore"),
        ".vscode/*\n!.vscode/\n!.vscode/settings.json\n!package.json\n",
    )
    .unwrap();
    fs::write(repo.join("package.json"), "{ \"name\": \"demo\" }\n").unwrap();
    fs::write(repo.join(".vscode/settings.json"), "{ \"editor\": true }\n").unwrap();

    let respect_results = run(
        "package",
        vec![repo.clone()],
        FileSearchOptions {
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            threads: NonZero::new(2).unwrap(),
            index_unit: None,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )
    .expect("run ok");
    assert!(
        respect_results
            .matches
            .iter()
            .any(|m| m.path.as_path() == Path::new("package.json"))
    );

    let nested_file_results = run(
        "settings",
        vec![repo],
        FileSearchOptions {
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            threads: NonZero::new(2).unwrap(),
            index_unit: None,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )
    .expect("run ok");
    assert!(
        nested_file_results
            .matches
            .iter()
            .any(|m| m.path.as_path() == Path::new(".vscode/settings.json"))
    );
}

#[test]
fn git_repo_still_respects_local_gitignore_when_enabled() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("home");
    let repo = parent.join("repo");
    fs::create_dir_all(repo.join(".vscode")).unwrap();

    fs::write(parent.join(".gitignore"), "*\n!.gitignore\n").unwrap();
    fs::write(
        repo.join(".gitignore"),
        ".vscode/*\n!.vscode/\n!.vscode/settings.json\n!package.json\n",
    )
    .unwrap();
    fs::write(repo.join("package.json"), "{ \"name\": \"demo\" }\n").unwrap();
    fs::write(repo.join(".vscode/settings.json"), "{ \"editor\": true }\n").unwrap();
    fs::write(
        repo.join(".vscode/extensions.json"),
        "{ \"extensions\": [] }\n",
    )
    .unwrap();

    fs::create_dir_all(repo.join(".git")).unwrap();

    let package_results = run(
        "package",
        vec![repo.clone()],
        FileSearchOptions {
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            threads: NonZero::new(2).unwrap(),
            index_unit: None,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )
    .expect("run ok");
    assert!(
        package_results
            .matches
            .iter()
            .any(|m| m.path.as_path() == Path::new("package.json"))
    );

    let ignored_results = run(
        "extensions.json",
        vec![repo.clone()],
        FileSearchOptions {
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            threads: NonZero::new(2).unwrap(),
            index_unit: None,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )
    .expect("run ok");
    assert!(
        !ignored_results
            .matches
            .iter()
            .any(|m| m.path.as_path() == Path::new(".vscode/extensions.json"))
    );

    let whitelisted_results = run(
        "settings.json",
        vec![repo],
        FileSearchOptions {
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            threads: NonZero::new(2).unwrap(),
            index_unit: None,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )
    .expect("run ok");
    assert!(
        whitelisted_results
            .matches
            .iter()
            .any(|m| m.path.as_path() == Path::new(".vscode/settings.json"))
    );
}

#[path = "matcher_tests.rs"]
mod matcher_tests;
