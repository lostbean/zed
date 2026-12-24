use std::{sync::Arc, time::Duration};

use acp_thread::{AcpThread, AgentThreadEntry, ToolCall, ToolCallStatus};
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use collections::{HashMap, HashSet, IndexMap};
use db::kvp::Dismissable;
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{
    App, BackgroundExecutor, ClipboardItem, Context, Entity, Global, SharedString, Subscription,
    Task, Window,
};
use managed_resources::ShellEnvironmentLoaded;
use serde::Deserialize;
use settings::{Settings as _, SettingsStore};
use task::{SpawnInTerminal, TaskId};
use terminal_view::terminal_panel::TerminalPanel;
use ui::{ButtonLike, DiffStat, prelude::*, tooltip_container};
use workspace::{Workspace, notifications::NotifyTaskExt as _};

use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};

const ACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(3 * 60);
/// Noticing that `gh` got installed or signed in needs no request to GitHub, so it can be often.
const SETUP_POLL_INTERVAL: Duration = Duration::from_secs(30);
const MIN_RETRY_INTERVAL: Duration = Duration::from_secs(15);
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
const RATE_LIMIT_RETRY_INTERVAL: Duration = Duration::from_secs(10 * 60);
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// GitHub needs a moment after a push before it reports the new commit's checks.
const PUSH_REFRESH_DELAY: Duration = Duration::from_secs(5);
const MAX_LOOKUPS_PER_QUERY: usize = 25;
const GITHUB_CLI_URL: &str = "https://cli.github.com";
const SIGN_IN_COMMAND: &str = "gh auth login --hostname github.com --web";

const PULL_REQUEST_FIELDS: &str = "number title url state isDraft additions deletions createdAt \
    mergeable reviewDecision headRepositoryOwner { login } \
    commits(last: 1) { nodes { commit { statusCheckRollup { state contexts(first: 100) { nodes { \
    ... on CheckRun { name conclusion detailsUrl } \
    ... on StatusContext { context state targetUrl } } } } } } }";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PullRequestRef {
    pub owner: SharedString,
    pub repo: SharedString,
    pub number: u32,
}

impl PullRequestRef {
    /// Parses the address of a pull request, or of a page below it.
    pub fn from_url(url: &str) -> Option<Self> {
        let mut segments = url.strip_prefix("https://github.com/")?.split('/');
        let owner = segments.next().filter(|name| is_github_name(name))?;
        let repo = segments.next().filter(|name| is_github_name(name))?;
        if segments.next()? != "pull" {
            return None;
        }
        let number = segments.next()?.split(['?', '#']).next()?.parse().ok()?;
        Some(Self {
            owner: owner.to_string().into(),
            repo: repo.to_string().into(),
            number,
        })
    }

    pub fn url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner, self.repo, self.number
        )
    }
}

fn is_github_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
}

/// The pull requests that a finished tool call created. Pull requests that it only mentions don't
/// count, or a thread would collect every one that its agent reads about.
fn created_pull_requests(tool_call: &ToolCall, cx: &App) -> Vec<PullRequestRef> {
    if !is_finished(tool_call) {
        return Vec::new();
    }
    let uses_create_tool = [&tool_call.name, &tool_call.tool_name]
        .into_iter()
        .flatten()
        .any(|name| name.contains("create_pull_request"));
    if !uses_create_tool && !runs_command(tool_call, "gh pr create", cx) {
        return Vec::new();
    }

    let mut output = String::new();
    for content in tool_call.content() {
        output.push_str(&content.to_markdown(cx));
        output.push('\n');
    }
    if let Some(raw_output) = &tool_call.raw_output {
        push_strings(raw_output, &mut output);
    }
    if uses_create_tool {
        first_pull_request(&output).into_iter().collect()
    } else {
        pull_requests_on_own_line(&output)
    }
}

/// `gh pr create` prints the address on a line of its own, unlike the pull requests that a
/// description mentions.
fn pull_requests_on_own_line(output: &str) -> Vec<PullRequestRef> {
    let mut pull_requests = Vec::new();
    for line in output.lines() {
        if let Some(pull_request) = PullRequestRef::from_url(line.trim())
            && !pull_requests.contains(&pull_request)
        {
            pull_requests.push(pull_request);
        }
    }
    pull_requests
}

fn first_pull_request(output: &str) -> Option<PullRequestRef> {
    output
        .split(|character: char| character.is_whitespace() || "\"'<>()[],\\".contains(character))
        .find_map(PullRequestRef::from_url)
}

fn is_finished(tool_call: &ToolCall) -> bool {
    // `gh pr create` fails when the branch already has a pull request, and prints its address.
    matches!(
        tool_call.status(),
        ToolCallStatus::Completed | ToolCallStatus::Failed
    )
}

fn runs_command(tool_call: &ToolCall, command: &str, cx: &App) -> bool {
    if tool_call.label.read(cx).source().contains(command) {
        return true;
    }
    let mut input = String::new();
    if let Some(raw_input) = &tool_call.raw_input {
        push_strings(raw_input, &mut input);
    }
    input.contains(command)
}

fn push_strings(value: &serde_json::Value, output: &mut String) {
    match value {
        serde_json::Value::String(string) => {
            output.push_str(string);
            output.push('\n');
        }
        serde_json::Value::Array(values) => {
            for value in values {
                push_strings(value, output);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                push_strings(value, output);
            }
        }
        _ => {}
    }
}

/// Links the pull requests created by one entry of a conversation to its thread.
pub(crate) fn track_entry(
    thread_id: ThreadId,
    thread: &Entity<AcpThread>,
    entry_index: usize,
    cx: &mut App,
) {
    let Some(AgentThreadEntry::ToolCall(tool_call)) = thread.read(cx).entries().get(entry_index)
    else {
        return;
    };
    let pull_requests = created_pull_requests(tool_call, cx);
    let pushes = is_finished(tool_call) && runs_command(tool_call, "git push", cx);
    link(thread_id, pull_requests, cx);
    if pushes && let Some(store) = PullRequestStatusStore::try_global(cx) {
        store.update(cx, |store, cx| {
            store.refresh_after(PUSH_REFRESH_DELAY, cx);
        });
    }
}

/// Like [`track_entry`], for the entries that a conversation already has when it is loaded.
pub(crate) fn track_all_entries(thread_id: ThreadId, thread: &Entity<AcpThread>, cx: &mut App) {
    let pull_requests = thread
        .read(cx)
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            AgentThreadEntry::ToolCall(tool_call) => Some(tool_call),
            _ => None,
        })
        .flat_map(|tool_call| created_pull_requests(tool_call, cx))
        .collect();
    link(thread_id, pull_requests, cx);
}

