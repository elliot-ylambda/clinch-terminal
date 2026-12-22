use std::path::PathBuf;

use repo_metadata::{RepositoryUpdate, TargetFile};

use super::*;

#[test]
fn should_refresh_metadata_ignores_ignored_file_updates() {
    let mut ignored_update = RepositoryUpdate::default();
    ignored_update
        .modified
        .insert(TargetFile::new(PathBuf::from("/repo/ignored.log"), true));
    assert!(!LocalGitRepoStatusModel::should_refresh_metadata(
        &ignored_update
    ));

    let mut tracked_update = RepositoryUpdate::default();
    tracked_update
        .modified
        .insert(TargetFile::new(PathBuf::from("/repo/src/main.rs"), false));
    assert!(LocalGitRepoStatusModel::should_refresh_metadata(
        &tracked_update
    ));

    let remote_ref_update = RepositoryUpdate {
        remote_ref_updated: true,
        ..Default::default()
    };
    assert!(LocalGitRepoStatusModel::should_refresh_metadata(
        &remote_ref_update
    ));
}

#[cfg(feature = "local_fs")]
#[test]
fn parse_branch_tracking_counts_accepts_git_rev_list_output() {
    assert_eq!(
        LocalGitRepoStatusModel::parse_branch_tracking_counts("2\t3\n"),
        Some((2, 3, 0))
    );
    assert_eq!(
        LocalGitRepoStatusModel::parse_branch_tracking_counts("10 0 4"),
        Some((10, 0, 4))
    );
    assert_eq!(
        LocalGitRepoStatusModel::parse_branch_tracking_counts("error"),
        None
    );
}

#[tokio::test]
async fn concurrent_worktrees_keep_their_own_branch_and_all_changes() -> anyhow::Result<()> {
    use std::fs;

    let dir = tempfile::tempdir()?;
    let repo = git2::Repository::init_opts(
        dir.path().join("repo"),
        git2::RepositoryInitOptions::new().initial_head("main")?,
    )?;
    let author = git2::Signature::now("Test", "test@example.com")?;
    let mut tree = repo.treebuilder(None)?;
    tree.insert("tracked.txt", repo.blob(b"old\n")?, 0o100644)?;
    repo.commit(
        Some("HEAD"),
        &author,
        &author,
        "Baseline",
        &repo.find_tree(tree.write()?)?,
        &[],
    )?;

    let mut reads = Vec::new();
    for i in 1..=8 {
        let name = format!("worktree-{i}");
        let path = dir.path().join(&name);
        repo.worktree(&name, &path, None)?;
        fs::write(path.join("tracked.txt"), "new\n")?;
        fs::write(path.join("untracked.txt"), "line\n".repeat(i))?;
        reads.push(LocalGitRepoStatusModel::load_metadata(path, Arc::default()));
    }
    for (i, result) in futures::future::join_all(reads)
        .await
        .into_iter()
        .enumerate()
    {
        let data = result?;
        assert_eq!(data.current_branch_name, format!("worktree-{}", i + 1));
        assert_eq!(data.stats_against_head.files_changed, 2);
        assert_eq!(data.stats_against_head.total_additions, i + 2);
        assert_eq!(data.stats_against_head.total_deletions, 1);
    }
    Ok(())
}

#[test]
fn refresh_burst_keeps_one_queued_read_and_observes_the_latest_files() {
    use repo_metadata::DirectoryWatcher;
    use warp_util::standardized_path::StandardizedPath;
    use warpui::App;

    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let repo = git2::Repository::init(&path).unwrap();
        let author = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        repo.commit(
            Some("HEAD"),
            &author,
            &author,
            "Baseline",
            &repo.find_tree(tree).unwrap(),
            &[],
        )
        .unwrap();
        let watcher = app.add_singleton_model(DirectoryWatcher::new_for_testing);
        let repository = watcher.update(&mut app, |watcher, ctx| {
            watcher
                .add_directory(
                    StandardizedPath::from_local_canonicalized(&path).unwrap(),
                    ctx,
                )
                .unwrap()
        });
        let model = app.add_model(move |_| LocalGitRepoStatusModel::new_for_test(repository, None));
        let first = model.update(&mut app, |model, ctx| {
            model.repo_path = path.clone();
            model.refresh_metadata(ctx);
            let id = model
                .computing_metadata_abort_handle
                .as_ref()
                .unwrap()
                .future_id();
            std::fs::write(path.join("new.txt"), "added\n").unwrap();
            for _ in 0..51 {
                model.refresh_metadata(ctx);
                assert_eq!(
                    model
                        .computing_metadata_abort_handle
                        .as_ref()
                        .unwrap()
                        .future_id(),
                    id
                );
            }
            ctx.await_spawned_future(id)
        });
        first.await;
        // If the scan started before the edit, finish the one trailing read.
        let trailing = model.update(&mut app, |model, ctx| {
            model
                .computing_metadata_abort_handle
                .as_ref()
                .map(|h| ctx.await_spawned_future(h.future_id()))
        });
        if let Some(trailing) = trailing {
            trailing.await;
        }
        model.read(&app, |model, _| {
            assert!(model.computing_metadata_abort_handle.is_none());
            assert_eq!(
                model.metadata().unwrap().stats_against_head.files_changed,
                1
            );
        });
    });
}
