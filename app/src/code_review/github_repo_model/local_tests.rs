use instant::Instant;
use repo_metadata::DirectoryWatcher;
use warp_util::standardized_path::StandardizedPath;
use warpui::elements::{ChildView, Empty};
use warpui::platform::WindowStyle;
use warpui::{App, AppContext, Element, Entity, ModelHandle, TypedActionView, View, ViewHandle};

use super::*;
use crate::code_review::git_repo_model::GitRepoStatusModel;
use crate::util::git::RepositoryInfo;

fn pr(number: u64) -> PrInfo {
    PrInfo {
        number,
        url: format!("https://github.com/warp/warp/pull/{number}"),
        state: "OPEN".to_string(),
        draft: false,
        base_branch: "main".to_string(),
    }
}

fn repository_info() -> RepositoryInfo {
    RepositoryInfo {
        name: "warp".to_string(),
        owner: Some("warpdotdev".to_string()),
    }
}

fn test_repository_handle(
    app: &mut App,
    temp_dir: &tempfile::TempDir,
) -> ModelHandle<repo_metadata::Repository> {
    let watcher_handle = app.add_singleton_model(DirectoryWatcher::new_for_testing);
    watcher_handle.update(app, |watcher, ctx| {
        watcher
            .add_directory(
                StandardizedPath::from_local_canonicalized(temp_dir.path()).unwrap(),
                ctx,
            )
            .unwrap()
    })
}

/// Builds an inert `GitHubRepoModel` over a throwaway sibling git-status
/// model. The model never subscribes or fetches; tests drive state directly.
fn new_github_repo_model_for_test(
    app: &mut App,
) -> (tempfile::TempDir, ModelHandle<LocalGitHubRepoModel>) {
    let temp_dir = tempfile::TempDir::new().unwrap();
    let repository = test_repository_handle(app, &temp_dir);
    let git_status =
        app.add_model(move |ctx| GitRepoStatusModel::new_local_for_test(repository, None, ctx));
    let model = app.add_model(move |_| LocalGitHubRepoModel::new_for_test(git_status));
    (temp_dir, model)
}

#[test]
fn pr_info_cleared_on_branch_change() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        // On feature-a with a cached PR.
        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-a".to_string());
            model.set_pr_info_for_test(Some(pr(123)), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.pr_info(), Some(&pr(123)));
        });

        // Switching branches clears the now-stale PR.
        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-b".to_string());
            if model.pr_info.take().is_some() {
                ctx.emit(GitHubRepoEvent::PrInfoChanged);
            }
        });
        model.read(&app, |model, _| {
            assert_eq!(model.pr_info(), None);
        });
    });
}

#[test]
fn repository_info_preserved_on_fetch_error() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.set_repository_info_for_test(Some(repository_info()), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });

        model.update(&mut app, |model, ctx| {
            model.handle_repository_info_result(Err(anyhow::anyhow!("gh failed")), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });
    });
}

#[test]
fn repository_info_cleared_on_authoritative_empty_result() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.set_repository_info_for_test(Some(repository_info()), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });

        model.update(&mut app, |model, ctx| {
            model.handle_repository_info_result(Ok(None), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), None);
        });
    });
}

#[test]
fn pr_info_cleared_when_branch_goes_away() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-a".to_string());
            model.set_pr_info_for_test(Some(pr(123)), ctx);
        });

        // Branch goes to `None` (e.g. metadata load failure / detached HEAD).
        model.update(&mut app, |model, ctx| {
            model.branch = None;
            if model.pr_info.take().is_some() {
                ctx.emit(GitHubRepoEvent::PrInfoChanged);
            }
        });
        model.read(&app, |model, _| {
            assert_eq!(model.pr_info(), None);
        });
    });
}

#[test]
fn repository_info_survives_branch_change() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-a".to_string());
            model.set_repository_info_for_test(Some(repository_info()), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });

        // Repository info is branch-independent — a branch change leaves it.
        model.update(&mut app, |model, _| {
            model.branch = Some("feature-b".to_string());
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });
    });
}

/// Stands in for a terminal that shows the repo's GitHub info.
struct Viewer;

impl Entity for Viewer {
    type Event = ();
}

