use std::{cell::RefCell, cmp::Ordering, rc::Rc, sync::Arc, time::Duration};

use acp_thread::ProtocolErrorInfo;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use chrono::{DateTime, Local, TimeDelta, Utc};
use collections::{HashMap, IndexMap, IndexSet};
use fs::Fs;
use futures::{StreamExt as _, channel::oneshot};
use gpui::{App, Entity, FutureExt as _, Global, SharedString, Window};
use itertools::Itertools as _;
use project::{AgentId, Project};
use serde::{Deserialize, Serialize};
use settings::{
    ProjectAgentContent, RegisterSetting, Settings, update_settings_file_with_completion,
};
use util::path_list::PathList;

use crate::{
    Agent,
    account_usage::{
        self, AccountKey, AccountUsageStore, Allowance, MenuUsage, Obstacle, Unusable,
    },
    conversation_view::ConversationView,
    thread_family::ThreadFamilies,
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};

/// Without this, an account whose reset is minutes away would win with almost nothing left.
const MIN_TIME_UNTIL_RESET: TimeDelta = TimeDelta::hours(6);

/// A thread that never starts must not lower its account's score forever.
const MAX_TIME_TO_FIRST_TURN: Duration = Duration::from_secs(60);

/// Accounts of one provider that share new threads between them, by the name of the pool.
#[derive(Clone, Debug, Default, PartialEq, RegisterSetting)]
pub(crate) struct AgentPoolsSettings {
    pools: IndexMap<SharedString, IndexSet<AgentId>>,
    project_agents: Vec<ProjectAgent>,
}

#[derive(Clone, Debug, PartialEq)]
struct ProjectAgent {
    paths: PathList,
    host: String,
    agent: SharedString,
}

impl Settings for AgentPoolsSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let mut pools = content
            .agent_pools
            .iter()
            .flatten()
            .filter(|(name, _)| {
                let is_taken = name.as_str() == agent::ZED_AGENT_ID.as_ref()
                    || content
                        .agent_servers
                        .as_ref()
                        .is_some_and(|agents| agents.contains_key(name.as_str()));
                if is_taken {
                    log::warn!("Ignoring the agent pool {name:?}, because an agent has that name");
                }
                !is_taken
            })
            .map(|(name, pool)| {
                let agents = pool.agents.iter().flatten().cloned().map(AgentId::new);
                (name.clone().into(), agents.collect())
            })
            .collect::<Vec<(SharedString, _)>>();
        pools.sort_by_cached_key(|(name, _)| name.to_lowercase());
        Self {
            pools: pools.into_iter().collect(),
            project_agents: content
                .project_agents
                .iter()
                .flatten()
                .filter_map(|entry| {
                    let (paths, host) = project_of_entry(entry)?;
                    Some(ProjectAgent {
                        paths,
                        host,
                        agent: entry.agent.clone()?.into(),
                    })
                })
                .collect(),
        }
    }
}

fn project_of_entry(entry: &ProjectAgentContent) -> Option<(PathList, String)> {
    let paths = PathList::new(entry.paths.as_ref()?);
    Some((paths, entry.host.clone().unwrap_or_default()))
}

/// What a new thread was started from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AgentChoice {
    Agent(Agent),
    Pool(SharedString),
}

impl AgentChoice {
    /// A thread whose pool can't be used anymore counts as started from its agent.
    pub(crate) fn of_thread(
        thread_id: ThreadId,
        agent: Agent,
        project: &Entity<Project>,
        cx: &App,
    ) -> Self {
        pool_of_thread(thread_id, project, cx).map_or(Self::Agent(agent), Self::Pool)
    }

    /// The agent or pool with this name, if the project can use it.
    pub(crate) fn named(name: &str, project: &Entity<Project>, cx: &App) -> Option<Self> {
        if name == agent::ZED_AGENT_ID.as_ref() {
            return Some(Self::Agent(Agent::NativeAgent));
        }
        let agents = project.read(cx).agent_server_store().read(cx);
        if let Some(id) = agents.external_agents().find(|id| id.0.as_ref() == name) {
            return Some(Self::Agent(Agent::Custom { id: id.clone() }));
        }
        (!accounts(name, project, cx).is_empty()).then(|| Self::Pool(name.to_string().into()))
    }

