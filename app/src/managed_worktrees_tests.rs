use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use futures::executor::block_on;
use tempfile::TempDir;

use super::*;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = command::blocking::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A repository with one commit on `main`, whose worktrees go in the same temporary folder.
struct Fixture {
    _dir: TempDir,
    repository: Repository,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("a temporary folder");
        let primary = dir.path().join("project");
        std::fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "--quiet"]);
        std::fs::write(
            primary.join(".gitignore"),
            "node_modules/\n.env\nnotes.txt\n",
        )
        .unwrap();
        std::fs::write(primary.join("README.md"), "hello\n").unwrap();
        std::fs::write(primary.join(".env"), "KEY=1\n").unwrap();
        git(&primary, &["add", "."]);
        git(&primary, &["commit", "--quiet", "-m", "first"]);
        let worktrees_dir = dir.path().join("worktrees").join("project");
        Self {
            repository: Repository::with_worktrees_dir(primary, worktrees_dir),
            _dir: dir,
        }
    }

    fn primary(&self) -> &Path {
        &self.repository.primary
    }

    fn prepare(&self, in_use: &[&Path]) -> PreparedWorktree {
        let in_use = FoldersInUse::new(in_use.iter().map(|path| path.to_path_buf()));
        let prepared = block_on(prepare_worktree(
            self.repository.clone(),
            in_use,
            HashSet::new(),
        ))
        .expect("a worktree is ready");
        // The new tab's shell would be running in it by now; these tests close that tab at once.
        release(&worktree_git_dir(&prepared.path).unwrap());
        prepared
    }

    fn clean_up(&self, keep: usize) -> Vec<RemovedWorktree> {
        block_on(clean_up(
            self.repository.clone(),
            FoldersInUse::default(),
            keep,
            REMOVE_AFTER,
        ))
    }

    fn branches(&self) -> Vec<String> {
        git(
            self.primary(),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    /// Adds a `library` submodule to `main` and returns the library's own repository.
    fn add_submodule(&self) -> PathBuf {
        let library = self._dir.path().join("library");
        std::fs::create_dir(&library).unwrap();
        git(&library, &["init", "--quiet"]);
        git(
            &library,
            &["commit", "--quiet", "--allow-empty", "-m", "library"],
        );
        git(
            self.primary(),
            &[
                "submodule",
                "add",
                "--quiet",
                &library.to_string_lossy(),
                "library",
            ],
        );
        git(self.primary(), &["commit", "--quiet", "-m", "add library"]);
        library
    }

    /// Makes a new commit in the library and points `main`'s submodule at it, as bumping a pinned
    /// dependency does. Returns the new commit.
    fn bump_submodule(&self, library: &Path) -> String {
        git(
            library,
            &["commit", "--quiet", "--allow-empty", "-m", "newer library"],
        );
        let newer = git(library, &["rev-parse", "HEAD"]);
        let checkout = self.primary().join("library");
        git(&checkout, &["fetch", "--quiet", "origin"]);
        git(&checkout, &["checkout", "--quiet", "--detach", &newer]);
        git(
            self.primary(),
            &["commit", "--quiet", "-am", "bump library"],
        );
        newer
    }
}

/// Makes the worktree look untouched for `age`: Git's files for it, and the time of each move of
/// its HEAD that its history records.
fn age_worktree(worktree: &Path, age: Duration) {
    let when = SystemTime::now() - age;
    let git_dir = worktree_git_dir(worktree).unwrap();
    let seconds = when
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let history = git_dir.join("logs/HEAD");
    if let Ok(entries) = std::fs::read_to_string(&history) {
        let aged: String = entries
            .lines()
            .map(|entry| {
                // The entry `git worktree add` makes has no message, and no tab before one.
                let (who_and_when, message) = match entry.find('\t') {
                    Some(tab) => entry.split_at(tab),
                    None => (entry, ""),
                };
                let (who_and_seconds, zone) = who_and_when.rsplit_once(' ').unwrap();
                let (who, _) = who_and_seconds.rsplit_once(' ').unwrap();
                format!("{who} {seconds} {zone}{message}\n")
            })
            .collect();
        std::fs::write(&history, aged).unwrap();
    }
    for file in ["HEAD", "index", "logs/HEAD"] {
        if let Ok(file) = std::fs::File::options()
            .write(true)
            .open(git_dir.join(file))
        {
            file.set_modified(when).unwrap();
        }
    }
}

/// Marks the file as just written, as `git gc` does when it rewrites every worktree's history.
fn touch(file: &Path) {
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
}

fn current_branch(worktree: &Path) -> String {
    git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"])
}

#[test]
fn a_new_tab_gets_a_new_worktree_on_a_new_branch_from_main() {
    let fixture = Fixture::new();
    let prepared = fixture.prepare(&[]);
    assert!(!prepared.reused);
    assert_eq!(prepared.base, "main");
    assert!(is_generated_worktree_name(&prepared.branch));
    assert_eq!(prepared.path.file_name().unwrap(), prepared.branch.as_str());
    assert_eq!(current_branch(&prepared.path), prepared.branch);
}

#[test]
fn an_unused_worktree_is_reused_with_its_dependencies_on_a_new_branch() {
    let fixture = Fixture::new();
    let first = fixture.prepare(&[]);
    std::fs::create_dir_all(first.path.join("node_modules/left-pad")).unwrap();

    let second = fixture.prepare(&[]);
    assert!(second.reused);
    assert_eq!(
        canonical(second.path.clone()),
        canonical(first.path.clone())
    );
    assert_ne!(second.branch, first.branch);
    assert_eq!(current_branch(&second.path), second.branch);
    assert!(second.path.join("node_modules/left-pad").is_dir());
    // The old branch held nothing the base lacks, so it is gone.
    assert!(!fixture.branches().contains(&first.branch));
}

#[test]
fn worktrees_holding_work_or_in_use_are_not_reused() {
    let fixture = Fixture::new();
    let untracked = fixture.prepare(&[]);
    std::fs::write(untracked.path.join("draft.md"), "unsaved thoughts\n").unwrap();

    let committed = fixture.prepare(&[]);
    assert!(!committed.reused);
    std::fs::write(committed.path.join("README.md"), "changed\n").unwrap();
    git(&committed.path, &["commit", "--quiet", "-am", "work"]);

    let open = fixture.prepare(&[]);
    assert!(!open.reused);

    let fourth = fixture.prepare(&[&open.path.join("src")]);
    assert!(!fourth.reused, "every worktree holds work or is in use");
    let paths: HashSet<PathBuf> = [&untracked, &committed, &open, &fourth]
        .iter()
        .map(|prepared| canonical(prepared.path.clone()))
        .collect();
    assert_eq!(paths.len(), 4);
    assert!(untracked.path.join("draft.md").is_file());
    assert_eq!(current_branch(&committed.path), committed.branch);
}

#[test]
fn a_new_tab_takes_the_spare_with_what_its_setup_made_on_the_newest_main() {
    let fixture = Fixture::new();
    let spare = block_on(prepare_spare(
        fixture.repository.clone(),
        FoldersInUse::default(),
        HashSet::new(),
    ))
    .unwrap();
    std::fs::create_dir(spare.path.join("node_modules")).unwrap();
    // `main` moves on while the spare waits.
    git(
        fixture.primary(),
        &["commit", "--quiet", "--allow-empty", "-m", "second"],
    );

    let claim = |in_use: &FoldersInUse| {
        block_on(claim_spare(
            &fixture.repository,
            &spare.path,
            in_use,
            &HashSet::new(),
        ))
    };
    claim(&FoldersInUse::new([spare.path.clone()])).expect_err("a pane is in it");

    let prepared = claim(&FoldersInUse::default()).unwrap();
    assert_eq!(prepared.path, canonical(spare.path.clone()));
    assert_ne!(prepared.branch, spare.branch);
    assert!(prepared.path.join("node_modules").is_dir());
    assert_eq!(
        git(&prepared.path, &["rev-parse", "HEAD"]),
        git(fixture.primary(), &["rev-parse", "main"])
    );
    claim(&FoldersInUse::default()).expect_err("the first tab has it");
}

#[test]
fn a_spare_holding_work_is_left_alone() {
    let fixture = Fixture::new();
    let spare = fixture.prepare(&[]);
    std::fs::write(spare.path.join("README.md"), "changed\n").unwrap();
    block_on(claim_spare(
        &fixture.repository,
        &spare.path,
        &FoldersInUse::default(),
        &HashSet::new(),
    ))
    .expect_err("it has changes");
    assert_eq!(current_branch(&spare.path), spare.branch);
}

#[cfg(unix)]
#[test]
fn setup_runs_in_the_worktree_and_knows_the_main_checkout() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let worktree = fixture.prepare(&[]);
    let script = fixture._dir.path().join("setup");
    std::fs::write(
        &script,
        "#!/bin/sh\ncp \"$CLINCH_MAIN_CHECKOUT/.env\" copied.env\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    block_on(run_setup(
        &script,
        fixture.primary(),
        &worktree.path,
        SETUP_TIMEOUT,
    ));
    assert_eq!(
        std::fs::read_to_string(worktree.path.join("copied.env")).unwrap(),
        "KEY=1\n"
    );
}