fn link(thread_id: ThreadId, pull_requests: Vec<PullRequestRef>, cx: &mut App) {
    if pull_requests.is_empty() {
        return;
    }
    let Some(store) = ThreadMetadataStore::try_global(cx) else {
        return;
    };
    store.update(cx, |store, cx| {
        for pull_request in pull_requests {
            store.add_pull_request(thread_id, pull_request, cx);
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksState {
    Pending,
    Passed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCheck {
    pub name: SharedString,
    pub url: Option<SharedString>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestStatus {
    pub title: SharedString,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub lines_added: usize,
    pub lines_removed: usize,
    /// `None` when the head commit has no checks.
    pub checks: Option<ChecksState>,
    pub failed_checks: Vec<FailedCheck>,
    /// `None` while GitHub is still working it out.
    pub has_conflicts: Option<bool>,
    pub changes_requested: bool,
    pub approved: bool,
}

impl PullRequestStatus {
    pub(crate) fn needs_attention(&self) -> bool {
        self.state == PullRequestState::Open
            && (self.checks == Some(ChecksState::Failed)
                || self.has_conflicts == Some(true)
                || self.changes_requested)
    }

    fn is_settling(&self) -> bool {
        self.state == PullRequestState::Open
            && (self.checks == Some(ChecksState::Pending) || self.has_conflicts.is_none())
    }
}

/// A branch that a thread works on, whose pull requests belong to the thread.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PullRequestHead {
    /// Owner of the repository that the branch is pushed to.
    pub owner: SharedString,
    pub branch: SharedString,
    /// Owner and name of each repository that the pull request may have been opened in.
    pub base_repositories: Vec<(SharedString, SharedString)>,
}

struct FoundPullRequest {
    pull_request: PullRequestRef,
    status: PullRequestStatus,
    created_at: DateTime<Utc>,
}

#[derive(Default)]
struct Lookup {
    pull_requests: HashMap<PullRequestRef, PullRequestStatus>,
    by_head: Vec<(PullRequestHead, FoundPullRequest)>,
    /// Pull requests that GitHub won't show to this account, with the reason.
    unavailable: HashMap<PullRequestRef, SharedString>,
    problem: Option<GitHubProblem>,
}

/// Why the state of pull requests can't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitHubProblem {
    NotInstalled,
    SignedOut,
    /// GitHub refused the token in this environment variable, which `gh` prefers to its own login.
    TokenRejected {
        variable: &'static str,
    },
    RateLimited,
    Unreachable,
    Other(SharedString),
}

impl GitHubProblem {
    fn from_failure(
        exit_code: Option<i32>,
        stderr: &str,
        token_variable: Option<&'static str>,
    ) -> Self {
        let message = stderr.to_lowercase();
        let mentions = |phrases: &[&str]| phrases.iter().any(|phrase| message.contains(phrase));
        // `gh` exits with 4 when it has no login.
        if exit_code == Some(4) || mentions(&["gh auth login", "http 401", "bad credentials"]) {
            token_variable.map_or(Self::SignedOut, |variable| Self::TokenRejected { variable })
        } else if mentions(&["rate limit"]) {
            Self::RateLimited
        } else if mentions(&[
            "error connecting to",
            "check your internet connection",
            "dial tcp",
            "no such host",
            "connection re",
            "timeout",
            "timed out",
        ]) {
            Self::Unreachable
        } else {
            Self::Other(stderr.lines().next().unwrap_or_default().to_string().into())
        }
    }

    /// Whether it lasts until the user does something about it.
    fn needs_user(&self) -> bool {
        matches!(
            self,
            Self::NotInstalled | Self::SignedOut | Self::TokenRejected { .. }
        )
    }

    /// Whether other queries would fail in the same way.
    fn affects_every_query(&self) -> bool {
        !matches!(self, Self::Other(_))
    }

    fn retry_interval(&self, failures: u32) -> Duration {
        match self {
            Self::NotInstalled | Self::SignedOut => SETUP_POLL_INTERVAL,
            Self::TokenRejected { .. } => MAX_RETRY_INTERVAL,
            Self::RateLimited => RATE_LIMIT_RETRY_INTERVAL,
            Self::Unreachable | Self::Other(_) => MIN_RETRY_INTERVAL
                .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)))
                .min(MAX_RETRY_INTERVAL),
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::NotInstalled => "GitHub CLI Not Found",
            Self::SignedOut => "Sign in to GitHub",
            Self::TokenRejected { .. } => "GitHub Token Rejected",
            Self::RateLimited => "GitHub Rate Limit Reached",
            Self::Unreachable => "Can't Reach GitHub",
            Self::Other(_) => "Couldn't Update from GitHub",
        }
    }

    fn description(&self) -> SharedString {
        match self {
            Self::NotInstalled => "Install the GitHub CLI (gh) and sign in to see the pull \
                requests of your threads."
                .into(),
            Self::SignedOut => {
                "Sign in with the GitHub CLI (gh) to see the pull requests of your threads.".into()
            }
            Self::TokenRejected { variable } => format!(
                "The token in {variable} is invalid or expired. Update or remove it, then \
                restart Zed."
            )
            .into(),
            Self::RateLimited => "Zed tries again in a few minutes.".into(),
            Self::Unreachable => "Zed keeps trying. What you see may be out of date.".into(),
            Self::Other(message) => message.clone(),
        }
    }
}

struct PullRequestsNotice;

impl Dismissable for PullRequestsNotice {
    const KEY: &'static str = "dismissed-pull-requests-notice";
}

type RunQuery = Arc<
    dyn Fn(String) -> BoxFuture<'static, std::result::Result<Vec<u8>, GitHubProblem>> + Send + Sync,
>;

/// Keeps the GitHub status of the pull requests linked to threads up to date.
pub struct PullRequestStatusStore {
    run_query: RunQuery,
    statuses: HashMap<PullRequestRef, PullRequestStatus>,
    heads: HashMap<ThreadId, Vec<PullRequestHead>>,
    requested: HashSet<PullRequestRef>,
    unavailable: HashMap<PullRequestRef, SharedString>,
    /// Whether each SSH host that isn't github.com itself is an alias of it.
    ssh_hosts: HashMap<String, Option<bool>>,
    problem: Option<GitHubProblem>,
    consecutive_failures: u32,
    is_enabled: bool,
    /// Whether `refresh_task` keeps going, rather than having run out of things to look up.
    is_polling: bool,
    refresh_task: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

struct GlobalPullRequestStatusStore(Entity<PullRequestStatusStore>);

impl Global for GlobalPullRequestStatusStore {}

pub fn init(cx: &mut App) {
    if cx.has_global::<GlobalPullRequestStatusStore>() {
        return;
    }
    let store = cx
        .new(|cx| PullRequestStatusStore::new(Arc::new(|query| Box::pin(run_gh_query(query))), cx));
    cx.set_global(GlobalPullRequestStatusStore(store));
}

/// Like [`init`], but answers every query with this problem instead of running `gh`.
#[cfg(any(test, feature = "test-support"))]
pub fn init_with_problem(problem: GitHubProblem, cx: &mut App) {
    let run_query: RunQuery = Arc::new(move |_| {
        let problem = problem.clone();
        Box::pin(async move { Err(problem) })
    });
    let store = cx.new(|cx| PullRequestStatusStore::new(run_query, cx));
    cx.set_global(GlobalPullRequestStatusStore(store));
}

fn is_enabled(cx: &App) -> bool {
    let settings = AgentSettings::get_global(cx);
    settings.enabled(cx) && settings.threads_sidebar.show_pull_requests
}

impl PullRequestStatusStore {
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalPullRequestStatusStore>()
            .map(|store| store.0.clone())
    }

    fn new(run_query: RunQuery, cx: &mut Context<Self>) -> Self {
        let metadata_store = ThreadMetadataStore::global(cx);
        Self {
            run_query,
            statuses: HashMap::default(),
            heads: HashMap::default(),
            requested: HashSet::default(),
            unavailable: HashMap::default(),
            ssh_hosts: HashMap::default(),
            problem: None,
            consecutive_failures: 0,
            is_enabled: is_enabled(cx),
            is_polling: false,
            refresh_task: None,
            _subscriptions: [
                cx.observe(&metadata_store, |this, _, cx| {
                    // A thread that is brought back from the archive can restart the polling.
                    let needs_refresh = this.is_enabled
                        && this
                            .unfinished_pull_requests(cx)
                            .iter()
                            .any(|pull_request| {
                                !this.is_polling || !this.requested.contains(pull_request)
                            });
                    if needs_refresh {
                        this.refresh_after(Duration::ZERO, cx);
                    }
                }),
                cx.observe_global::<SettingsStore>(|this, cx| {
                    let is_enabled = is_enabled(cx);
                    if this.is_enabled != is_enabled {
                        this.is_enabled = is_enabled;
                        this.refresh_after(Duration::ZERO, cx);
                        cx.notify();
                    }
                }),
            ],
        }
    }

    /// The problem that the user should be told about, unless they dismissed it.
    pub fn problem_to_notify(&self, cx: &App) -> Option<&GitHubProblem> {
        self.problem
            .as_ref()
            .filter(|problem| problem.needs_user() && !PullRequestsNotice::dismissed(cx))
    }

    fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        PullRequestsNotice::set_dismissed(true, cx);
        cx.notify();
    }

    /// Whether SSH reaches github.com under this name, as set up in the user's SSH configuration.
    /// `false` until it is known, and then the store notifies its observers.
    pub fn is_github_ssh_host(&mut self, host: &str, cx: &mut Context<Self>) -> bool {
        if !self.is_enabled {
            return false;
        }
        if let Some(is_github) = self.ssh_hosts.get(host) {
            return is_github.unwrap_or(false);
        }
        self.ssh_hosts.insert(host.to_string(), None);
        let host = host.to_string();
        cx.spawn(async move |this, cx| {
            let resolved = cx
                .background_spawn({
                    let host = host.clone();
                    async move { resolve_ssh_host(&host).await }
                })
                .await;
            let is_github = match resolved {
                Ok(name) => is_github_host(&name),
                Err(error) => {
                    log::warn!("Couldn't look up the SSH host {host}: {error:#}");
                    false
                }
            };
            this.update(cx, |this, cx| {
                this.ssh_hosts.insert(host, Some(is_github));
                if is_github {
                    cx.notify();
                }
            })
        })
        .detach_and_log_err(cx);
        false
    }

    pub fn status(&self, pull_request: &PullRequestRef) -> Option<&PullRequestStatus> {
        self.statuses.get(pull_request)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn add_github_ssh_host(&mut self, host: &str) {
        self.ssh_hosts.insert(host.to_string(), Some(true));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn watched_heads(&self, thread_id: ThreadId) -> &[PullRequestHead] {
        self.heads.get(&thread_id).map_or(&[], Vec::as_slice)
    }

    /// Finds the pull requests of these branches and links them to their threads.
    pub fn watch_heads(
        &mut self,
        heads: impl IntoIterator<Item = (ThreadId, Vec<PullRequestHead>)>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        for (thread_id, heads) in heads {
            if self.heads.get(&thread_id) != Some(&heads) {
                self.heads.insert(thread_id, heads);
                changed = true;
            }
        }
        if changed {
            self.refresh_after(Duration::ZERO, cx);
        }
    }

    /// The linked pull requests whose status can still change, or isn't known yet.
    fn unfinished_pull_requests(&self, cx: &App) -> HashSet<PullRequestRef> {
        let metadata_store = ThreadMetadataStore::global(cx);
        let metadata_store = metadata_store.read(cx);
        metadata_store
            .entries()
            .filter(|thread| !thread.archived)
            .flat_map(|thread| metadata_store.pull_requests(thread.thread_id))
            .filter(|pull_request| {
                self.statuses
                    .get(*pull_request)
                    .is_none_or(|status| status.state == PullRequestState::Open)
            })
            .cloned()
            .collect()
    }

    fn refresh_after(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.is_polling = true;
        // `gh` can be missing from the `PATH` that an app gets when it isn't started from a shell.
        let shell_environment_loaded = cx
            .try_global::<ShellEnvironmentLoaded>()
            .map(|loaded| loaded.0.clone());
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            if let Some(shell_environment_loaded) = shell_environment_loaded {
                shell_environment_loaded.await;
            }
            let mut delay = delay;
            loop {
                if !delay.is_zero() {
                    cx.background_executor().timer(delay).await;
                }
                let Ok(Some(lookup)) = this.update(cx, |this, cx| this.start_lookup(cx)) else {
                    return;
                };
                let lookup = lookup.await;
                let Ok(next_delay) = this.update(cx, |this, cx| this.finish_lookup(lookup, cx))
                else {
                    return;
                };
                delay = next_delay;
            }
        }));
    }

    fn start_lookup(&mut self, cx: &mut Context<Self>) -> Option<Task<Lookup>> {
        if !self.is_enabled {
            self.stop_polling(cx);
            return None;
        }
        let pull_requests = self.unfinished_pull_requests(cx);
        self.requested.extend(pull_requests.iter().cloned());

        let metadata_store = ThreadMetadataStore::global(cx);
        let metadata_store = metadata_store.read(cx);
        self.heads.retain(|thread_id, _| {
            metadata_store
                .entry(*thread_id)
                .is_some_and(|thread| !thread.archived)
        });
        let heads = self
            .heads
            .values()
            .flatten()
            .cloned()
            .collect::<HashSet<_>>();
        if pull_requests.is_empty() && heads.is_empty() {
            self.stop_polling(cx);
            return None;
        }
        let run_query = self.run_query.clone();
        let executor = cx.background_executor().clone();
        Some(cx.background_spawn(look_up(pull_requests, heads, run_query, executor)))
    }

    fn stop_polling(&mut self, cx: &mut Context<Self>) {
        self.is_polling = false;
        self.consecutive_failures = 0;
        if self.problem.take().is_some() {
            cx.notify();
        }
    }

    fn finish_lookup(&mut self, lookup: Lookup, cx: &mut Context<Self>) -> Duration {
        if let Some(problem) = &lookup.problem {
            if self.problem.as_ref() != Some(problem) {
                log::error!("Failed to load pull requests from GitHub: {problem:?}");
            }
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else {
            self.consecutive_failures = 0;
            // Dismissing the notice shouldn't hide the next problem, such as a login that expires.
            if PullRequestsNotice::dismissed(cx) {
                PullRequestsNotice::set_dismissed(false, cx);
            }
        }
        self.problem = lookup.problem;
        for (pull_request, status) in lookup.pull_requests {
            self.unavailable.remove(&pull_request);
            self.statuses.insert(pull_request, status);
        }
        for (pull_request, reason) in lookup.unavailable {
            self.statuses.remove(&pull_request);
            self.unavailable.insert(pull_request, reason);
        }

        let mut links = Vec::new();
        let metadata_store = ThreadMetadataStore::global(cx);
        for (head, found) in lookup.by_head {
            for (thread_id, thread_heads) in &self.heads {
                if !thread_heads.contains(&head) {
                    continue;
                }
                // Branch names get reused, so a pull request that was finished before the thread
                // started belongs to earlier work.
                let started_at = metadata_store
                    .read(cx)
                    .entry(*thread_id)
                    .and_then(|thread| thread.created_at);
                if found.status.state == PullRequestState::Open
                    || started_at.is_some_and(|started_at| found.created_at >= started_at)
                {
                    links.push((*thread_id, found.pull_request.clone()));
                }
            }
            self.requested.insert(found.pull_request.clone());
            self.unavailable.remove(&found.pull_request);
            self.statuses.insert(found.pull_request, found.status);
        }
        metadata_store.update(cx, |store, cx| {
            for (thread_id, pull_request) in links {
                store.add_pull_request(thread_id, pull_request, cx);
            }
        });
        cx.notify();

        if let Some(problem) = &self.problem {
            problem.retry_interval(self.consecutive_failures)
        } else if self
            .unfinished_pull_requests(cx)
            .iter()
            .filter_map(|pull_request| self.statuses.get(pull_request))
            .any(PullRequestStatus::is_settling)
        {
            ACTIVE_POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        }
    }
}