    /// Every agent and pool that new threads in the project can start from.
    pub(crate) fn all(project: &Entity<Project>, cx: &App) -> Vec<Self> {
        let pools = pool_names(project, cx)
            .into_iter()
            .filter(|pool| !accounts(pool, project, cx).is_empty())
            .map(Self::Pool);
        let agents = project.read(cx).agent_server_store().read(cx);
        let external = agents
            .external_agents()
            .cloned()
            .sorted_by_cached_key(|id| account_name(id, project, cx).to_lowercase())
            .map(|id| Self::Agent(Agent::Custom { id }));
        std::iter::once(Self::Agent(Agent::NativeAgent))
            .chain(pools)
            .chain(external)
            .collect()
    }

    pub(crate) fn label(&self, project: &Entity<Project>, cx: &App) -> SharedString {
        match self {
            Self::Agent(agent) => account_name(&agent.id(), project, cx),
            Self::Pool(pool) => pool.clone(),
        }
    }

    /// What [`Self::named`] finds this choice by.
    pub(crate) fn name(&self) -> String {
        match self {
            Self::Agent(agent) => agent.id().0.to_string(),
            Self::Pool(pool) => pool.to_string(),
        }
    }
}

/// What new threads in the project start from. `None` when nothing was chosen for it, or when the
/// chosen agent or pool can't be used.
pub(crate) fn project_default(project: &Entity<Project>, cx: &App) -> Option<AgentChoice> {
    if project.read(cx).is_via_collab() {
        return None;
    }
    let settings = AgentPoolsSettings::get_global(cx);
    if settings.project_agents.is_empty() {
        return None;
    }
    let (paths, host) = project_identity(project, cx);
    let entry = settings
        .project_agents
        .iter()
        .find(|entry| entry.paths == paths && entry.host == host)?;
    AgentChoice::named(&entry.agent, project, cx)
}

/// Whether the project can have a default, which takes an agent to choose besides Zed's own.
pub(crate) fn can_have_default(project: &Entity<Project>, cx: &App) -> bool {
    let project = project.read(cx);
    let agents = project.agent_server_store().read(cx);
    !project.is_via_collab() && agents.external_agents().next().is_some()
}

/// All worktrees of a repository count as one project.
fn project_identity(project: &Entity<Project>, cx: &App) -> (PathList, String) {
    let project = project.read(cx);
    let host = project.remote_connection_identity(cx);
    (
        project.project_group_key(cx).path_list().clone(),
        account_usage::remote_identity_text(host.as_ref()),
    )
}

pub(crate) fn save_project_default(
    choice: &AgentChoice,
    project: &Entity<Project>,
    fs: Arc<dyn Fs>,
    cx: &App,
) -> oneshot::Receiver<Result<()>> {
    let identity = project_identity(project, cx);
    let agent = choice.name();
    update_settings_file_with_completion(fs, cx, move |content, _| {
        let entries = content.project_agents.get_or_insert_default();
        if let Some(entry) = entries
            .iter_mut()
            .find(|entry| project_of_entry(entry).as_ref() == Some(&identity))
        {
            entry.agent = Some(agent);
            return;
        }
        let (paths, host) = identity;
        entries.push(ProjectAgentContent {
            paths: Some(
                paths
                    .ordered_paths()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect(),
            ),
            host: (!host.is_empty()).then_some(host),
            agent: Some(agent),
        });
    })
}

/// The pool that a thread was started from, if it can still be used.
pub(crate) fn pool_of_thread(
    thread_id: ThreadId,
    project: &Entity<Project>,
    cx: &App,
) -> Option<SharedString> {
    ThreadMetadataStore::try_global(cx)
        .and_then(|store| Some(store.read(cx).pool_pick(thread_id)?.pool.clone()))
        .filter(|pool| !accounts(pool, project, cx).is_empty())
}

/// The configured pools, including those without any account in this project.
pub(crate) fn pool_names(project: &Entity<Project>, cx: &App) -> Vec<SharedString> {
    let agents = project.read(cx).agent_server_store().read(cx);
    AgentPoolsSettings::get_global(cx)
        .pools
        .keys()
        .filter(|name| !agents.external_agents().any(|id| id.0 == ***name))
        .cloned()
        .collect()
}