#[test]
fn a_setup_script_is_only_for_the_checkout_at_its_exact_path() {
    let scripts = TempDir::new().unwrap();
    let script = scripts.path().join("Users/me/work/project");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, "").unwrap();
    let find = |primary| setup_script(scripts.path(), Path::new(primary));
    assert_eq!(find("/Users/me/work/project"), Some(script.clone()));
    assert_eq!(find("/Users/me/downloads/project"), None);
    assert_eq!(find("/Users/me/work"), None, "a folder is not a script");
}

#[cfg(unix)]
#[test]
fn setup_that_takes_too_long_is_ended_with_everything_it_started() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let worktree = fixture.prepare(&[]);
    let script = fixture._dir.path().join("setup");
    std::fs::write(&script, "#!/bin/sh\n(sleep 2; touch late) &\nwait\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    block_on(run_setup(
        &script,
        fixture.primary(),
        &worktree.path,
        Duration::from_millis(300),
    ));
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!worktree.path.join("late").exists());
}

#[test]
fn a_worktree_another_new_tab_just_took_is_not_reused() {
    let fixture = Fixture::new();
    let first = block_on(prepare_worktree(
        fixture.repository.clone(),
        FoldersInUse::default(),
        HashSet::new(),
    ))
    .unwrap();
    let second = fixture.prepare(&[]);
    assert!(!second.reused);
    assert_ne!(canonical(second.path), canonical(first.path));
}

