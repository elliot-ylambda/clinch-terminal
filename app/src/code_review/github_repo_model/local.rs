use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use instant::Instant;
use settings::Setting as _;
use warpui::r#async::SpawnedFutureHandle;
use warpui::{AppContext, Entity, EntityId, ModelContext, ModelHandle, SingletonEntity as _};

use super::GitHubRepoEvent;
use crate::code_review::git_repo_model::{GitRepoStatusEvent, GitRepoStatusModel};
use crate::report_if_error;
#[cfg(feature = "local_tty")]
use crate::terminal::local_shell::LocalShellState;
use crate::terminal::session_settings::{GithubPrPromptChipDefaultValidation, SessionSettings};
use crate::util::git::{
    get_pr_for_branch, get_repository_info, is_gh_auth_error, is_gh_missing_error,
    is_gh_rate_limit_error, PrInfo, RepositoryInfo,
};

const PR_INFO_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const REPOSITORY_INFO_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the model checks whether a `gh` fetch is due. A check that finds
/// nothing due, or nobody looking, runs no `gh` command.
const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// How old PR info may get while someone can see it. Failed fetches of either
/// kind are retried at this pace too.
const PR_INFO_MAX_AGE: Duration = Duration::from_secs(60);
/// How often a repository's name/owner, which almost never changes, is
/// re-checked once a fetch has succeeded.
const REPOSITORY_INFO_MAX_AGE: Duration = Duration::from_secs(30 * 60);
/// How long periodic fetches stop after GitHub says the account is over its
/// API rate limit, instead of failing again every minute.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(15 * 60);

/// Per-repository model that owns the GitHub-sourced metadata lifecycle for a
/// single repo — the values fetched through the (relatively expensive) `gh`
/// CLI rather than local `git`:
///   - `pr_info` for the current branch (`gh pr view`), and
///   - `repository_info` (name/owner) for the repo (`gh repo view`).
///
/// `GitHubRepoModel` is created lazily when a consumer asks for it via
/// [`crate::code_review::git_repo_model::GitRepoModels::subscribe_github_repo`].
/// While at least one strong `ModelHandle<GitHubRepoModel>` is alive, the model:
///   - tracks the current branch by subscribing to its sibling
///     [`GitRepoStatusModel`] for `MetadataChanged` events,
///   - fetches `gh pr view` for the current branch on branch change and once
///     it is older than [`PR_INFO_MAX_AGE`],
///   - fetches `gh repo view` once and re-checks it every
///     [`REPOSITORY_INFO_MAX_AGE`] (independent of the branch), and
///   - emits [`GitHubRepoEvent`] when the cached PR or repository info moves.
///
/// Every `gh` call spends the account's GitHub API quota (5,000 GraphQL
/// requests an hour), and Clinch can hold one model per open worktree, so the
/// periodic fetches run only while a registered viewer (see
/// [`Self::add_viewer`]) is on screen, and pause after a rate-limit error.
///
/// `repository_info` is intentionally NOT refreshed on branch change: the
/// repo's name/owner does not depend on the checked-out branch, so a branch
/// flip must not trigger a fresh `gh repo view`.
///
/// When the last strong handle is dropped, the model is torn down and any
/// in-flight `gh` fetch is aborted. The sibling [`GitRepoStatusModel`] is
/// retained via a strong handle, so creating a `LocalGitHubRepoModel` keeps git
/// status alive for as long as GitHub info is needed.
pub struct LocalGitHubRepoModel {
    repo_path: PathBuf,
    /// Strong handle to the sibling git-status model. Keeps it alive so we
    /// always have a branch source.
    git_status: ModelHandle<GitRepoStatusModel>,
    /// Current branch name, mirrored from `git_status`. `None` until the
    /// sibling's metadata is available.
    branch: Option<String>,
    /// PR info for `branch`. `None` means no fetch has succeeded yet, the
    /// branch has no PR, or fetching is suppressed (gh missing/auth error).
    pr_info: Option<PrInfo>,
    /// Repository info (name/owner) returned by `gh repo view`. Branch-
    /// independent; fetched once and re-checked every
    /// [`REPOSITORY_INFO_MAX_AGE`].
    repository_info: Option<RepositoryInfo>,
    /// Handle for the in-flight `gh pr view` fetch, if any. Aborted in `Drop`.
    /// Used to avoid overlapping PR-info fetches; branch changes abort the
    /// current handle before starting a new branch's fetch.
    refreshing_pr_info_abort_handle: Option<SpawnedFutureHandle>,
    /// Handle for the in-flight `gh repo view` fetch, if any. Aborted in
    /// `Drop`. Used to avoid overlapping repository-info fetches.
    repository_info_abort_handle: Option<SpawnedFutureHandle>,
    /// Views showing this repo's GitHub info. While any are registered,
    /// periodic fetches run only when one of them is on screen; with none
    /// (e.g. on the remote server) they always run.
    viewers: HashSet<EntityId>,
    /// When the last `gh pr view` started. `None` makes the next check fetch.
    pr_info_requested_at: Option<Instant>,
    /// When the last `gh repo view` started.
    repository_info_requested_at: Option<Instant>,
    /// Whether any `gh repo view` has succeeded, which stretches its re-check
    /// interval from [`PR_INFO_MAX_AGE`] to [`REPOSITORY_INFO_MAX_AGE`].
    repository_info_loaded: bool,
    /// Until when periodic fetches are paused after a rate-limit error.
    rate_limited_until: Option<Instant>,
    /// Handle for the pending refresh check. Aborted in `Drop` so the timer
    /// doesn't outlive the model.
    refresh_check_handle: Option<SpawnedFutureHandle>,
}