pub(crate) fn open_settings(window: &mut Window, cx: &mut App) {
    window.dispatch_action(
        Box::new(zed_actions::OpenSettingsAt {
            path: "agent_servers".to_string(),
            target: None,
        }),
        cx,
    );
}

/// The accounts of the pool that this project has, in the order of the settings.
pub(crate) fn accounts(pool: &str, project: &Entity<Project>, cx: &App) -> Vec<AgentId> {
    if project.read(cx).is_via_collab() || !pool_names(project, cx).iter().any(|name| name == pool)
    {
        return Vec::new();
    }
    let agents = project.read(cx).agent_server_store().read(cx);
    AgentPoolsSettings::get_global(cx)
        .pools
        .get(pool)
        .into_iter()
        .flatten()
        .filter(|id| agents.external_agents().any(|known| known == *id))
        .cloned()
        .collect()
}

/// The agents in the settings of the pool that this project doesn't have, because they were
/// removed, are misspelled, or are on another computer.
pub(crate) fn missing_accounts(pool: &str, project: &Entity<Project>, cx: &App) -> Vec<AgentId> {
    if project.read(cx).is_via_collab() {
        return Vec::new();
    }
    let known = accounts(pool, project, cx);
    AgentPoolsSettings::get_global(cx)
        .pools
        .get(pool)
        .into_iter()
        .flatten()
        .filter(|id| !known.contains(id))
        .cloned()
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PickReason {
    /// The user selected the pool.
    Selected,
    /// The pool is the project's default.
    ProjectDefault,
    /// The thread that created this one was started from the pool.
    Parent,
    /// An agent named the pool when it created the thread.
    Named,
}

impl PickReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::ProjectDefault => "project_default",
            Self::Parent => "parent",
            Self::Named => "named",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Selected => "You chose the pool",
            Self::ProjectDefault => "Project default",
            Self::Parent => "Same pool as its parent",
            Self::Named => "An agent chose the pool",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [
            Self::Selected,
            Self::ProjectDefault,
            Self::Parent,
            Self::Named,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == text)
    }
}

/// Which account a pool gave to a thread, and why.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PoolPick {
    pub pool: SharedString,
    pub account: AgentId,
    pub reason: PickReason,
    pub picked_at: DateTime<Utc>,
    pub candidates: Vec<CandidateScore>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CandidateScore {
    pub account: String,
    pub percent_left: Option<f64>,
    pub resets_at: Option<DateTime<Utc>>,
    pub running: usize,
    /// `None` when the usage is unknown.
    pub score: Option<f64>,
    pub at_limit: bool,
    /// What else than a limit kept the account from being used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obstacle: Option<String>,
}

impl CandidateScore {
    pub(crate) fn is_usable(&self) -> bool {
        !self.at_limit && self.obstacle.is_none()
    }
}

struct Candidate {
    account: AgentId,
    allowance: Allowance,
    running: usize,
}

impl Candidate {
    /// The share of the week that a new thread could use per day, so that allowance about to
    /// expire is used first.
    fn score(&self, now: DateTime<Utc>) -> Option<f64> {
        let week = self.allowance.week.as_ref()?;
        let time_left = (week.resets_at - now).max(MIN_TIME_UNTIL_RESET);
        let days_left = time_left.as_seconds_f64() / TimeDelta::days(1).as_seconds_f64();
        Some(week.percent_left / days_left / (self.running + 1) as f64)
    }