impl View for Viewer {
    fn ui_name() -> &'static str {
        "GitHubRepoModelTestViewer"
    }

    fn render(&self, _: &AppContext) -> Box<dyn Element> {
        Empty::new().finish()
    }
}

impl TypedActionView for Viewer {
    type Action = ();
}

/// A window root standing in for a tab: it lays out its viewer only while
/// the tab is selected, the way hidden tabs' terminals are not laid out.
struct Tab {
    viewer: ViewHandle<Viewer>,
    selected: bool,
}

impl Entity for Tab {
    type Event = ();
}

impl View for Tab {
    fn ui_name() -> &'static str {
        "GitHubRepoModelTestTab"
    }

    fn render(&self, _: &AppContext) -> Box<dyn Element> {
        if self.selected {
            ChildView::new(&self.viewer).finish()
        } else {
            Empty::new().finish()
        }
    }
}

impl TypedActionView for Tab {
    type Action = ();
}

fn may_refresh_now(app: &App, model: &ModelHandle<LocalGitHubRepoModel>) -> bool {
    model.read(app, |model, ctx| {
        model.may_refresh_periodically(Instant::now(), ctx)
    })
}

#[test]
fn periodic_fetches_run_only_while_a_viewer_is_on_screen() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        assert!(
            may_refresh_now(&app, &model),
            "with no viewer registered (e.g. on the remote server) fetches always run"
        );

        let (_, tab) = app.add_window(WindowStyle::NotStealFocus, |ctx| Tab {
            viewer: ctx.add_view(|_| Viewer),
            selected: false,
        });
        tab.update(&mut app, |_, ctx| ctx.notify());
        let viewer_id = tab.read(&app, |tab, _| tab.viewer.id());
        model.update(&mut app, |model, ctx| model.add_viewer(viewer_id, ctx));
        assert!(
            !may_refresh_now(&app, &model),
            "a viewer in a tab that isn't selected is off screen"
        );

        tab.update(&mut app, |tab, ctx| {
            tab.selected = true;
            ctx.notify();
        });
        assert!(
            may_refresh_now(&app, &model),
            "selecting the tab lays the viewer out, so fetches resume"
        );

        tab.update(&mut app, |tab, ctx| {
            tab.selected = false;
            ctx.notify();
        });
        assert!(!may_refresh_now(&app, &model));

        model.update(&mut app, |model, _| model.remove_viewer(viewer_id));
        assert!(may_refresh_now(&app, &model));
    });
}

#[test]
fn a_rate_limit_error_pauses_periodic_fetches_until_a_fetch_succeeds() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.handle_fetch_result(
                Err(anyhow::anyhow!(
                    "gh command failed: GraphQL: API rate limit already exceeded for user ID 1."
                )),
                "main".to_string(),
                ctx,
            );
        });
        model.read(&app, |model, ctx| {
            let now = Instant::now();
            assert!(!model.may_refresh_periodically(now, ctx));
            assert!(
                model.may_refresh_periodically(now + RATE_LIMIT_PAUSE, ctx),
                "the pause ends on its own"
            );
        });

        // A fetch that gets through, such as the one after `gh pr create`,
        // means the quota is back.
        model.update(&mut app, |model, ctx| {
            model.handle_repository_info_result(Ok(Some(repository_info())), ctx);
        });
        assert!(may_refresh_now(&app, &model));
    });
}

#[test]
fn repository_info_is_rechecked_every_half_hour_once_a_fetch_succeeds() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        let start = Instant::now();
        model.update(&mut app, |model, _| {
            model.pr_info_requested_at = Some(start);
            model.repository_info_requested_at = Some(start);
        });
        model.read(&app, |model, _| {
            assert!(!model.is_pr_info_due(start + PR_INFO_MAX_AGE / 2));
            assert!(model.is_pr_info_due(start + PR_INFO_MAX_AGE));
            assert!(
                model.is_repository_info_due(start + PR_INFO_MAX_AGE),
                "until a fetch succeeds, repository info retries at the PR pace"
            );
        });

        model.update(&mut app, |model, ctx| {
            model.handle_repository_info_result(Ok(Some(repository_info())), ctx);
        });
        model.read(&app, |model, _| {
            assert!(!model.is_repository_info_due(start + PR_INFO_MAX_AGE));
            assert!(model.is_repository_info_due(start + REPOSITORY_INFO_MAX_AGE));
        });
    });
}