impl Entity for LocalGitHubRepoModel {
    type Event = GitHubRepoEvent;
}

impl LocalGitHubRepoModel {
    /// Create a new per-repo GitHub-info model.
    ///
    /// Subscribes to `git_status` for `MetadataChanged` events to track the
    /// current branch, and seeds `branch` from the sibling's current metadata
    /// (if any). Fetching starts with a refresh check on the next turn, after
    /// the caller has registered its view; the recurring checks also let a
    /// previously-suppressed default chip recover after the user
    /// installs/authenticates `gh`.
    pub(crate) fn new(
        repo_path: PathBuf,
        git_status: ModelHandle<GitRepoStatusModel>,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        let branch = git_status
            .as_ref(ctx)
            .metadata(ctx)
            .map(|m| m.current_branch_name.clone());

        // Track branch changes from the sibling. Only PR info depends on the
        // branch — repository info is deliberately left untouched here.
        ctx.subscribe_to_model(&git_status, |me, _, event, ctx| match event {
            GitRepoStatusEvent::MetadataChanged => {
                let new_branch = me
                    .git_status
                    .as_ref(ctx)
                    .metadata(ctx)
                    .map(|m| m.current_branch_name.clone());
                if new_branch != me.branch {
                    me.branch = new_branch;
                    if me.pr_info.take().is_some() {
                        ctx.emit(GitHubRepoEvent::PrInfoChanged);
                    }
                    if let Some(handle) = me.refreshing_pr_info_abort_handle.take() {
                        handle.abort();
                    }
                    // Fetch the new branch's PR now if anyone can see it, or
                    // at the first check that finds a viewer on screen.
                    me.pr_info_requested_at = None;
                    me.refresh_if_due(ctx);
                }
            }
        });

        let mut model = Self {
            repo_path,
            git_status,
            branch,
            pr_info: None,
            repository_info: None,
            refreshing_pr_info_abort_handle: None,
            repository_info_abort_handle: None,
            viewers: HashSet::new(),
            pr_info_requested_at: None,
            repository_info_requested_at: None,
            repository_info_loaded: false,
            rate_limited_until: None,
            refresh_check_handle: None,
        };
        model.schedule_refresh_check(Duration::ZERO, ctx);
        model
    }