#[test]
fn the_base_is_origin_main_when_the_local_main_is_behind_it() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    assert_eq!(block_on(base_branch(primary)).as_deref(), Some("main"));

    let first = git(primary, &["rev-parse", "HEAD"]);
    std::fs::write(primary.join("README.md"), "newer\n").unwrap();
    git(primary, &["commit", "--quiet", "-am", "second"]);
    git(primary, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(primary, &["reset", "--quiet", "--hard", &first]);
    assert_eq!(
        block_on(base_branch(primary)).as_deref(),
        Some("origin/main")
    );

    // Local commits the remote lacks keep the local branch.
    std::fs::write(primary.join("README.md"), "local\n").unwrap();
    git(primary, &["commit", "--quiet", "-am", "local"]);
    assert_eq!(block_on(base_branch(primary)).as_deref(), Some("main"));
}

#[test]
fn the_base_is_the_remote_branch_main_tracks_when_main_is_behind_it() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    // A fork whose `main` tracks another remote, and no `origin/main` at all.
    let first = git(primary, &["rev-parse", "HEAD"]);
    std::fs::write(primary.join("README.md"), "newer\n").unwrap();
    git(primary, &["commit", "--quiet", "-am", "second"]);
    git(primary, &["update-ref", "refs/remotes/fork/main", "HEAD"]);
    git(primary, &["reset", "--quiet", "--hard", &first]);
    git(
        primary,
        &["remote", "add", "fork", "https://example.invalid/fork.git"],
    );
    git(primary, &["config", "branch.main.remote", "fork"]);
    git(primary, &["config", "branch.main.merge", "refs/heads/main"]);
    assert_eq!(block_on(base_branch(primary)).as_deref(), Some("fork/main"));

    let prepared = fixture.prepare(&[]);
    assert_eq!(prepared.base, "fork/main");
    assert_eq!(
        git(&prepared.path, &["rev-parse", "HEAD"]),
        git(primary, &["rev-parse", "fork/main"])
    );
}