async fn run_gh_query(query: String) -> std::result::Result<Vec<u8>, GitHubProblem> {
    let output = util::command::new_command("gh")
        // Without a host, `gh` uses the one that the user made its default.
        .args(["api", "--hostname", "github.com", "graphql", "-f"])
        .arg(format!("query={query}"))
        .env_remove("GH_FORCE_TTY")
        .env_remove("CLICOLOR_FORCE")
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => GitHubProblem::NotInstalled,
            _ => GitHubProblem::Other(format!("Couldn't run gh: {error}").into()),
        })?;
    // When only some of the repositories are accessible, `gh` fails but still prints the rest.
    if output.status.success() || output.stdout.starts_with(b"{\"data\"") {
        return Ok(output.stdout);
    }
    let token_variable = ["GH_TOKEN", "GITHUB_TOKEN"]
        .into_iter()
        .find(|variable| std::env::var_os(variable).is_some_and(|token| !token.is_empty()));
    Err(GitHubProblem::from_failure(
        output.status.code(),
        &String::from_utf8_lossy(&output.stderr),
        token_variable,
    ))
}

fn is_github_host(host: &str) -> bool {
    // GitHub also takes SSH connections on the HTTPS port, under a name of its own.
    host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("ssh.github.com")
}

/// The name that SSH connects to for a host, which can be an alias from the user's configuration.
async fn resolve_ssh_host(host: &str) -> Result<String> {
    // The host comes from the repository's configuration, so it must not pass for an option.
    anyhow::ensure!(
        host.starts_with(|character: char| character.is_ascii_alphanumeric())
            && is_github_name(host),
        "unexpected characters in the host name"
    );
    let output = util::command::new_command("ssh")
        .args(["-G", "--", host])
        .kill_on_drop(true)
        .output()
        .await
        .context("running ssh")?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ssh_host_name(&String::from_utf8_lossy(&output.stdout))
        .map(ToString::to_string)
        .context("ssh didn't print a host name")
}

fn ssh_host_name(configuration: &str) -> Option<&str> {
    configuration
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(str::trim)
}

enum LookupTarget {
    PullRequest(PullRequestRef),
    Head {
        head: PullRequestHead,
        base_owner: SharedString,
        base_repo: SharedString,
    },
}

