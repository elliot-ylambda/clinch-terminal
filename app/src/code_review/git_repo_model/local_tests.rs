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
        git2::RepositoryInitOptions::new().initial_head("main"),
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
        reads.push(LocalGitRepoStatusModel::load_metadata(path));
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