    /// Registers a view that shows this repo's GitHub info. From then on,
    /// periodic fetches run only while a registered view is on screen, so
    /// background tabs don't spend the account's GitHub API quota; a view
    /// that comes back on screen is refreshed within
    /// [`REFRESH_CHECK_INTERVAL`].
    pub fn add_viewer(&mut self, view_id: EntityId, ctx: &mut ModelContext<Self>) {
        if self.viewers.insert(view_id) {
            self.refresh_if_due(ctx);
        }
    }

    /// Undoes [`Self::add_viewer`].
    pub fn remove_viewer(&mut self, view_id: EntityId) {
        self.viewers.remove(&view_id);
    }

    /// Runs [`Self::refresh_if_due`] after `delay`, then every
    /// [`REFRESH_CHECK_INTERVAL`].
    fn schedule_refresh_check(&mut self, delay: Duration, ctx: &mut ModelContext<Self>) {
        let handle = ctx.spawn(
            async move {
                async_io::Timer::after(delay).await;
            },
            |me, _, ctx| {
                me.refresh_if_due(ctx);
                me.schedule_refresh_check(REFRESH_CHECK_INTERVAL, ctx);
            },
        );
        self.refresh_check_handle = Some(handle);
    }

    /// Starts whichever fetches are due, if periodic fetches may run now.
    fn refresh_if_due(&mut self, ctx: &mut ModelContext<Self>) {
        let now = Instant::now();
        if !self.may_refresh_periodically(now, ctx) {
            return;
        }
        if self.is_pr_info_due(now) {
            self.refresh_pr_info(ctx);
        }
        if self.is_repository_info_due(now) {
            self.refresh_repository_info(ctx);
        }
    }

    /// Whether PR info is older than [`PR_INFO_MAX_AGE`] (or never fetched).
    fn is_pr_info_due(&self, now: Instant) -> bool {
        is_due(self.pr_info_requested_at, PR_INFO_MAX_AGE, now)
    }

    /// Whether repository info is older than [`REPOSITORY_INFO_MAX_AGE`], or
    /// than [`PR_INFO_MAX_AGE`] until a fetch has succeeded.
    fn is_repository_info_due(&self, now: Instant) -> bool {
        let max_age = if self.repository_info_loaded {
            REPOSITORY_INFO_MAX_AGE
        } else {
            PR_INFO_MAX_AGE
        };
        is_due(self.repository_info_requested_at, max_age, now)
    }

    /// Whether periodic fetches may run: GitHub is not rate-limiting the
    /// account, and a registered viewer is on screen (or none is registered).
    fn may_refresh_periodically(&self, now: Instant, ctx: &AppContext) -> bool {
        if self.rate_limited_until.is_some_and(|until| now < until) {
            return false;
        }
        self.viewers.is_empty()
            || self
                .viewers
                .iter()
                .any(|&view_id| ctx.is_view_on_screen(view_id))
    }

    /// Pauses periodic fetches after GitHub refused one for the rate limit.
    fn pause_for_rate_limit(&mut self) {
        log::info!(
            "GitHubRepoModel: GitHub API rate limit reached; pausing refreshes for {} minutes",
            RATE_LIMIT_PAUSE.as_secs() / 60
        );
        self.rate_limited_until = Some(Instant::now() + RATE_LIMIT_PAUSE);
    }

    /// PR info for the current branch.
    pub fn pr_info(&self) -> Option<&PrInfo> {
        self.pr_info.as_ref()
    }

    /// Repository info (name/owner) returned by `gh repo view`.
    pub fn repository_info(&self) -> Option<&RepositoryInfo> {
        self.repository_info.as_ref()
    }

    /// Whether a `gh pr view` fetch is currently in flight.
    pub fn is_refreshing_pr_info(&self) -> bool {
        self.refreshing_pr_info_abort_handle.is_some()
    }