impl LookupTarget {
    fn query(&self, index: usize) -> serde_json::Result<String> {
        let (owner, repo, field) = match self {
            Self::PullRequest(pull_request) => (
                &pull_request.owner,
                &pull_request.repo,
                format!(
                    "pullRequest(number: {}) {{ {PULL_REQUEST_FIELDS} }}",
                    pull_request.number
                ),
            ),
            Self::Head {
                head,
                base_owner,
                base_repo,
            } => (
                base_owner,
                base_repo,
                format!(
                    "pullRequests(headRefName: {}, first: 10, \
                     orderBy: {{ field: CREATED_AT, direction: DESC }}) \
                     {{ nodes {{ {PULL_REQUEST_FIELDS} }} }}",
                    serde_json::to_string(head.branch.as_ref())?
                ),
            ),
        };
        Ok(format!(
            "r{index}: repository(owner: {}, name: {}) {{ owner {{ login }} {field} }}\n",
            serde_json::to_string(owner.as_ref())?,
            serde_json::to_string(repo.as_ref())?,
        ))
    }
}

async fn look_up(
    pull_requests: HashSet<PullRequestRef>,
    heads: HashSet<PullRequestHead>,
    run_query: RunQuery,
    executor: BackgroundExecutor,
) -> Lookup {
    let targets = pull_requests
        .into_iter()
        .map(LookupTarget::PullRequest)
        .chain(heads.into_iter().flat_map(|head| {
            head.base_repositories
                .clone()
                .into_iter()
                .map(move |(base_owner, base_repo)| LookupTarget::Head {
                    head: head.clone(),
                    base_owner,
                    base_repo,
                })
        }))
        .collect::<Vec<_>>();

    let mut lookup = Lookup::default();
    for targets in targets.chunks(MAX_LOOKUPS_PER_QUERY) {
        if let Err(problem) = look_up_chunk(targets, &run_query, &executor, &mut lookup).await {
            let affects_every_query = problem.affects_every_query();
            lookup.problem = Some(problem);
            if affects_every_query {
                break;
            }
        }
    }
    lookup
}

async fn look_up_chunk(
    targets: &[LookupTarget],
    run_query: &RunQuery,
    executor: &BackgroundExecutor,
    lookup: &mut Lookup,
) -> std::result::Result<(), GitHubProblem> {
    let unexpected = |error: serde_json::Error| {
        GitHubProblem::Other(format!("Unexpected response from GitHub: {error}").into())
    };
    let mut query = String::from("query {\n");
    for (index, target) in targets.iter().enumerate() {
        query.push_str(&target.query(index).map_err(unexpected)?);
    }
    query.push('}');

    let response = futures::select_biased! {
        response = run_query(query).fuse() => response?,
        _ = executor.timer(QUERY_TIMEOUT).fuse() => return Err(GitHubProblem::Unreachable),
    };
    let response: Response = serde_json::from_slice(&response).map_err(unexpected)?;
    let Some(mut data) = response.data else {
        return Err(response.errors.into_iter().next().map_or(
            GitHubProblem::Unreachable,
            |error| {
                if error.kind.as_deref() == Some("RATE_LIMITED") {
                    GitHubProblem::RateLimited
                } else {
                    GitHubProblem::Other(error.message.into())
                }
            },
        ));
    };
    let mut problem = None;
    for (index, target) in targets.iter().enumerate() {
        let key = format!("r{index}");
        // Each one is read on its own, so that one GitHub can't answer doesn't hide the others.
        let repository = match data.remove(&key).map(serde_json::from_value) {
            Some(Ok(repository)) => repository,
            Some(Err(error)) => {
                problem = Some(unexpected(error));
                continue;
            }
            None => None,
        };
        let repository: RepositoryNode = repository.unwrap_or_default();
        match target {
            LookupTarget::PullRequest(pull_request) => {
                if let Some(node) = repository.pull_request {
                    lookup
                        .pull_requests
                        .insert(pull_request.clone(), node.into_status());
                } else if let Some(reason) = response
                    .errors
                    .iter()
                    .filter(|error| error.is_about(&key))
                    .find_map(ResponseError::unavailable_reason)
                {
                    lookup.unavailable.insert(pull_request.clone(), reason);
                }
            }
            LookupTarget::Head {
                head, base_owner, ..
            } => {
                // A remote can still have the name that its owner had before a rename or transfer.
                let head_owner = repository
                    .owner
                    .filter(|_| head.owner.eq_ignore_ascii_case(base_owner))
                    .map_or_else(|| head.owner.to_string(), |owner| owner.login);
                let nodes = repository
                    .pull_requests
                    .map(|connection| connection.nodes)
                    .unwrap_or_default();
                for node in nodes {
                    // Other forks can have a branch with the same name.
                    let is_same_head = node
                        .head_repository_owner
                        .as_ref()
                        .is_some_and(|owner| owner.login.eq_ignore_ascii_case(&head_owner));
                    let Some(pull_request) = PullRequestRef::from_url(&node.url) else {
                        continue;
                    };
                    if is_same_head {
                        lookup.by_head.push((
                            head.clone(),
                            FoundPullRequest {
                                pull_request,
                                created_at: node.created_at,
                                status: node.into_status(),
                            },
                        ));
                    }
                }
            }
        }
    }
    problem.map_or(Ok(()), Err)
}

#[derive(Deserialize)]
struct Response {
    data: Option<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    errors: Vec<ResponseError>,
}

#[derive(Deserialize)]
struct ResponseError {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    path: Vec<serde_json::Value>,
    #[serde(default)]
    message: String,
}

impl ResponseError {
    fn is_about(&self, key: &str) -> bool {
        self.path.first().and_then(|segment| segment.as_str()) == Some(key)
    }