#[test]
fn cleanup_removes_old_unused_worktrees_beyond_those_kept() {
    let fixture = Fixture::new();
    let in_use_worktree = |fixture: &Fixture, in_use: &[&Path]| fixture.prepare(in_use);
    // Each one is open in a tab while the next is made, so none is reused.
    let recent = in_use_worktree(&fixture, &[]);
    let with_dependencies = in_use_worktree(&fixture, &[&recent.path]);
    let with_env_copy = in_use_worktree(&fixture, &[&recent.path, &with_dependencies.path]);
    let with_notes = in_use_worktree(
        &fixture,
        &[&recent.path, &with_dependencies.path, &with_env_copy.path],
    );
    let with_changes = in_use_worktree(
        &fixture,
        &[
            &recent.path,
            &with_dependencies.path,
            &with_env_copy.path,
            &with_notes.path,
        ],
    );
    std::fs::create_dir_all(with_dependencies.path.join("node_modules/left-pad")).unwrap();
    std::fs::copy(
        fixture.primary().join(".env"),
        with_env_copy.path.join(".env"),
    )
    .unwrap();
    std::fs::write(with_notes.path.join("notes.txt"), "only here\n").unwrap();
    std::fs::write(with_changes.path.join("README.md"), "edited\n").unwrap();
    let week = Duration::from_secs(8 * 24 * 60 * 60);
    for old in [
        &with_dependencies,
        &with_env_copy,
        &with_notes,
        &with_changes,
    ] {
        age_worktree(&old.path, week);
    }
    // A merged branch Clinch didn't name stays.
    git(fixture.primary(), &["branch", "feature-x"]);

    let removed = fixture.clean_up(1);
    let removed_paths: HashSet<PathBuf> =
        removed.iter().map(|removed| removed.path.clone()).collect();
    assert_eq!(
        removed_paths,
        HashSet::from([
            canonical(with_dependencies.path.clone()),
            canonical(with_env_copy.path.clone())
        ])
    );
    assert!(recent.path.is_dir(), "the most recent unused one is kept");
    assert!(with_notes.path.join("notes.txt").is_file());
    assert!(with_changes.path.is_dir());
    assert!(!with_dependencies.path.exists());

    let branches = fixture.branches();
    assert!(!branches.contains(&with_dependencies.branch));
    assert!(!branches.contains(&with_env_copy.branch));
    assert!(branches.contains(&recent.branch));
    assert!(branches.contains(&"feature-x".to_owned()));
}

#[test]
fn a_worktree_s_age_is_when_its_head_last_moved_not_when_git_rewrote_its_history() {
    let fixture = Fixture::new();
    let first = fixture.prepare(&[]);
    let second = fixture.prepare(&[&first.path]);
    for prepared in [&first, &second] {
        age_worktree(&prepared.path, Duration::from_secs(8 * 24 * 60 * 60));
    }
    // `git gc` expires old history entries in every worktree, writing each history file anew.
    touch(&worktree_git_dir(&first.path).unwrap().join("logs/HEAD"));

    let removed = fixture.clean_up(0);
    assert_eq!(removed.len(), 2, "both went unused for 8 days: {removed:?}");
    assert!(!first.path.exists() && !second.path.exists());
}

#[test]
fn the_newest_history_entry_s_time_is_read() {
    let history = "0000000 1111111 Ada Lovelace <ada@example.com> 1700000000 +0100\tcommit: one\n\
                   1111111 2222222 Ada Lovelace <ada@example.com> 1700000500 -0700\tcheckout: moving\n";
    assert_eq!(
        newest_history_entry_time(history),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_500))
    );
    // The entry `git worktree add` makes has no message.
    assert_eq!(
        newest_history_entry_time(
            "0000000 1111111 Ada Lovelace <ada@example.com> 1700000900 +0000\n"
        ),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_900))
    );
    assert_eq!(newest_history_entry_time(""), None);
    assert_eq!(newest_history_entry_time("garbled\n"), None);
}