    /// Manually trigger a PR-info refresh. Called after `gh`/`gt` commands
    /// complete, since those don't touch `.git/` so the filesystem watcher won't
    /// catch them.
    pub fn refresh_pr_info(&mut self, ctx: &mut ModelContext<Self>) {
        let Some(branch) = self.branch.clone() else {
            return;
        };
        // Branch changes abort in-flight fetches, so any handle
        // here is already for the current branch.
        if self.refreshing_pr_info_abort_handle.is_some() {
            return;
        }
        let repo_path = self.repo_path.clone();
        #[cfg(feature = "local_tty")]
        let path_future = {
            // Use the shell's interactive PATH so `gh` can be found when Warp
            // was launched outside of a login shell, e.g. from the macOS GUI.
            LocalShellState::handle(ctx).update(ctx, |shell_state, ctx| {
                shell_state.get_interactive_path_env_var(ctx)
            })
        };
        #[cfg(not(feature = "local_tty"))]
        let path_future = futures::future::ready(None);
        let branch_for_callback = branch.clone();
        let abort_handle = ctx.spawn(
            async move {
                let path_env = path_future.await;
                let fetch = get_pr_for_branch(&repo_path, path_env.as_deref());
                let timeout = async_io::Timer::after(PR_INFO_FETCH_TIMEOUT);
                futures::pin_mut!(fetch);
                match futures::future::select(fetch, timeout).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right((_, _)) => {
                        Err(anyhow::anyhow!("PR info fetch timed out"))
                    }
                }
            },
            move |me, result, ctx| {
                me.refreshing_pr_info_abort_handle = None;
                me.handle_fetch_result(result, branch_for_callback, ctx);
            },
        );
        self.refreshing_pr_info_abort_handle = Some(abort_handle);
        self.pr_info_requested_at = Some(Instant::now());
    }

    /// Fetch repository info (`gh repo view`). Branch-independent: started by
    /// [`Self::refresh_if_due`] only once it is due, so switching branches
    /// never adds a `gh repo view`.
    pub fn refresh_repository_info(&mut self, ctx: &mut ModelContext<Self>) {
        // Guard against overlapping fetches.
        if self.repository_info_abort_handle.is_some() {
            return;
        }
        let repo_path = self.repo_path.clone();
        #[cfg(feature = "local_tty")]
        let path_future = {
            // Use the shell's interactive PATH so `gh` can be found when Warp
            // was launched outside of a login shell, e.g. from the macOS GUI.
            LocalShellState::handle(ctx).update(ctx, |shell_state, ctx| {
                shell_state.get_interactive_path_env_var(ctx)
            })
        };
        #[cfg(not(feature = "local_tty"))]
        let path_future = futures::future::ready(None);
        self.repository_info_abort_handle = Some(ctx.spawn(
            async move {
                let path_env = path_future.await;
                let fetch = get_repository_info(&repo_path, path_env.as_deref());
                let timeout = async_io::Timer::after(REPOSITORY_INFO_FETCH_TIMEOUT);
                futures::pin_mut!(fetch);
                match futures::future::select(fetch, timeout).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right((_, _)) => {
                        Err(anyhow::anyhow!("Repository info fetch timed out"))
                    }
                }
            },
            |me, result, ctx| {
                me.repository_info_abort_handle = None;
                me.handle_repository_info_result(result, ctx);
            },
        ));
        self.repository_info_requested_at = Some(Instant::now());
    }

    fn handle_repository_info_result(
        &mut self,
        result: anyhow::Result<Option<RepositoryInfo>>,
        ctx: &mut ModelContext<Self>,
    ) {
        match result {
            Ok(repository_info) => {
                self.repository_info_loaded = true;
                self.rate_limited_until = None;
                if self.repository_info != repository_info {
                    self.repository_info = repository_info;
                    ctx.emit(GitHubRepoEvent::RepositoryInfoChanged);
                }
            }
            Err(err) => {
                log::debug!("GitHubRepoModel: repository info load failed: {err}");
                if is_gh_rate_limit_error(&err.to_string()) {
                    self.pause_for_rate_limit();
                }
            }
        }
    }

    fn handle_fetch_result(
        &mut self,
        result: anyhow::Result<Option<PrInfo>>,
        branch: String,
        ctx: &mut ModelContext<Self>,
    ) {
        match result {
            Ok(pr_info) => {
                self.rate_limited_until = None;
                Self::maybe_validate_github_pr_default(ctx);
                // Only emit when the updated branch is still current.
                if self.branch.as_deref() == Some(branch.as_str()) {
                    let changed = self.pr_info.as_ref() != pr_info.as_ref();
                    self.pr_info = pr_info;
                    if changed {
                        ctx.emit(GitHubRepoEvent::PrInfoChanged);
                    }
                }
            }
            Err(e) => {
                let error_msg = e.to_string();
                if is_gh_missing_error(&error_msg) || is_gh_auth_error(&error_msg) {
                    log::info!(
                        "GitHubRepoModel: suppressing default PR chip \
                         due to deterministic gh setup error"
                    );
                    if self.pr_info.take().is_some() {
                        ctx.emit(GitHubRepoEvent::PrInfoChanged);
                    }
                    Self::maybe_suppress_github_pr_default(ctx);
                } else if is_gh_rate_limit_error(&error_msg) {
                    self.pause_for_rate_limit();
                }
                // On transient errors, keep existing PR info to avoid
                // flashing the UI.
            }
        }
    }

    fn maybe_suppress_github_pr_default(ctx: &mut ModelContext<Self>) {
        let current = *SessionSettings::as_ref(ctx).github_pr_chip_default_validation;
        if current != GithubPrPromptChipDefaultValidation::Suppressed {
            SessionSettings::handle(ctx).update(ctx, |settings, ctx| {
                report_if_error!(settings
                    .github_pr_chip_default_validation
                    .set_value(GithubPrPromptChipDefaultValidation::Suppressed, ctx));
            });
        }
    }

    fn maybe_validate_github_pr_default(ctx: &mut ModelContext<Self>) {
        let current = *SessionSettings::as_ref(ctx).github_pr_chip_default_validation;
        if current != GithubPrPromptChipDefaultValidation::Validated {
            SessionSettings::handle(ctx).update(ctx, |settings, ctx| {
                report_if_error!(settings
                    .github_pr_chip_default_validation
                    .set_value(GithubPrPromptChipDefaultValidation::Validated, ctx));
            });
        }
    }
}