    /// `None` when GitHub may well answer next time.
    fn unavailable_reason(&self) -> Option<SharedString> {
        match self.kind.as_deref()? {
            // GitHub answers the same for what doesn't exist and what the account can't see.
            "NOT_FOUND" => Some("It was deleted, or your GitHub account can't access it.".into()),
            "FORBIDDEN" | "INSUFFICIENT_SCOPES" => Some(self.message.clone().into()),
            _ => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryNode {
    owner: Option<OwnerNode>,
    pull_request: Option<PullRequestNode>,
    pull_requests: Option<Connection<PullRequestNode>>,
}

#[derive(Deserialize)]
struct Connection<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestNode {
    title: String,
    url: String,
    state: PullRequestState,
    is_draft: bool,
    additions: usize,
    deletions: usize,
    created_at: DateTime<Utc>,
    mergeable: String,
    review_decision: Option<String>,
    head_repository_owner: Option<OwnerNode>,
    commits: Connection<PullRequestCommitNode>,
}

#[derive(Deserialize)]
struct OwnerNode {
    login: String,
}

#[derive(Deserialize)]
struct PullRequestCommitNode {
    commit: CommitNode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitNode {
    status_check_rollup: Option<ChecksNode>,
}

#[derive(Deserialize)]
struct ChecksNode {
    state: String,
    contexts: Connection<CheckNode>,
}

/// Either a check run or a commit status, which name the same things differently.
#[derive(Deserialize)]
struct CheckNode {
    #[serde(alias = "context")]
    name: Option<String>,
    #[serde(alias = "state")]
    conclusion: Option<String>,
    #[serde(alias = "detailsUrl", alias = "targetUrl")]
    url: Option<String>,
}

impl PullRequestNode {
    fn into_status(self) -> PullRequestStatus {
        let checks = self
            .commits
            .nodes
            .into_iter()
            .next()
            .and_then(|node| node.commit.status_check_rollup);
        let checks_state = checks.as_ref().map(|checks| match checks.state.as_str() {
            "SUCCESS" => ChecksState::Passed,
            "FAILURE" | "ERROR" => ChecksState::Failed,
            _ => ChecksState::Pending,
        });
        let failed_checks = checks
            .into_iter()
            .flat_map(|checks| checks.contexts.nodes)
            .filter(|check| {
                matches!(
                    check.conclusion.as_deref(),
                    Some(
                        "FAILURE"
                            | "ERROR"
                            | "TIMED_OUT"
                            | "CANCELLED"
                            | "ACTION_REQUIRED"
                            | "STARTUP_FAILURE"
                    )
                )
            })
            .filter_map(|check| {
                Some(FailedCheck {
                    name: check.name?.into(),
                    url: check.url.map(Into::into),
                })
            })
            .collect();
        PullRequestStatus {
            title: self.title.into(),
            state: self.state,
            is_draft: self.is_draft,
            lines_added: self.additions,
            lines_removed: self.deletions,
            checks: checks_state,
            failed_checks,
            has_conflicts: match self.mergeable.as_str() {
                "CONFLICTING" => Some(true),
                "MERGEABLE" => Some(false),
                _ => None,
            },
            changes_requested: self.review_decision.as_deref() == Some("CHANGES_REQUESTED"),
            approved: self.review_decision.as_deref() == Some("APPROVED"),
        }
    }
}

fn merged_color(cx: &App) -> Color {
    let lightness = if cx.theme().appearance().is_light() {
        0.5
    } else {
        0.75
    };
    Color::Custom(gpui::hsla(262. / 360., 0.75, lightness, 1.))
}

fn state_appearance(
    status: Option<&PullRequestStatus>,
    cx: &App,
) -> (IconName, Color, &'static str) {
    let Some(status) = status else {
        return (IconName::PullRequest, Color::Muted, "Loading…");
    };
    match status.state {
        PullRequestState::Merged => (IconName::GitMerge, merged_color(cx), "Merged"),
        PullRequestState::Closed => (IconName::PullRequest, Color::Muted, "Closed"),
        PullRequestState::Open if status.is_draft => (IconName::PullRequest, Color::Muted, "Draft"),
        PullRequestState::Open => (IconName::PullRequest, Color::Success, "Open"),
    }
}

/// The state that best represents a whole thread: what needs the user first, finished work last.
fn badge_appearance(statuses: &[Option<&PullRequestStatus>], cx: &App) -> (IconName, Color) {
    let open = || {
        statuses
            .iter()
            .flatten()
            .filter(|status| status.state == PullRequestState::Open)
    };
    if open().any(|status| status.needs_attention()) {
        return (IconName::PullRequest, Color::Error);
    }
    if open().any(|status| status.checks == Some(ChecksState::Pending)) {
        return (IconName::PullRequest, Color::Warning);
    }
    let representative = open()
        .find(|status| !status.is_draft)
        .or_else(|| open().next())
        .or_else(|| {
            statuses
                .iter()
                .flatten()
                .find(|status| status.state == PullRequestState::Merged)
        })
        .or_else(|| statuses.iter().flatten().next())
        .copied();
    let (icon, color, _) = state_appearance(representative, cx);
    (icon, color)
}

/// Sums up the pull requests of a thread, and lists them on hover. `None` if there aren't any.
pub fn render_pull_requests_badge(
    id: impl Into<ElementId>,
    thread_id: ThreadId,
    cx: &App,
) -> Option<AnyElement> {
    let status_store = PullRequestStatusStore::try_global(cx)?;
    if !status_store.read(cx).is_enabled {
        return None;
    }
    let metadata_store = ThreadMetadataStore::try_global(cx)?;
    let statuses = metadata_store
        .read(cx)
        .pull_requests(thread_id)
        .map(|pull_request| status_store.read(cx).status(pull_request))
        .collect::<Vec<_>>();
    if statuses.is_empty() {
        return None;
    }
    Some(
        badge(id, &statuses, cx)
            .hoverable_tooltip(move |_, cx| {
                cx.new(|cx| PullRequestsCard::new(thread_id, cx)).into()
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let latest = ThreadMetadataStore::global(cx)
                    .read(cx)
                    .pull_requests(thread_id)
                    .last()
                    .map(PullRequestRef::url);
                if let Some(url) = latest {
                    cx.open_url(&url);
                }
            })
            .into_any_element(),
    )
}

fn badge(
    id: impl Into<ElementId>,
    statuses: &[Option<&PullRequestStatus>],
    cx: &App,
) -> ButtonLike {
    let (icon, color) = badge_appearance(statuses, cx);
    ButtonLike::new(id).size(ButtonSize::None).child(
        h_flex()
            .gap_0p5()
            .child(Icon::new(icon).size(IconSize::XSmall).color(color))
            .when(statuses.len() > 1, |this| {
                this.child(
                    Label::new(statuses.len().to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            }),
    )
}

/// Tells the user what keeps pull requests from showing, and helps them fix it. `None` if nothing
/// does, or if they dismissed it.
pub fn render_pull_requests_notice(
    workspace: Option<Entity<Workspace>>,
    cx: &App,
) -> Option<AnyElement> {
    let store = PullRequestStatusStore::try_global(cx)?;
    let problem = store.read(cx).problem_to_notify(cx)?.clone();
    Some(notice(&problem, workspace, cx).into_any_element())
}

fn notice(
    problem: &GitHubProblem,
    workspace: Option<Entity<Workspace>>,
    cx: &App,
) -> impl IntoElement + use<> {
    // A remote project's terminals run on the remote machine, but `gh` runs on this one.
    let local_workspace =
        workspace.filter(|workspace| workspace.read(cx).project().read(cx).is_local());
    let button = |id: &'static str, label: &'static str| {
        Button::new(id, label)
            .full_width()
            .style(ButtonStyle::OutlinedCustom(cx.theme().colors().border))
            .label_size(LabelSize::Small)
    };
    let action = match problem {
        GitHubProblem::NotInstalled => Some(
            button("install-github-cli", "Install GitHub CLI")
                .on_click(|_, _, cx| cx.open_url(GITHUB_CLI_URL)),
        ),
        GitHubProblem::SignedOut => Some(match local_workspace {
            Some(workspace) => button("sign-in-to-github", "Sign In")
                .on_click(move |_, window, cx| sign_in(&workspace, window, cx)),
            None => button("copy-github-sign-in", "Copy Sign-In Command")
                .tooltip(ui::Tooltip::text(
                    "Run it in a terminal on this computer, not on the remote one",
                ))
                .on_click(|_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(SIGN_IN_COMMAND.to_string()));
                }),
        }),
        _ => None,
    };

    v_flex()
        .min_w_0()
        .w_full()
        .p_2()
        .gap_1()
        .border_t_1()
        .border_color(cx.theme().colors().border)
        .child(
            h_flex()
                .min_w_0()
                .w_full()
                .gap_1()
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .child(Label::new(problem.title()).size(LabelSize::Small)),
                )
                .child(
                    IconButton::new("retry-github", IconName::RotateCw)
                        .icon_size(IconSize::Small)
                        .tooltip(ui::Tooltip::text("Check Again"))
                        .on_click(|_, _, cx| {
                            update_status_store(cx, |store, cx| {
                                store.refresh_after(Duration::ZERO, cx)
                            })
                        }),
                )
                .child(
                    IconButton::new("dismiss-github-notice", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(ui::Tooltip::text("Dismiss"))
                        .on_click(|_, _, cx| {
                            update_status_store(cx, PullRequestStatusStore::dismiss_notice)
                        }),
                ),
        )
        .child(
            Label::new(problem.description())
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .children(action)
}

fn update_status_store(
    cx: &mut App,
    update: impl FnOnce(&mut PullRequestStatusStore, &mut Context<PullRequestStatusStore>),
) {
    if let Some(store) = PullRequestStatusStore::try_global(cx) {
        store.update(cx, update);
    }
}

/// Runs the sign-in of `gh` in a terminal, and looks up the pull requests again when it ends.
fn sign_in(workspace: &Entity<Workspace>, window: &mut Window, cx: &mut App) {
    let terminal_panel = workspace.read(cx).panel::<TerminalPanel>(cx);
    let task = window.spawn(cx, async move |cx| {
        let terminal = terminal_panel
            .context("The terminal panel is unavailable")?
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.spawn_task(&sign_in_task(), window, cx)
            })?
            .await?;
        terminal
            .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))?
            .await;
        cx.update(|_, cx| {
            update_status_store(cx, |store, cx| store.refresh_after(Duration::ZERO, cx))
        })
    });
    task.detach_and_notify_err(workspace.downgrade(), window, cx);
}

fn sign_in_task() -> SpawnInTerminal {
    let mut words = SIGN_IN_COMMAND.split(' ').map(ToString::to_string);
    SpawnInTerminal {
        id: TaskId("github-sign-in".to_string()),
        label: "Sign in to GitHub".to_string(),
        full_label: "Sign in to GitHub".to_string(),
        command: words.next(),
        args: words.collect(),
        command_label: SIGN_IN_COMMAND.to_string(),
        cwd: Some(paths::home_dir().clone()),
        // Clicking again starts over in the same terminal.
        allow_concurrent_runs: true,
        show_command: true,
        show_summary: true,
        ..Default::default()
    }
}

#[derive(Clone)]
enum CardStatus {
    Known(PullRequestStatus),
    Unavailable(SharedString),
    Loading,
}

#[derive(RegisterComponent)]
struct PullRequestsCard {
    thread_id: ThreadId,
    _subscriptions: Vec<Subscription>,
}

impl PullRequestsCard {
    fn new(thread_id: ThreadId, cx: &mut Context<Self>) -> Self {
        let mut subscriptions =
            vec![cx.observe(&ThreadMetadataStore::global(cx), |_, _, cx| cx.notify())];
        if let Some(store) = PullRequestStatusStore::try_global(cx) {
            subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
        }
        Self {
            thread_id,
            _subscriptions: subscriptions,
        }
    }