#[test]
fn reuse_crosses_a_submodule_change_when_git_recurses_into_submodules() {
    let fixture = Fixture::new();
    let library = fixture.add_submodule();
    // As in a repository whose shared config turns recursion on for every worktree.
    git(fixture.primary(), &["config", "submodule.recurse", "true"]);
    let first = fixture.prepare(&[]);
    fixture.bump_submodule(&library);

    let second = fixture.prepare(&[]);
    assert!(
        second.reused,
        "the unused worktree is switched, not replaced"
    );
    assert_eq!(
        canonical(second.path.clone()),
        canonical(first.path.clone())
    );
    assert_eq!(git(&second.path, &["status", "--porcelain"]), "");
    assert_eq!(
        git(&second.path, &["rev-parse", "HEAD"]),
        git(fixture.primary(), &["rev-parse", "main"])
    );
}

#[test]
fn reuse_brings_checked_out_submodules_to_the_base_s_commits_without_fetching() {
    let fixture = Fixture::new();
    let library = fixture.add_submodule();
    git(fixture.primary(), &["config", "submodule.recurse", "true"]);
    let first = fixture.prepare(&[]);
    git(&first.path, &["submodule", "update", "--quiet", "--init"]);
    let newer = fixture.bump_submodule(&library);
    // The worktree's copy of the library already has the newer commit.
    git(&first.path.join("library"), &["fetch", "--quiet", "origin"]);

    let second = fixture.prepare(&[]);
    assert!(second.reused);
    assert_eq!(
        git(&second.path.join("library"), &["rev-parse", "HEAD"]),
        newer
    );
    assert_eq!(git(&second.path, &["status", "--porcelain"]), "");
}

#[test]
fn a_worktree_whose_submodule_lacks_the_base_s_commit_is_not_reused() {
    let fixture = Fixture::new();
    let library = fixture.add_submodule();
    let first = fixture.prepare(&[]);
    git(&first.path, &["submodule", "update", "--quiet", "--init"]);
    let recorded = git(&first.path.join("library"), &["rev-parse", "HEAD"]);
    fixture.bump_submodule(&library);

    let second = fixture.prepare(&[]);
    assert!(!second.reused, "matching the base would need a fetch");
    assert_eq!(current_branch(&first.path), first.branch);
    assert_eq!(
        git(&first.path.join("library"), &["rev-parse", "HEAD"]),
        recorded
    );
    assert_eq!(git(&first.path, &["status", "--porcelain"]), "");
}

#[test]
fn cleanup_keeps_worktrees_used_this_week() {
    let fixture = Fixture::new();
    let first = fixture.prepare(&[]);
    let second = fixture.prepare(&[&first.path]);
    assert!(fixture.clean_up(0).is_empty());
    assert!(first.path.is_dir() && second.path.is_dir());
}

#[test]
fn repositories_are_found_from_their_worktrees() {
    let fixture = Fixture::new();
    fixture.prepare(&[]);
    let root = fixture.repository.worktrees_dir.parent().unwrap();
    let repositories = repositories_in(root);
    assert_eq!(repositories.len(), 1);
    assert_eq!(repositories[0].primary, fixture.repository.primary);
}

#[test]
fn listed_worktrees_are_clinch_ones_that_are_not_locked() {
    let managed = Path::new("/nonexistent/worktrees/project");
    let porcelain = "worktree /nonexistent/project\nHEAD 1\nbranch refs/heads/main\n\n\
                     worktree /nonexistent/worktrees/project/mesa-quail\nHEAD 2\nbranch refs/heads/mesa-quail\n\n\
                     worktree /nonexistent/worktrees/project/kept\nHEAD 3\nbranch refs/heads/kept\nlocked\n\n\
                     worktree /nonexistent/worktrees/project/gone\nHEAD 4\ndetached\nprunable gitdir file points to non-existent location\n\n\
                     worktree /nonexistent/worktrees/project/detached\nHEAD 5\ndetached\n";
    assert_eq!(
        listed_worktrees(porcelain, managed),
        vec![
            (managed.join("mesa-quail"), Some("mesa-quail".to_owned())),
            (managed.join("detached"), None),
        ]
    );
}

#[test]
fn only_dependency_and_build_folders_are_rebuildable() {
    for rebuildable in [
        "node_modules/",
        "packages/web/node_modules/",
        "apps/site/.next/",
        "target/",
        ".DS_Store",
        "src/.DS_Store",
        "tsconfig.tsbuildinfo",
    ] {
        assert!(is_rebuildable(rebuildable), "{rebuildable}");
    }
    for kept in [
        ".env",
        "notes.txt",
        "local-data/",
        "\"odd name\"",
        "nodemodules/",
        // A file in a tracked folder with a build folder's name.
        "build/signing.p12",
        "node_modules/kept.txt",
    ] {
        assert!(!is_rebuildable(kept), "{kept}");
    }
}