/// Whether a fetch last started at `requested_at` is now older than `max_age`.
fn is_due(requested_at: Option<Instant>, max_age: Duration, now: Instant) -> bool {
    requested_at.is_none_or(|at| now.saturating_duration_since(at) >= max_age)
}

#[cfg(test)]
impl LocalGitHubRepoModel {
    /// Inert constructor: no branch-tracking subscription, timers, or `gh`
    /// fetch, so tests stay deterministic and never spawn a real subprocess.
    /// Drive state via the `set_*_for_test` helpers.
    pub(crate) fn new_for_test(git_status: ModelHandle<GitRepoStatusModel>) -> Self {
        Self {
            repo_path: PathBuf::from("/test"),
            git_status,
            branch: None,
            pr_info: None,
            repository_info: None,
            refreshing_pr_info_abort_handle: None,
            repository_info_abort_handle: None,
            viewers: HashSet::new(),
            pr_info_requested_at: None,
            repository_info_requested_at: None,
            repository_info_loaded: false,
            rate_limited_until: None,
            refresh_check_handle: None,
        }
    }

    pub(crate) fn set_pr_info_for_test(
        &mut self,
        pr_info: Option<PrInfo>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.pr_info = pr_info;
        ctx.emit(GitHubRepoEvent::PrInfoChanged);
    }

    pub(crate) fn set_repository_info_for_test(
        &mut self,
        repository_info: Option<RepositoryInfo>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.repository_info = repository_info;
        ctx.emit(GitHubRepoEvent::RepositoryInfoChanged);
    }
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;

impl Drop for LocalGitHubRepoModel {
    fn drop(&mut self) {
        if let Some(h) = self.refreshing_pr_info_abort_handle.take() {
            h.abort();
        }
        if let Some(h) = self.repository_info_abort_handle.take() {
            h.abort();
        }
        if let Some(h) = self.refresh_check_handle.take() {
            h.abort();
        }
    }
}