    fn render_pull_requests(
        pull_requests: &IndexMap<PullRequestRef, CardStatus>,
        problem: Option<&GitHubProblem>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        v_flex()
            .id("pull-requests")
            .w(rems(22.))
            .max_h(rems(28.))
            .overflow_y_scroll()
            .children(pull_requests.iter().rev().enumerate().map(
                |(index, (pull_request, status))| {
                    Self::render_pull_request(index, pull_request, status, problem, cx)
                },
            ))
            .when_some(problem, |this, problem| {
                this.child(
                    v_flex()
                        .px_2()
                        .py_1()
                        .child(
                            Label::new(problem.title())
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        )
                        .child(
                            Label::new(problem.description())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            })
    }

    fn render_pull_request(
        index: usize,
        pull_request: &PullRequestRef,
        status: &CardStatus,
        problem: Option<&GitHubProblem>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let (status, unavailable_reason) = match status {
            CardStatus::Known(status) => (Some(status), None),
            CardStatus::Unavailable(reason) => (None, Some(reason.clone())),
            CardStatus::Loading => (None, None),
        };
        let (icon, color, mut state) = state_appearance(status, cx);
        if unavailable_reason.is_some() {
            state = "Unavailable";
        } else if status.is_none() && problem.is_some() {
            state = "Unknown";
        }
        let url = pull_request.url();
        let title = status.map_or_else(
            || format!("Pull request #{}", pull_request.number).into(),
            |status| status.title.clone(),
        );
        v_flex()
            .id(("pull-request", index))
            .w_full()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .on_click(move |_, _, cx| cx.open_url(&url))
            .child(Label::new(title).truncate())
            .child(
                h_flex()
                    .gap_1()
                    .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                    .child(Label::new(state).size(LabelSize::Small).color(color))
                    .child(
                        div().min_w_0().flex_1().child(
                            Label::new(format!(
                                "{}/{} #{}",
                                pull_request.owner, pull_request.repo, pull_request.number
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                        ),
                    )
                    .when_some(status, |this, status| {
                        this.child(DiffStat::new(
                            ("pull-request-diff", index),
                            status.lines_added,
                            status.lines_removed,
                        ))
                    }),
            )
            .children(
                status
                    .filter(|status| status.state == PullRequestState::Open)
                    .map(|status| Self::render_open_details(index, status)),
            )
            .children(unavailable_reason.map(|reason| {
                Label::new(reason)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
            }))
    }

    fn render_open_details(index: usize, status: &PullRequestStatus) -> impl IntoElement + use<> {
        let detail = |icon, color, text: &'static str| {
            h_flex()
                .gap_1()
                .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
        };
        v_flex()
            .children(status.checks.map(|checks| match checks {
                ChecksState::Pending => {
                    detail(IconName::LoadCircle, Color::Warning, "Checks running")
                }
                ChecksState::Passed => detail(IconName::Check, Color::Success, "Checks passed"),
                ChecksState::Failed => detail(IconName::Close, Color::Error, "Checks failed"),
            }))
            .children(
                status
                    .failed_checks
                    .iter()
                    .enumerate()
                    .map(|(check_index, check)| {
                        let url = check.url.clone();
                        h_flex()
                            .id(SharedString::from(format!(
                                "failed-check-{index}-{check_index}"
                            )))
                            .pl_4()
                            .child(
                                Label::new(check.name.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Error)
                                    .truncate(),
                            )
                            .when_some(url, |this, url| {
                                this.hover(|style| style.underline())
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        cx.open_url(&url);
                                    })
                            })
                    }),
            )
            .when(status.has_conflicts == Some(true), |this| {
                this.child(detail(
                    IconName::GitMergeConflict,
                    Color::Error,
                    "Merge conflicts",
                ))
            })
            .when(status.changes_requested, |this| {
                this.child(detail(IconName::Close, Color::Error, "Changes requested"))
            })
            .when(status.approved, |this| {
                this.child(detail(IconName::Check, Color::Success, "Approved"))
            })
    }
}

impl Render for PullRequestsCard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut statuses = IndexMap::default();
        let mut problem = None;
        if let Some(store) = PullRequestStatusStore::try_global(cx) {
            let store = store.read(cx);
            problem = store.problem.clone();
            for pull_request in ThreadMetadataStore::global(cx)
                .read(cx)
                .pull_requests(self.thread_id)
            {
                let status = if let Some(status) = store.status(pull_request) {
                    CardStatus::Known(status.clone())
                } else if let Some(reason) = store.unavailable.get(pull_request) {
                    CardStatus::Unavailable(reason.clone())
                } else {
                    CardStatus::Loading
                };
                statuses.insert(pull_request.clone(), status);
            }
        }
        tooltip_container(cx, move |this, cx| {
            this.child(Self::render_pull_requests(&statuses, problem.as_ref(), cx))
        })
    }
}

impl Component for PullRequestsCard {
    fn scope() -> ComponentScope {
        ComponentScope::Agent
    }