#[test]
fn a_commit_only_head_s_history_reaches_keeps_the_worktree() {
    let fixture = Fixture::new();
    let first = fixture.prepare(&[]);
    git(&first.path, &["switch", "--quiet", "--detach"]);
    git(
        &first.path,
        &["commit", "--quiet", "--allow-empty", "-m", "made and left"],
    );
    git(&first.path, &["switch", "--quiet", "--detach", "main"]);
    assert_eq!(git(&first.path, &["status", "--porcelain"]), "");

    let second = fixture.prepare(&[]);
    assert!(!second.reused);
    age_worktree(&first.path, Duration::from_secs(8 * 24 * 60 * 60));
    assert!(fixture.clean_up(0).is_empty());
    assert!(first.path.is_dir());
}

#[test]
fn reuse_never_replaces_an_ignored_file_the_base_now_tracks() {
    let fixture = Fixture::new();
    let first = fixture.prepare(&[]);
    std::fs::write(first.path.join("notes.txt"), "my notes\n").unwrap();
    // The main branch starts tracking a file of that name.
    let primary = fixture.primary();
    std::fs::write(primary.join(".gitignore"), "node_modules/\n.env\n").unwrap();
    std::fs::write(primary.join("notes.txt"), "tracked\n").unwrap();
    git(primary, &["add", "."]);
    git(primary, &["commit", "--quiet", "-m", "track notes"]);

    let second = fixture.prepare(&[]);
    assert!(!second.reused);
    assert_eq!(
        std::fs::read_to_string(first.path.join("notes.txt")).unwrap(),
        "my notes\n"
    );
}

#[test]
fn work_only_a_submodule_holds_keeps_the_worktree() {
    let fixture = Fixture::new();
    fixture.add_submodule();

    let first = fixture.prepare(&[]);
    git(&first.path, &["submodule", "update", "--quiet", "--init"]);
    let submodule = first.path.join("library");
    let recorded = git(&submodule, &["rev-parse", "HEAD"]);
    // A commit on a branch no remote has, then back to the recorded commit: nothing shows.
    git(&submodule, &["switch", "--quiet", "-c", "fix"]);
    git(
        &submodule,
        &["commit", "--quiet", "--allow-empty", "-m", "unpushed"],
    );
    git(&submodule, &["switch", "--quiet", "--detach", &recorded]);
    assert_eq!(git(&first.path, &["status", "--porcelain"]), "");

    let second = fixture.prepare(&[&first.path]);
    age_worktree(&first.path, Duration::from_secs(8 * 24 * 60 * 60));
    age_worktree(&second.path, Duration::from_secs(8 * 24 * 60 * 60));
    let removed = fixture.clean_up(0);
    assert!(first.path.is_dir(), "the submodule's branch would be lost");
    assert!(git(&submodule, &["branch", "--list", "fix"]).contains("fix"));
    // The second worktree never initialized the submodule, so it goes.
    assert_eq!(removed.len(), 1);
    assert!(!second.path.exists());
}

#[test]
fn a_worktree_reports_whether_it_is_still_on_its_branch() {
    let fixture = Fixture::new();
    let prepared = fixture.prepare(&[]);
    assert!(worktree_is_on_branch(&prepared.path, &prepared.branch));
    git(&prepared.path, &["switch", "--quiet", "-c", "someone-else"]);
    assert!(!worktree_is_on_branch(&prepared.path, &prepared.branch));
}

#[test]
fn initialized_submodules_and_lsof_folders_are_parsed() {
    let status =
        " 1234567 vendor/lib (v1.0)\n-89abcde docs/site\n+fedcba9 tools/cli (heads/main)\n";
    assert_eq!(
        initialized_submodules(status),
        vec![PathBuf::from("vendor/lib"), PathBuf::from("tools/cli")]
    );
    assert_eq!(
        lsof_folders("p123\nfcwd\nn/Users/me/project\np456\nfcwd\nn/tmp\n"),
        vec![PathBuf::from("/Users/me/project"), PathBuf::from("/tmp")]
    );
}
