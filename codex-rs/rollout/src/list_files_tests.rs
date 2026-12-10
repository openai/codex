//! Candidate discovery coverage shared by flat and date-partitioned rollout layouts.

use super::*;
use crate::list::ThreadListLayout;
use pretty_assertions::assert_eq;
use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::UNIX_EPOCH;
use tempfile::TempDir;

#[test]
fn cwd_filters_preserve_missing_path_fallback() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let cwd = dir.path().join("missing");
    assert!(!crate::matches_cwd_filters(&cwd, &[]));
    assert!(!crate::matches_cwd_filters(&cwd, &[dir.path().to_owned()]));
    assert!(crate::matches_cwd_filters(&cwd, &[cwd.join(".")]));
    Ok(())
}

#[cfg(unix)]
#[test]
fn cwd_filters_follow_changed_project_roots_between_rows() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let cwd = dir.path().join("project");
    let alias = dir.path().join("link");
    std::fs::create_dir(&cwd)?;
    std::os::unix::fs::symlink(&cwd, &alias)?;
    let roots = [dir.path().to_owned(), alias.clone()];
    assert!(crate::matches_cwd_filters(&cwd, &roots));
    std::fs::remove_file(&alias)?;
    std::os::unix::fs::symlink(dir.path(), &alias)?;
    assert!(!crate::matches_cwd_filters(&cwd, &roots));
    assert!(crate::matches_cwd_filters(&alias, &roots));
    Ok(())
}

#[tokio::test]
async fn sibling_rollout_candidates_prioritize_first_ancestor_at_capacity() -> anyhow::Result<()> {
    let directory = TempDir::new()?;
    let thread_id = ThreadId::new();
    let child_id = RolloutId::new();
    let sibling_ids: Vec<_> = (0..=MAX_SIBLING_ROLLOUT_IDS)
        .map(|_| RolloutId::new())
        .collect();
    for rollout_id in sibling_ids.iter().copied().chain([child_id]) {
        let file_name = RolloutFileName::new(OffsetDateTime::UNIX_EPOCH, thread_id, rollout_id);
        File::create(directory.path().join(file_name.render()?))?;
    }

    let initial =
        collect_sibling_rollout_ids(directory.path(), thread_id, child_id, sibling_ids[0]).await?;
    let omitted = sibling_ids
        .into_iter()
        .find(|id| !initial.contains(id))
        .expect("one sibling must exceed the candidate limit");
    let prioritized =
        collect_sibling_rollout_ids(directory.path(), thread_id, child_id, omitted).await?;

    assert_eq!(prioritized.len(), MAX_SIBLING_ROLLOUT_IDS);
    assert!(prioritized.contains(&omitted));
    Ok(())
}

#[tokio::test]
async fn dropping_scan_stops_directory_enumeration() -> anyhow::Result<()> {
    let root = TempDir::new()?;
    for name in ["first", "second"] {
        File::create(root.path().join(name))?;
    }
    let path = root.path().to_path_buf();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    let visited = Arc::new(AtomicUsize::new(0));
    let worker_visited = Arc::clone(&visited);
    let task = tokio::spawn(run_scan(move |scan| {
        let mut started_tx = Some(started_tx);
        let result = collect_files(
            &path,
            |name, _| {
                worker_visited.fetch_add(1, Ordering::SeqCst);
                if let Some(started_tx) = started_tx.take() {
                    let _ = started_tx.send(());
                    resume_rx.recv().expect("resume scan");
                }
                Some(name.to_string())
            },
            scan,
        );
        let _ = finished_tx.send(result.as_ref().err().map(io::Error::kind));
        result
    }));
    started_rx.await?;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    resume_tx.send(())?;
    assert_eq!(
        (finished_rx.await?, visited.load(Ordering::SeqCst)),
        (Some(io::ErrorKind::Interrupted), 1),
    );
    Ok(())
}

#[tokio::test]
async fn updated_candidates_preserve_layout_and_plain_sibling_preference() -> io::Result<()> {
    for layout in [ThreadListLayout::Flat, ThreadListLayout::NestedByDate] {
        let root = TempDir::new()?;
        let directory = match layout {
            ThreadListLayout::Flat => root.path().to_path_buf(),
            ThreadListLayout::NestedByDate => root.path().join("2026/09/26"),
        };
        std::fs::create_dir_all(&directory)?;
        let id = Uuid::from_u128(1);
        let path = directory.join(format!("rollout-2026-09-26T10-00-00-{id}.jsonl"));
        File::create(&path)?.set_modified(UNIX_EPOCH + Duration::from_secs(100))?;
        File::create(compression::compressed_rollout_path(&path))?
            .set_modified(UNIX_EPOCH + Duration::from_secs(200))?;
        File::create(directory.join("unrelated.jsonl"))?;
        std::fs::create_dir(directory.join("rollout-2026-09-26T10-00-01-invalid.jsonl"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            &path,
            directory.join(format!(
                "rollout-2026-09-26T10-00-02-{}.jsonl",
                Uuid::from_u128(2)
            )),
        )?;

        let mut scanned = 0;
        let candidates = match layout {
            ThreadListLayout::Flat => {
                collect_flat_files_by_updated_at(root.path(), &mut scanned).await?
            }
            ThreadListLayout::NestedByDate => {
                collect_files_by_updated_at(root.path(), &mut scanned).await?
            }
        };
        assert_eq!(
            (
                scanned,
                candidates
                    .into_iter()
                    .map(|candidate| (candidate.id, candidate.path, candidate.updated_at))
                    .collect::<Vec<_>>()
            ),
            (
                1,
                vec![(
                    id,
                    path,
                    Some(OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(100))
                )]
            ),
        );
    }
    Ok(())
}