    fn name() -> &'static str {
        "Thread Pull Requests"
    }

    fn description() -> &'static str {
        "The badge that sums up the pull requests of a thread in the sidebar, and the card that \
        lists them on hover."
    }

    fn preview(_window: &mut Window, cx: &mut App) -> AnyElement {
        let status = |title: &'static str, state| PullRequestStatus {
            title: title.into(),
            state,
            is_draft: false,
            lines_added: 262,
            lines_removed: 1354,
            checks: Some(ChecksState::Passed),
            failed_checks: Vec::new(),
            has_conflicts: Some(false),
            changes_requested: false,
            approved: false,
        };
        let merged = status(
            "Give every configured timeout one maximum",
            PullRequestState::Merged,
        );
        let approved = PullRequestStatus {
            approved: true,
            ..status("Retire finished records", PullRequestState::Open)
        };
        let running = PullRequestStatus {
            checks: Some(ChecksState::Pending),
            has_conflicts: None,
            ..status("Simplify closing connections", PullRequestState::Open)
        };
        let failing = PullRequestStatus {
            checks: Some(ChecksState::Failed),
            failed_checks: vec![FailedCheck {
                name: "gate / test".into(),
                url: Some("https://github.com".into()),
            }],
            has_conflicts: Some(true),
            changes_requested: true,
            ..status(
                "Remove dead code and duplicated helpers from every package",
                PullRequestState::Open,
            )
        };

        let known = CardStatus::Known;
        let unavailable = CardStatus::Unavailable(
            "It was deleted, or your GitHub account can't access it.".into(),
        );
        let unreachable = Some(GitHubProblem::Unreachable);
        let examples =
            [
                (
                    "Merged",
                    vec![known(merged.clone()), known(merged.clone())],
                    None,
                ),
                ("Open", vec![known(merged.clone()), known(approved)], None),
                ("Checks Running", vec![known(running)], None),
                ("Needs Attention", vec![known(failing)], None),
                ("Loading", vec![CardStatus::Loading], None),
                ("Unavailable", vec![unavailable], None),
                (
                    "Offline",
                    vec![known(merged), CardStatus::Loading],
                    unreachable,
                ),
            ]
            .into_iter()
            .map(|(name, statuses, problem)| {
                let badge_statuses = statuses
                    .iter()
                    .map(|status| match status {
                        CardStatus::Known(status) => Some(status),
                        CardStatus::Unavailable(_) | CardStatus::Loading => None,
                    })
                    .collect::<Vec<_>>();
                let thread_item = ui::ThreadItem::new(name, "Entropy report: http_gun")
                    .timestamp("3h")
                    .metadata_end_slot(badge(name, &badge_statuses, cx));
                let pull_requests = statuses
                    .into_iter()
                    .zip(40..)
                    .map(|(status, number)| {
                        (
                            PullRequestRef {
                                owner: "gleam-dream".into(),
                                repo: "http_gun".into(),
                                number,
                            },
                            status,
                        )
                    })
                    .collect();
                single_example(
                    name,
                    v_flex()
                        .id(name)
                        .gap_2()
                        .child(div().w_72().child(thread_item))
                        .child(div().elevation_2(cx).py_1().px_2().child(
                            Self::render_pull_requests(&pull_requests, problem.as_ref(), cx),
                        ))
                        .into_any_element(),
                )
            })
            .collect::<Vec<_>>();
        let notices = [
            ("GitHub CLI Missing", GitHubProblem::NotInstalled),
            ("Signed Out", GitHubProblem::SignedOut),
            (
                "Token Rejected",
                GitHubProblem::TokenRejected {
                    variable: "GH_TOKEN",
                },
            ),
        ]
        .into_iter()
        .map(|(name, problem)| {
            single_example(
                name,
                div()
                    .id(name)
                    .w_72()
                    .child(notice(&problem, None, cx))
                    .into_any_element(),
            )
        })
        .collect::<Vec<_>>();
        v_flex()
            .gap_6()
            .children(examples)
            .children(notices)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::UpdateGlobal as _;
    use parking_lot::Mutex;
    use serde_json::json;

    fn pull_request(number: u32) -> PullRequestRef {
        PullRequestRef {
            owner: "gleam-dream".into(),
            repo: "http_gun".into(),
            number,
        }
    }

    fn head() -> PullRequestHead {
        PullRequestHead {
            owner: "gleam-dream".into(),
            branch: "fix-timeouts".into(),
            base_repositories: vec![("gleam-dream".into(), "http_gun".into())],
        }
    }

    fn node(number: u32, owner: &str, state: &str) -> serde_json::Value {
        json!({
            "number": number,
            "title": "Give every timeout one meaning",
            "url": pull_request(number).url(),
            "state": state,
            "isDraft": false,
            "additions": 262,
            "deletions": 48,
            "createdAt": "2026-12-01T00:00:00Z",
            "mergeable": "CONFLICTING",
            "reviewDecision": "CHANGES_REQUESTED",
            "headRepositoryOwner": { "login": owner },
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": {
                "state": "FAILURE",
                "contexts": { "nodes": [
                    { "name": "test", "conclusion": "FAILURE", "detailsUrl": "https://ci/1" },
                    { "name": "lint", "conclusion": "SUCCESS", "detailsUrl": "https://ci/2" },
                    { "name": "docs", "conclusion": null, "detailsUrl": "https://ci/3" },
                    { "context": "deploy", "state": "ERROR", "targetUrl": null }
                ] }
            } } }] }
        })
    }

    fn respond_with(response: serde_json::Value) -> (RunQuery, Arc<Mutex<Vec<String>>>) {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let run_query: RunQuery = Arc::new({
            let queries = queries.clone();
            move |query| {
                queries.lock().push(query);
                let response = response.to_string().into_bytes();
                Box::pin(async move { Ok(response) })
            }
        });
        (run_query, queries)
    }

    #[test]
    fn test_parses_pull_request_urls() {
        let url = "https://github.com/gleam-dream/http_gun/pull/42";
        assert_eq!(PullRequestRef::from_url(url), Some(pull_request(42)));
        assert_eq!(pull_request(42).url(), url);
        assert_eq!(
            PullRequestRef::from_url(&format!("{url}/files")),
            Some(pull_request(42))
        );
        assert_eq!(
            PullRequestRef::from_url(&format!("{url}#issuecomment-1")),
            Some(pull_request(42))
        );
        for other in [
            "https://github.com/gleam-dream/http_gun/pull/new/fix-timeouts",
            "https://github.com/gleam-dream/http_gun/issues/42",
            "https://github.com/gleam-dream/\"evil/pull/42",
            "https://example.com/gleam-dream/http_gun/pull/42",
        ] {
            assert_eq!(PullRequestRef::from_url(other), None, "{other}");
        }
    }

    #[test]
    fn test_ignores_mentioned_pull_requests() {
        let output = "Creating pull request\n\
            Follows https://github.com/gleam-dream/http_gun/pull/40 from last week\n\
            https://github.com/gleam-dream/http_gun/pull/42\n\
            https://github.com/gleam-dream/http_gun/pull/42\n";
        assert_eq!(pull_requests_on_own_line(output), vec![pull_request(42)]);
        assert_eq!(
            first_pull_request(
                r#"{"html_url":"https://github.com/gleam-dream/http_gun/pull/41","id":1}"#
            ),
            Some(pull_request(41))
        );
    }

    #[gpui::test]
    async fn test_look_up_reads_status_and_skips_other_forks(executor: BackgroundExecutor) {
        let (run_query, queries) = respond_with(json!({ "data": {
            "r0": { "pullRequest": node(42, "gleam-dream", "OPEN") },
            "r1": { "pullRequests": { "nodes": [
                node(43, "gleam-dream", "OPEN"),
                node(44, "someone-else", "OPEN"),
            ] } }
        } }));
        let lookup = look_up(
            HashSet::from_iter([pull_request(42)]),
            HashSet::from_iter([head()]),
            run_query,
            executor,
        )
        .await;

        assert_eq!(lookup.problem, None);
        assert_eq!(queries.lock().len(), 1);
        let status = &lookup.pull_requests[&pull_request(42)];
        assert_eq!(status.checks, Some(ChecksState::Failed));
        assert_eq!(status.has_conflicts, Some(true));
        assert!(status.needs_attention());
        assert_eq!(
            status.failed_checks,
            vec![
                FailedCheck {
                    name: "test".into(),
                    url: Some("https://ci/1".into())
                },
                FailedCheck {
                    name: "deploy".into(),
                    url: None
                }
            ]
        );
        let found = lookup
            .by_head
            .iter()
            .map(|(_, found)| found.pull_request.clone())
            .collect::<Vec<_>>();
        assert_eq!(found, vec![pull_request(43)]);
    }

    #[gpui::test]
    async fn test_look_up_keeps_accessible_repositories(executor: BackgroundExecutor) {
        let (run_query, _) = respond_with(json!({
            "data": { "r0": { "pullRequest": node(1, "gleam-dream", "MERGED") }, "r1": null },
            "errors": [{
                "type": "NOT_FOUND",
                "path": ["r1"],
                "message": "Could not resolve to a Repository"
            }]
        }));
        let lookup = look_up(
            HashSet::from_iter([pull_request(1), pull_request(2)]),
            HashSet::default(),
            run_query,
            executor,
        )
        .await;
        assert_eq!(lookup.problem, None);
        assert_eq!(lookup.pull_requests.len(), 1);
        assert_eq!(lookup.unavailable.len(), 1);
        assert!(
            lookup
                .pull_requests
                .values()
                .all(|status| status.state == PullRequestState::Merged)
        );
    }

    #[test]
    fn test_recognizes_problems() {
        // What gh 2.102 prints.
        for (exit_code, stderr, expected) in [
            (
                4,
                "To get started with GitHub CLI, please run:  gh auth login\n\
                 Alternatively, populate the GH_TOKEN environment variable with a GitHub API \
                 authentication token.",
                GitHubProblem::SignedOut,
            ),
            (
                1,
                "gh: Bad credentials (HTTP 401)",
                GitHubProblem::SignedOut,
            ),
            (
                1,
                "error connecting to api.github.com\n\
                 check your internet connection or https://githubstatus.com",
                GitHubProblem::Unreachable,
            ),
            (
                1,
                "Post \"https://api.github.com/graphql\": proxyconnect tcp: dial tcp \
                 127.0.0.1:9: connect: connection refused",
                GitHubProblem::Unreachable,
            ),
            (
                1,
                "gh: API rate limit exceeded for user ID 1. (HTTP 403)",
                GitHubProblem::RateLimited,
            ),
            (
                1,
                "gh: Something went wrong (HTTP 502)\nmore",
                GitHubProblem::Other("gh: Something went wrong (HTTP 502)".into()),
            ),
        ] {
            assert_eq!(
                GitHubProblem::from_failure(Some(exit_code), stderr, None),
                expected,
                "{stderr}"
            );
        }
        // `gh auth login` refuses to run while this variable is set.
        assert_eq!(
            GitHubProblem::from_failure(
                Some(1),
                "gh: Bad credentials (HTTP 401)",
                Some("GH_TOKEN")
            ),
            GitHubProblem::TokenRejected {
                variable: "GH_TOKEN"
            }
        );
    }

    #[test]
    fn test_retries_less_often_after_each_failure() {
        let intervals = [1, 2, 3, 100].map(|failures| {
            GitHubProblem::Unreachable
                .retry_interval(failures)
                .as_secs()
        });
        assert_eq!(intervals, [15, 30, 60, 300]);
    }

    #[test]
    fn test_reads_ssh_host_name() {
        assert_eq!(
            ssh_host_name("user git\nhostname github.com\nport 22\n"),
            Some("github.com")
        );
        assert!(is_github_host("ssh.github.com"));
        assert!(!is_github_host("github.com.example.com"));
    }

    #[gpui::test]
    async fn test_rejects_ssh_hosts_that_look_like_options() {
        for host in ["-oProxyCommand=evil", "", "host name", "host;evil"] {
            assert!(resolve_ssh_host(host).await.is_err(), "{host}");
        }
    }

    #[gpui::test]
    async fn test_look_up_survives_partial_and_failed_responses(executor: BackgroundExecutor) {
        let look_up_two = |response| {
            look_up(
                HashSet::from_iter([pull_request(1), pull_request(2)]),
                HashSet::default(),
                respond_with(response).0,
                executor.clone(),
            )
        };

        let lookup = look_up_two(json!({ "data": {
            "r0": { "pullRequest": { "title": 1 } },
            "r1": { "pullRequest": node(2, "gleam-dream", "OPEN") }
        } }))
        .await;
        assert_eq!(lookup.pull_requests.len(), 1);
        assert!(matches!(lookup.problem, Some(GitHubProblem::Other(_))));

        // An outage on GitHub's side doesn't mean that the pull request is gone.
        let lookup = look_up_two(json!({
            "data": { "r0": null, "r1": null },
            "errors": [{ "path": ["r0"], "message": "Something went wrong" }]
        }))
        .await;
        assert!(lookup.unavailable.is_empty());

        let lookup = look_up_two(json!({
            "data": null,
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }]
        }))
        .await;
        assert_eq!(lookup.problem, Some(GitHubProblem::RateLimited));
    }

    #[gpui::test]
    async fn test_look_up_gives_up_on_a_stalled_query(cx: &mut gpui::TestAppContext) {
        let run_query: RunQuery = Arc::new(|_| Box::pin(futures::future::pending()));
        let lookup = cx.background_spawn(look_up(
            HashSet::from_iter([pull_request(1)]),
            HashSet::default(),
            run_query,
            cx.executor(),
        ));
        cx.run_until_parked();
        cx.executor().advance_clock(QUERY_TIMEOUT);
        assert_eq!(lookup.await.problem, Some(GitHubProblem::Unreachable));
    }

    #[gpui::test]
    async fn test_look_up_follows_a_renamed_owner(executor: BackgroundExecutor) {
        let (run_query, _) = respond_with(json!({ "data": { "r0": {
            "owner": { "login": "new-name" },
            "pullRequests": { "nodes": [
                node(43, "new-name", "OPEN"),
                node(44, "someone-else", "OPEN"),
            ] }
        } } }));
        let lookup = look_up(
            HashSet::default(),
            HashSet::from_iter([head()]),
            run_query,
            executor,
        )
        .await;
        assert_eq!(lookup.by_head.len(), 1);
    }

    #[gpui::test]
    async fn test_reports_problems_until_they_are_solved(cx: &mut gpui::TestAppContext) {
        let thread_id = init_with_thread(cx);
        let response = Arc::new(Mutex::new(Err(GitHubProblem::SignedOut)));
        let query_count = Arc::new(Mutex::new(0));
        let run_query: RunQuery = Arc::new({
            let response = response.clone();
            let query_count = query_count.clone();
            move |_| {
                *query_count.lock() += 1;
                let response = response.lock().clone();
                Box::pin(async move { response })
            }
        });
        let store = cx.new(|cx| PullRequestStatusStore::new(run_query, cx));
        let problem_to_notify = |cx: &mut gpui::TestAppContext| {
            cx.read(|cx| store.read(cx).problem_to_notify(cx).cloned())
        };
        assert_eq!(problem_to_notify(cx), None);

        cx.update(|cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.add_pull_request(thread_id, pull_request(42), cx)
            });
        });
        cx.run_until_parked();
        assert_eq!(problem_to_notify(cx), Some(GitHubProblem::SignedOut));

        store.update(cx, |store, cx| store.dismiss_notice(cx));
        cx.run_until_parked();
        assert_eq!(problem_to_notify(cx), None);

        let open = json!({ "data": {
            "r0": { "pullRequest": node(42, "gleam-dream", "OPEN") }
        } });
        *response.lock() = Ok(open.to_string().into_bytes());
        cx.executor().advance_clock(SETUP_POLL_INTERVAL);
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(store.read(cx).problem, None);
            assert!(store.read(cx).status(&pull_request(42)).is_some());
        });

        // Dismissing the first problem doesn't hide the next one, but being offline needs no
        // action from the user.
        *response.lock() = Err(GitHubProblem::Unreachable);
        cx.executor().advance_clock(IDLE_POLL_INTERVAL);
        cx.run_until_parked();
        assert_eq!(problem_to_notify(cx), None);
        cx.read(|cx| {
            assert_eq!(store.read(cx).problem, Some(GitHubProblem::Unreachable));
            assert!(store.read(cx).status(&pull_request(42)).is_some());
        });
        *response.lock() = Err(GitHubProblem::SignedOut);
        cx.executor().advance_clock(IDLE_POLL_INTERVAL);
        cx.run_until_parked();
        assert_eq!(problem_to_notify(cx), Some(GitHubProblem::SignedOut));

        let set_enabled = |enabled: bool, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings
                            .agent
                            .get_or_insert_default()
                            .threads_sidebar
                            .get_or_insert_default()
                            .show_pull_requests = Some(enabled);
                    });
                });
            });
            cx.run_until_parked();
        };
        set_enabled(false, cx);
        assert_eq!(problem_to_notify(cx), None);
        let queries_before = *query_count.lock();
        cx.executor().advance_clock(MAX_RETRY_INTERVAL);
        cx.run_until_parked();
        assert_eq!(*query_count.lock(), queries_before);
        set_enabled(true, cx);
        assert_eq!(*query_count.lock(), queries_before + 1);
    }

    fn init_with_thread(cx: &mut gpui::TestAppContext) -> ThreadId {
        use crate::thread_metadata_store::{ThreadMetadata, WorktreePaths};
        use workspace::PathList;

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            ThreadMetadataStore::init_global(cx);
        });
        cx.run_until_parked();

        let thread_id = ThreadId::new();
        let started_at = "2026-12-10T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        cx.update(|cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    ThreadMetadata {
                        thread_id,
                        session_id: Some(agent_client_protocol::v2::schema::SessionId::new("1")),
                        agent_id: agent::ZED_AGENT_ID.clone(),
                        title: None,
                        title_override: None,
                        updated_at: started_at,
                        created_at: Some(started_at),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[
                            std::path::Path::new("/worktree"),
                        ])),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });

        thread_id
    }

    #[gpui::test]
    async fn test_links_pull_requests_of_watched_heads(cx: &mut gpui::TestAppContext) {
        let thread_id = init_with_thread(cx);

        // The merged one was created before the thread, by earlier work on the same branch.
        let (run_query, queries) = respond_with(json!({ "data": { "r0": {
            "pullRequests": { "nodes": [
                node(43, "gleam-dream", "OPEN"),
                node(12, "gleam-dream", "MERGED"),
            ] },
            "pullRequest": node(43, "gleam-dream", "OPEN")
        } } }));
        let store = cx.new(|cx| PullRequestStatusStore::new(run_query, cx));
        cx.run_until_parked();
        assert_eq!(queries.lock().len(), 0);

        store.update(cx, |store, cx| {
            store.watch_heads([(thread_id, vec![head()])], cx);
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let linked = ThreadMetadataStore::global(cx)
                .read(cx)
                .pull_requests(thread_id)
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(linked, vec![pull_request(43)]);
            assert!(store.read(cx).status(&pull_request(43)).is_some());
        });

        let queries_before = queries.lock().len();
        store.update(cx, |store, cx| {
            store.watch_heads([(thread_id, vec![head()])], cx);
        });
        cx.run_until_parked();
        assert_eq!(queries.lock().len(), queries_before);
        cx.executor().advance_clock(IDLE_POLL_INTERVAL);
        cx.run_until_parked();
        assert_eq!(queries.lock().len(), queries_before + 1);

        let set_archived = |archived: bool, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    if archived {
                        store.archive(thread_id, None, cx);
                    } else {
                        store.unarchive(thread_id, cx);
                    }
                });
            });
            cx.executor().advance_clock(IDLE_POLL_INTERVAL);
            cx.run_until_parked();
        };
        set_archived(true, cx);
        let queries_before = queries.lock().len();
        set_archived(true, cx);
        assert_eq!(queries.lock().len(), queries_before);
        set_archived(false, cx);
        assert!(queries.lock().len() > queries_before);
    }
}