    fn describe(&self, now: DateTime<Utc>) -> CandidateScore {
        let week = self.allowance.week.as_ref();
        let obstacle = self.allowance.unusable.as_ref().map(|it| &it.obstacle);
        CandidateScore {
            account: self.account.0.to_string(),
            percent_left: week.map(|week| week.percent_left),
            resets_at: week.map(|week| week.resets_at),
            running: self.running,
            score: self.score(now),
            at_limit: obstacle == Some(&Obstacle::Limit),
            obstacle: obstacle
                .filter(|obstacle| **obstacle != Obstacle::Limit)
                .map(|obstacle| obstacle.label().to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pick {
    pub account: AgentId,
    /// Set when no account can be used. `account` is then the one that is easiest to use again.
    pub blocked: Option<Blocked>,
    pub candidates: Vec<CandidateScore>,
}

/// Why each account of a pool can't be used, in the order of their ranks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Blocked(Vec<(AgentId, Unusable)>);

impl Blocked {
    pub(crate) fn describe(&self, pool: &str, project: &Entity<Project>, cx: &App) -> String {
        self.describe_with(pool, project, cx, true, |usable_at| {
            format!("on {}", account_usage::format_reset(usable_at, &Local))
        })
    }

    /// Leaves out what the agents said, which can hold details of the account.
    pub(crate) fn describe_for_agents(
        &self,
        pool: &str,
        project: &Entity<Project>,
        cx: &App,
    ) -> String {
        self.describe_with(pool, project, cx, false, |usable_at| {
            format!("at {}", account_usage::format_timestamp(usable_at))
        })
    }

    fn describe_with(
        &self,
        pool: &str,
        project: &Entity<Project>,
        cx: &App,
        show_errors: bool,
        format_time: impl Fn(DateTime<Utc>) -> String,
    ) -> String {
        let is_limit = |unusable: &Unusable| unusable.obstacle == Obstacle::Limit;
        if self.0.iter().all(|(_, unusable)| is_limit(unusable)) {
            let mut message = format!("Every account in {pool} is at its limit.");
            // The others can only be used later than the first one.
            if let Some((account, unusable)) = self.0.first()
                && let Some(usable_at) = unusable.usable_at
            {
                let name = account_name(account, project, cx);
                message.push_str(&format!(
                    " {name} is usable again {}.",
                    format_time(usable_at)
                ));
            }
            return message;
        }
        let mut message = format!("No account in {pool} can be used now.");
        for (account, unusable) in &self.0 {
            let reason = match (&unusable.obstacle, unusable.usable_at) {
                (Obstacle::Limit, Some(usable_at)) => {
                    format!("is usable again {}", format_time(usable_at))
                }
                (Obstacle::Limit, None) => "is at its limit".into(),
                (Obstacle::NeedsSignIn, _) => "needs a sign-in".into(),
                (Obstacle::FailedToStart(error), _) if show_errors => {
                    format!("couldn't start: {error}")
                }
                (Obstacle::FailedToStart(_), _) => "couldn't start".into(),
            };
            let name = account_name(account, project, cx);
            message.push_str(&format!(" {name} {reason}."));
        }
        message
    }
}

impl Pick {
    pub(crate) fn into_record(self, pool: SharedString, reason: PickReason) -> PoolPick {
        match &self.blocked {
            None => log::info!("{pool} picked {}: {:?}", self.account, self.candidates),
            Some(blocked) => log::info!("No account in {pool} can be used: {blocked:?}"),
        }
        PoolPick {
            pool,
            account: self.account,
            reason,
            picked_at: Utc::now(),
            candidates: self.candidates,
        }
    }
}

/// The order in which a pool would use its accounts. Those that can't be used come last: first
/// the ones that the user can do something about, then those at a limit by when it ends.
fn rank(candidates: &[Candidate], now: DateTime<Utc>) -> Vec<&Candidate> {
    let mut ranked = candidates.iter().collect::<Vec<_>>();
    // The sort is stable, so equal candidates stay in the order of the pool.
    ranked.sort_by(
        |a, b| match (&a.allowance.unusable, &b.allowance.unusable) {
            (None, None) => match (a.score(now), b.score(now)) {
                (Some(a), Some(b)) => b.total_cmp(&a),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => a.running.cmp(&b.running),
            },
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(a), Some(b)) => {
                let key = |unusable: &Unusable| {
                    let obstacle = match unusable.obstacle {
                        Obstacle::NeedsSignIn => 0,
                        Obstacle::FailedToStart(_) => 1,
                        Obstacle::Limit => 2,
                    };
                    (obstacle, unusable.usable_at.is_none(), unusable.usable_at)
                };
                key(a).cmp(&key(b))
            }
        },
    );
    ranked
}

/// `None` without candidates.
fn pick(candidates: &[Candidate], now: DateTime<Utc>) -> Option<Pick> {
    let ranked = rank(candidates, now);
    let best = *ranked.first()?;
    let blocked = best.allowance.unusable.is_some().then(|| {
        let accounts = ranked.iter().filter_map(|candidate| {
            let unusable = candidate.allowance.unusable.clone()?;
            Some((candidate.account.clone(), unusable))
        });
        Blocked(accounts.collect())
    });
    Some(Pick {
        account: best.account.clone(),
        blocked,
        candidates: candidates.iter().map(|it| it.describe(now)).collect(),
    })
}

/// How an account compares with the others right now.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Standing {
    pub account: AgentId,
    pub allowance: Allowance,
    pub running: usize,
    /// `None` when the usage is unknown.
    pub score: Option<f64>,
}

impl Standing {
    fn new(candidate: &Candidate, now: DateTime<Utc>) -> Self {
        Self {
            account: candidate.account.clone(),
            allowance: candidate.allowance.clone(),
            running: candidate.running,
            score: candidate.score(now),
        }
    }

    pub(crate) fn of_account(account: AgentId, project: &Entity<Project>, cx: &App) -> Self {
        let now = Utc::now();
        let candidate = candidate(account, now, project, cx, |account| {
            ThreadFamilies::running_threads(account, cx)
        });
        Self::new(&candidate, now)
    }

    /// The accounts of a pool in the order in which it would use them.
    pub(crate) fn in_pool(pool: &str, project: &Entity<Project>, cx: &App) -> Vec<Self> {
        let now = Utc::now();
        let candidates = candidates(pool, now, project, cx, |account| {
            ThreadFamilies::running_threads(account, cx)
        });
        rank(&candidates, now)
            .into_iter()
            .map(|candidate| Self::new(candidate, now))
            .collect()
    }
}

/// Picks an account from the usage that is known now. `None` when the pool has no account in this
/// project.
pub(crate) fn pick_account(pool: &str, project: &Entity<Project>, cx: &App) -> Option<Pick> {
    pick_with(pool, project, cx, |account| {
        ThreadFamilies::running_threads(account, cx)
    })
}

fn pick_with(
    pool: &str,
    project: &Entity<Project>,
    cx: &App,
    running_threads: impl Fn(&AccountKey) -> usize,
) -> Option<Pick> {
    let now = Utc::now();
    pick(&candidates(pool, now, project, cx, running_threads), now)
}

fn candidates(
    pool: &str,
    now: DateTime<Utc>,
    project: &Entity<Project>,
    cx: &App,
    running_threads: impl Fn(&AccountKey) -> usize,
) -> Vec<Candidate> {
    accounts(pool, project, cx)
        .into_iter()
        .map(|account| candidate(account, now, project, cx, &running_threads))
        .collect()
}

fn candidate(
    account: AgentId,
    now: DateTime<Utc>,
    project: &Entity<Project>,
    cx: &App,
    running_threads: impl Fn(&AccountKey) -> usize,
) -> Candidate {
    let key = AccountKey::new(account.clone(), project, cx);
    Candidate {
        allowance: allowance(&key, now, cx),
        running: running_threads(&key),
        account,
    }
}

fn allowance(account: &AccountKey, now: DateTime<Utc>, cx: &App) -> Allowance {
    AccountUsageStore::try_global(cx)
        .map(|store| store.read(cx).allowance(account, now))
        .unwrap_or_default()
}

/// Whether a draft was started from a pool and its account is at a limit right now.
pub(crate) fn is_draft_at_limit(
    thread_id: ThreadId,
    account: &AgentId,
    project: &Entity<Project>,
    cx: &App,
) -> bool {
    let key = AccountKey::new(account.clone(), project, cx);
    allowance(&key, Utc::now(), cx)
        .unusable
        .is_some_and(|unusable| unusable.obstacle == Obstacle::Limit)
        && pool_of_thread(thread_id, project, cx).is_some()
}

/// What to tell the user about a draft whose pool has no account left to use.
pub(crate) fn describe_blocked_pool(
    thread_id: ThreadId,
    project: &Entity<Project>,
    cx: &App,
) -> Option<SharedString> {
    let pool = pool_of_thread(thread_id, project, cx)?;
    // A thread view asks for this while it's drawn, when running threads can't be counted. They
    // don't matter for a pool without usable accounts.
    let pick = pick_with(&pool, project, cx, |_| 0)?;
    Some(pick.blocked?.describe(&pool, project, cx).into())
}

/// How to go on after a turn that failed because of a usage limit. `None` for other errors, and
/// for threads that weren't started from a pool.
pub(crate) fn describe_way_on(
    thread_id: ThreadId,
    account: &AgentId,
    error: &anyhow::Error,
    project: &Entity<Project>,
    cx: &App,
) -> Option<String> {
    ProtocolErrorInfo::from_error(error)
        .filter(|error| error.code == i32::from(acp_v2::ErrorCode::QuotaExceeded))?;
    let pool = pool_of_thread(thread_id, project, cx)?;
    let key = AccountKey::new(account.clone(), project, cx);
    let usable_at = allowance(&key, Utc::now(), cx)
        .unusable
        .and_then(|unusable| unusable.usable_at);
    let mut message = usable_at
        .map(|usable_at| {
            let name = account_name(account, project, cx);
            let usable_at = account_usage::format_reset(usable_at, &Local);
            format!("{name} is usable again on {usable_at}. ")
        })
        .unwrap_or_default();
    message.push_str(&format!(
        "To go on now, start a new thread from {pool} and mention this one."
    ));
    Some(message)
}

pub(crate) fn account_name(account: &AgentId, project: &Entity<Project>, cx: &App) -> SharedString {
    let agents = project.read(cx).agent_server_store().read(cx);
    agents
        .agent_display_name(account)
        .unwrap_or_else(|| account.0.clone())
}

/// Counts a thread that is about to start as running, so that picks made until then see it.
pub(crate) struct Place {
    account: AccountKey,
    places: ReservedPlaces,
}

#[derive(Clone, Default)]
struct ReservedPlaces(Rc<RefCell<HashMap<AccountKey, usize>>>);

impl Global for ReservedPlaces {}

impl Place {
    pub(crate) fn reserve(account: AccountKey, cx: &mut App) -> Self {
        let places = cx.default_global::<ReservedPlaces>().clone();
        *places.0.borrow_mut().entry(account.clone()).or_default() += 1;
        Self { account, places }
    }

    pub(crate) fn count(account: &AccountKey, cx: &App) -> usize {
        cx.try_global::<ReservedPlaces>()
            .and_then(|places| places.0.borrow().get(account).copied())
            .unwrap_or_default()
    }

    /// Keeps the place until the thread counts as running itself, or won't start.
    pub(crate) fn hold_until_first_turn(self, thread: &Entity<ConversationView>, cx: &mut App) {
        let (sender, mut changes) = futures::channel::mpsc::unbounded();
        let subscription = cx.observe(thread, move |_, _| {
            sender.unbounded_send(()).ok();
        });
        let thread = thread.downgrade();
        cx.spawn(async move |cx| {
            let started = async {
                while thread
                    .read_with(cx, |thread, cx| thread.is_waiting_for_first_turn(cx))
                    .unwrap_or(false)
                {
                    // This ends when the thread is closed.
                    if changes.next().await.is_none() {
                        break;
                    }
                }
            };
            let executor = cx.background_executor().clone();
            if started
                .with_timeout(MAX_TIME_TO_FIRST_TURN, &executor)
                .await
                .is_err()
            {
                log::warn!("A thread from a pool didn't start its first turn in time");
            }
            drop(subscription);
            drop(self);
        })
        .detach();
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut places = self.places.0.borrow_mut();
        if let Some(count) = places.get_mut(&self.account) {
            *count = count.saturating_sub(1);
        }
    }
}

/// What a thread that an agent creates will run on.
pub(crate) struct ChosenAgent {
    pub agent: Agent,
    pub name: SharedString,
    pub pick: Option<(PoolPick, Place)>,
}

impl ChosenAgent {
    pub(crate) fn describe(&self) -> String {
        match &self.pick {
            Some((pick, _)) => format!("{} (from {})", self.name, pick.pool),
            None => self.name.to_string(),
        }
    }
}

/// What a menu says next to the name of a pool: which account it would use now, and how many can be
/// used when some can't.
pub(crate) fn describe_pool(pool: &str, project: &Entity<Project>, cx: &App) -> SharedString {
    let accounts = Standing::in_pool(pool, project, cx);
    let usable = accounts
        .iter()
        .filter(|account| account.allowance.unusable.is_none())
        .count();
    let total = accounts.len() + missing_accounts(pool, project, cx).len();
    let next = accounts
        .first()
        .filter(|account| account.allowance.unusable.is_none())
        .map(|next| account_name(&next.account, project, cx));
    match next {
        Some(next) if usable == total => format!("next: {next}").into(),
        Some(next) => format!("{usable} of {total} · next: {next}").into(),
        None => "none available".into(),
    }
}

pub(crate) fn usage_of_agent(id: &AgentId, project: &Entity<Project>, cx: &App) -> MenuUsage {
    let key = AccountKey::new(id.clone(), project, cx);
    let allowance = allowance(&key, Utc::now(), cx);
    MenuUsage::of_account(&key, &allowance, cx)
}

/// What a menu says about one account of a choice.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AccountLine {
    pub name: SharedString,
    pub usage: MenuUsage,
    /// Whether the pool would pick this account now.
    pub is_next: bool,
    pub running: usize,
}

impl AccountLine {
    fn new(name: SharedString, standing: &Standing, project: &Entity<Project>, cx: &App) -> Self {
        let key = AccountKey::new(standing.account.clone(), project, cx);
        Self {
            name,
            usage: MenuUsage::of_account(&key, &standing.allowance, cx),
            is_next: false,
            running: standing.running,
        }
    }
}

/// The accounts that a new thread can get, in the order in which they would be used. Their number
/// doesn't depend on what is known about them, so that a menu doesn't move while they are read.
pub(crate) fn describe_choice(
    choice: &AgentChoice,
    project: &Entity<Project>,
    cx: &App,
) -> Vec<AccountLine> {
    let pool = match choice {
        AgentChoice::Pool(pool) => pool,
        AgentChoice::Agent(Agent::Custom { id }) => {
            let standing = Standing::of_account(id.clone(), project, cx);
            return vec![AccountLine::new(
                "Weekly limit".into(),
                &standing,
                project,
                cx,
            )];
        }
        AgentChoice::Agent(_) => return Vec::new(),
    };
    Standing::in_pool(pool, project, cx)
        .iter()
        .enumerate()
        .map(|(rank, standing)| {
            let name = account_name(&standing.account, project, cx);
            AccountLine {
                is_next: rank == 0 && standing.allowance.unusable.is_none(),
                ..AccountLine::new(name, standing, project, cx)
            }
        })
        .chain(
            missing_accounts(pool, project, cx)
                .into_iter()
                .map(|id| AccountLine {
                    name: id.0,
                    usage: MenuUsage::Message("not found".into()),
                    is_next: false,
                    running: 0,
                }),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_usage::WeekLeft;

    fn time(timestamp: &str) -> DateTime<Utc> {
        timestamp.parse().expect("timestamp")
    }

    fn now() -> DateTime<Utc> {
        time("2026-12-23T19:15:00Z")
    }

    fn week(percent_left: f64, resets_at: DateTime<Utc>) -> Option<WeekLeft> {
        Some(WeekLeft {
            percent_left,
            resets_at,
            is_assumed: false,
        })
    }

    fn candidate(account: &str, week: Option<WeekLeft>, running: usize) -> Candidate {
        Candidate {
            account: AgentId::new(account.to_string()),
            allowance: Allowance {
                week,
                unusable: None,
            },
            running,
        }
    }

    fn blocked(account: &str, usable_at: Option<&str>) -> Candidate {
        set_aside(account, Obstacle::Limit, usable_at)
    }

    fn set_aside(account: &str, obstacle: Obstacle, usable_at: Option<&str>) -> Candidate {
        Candidate {
            account: AgentId::new(account.to_string()),
            allowance: Allowance {
                week: week(90., time("2026-12-30T07:00:00Z")),
                unusable: Some(Unusable {
                    obstacle,
                    usable_at: usable_at.map(time),
                    retry_at: None,
                }),
            },
            running: 0,
        }
    }

    fn picked(candidates: &[Candidate]) -> String {
        let pick = pick(candidates, now()).expect("candidates");
        assert_eq!(pick.blocked, None);
        pick.account.0.to_string()
    }

    #[test]
    fn five_threads_split_by_allowance_per_day() {
        let mut candidates = [
            candidate("claude-acp", week(89.6, time("2026-12-30T07:00:00Z")), 0),
            candidate("Claude Dash", week(55.8, time("2026-12-25T22:00:00Z")), 0),
        ];
        let scores = candidates
            .each_ref()
            .map(|candidate| (candidate.score(now()).expect("score") * 10.).round() / 10.);
        assert_eq!(scores, [13.8, 26.4]);

        let picks = std::iter::repeat_with(|| {
            let account = picked(&candidates);
            for candidate in &mut candidates {
                candidate.running += (*candidate.account.0 == *account) as usize;
            }
            account
        })
        .take(5)
        .collect::<Vec<_>>();
        assert_eq!(
            picks,
            [
                "Claude Dash",
                "claude-acp",
                "Claude Dash",
                "Claude Dash",
                "claude-acp"
            ]
        );
    }

    #[test]
    fn accounts_rank_by_score_then_unknown_then_blocked() {
        let candidates = [
            blocked("later", Some("2026-12-24T10:00:00Z")),
            set_aside("broken", Obstacle::FailedToStart("no network".into()), None),
            candidate("unknown", None, 0),
            set_aside("signed out", Obstacle::NeedsSignIn, None),
            blocked("earlier", Some("2026-12-23T22:00:00Z")),
            candidate("low", week(10., now() + TimeDelta::days(5)), 0),
            candidate("high", week(90., now() + TimeDelta::days(5)), 1),
        ];
        let ranked = rank(&candidates, now())
            .into_iter()
            .map(|candidate| candidate.account.0.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            ranked,
            [
                "high",
                "low",
                "unknown",
                "signed out",
                "broken",
                "earlier",
                "later"
            ]
        );
    }

    #[test]
    fn pace_compares_with_an_even_week() {
        let pace = |percent_left, days_left| {
            week(percent_left, now() + TimeDelta::days(days_left))
                .and_then(|week| week.pace(now()))
                .map(|pace| pace.round())
        };
        assert_eq!(pace(60., 1), Some(-46.));
        assert_eq!(pace(40., 4), Some(17.));
        assert_eq!(pace(100., 7), Some(0.));
        let assumed = WeekLeft {
            percent_left: 40.,
            resets_at: now() + TimeDelta::days(7),
            is_assumed: true,
        };
        assert_eq!(assumed.pace(now()), None);
    }

    #[test]
    fn a_close_reset_counts_as_six_hours() {
        let score = |hours| {
            candidate("a", week(10., now() + TimeDelta::hours(hours)), 0)
                .score(now())
                .expect("score")
        };
        assert_eq!(score(1), 40.);
        assert_eq!(score(6), 40.);
        assert_eq!(score(12), 20.);
    }

    #[test]
    fn unknown_usage_ranks_last() {
        let known = candidate("known", week(1., now() + TimeDelta::days(7)), 5);
        assert_eq!(picked(&[candidate("unknown", None, 0), known]), "known");
        assert_eq!(
            picked(&[
                candidate("busy", None, 2),
                candidate("first", None, 1),
                candidate("second", None, 1),
            ]),
            "first"
        );
        assert_eq!(
            picked(&[blocked("blocked", None), candidate("unknown", None, 0)]),
            "unknown"
        );
    }

    #[test]
    fn blocked_pools_name_the_first_usable_account() {
        let later = "2026-12-24T10:00:00Z";
        let earlier = "2026-12-23T22:00:00Z";
        let candidates = [
            blocked("unknown", None),
            blocked("later", Some(later)),
            blocked("earlier", Some(earlier)),
        ];
        let result = pick(&candidates, now()).expect("candidates");
        assert_eq!(*result.account.0, *"earlier");
        let reasons = result.blocked.expect("blocked").0;
        let reasons = reasons
            .iter()
            .map(|(account, unusable)| (account.0.as_ref(), unusable.usable_at))
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            [
                ("earlier", Some(time(earlier))),
                ("later", Some(time(later))),
                ("unknown", None)
            ]
        );
        assert!(result.candidates.iter().all(|candidate| candidate.at_limit));
        assert_eq!(pick(&[], now()), None);
    }
}
