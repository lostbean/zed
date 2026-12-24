use std::{
    fmt::Display,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use acp_thread::{AcpThread, AgentConnection, LoadError, ProtocolErrorInfo};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use chrono::{DateTime, Local, TimeDelta, TimeZone, Utc};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, FutureExt as _, Global, SharedString, Task,
    WeakEntity,
};
use project::{AgentId, Project};
use remote::RemoteConnectionIdentity;
use ui::prelude::*;

use crate::agent_connection_store::AgentConnectedState;
use util::ResultExt as _;

/// Providers report slightly different reset times for one window.
const RESET_TOLERANCE: TimeDelta = TimeDelta::minutes(5);
const WEEK: TimeDelta = TimeDelta::days(7);
const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

/// One provider login. An agent on a remote host can be signed in to another subscription than
/// the same agent on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AccountKey {
    agent_id: AgentId,
    remote: Option<RemoteConnectionIdentity<'static>>,
}

impl AccountKey {
    pub fn new(agent_id: AgentId, project: &Entity<Project>, cx: &App) -> Self {
        Self {
            agent_id,
            remote: project
                .read(cx)
                .remote_connection_identity(cx)
                .map(|identity| identity.into_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Login {
    email: Option<String>,
    organization: Option<String>,
}

impl Login {
    /// `None` when the agent doesn't say which single account it uses.
    fn from_status(status: &acp_v2::AuthStatusResponse) -> Option<Self> {
        if status.state != acp_v2::AuthState::Authenticated {
            return None;
        }
        let mut active = status
            .accounts
            .iter()
            .filter(|account| account.active == Some(true));
        let account = match (active.next(), active.next(), status.accounts.as_slice()) {
            (Some(account), None, _) => account,
            (None, _, [account]) if account.active.is_none() => account,
            _ => return None,
        };
        Some(Self {
            email: account.email.clone().filter(|email| !email.is_empty()),
            organization: account
                .organization
                .clone()
                .filter(|organization| !organization.is_empty()),
        })
    }

    fn is_replaced_by(&self, new: &Self) -> bool {
        let email_replaced = self.email.is_some() && self.email != new.email;
        let organization_replaced = self.organization.is_some()
            && new.organization.is_some()
            && self.organization != new.organization;
        email_replaced || organization_replaced
    }
}

/// A limit or pool that a failed turn reported as reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReachedMark {
    Until(DateTime<Utc>),
    UntilNextSnapshot,
}

impl ReachedMark {
    fn is_active(self, now: DateTime<Utc>) -> bool {
        match self {
            Self::Until(end) => now < end,
            Self::UntilNextSnapshot => true,
        }
    }

    fn clear_on_snapshot(mark: &mut Option<Self>) {
        if *mark == Some(Self::UntilNextSnapshot) {
            *mark = None;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct LimitUsage {
    meter_id: acp_v2::QuotaMeterId,
    label: Option<String>,
    used_percent: Option<f64>,
    status: Option<acp_v2::QuotaMeterStatus>,
    window: Option<TimeDelta>,
    resets_at: Option<DateTime<Utc>>,
    mark: Option<ReachedMark>,
    received_at: DateTime<Utc>,
}

impl LimitUsage {
    /// `None` for meters that aren't limits, such as a credit balance.
    fn from_meter(meter: &acp_v2::QuotaMeter, received_at: DateTime<Utc>) -> Option<Self> {
        let used_percent = meter.used_percent.filter(|percent| percent.is_finite());
        if used_percent.is_none() && meter.status.is_none() {
            return None;
        }
        Some(Self {
            meter_id: meter.meter_id.clone(),
            label: meter.label.clone().filter(|label| !label.is_empty()),
            used_percent,
            status: meter.status.clone(),
            window: meter.window.as_deref().and_then(parse_window),
            resets_at: meter.resets_at.as_deref().and_then(parse_timestamp),
            mark: None,
            received_at,
        })
    }

    fn merge(&mut self, new: Self) {
        let received_at = new.received_at;
        ReachedMark::clear_on_snapshot(&mut self.mark);
        match (self.resets_at, new.resets_at) {
            (Some(stored), Some(reported)) if reported > stored + RESET_TOLERANCE => *self = new,
            (Some(stored), Some(reported)) if reported < stored - RESET_TOLERANCE => {}
            // Usage can't go down within a window, so a lower value is an old one repeated.
            (Some(stored), Some(reported)) => {
                let exceeded = self.status == Some(acp_v2::QuotaMeterStatus::Exceeded);
                *self = Self {
                    used_percent: match (self.used_percent, new.used_percent) {
                        (Some(stored), Some(reported)) => Some(stored.max(reported)),
                        (stored, reported) => stored.or(reported),
                    },
                    resets_at: Some(stored.max(reported)),
                    status: if exceeded {
                        self.status.take()
                    } else {
                        new.status
                    },
                    mark: self.mark,
                    ..new
                };
            }
            _ => {
                *self = Self {
                    mark: self.mark,
                    ..new
                }
            }
        }
        self.received_at = received_at;
    }

    fn reset_passed(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_some_and(|resets_at| resets_at <= now)
    }

    fn reported_as_reached(&self, now: DateTime<Utc>) -> bool {
        self.status == Some(acp_v2::QuotaMeterStatus::Exceeded)
            || self.used_percent.is_some_and(|percent| percent >= 100.)
            || self.mark.is_some_and(|mark| mark.is_active(now))
    }

    fn is_reached(&self, now: DateTime<Utc>) -> bool {
        !self.reset_passed(now) && self.reported_as_reached(now)
    }

    /// `None` when unknown, or when the value belongs to a window that ended.
    fn percent_left(&self, now: DateTime<Utc>) -> Option<u32> {
        if self.reset_passed(now) {
            None
        } else if self.is_reached(now) {
            Some(0)
        } else {
            self.used_percent
                .map(|percent| (100. - percent).clamp(0., 100.).floor() as u32)
        }
    }

    fn name(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| self.meter_id.to_string())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct PoolUsage {
    pool_id: acp_v2::QuotaPoolId,
    state: Option<acp_v2::QuotaPoolState>,
    mark: Option<ReachedMark>,
    limits: Vec<LimitUsage>,
}

impl PoolUsage {
    fn is_reached(&self, now: DateTime<Utc>) -> bool {
        if self.limits.iter().any(|limit| limit.is_reached(now)) {
            return true;
        }
        if let Some(ReachedMark::Until(end)) = self.mark
            && now < end
        {
            return true;
        }
        // Nothing says when the pool itself becomes available again, so it follows the limits
        // that were reached.
        let reached_limits_have_reset = self
            .limits
            .iter()
            .any(|limit| limit.reset_passed(now) && limit.reported_as_reached(now));
        let reported_as_reached = self.state == Some(acp_v2::QuotaPoolState::Exhausted)
            || self.mark == Some(ReachedMark::UntilNextSnapshot);
        reported_as_reached && !reached_limits_have_reset
    }

    fn latest_reached_reset(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mark_end = match self.mark {
            Some(ReachedMark::Until(end)) if now < end => Some(end),
            _ => None,
        };
        self.limits
            .iter()
            .filter(|limit| limit.is_reached(now))
            .filter_map(|limit| match limit.mark {
                Some(ReachedMark::Until(end)) => limit.resets_at.max(Some(end)),
                _ => limit.resets_at,
            })
            .chain(mark_end)
            .max()
    }
}

/// The last known usage of one account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountUsage {
    login: Option<Login>,
    pools: Vec<PoolUsage>,
}

impl AccountUsage {
    /// Returns whether the account changed, in which case the usage of the old one is gone.
    fn observe_login(&mut self, status: &acp_v2::AuthStatusResponse) -> bool {
        let Some(mut login) = Login::from_status(status) else {
            return false;
        };
        let replaced = self
            .login
            .as_ref()
            .is_some_and(|known| known.is_replaced_by(&login));
        if replaced {
            self.pools.clear();
        } else if login.organization.is_none() {
            login.organization = self.login.take().and_then(|known| known.organization);
        }
        self.login = Some(login);
        replaced
    }

    /// The protocol defines a snapshot as a replacement of the previous one. The Claude agent
    /// repeats old values after a failed read and leaves out a limit after its reset, so a
    /// snapshot is merged limit by limit instead.
    fn merge(&mut self, snapshot: &acp_v2::QuotaStatusResponse, now: DateTime<Utc>) {
        for (index, reported) in snapshot.pools.iter().enumerate() {
            let position = self
                .pools
                .iter()
                .position(|pool| pool.pool_id == reported.pool_id);
            let position = position.unwrap_or_else(|| {
                let following = snapshot.pools.iter().skip(index + 1).find_map(|next| {
                    self.pools
                        .iter()
                        .position(|pool| pool.pool_id == next.pool_id)
                });
                let position = following.unwrap_or(self.pools.len());
                self.pools.insert(
                    position,
                    PoolUsage {
                        pool_id: reported.pool_id.clone(),
                        state: None,
                        mark: None,
                        limits: Vec::new(),
                    },
                );
                position
            });
            let Some(pool) = self.pools.get_mut(position) else {
                continue;
            };
            pool.state = reported.state.clone();
            ReachedMark::clear_on_snapshot(&mut pool.mark);
            for meter in &reported.meters {
                let Some(new) = LimitUsage::from_meter(meter, now) else {
                    continue;
                };
                match pool
                    .limits
                    .iter_mut()
                    .find(|limit| limit.meter_id == new.meter_id)
                {
                    Some(limit) => limit.merge(new),
                    None => pool.limits.push(new),
                }
            }
        }
    }

    /// Returns whether the error named a known limit or pool.
    fn mark_reached(&mut self, error: &acp_v2::QuotaExceededErrorData) -> bool {
        let resets_at = error.resets_at.as_deref().and_then(parse_timestamp);
        let Some(pool) = self
            .pools
            .iter_mut()
            .find(|pool| Some(&pool.pool_id) == error.pool_id.as_ref())
        else {
            return false;
        };
        if let Some(limit) = pool
            .limits
            .iter_mut()
            .find(|limit| Some(&limit.meter_id) == error.meter_id.as_ref())
        {
            limit.mark = Some(match resets_at.or(limit.resets_at) {
                Some(end) => ReachedMark::Until(end),
                None => ReachedMark::UntilNextSnapshot,
            });
        } else {
            pool.mark = Some(match resets_at {
                Some(end) => ReachedMark::Until(end),
                None => ReachedMark::UntilNextSnapshot,
            });
        }
        true
    }

    /// The pool that holds the limits of the subscription itself. The protocol doesn't name it.
    fn plan_pool(&self) -> Option<&PoolUsage> {
        self.pools
            .iter()
            .find(|pool| matches!(pool.pool_id.0.as_ref(), "plan" | "codex"))
            .or_else(|| {
                // The Claude agent sometimes reports only the pools of single models, whose
                // limits aren't the limits of the plan.
                let only_model_pools = self
                    .pools
                    .iter()
                    .any(|pool| pool.pool_id.0.starts_with("seven_day_"));
                self.pools.first().filter(|_| !only_model_pools)
            })
    }

    fn menu_suffix<Zone: TimeZone>(&self, now: DateTime<Utc>, timezone: &Zone) -> Option<String>
    where
        Zone::Offset: Display,
    {
        let plan = self.plan_pool()?;
        if plan.is_reached(now) {
            return Some(match plan.latest_reached_reset(now) {
                Some(resets_at) => format!(
                    "limit reached, resets {}",
                    format_reset(resets_at, timezone)
                ),
                None => "limit reached".into(),
            });
        }
        let weekly = plan
            .limits
            .iter()
            .find(|limit| limit.window == Some(WEEK))?;
        Some(format!("{}% left this week", weekly.percent_left(now)?))
    }

    fn detail_lines<Zone: TimeZone>(&self, now: DateTime<Utc>, timezone: &Zone) -> Vec<String>
    where
        Zone::Offset: Display,
    {
        let limits = || self.pools.iter().flat_map(|pool| &pool.limits);
        let mut lines = limits()
            .map(|limit| {
                let name = limit.name();
                if limit.reset_passed(now) {
                    return format!("{name}: reset, not yet read again");
                }
                let left = if limit.is_reached(now) {
                    "limit reached".to_string()
                } else if let Some(percent) = limit.percent_left(now) {
                    format!("{percent}% left")
                } else {
                    "usage unknown".to_string()
                };
                match limit.resets_at {
                    Some(resets_at) => {
                        format!(
                            "{name}: {left}, resets {}",
                            format_reset(resets_at, timezone)
                        )
                    }
                    None => format!("{name}: {left}"),
                }
            })
            .collect::<Vec<_>>();
        match limits().map(|limit| limit.received_at).min() {
            Some(received_at) => lines.push(format!("Received {}", format_age(now - received_at))),
            None => lines.push("Usage is not available".into()),
        }
        lines.extend(self.login.as_ref().and_then(|login| login.email.clone()));
        lines
    }
}

struct ObservedConnection {
    connection: Weak<dyn AgentConnection>,
    project: WeakEntity<Project>,
    /// The agent only knows its usage while a session is open. Without one it repeats the last
    /// values, and doesn't say so.
    needs_session: bool,
}

struct AccountRecord {
    usage: AccountUsage,
    connections: Vec<ObservedConnection>,
    refresh: Option<Task<()>>,
    refresh_again: bool,
    last_attempt: Option<Instant>,
}

impl AccountRecord {
    fn new() -> Self {
        Self {
            usage: AccountUsage::default(),
            connections: Vec::new(),
            refresh: None,
            refresh_again: false,
            last_attempt: None,
        }
    }
}

struct GlobalAccountUsageStore(Entity<AccountUsageStore>);

impl Global for GlobalAccountUsageStore {}

/// The last known usage of every account that external agents have reported. It is shared by all
/// projects, because they draw on the same subscriptions.
pub struct AccountUsageStore {
    accounts: HashMap<AccountKey, AccountRecord>,
}

pub fn init(cx: &mut App) {
    let store = cx.new(|_| AccountUsageStore {
        accounts: HashMap::default(),
    });
    cx.set_global(GlobalAccountUsageStore(store));
}

impl AccountUsageStore {
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalAccountUsageStore>()
            .map(|store| store.0.clone())
    }

    pub fn usage(&self, key: &AccountKey) -> Option<&AccountUsage> {
        Some(&self.accounts.get(key)?.usage)
    }

    #[cfg(test)]
    pub(crate) fn report_for_test(
        &mut self,
        key: AccountKey,
        snapshot: &acp_v2::QuotaStatusResponse,
        cx: &mut Context<Self>,
    ) {
        self.accounts
            .entry(key.clone())
            .or_insert_with(AccountRecord::new);
        self.apply_report(&key, None, Some(snapshot), cx);
    }

    /// Follows the usage that the connection reports until the connection is dropped.
    pub fn observe_connection(
        &mut self,
        key: AccountKey,
        project: &Entity<Project>,
        connection: &Rc<dyn AgentConnection>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut quota) = connection.quota_status() else {
            return;
        };
        let mut login = connection.auth_status();
        let record = self
            .accounts
            .entry(key.clone())
            .or_insert_with(AccountRecord::new);
        record
            .connections
            .retain(|observed| observed.connection.strong_count() > 0);
        record.connections.push(ObservedConnection {
            connection: Rc::downgrade(connection),
            project: project.downgrade(),
            needs_session: false,
        });

        cx.spawn(async move |this, cx| {
            let mut login_changed = true;
            let mut quota_changed = true;
            loop {
                let status = login
                    .as_mut()
                    .filter(|_| login_changed)
                    .and_then(|login| login.borrow().clone());
                let snapshot = quota_changed.then(|| quota.borrow().clone()).flatten();
                if this
                    .update(cx, |this, cx| {
                        this.apply_report(&key, status.as_ref(), snapshot.as_ref(), cx)
                    })
                    .is_err()
                {
                    break;
                }

                let login_closed = {
                    let next_login = async {
                        match login.as_mut() {
                            Some(login) => login.changed().await,
                            None => futures::future::pending().await,
                        }
                    };
                    let next_quota = quota.changed();
                    futures::pin_mut!(next_login, next_quota);
                    // `select` polls the login first, so usage that arrives together with a new
                    // login is counted for that login.
                    match futures::future::select(next_login, next_quota).await {
                        futures::future::Either::Left((result, _)) => {
                            (login_changed, quota_changed) = (result.is_ok(), false);
                            result.is_err()
                        }
                        futures::future::Either::Right((Ok(()), _)) => {
                            (login_changed, quota_changed) = (false, true);
                            false
                        }
                        futures::future::Either::Right((Err(_), _)) => break,
                    }
                };
                if login_closed {
                    login = None;
                }
            }
        })
        .detach();
    }

    fn apply_report(
        &mut self,
        key: &AccountKey,
        login: Option<&acp_v2::AuthStatusResponse>,
        snapshot: Option<&acp_v2::QuotaStatusResponse>,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.accounts.get_mut(key) else {
            return;
        };
        let account_changed = login.is_some_and(|login| record.usage.observe_login(login));
        if let Some(snapshot) = snapshot {
            record.usage.merge(snapshot, Utc::now());
        }
        if account_changed {
            if record.refresh.is_some() {
                record.refresh_again = true;
            } else {
                self.refresh_connected_account(key, cx);
            }
        }
        cx.notify();
    }

    fn quota_exceeded(
        &mut self,
        key: &AccountKey,
        error: &acp_v2::QuotaExceededErrorData,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.accounts.get_mut(key) else {
            return;
        };
        if record.usage.mark_reached(error) {
            cx.notify();
        } else {
            self.refresh_connected_account_if_due(key, cx);
        }
    }

    /// Reads the usage of every external agent in the project whose last read isn't recent, and
    /// connects the agents that aren't connected yet.
    pub fn refresh_project(
        &mut self,
        project: &Entity<Project>,
        connect: impl Fn(AgentId, &mut App) -> Shared<Task<Result<AgentConnectedState, LoadError>>>,
        cx: &mut Context<Self>,
    ) {
        if project.read(cx).is_via_collab() {
            return;
        }
        let agent_server_store = project.read(cx).agent_server_store().clone();
        let agent_ids = agent_server_store
            .read(cx)
            .external_agents()
            .cloned()
            .collect::<Vec<_>>();
        for agent_id in agent_ids {
            let key = AccountKey::new(agent_id.clone(), project, cx);
            self.accounts
                .entry(key.clone())
                .or_insert_with(AccountRecord::new);
            if self.is_refresh_due(&key, cx) {
                let connecting = connect(agent_id, cx);
                self.start_refresh(&key, project.clone(), connecting, cx);
            }
        }
    }

    fn is_refresh_due(&self, key: &AccountKey, cx: &App) -> bool {
        let now = cx.background_executor().now();
        self.accounts.get(key).is_some_and(|record| {
            record.refresh.is_none()
                && record
                    .last_attempt
                    .is_none_or(|attempt| now.duration_since(attempt) > REFRESH_INTERVAL)
        })
    }

    fn refresh_connected_account_if_due(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        if self.is_refresh_due(key, cx) {
            self.refresh_connected_account(key, cx);
        }
    }

    fn refresh_connected_account(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        let connected = self.accounts.get(key).and_then(|record| {
            record.connections.iter().rev().find_map(|observed| {
                Some((observed.project.upgrade()?, observed.connection.upgrade()?))
            })
        });
        if let Some((project, connection)) = connected {
            let connected = Task::ready(Ok(AgentConnectedState { connection })).shared();
            self.start_refresh(key, project, connected, cx);
        }
    }

    fn start_refresh(
        &mut self,
        key: &AccountKey,
        project: Entity<Project>,
        connecting: Shared<Task<Result<AgentConnectedState, LoadError>>>,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.accounts.get_mut(key) else {
            return;
        };
        let key = key.clone();
        record.refresh = Some(cx.spawn(async move |this, cx| {
            // The answer arrives through the connection's receiver, in order with notifications.
            let read = Self::read_usage(this.clone(), &key, project, connecting, cx.clone())
                .with_timeout(REFRESH_TIMEOUT, cx.background_executor())
                .await;
            match read {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log::warn!("Failed to read the usage of {}: {error:#}", key.agent_id)
                }
                Err(_) => log::warn!("Reading the usage of {} timed out", key.agent_id),
            }
            this.update(cx, |this, cx| this.finish_refresh(&key, cx))
                .log_err();
        }));
        cx.notify();
    }

    async fn read_usage(
        this: WeakEntity<Self>,
        key: &AccountKey,
        project: Entity<Project>,
        connecting: Shared<Task<Result<AgentConnectedState, LoadError>>>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let cx = &mut cx;
        let AgentConnectedState { connection } = connecting.await?;
        if connection.quota_status().is_none() {
            return Ok(());
        }
        cx.update(|cx| connection.refresh_auth_status(cx));
        let needs_session = this.update(cx, |this, _| {
            this.observed_connection(key, &connection)
                .is_some_and(|observed| observed.needs_session)
        })?;
        if !needs_session || connection.has_open_session() {
            let response = cx.update(|cx| connection.refresh_quota_status(cx)).await?;
            if !response.pools.is_empty() || connection.has_open_session() {
                return Ok(());
            }
            this.update(cx, |this, _| {
                if let Some(observed) = this.observed_connection(key, &connection) {
                    observed.needs_session = true;
                }
            })?;
        }
        cx.update(|cx| connection.read_quota_in_temporary_session(project, cx))
            .await?;
        Ok(())
    }

    fn observed_connection(
        &mut self,
        key: &AccountKey,
        connection: &Rc<dyn AgentConnection>,
    ) -> Option<&mut ObservedConnection> {
        self.accounts
            .get_mut(key)?
            .connections
            .iter_mut()
            .find(|observed| {
                observed
                    .connection
                    .upgrade()
                    .is_some_and(|observed| Rc::ptr_eq(&observed, connection))
            })
    }

    fn finish_refresh(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(record) = self.accounts.get_mut(key) else {
            return;
        };
        record.refresh = None;
        record.last_attempt = Some(now);
        if std::mem::take(&mut record.refresh_again) {
            self.refresh_connected_account(key, cx);
        }
        cx.notify();
    }
}

/// Records which limit a failed turn reached. It has to run before the error is converted for
/// display, because that drops the error's data.
pub fn record_turn_error(thread: &Entity<AcpThread>, error: &anyhow::Error, cx: &mut App) {
    let Some(error) = ProtocolErrorInfo::from_error(error)
        .filter(|error| error.code == i32::from(acp_v2::ErrorCode::QuotaExceeded))
    else {
        return;
    };
    let Some(store) = AccountUsageStore::try_global(cx) else {
        return;
    };
    let data = error
        .data
        .and_then(|data| serde_json::from_value(data.clone()).log_err())
        .unwrap_or_default();
    let key = {
        let thread = thread.read(cx);
        AccountKey::new(thread.connection().agent_id(), thread.project(), cx)
    };
    store.update(cx, |store, cx| store.quota_exceeded(&key, &data, cx));
}

/// The name of an agent in the new-thread menu, with what is left of its weekly limit.
pub fn menu_label(name: SharedString, usage: Option<&AccountUsage>) -> SharedString {
    match usage.and_then(|usage| usage.menu_suffix(Utc::now(), &Local)) {
        Some(suffix) => format!("{name} · {suffix}").into(),
        None => name,
    }
}

pub fn render_details(usage: Option<&AccountUsage>) -> AnyElement {
    let unknown = AccountUsage::default();
    v_flex()
        .gap_1()
        .children(
            usage
                .unwrap_or(&unknown)
                .detail_lines(Utc::now(), &Local)
                .into_iter()
                .map(|line| Label::new(line).size(LabelSize::Small)),
        )
        .into_any_element()
}

fn format_reset<Zone: TimeZone>(resets_at: DateTime<Utc>, timezone: &Zone) -> String
where
    Zone::Offset: Display,
{
    resets_at
        .with_timezone(timezone)
        .format("%a %b %-d, %H:%M")
        .to_string()
}

fn format_age(age: TimeDelta) -> String {
    let minutes = age.num_minutes();
    if minutes < 1 {
        "just now".into()
    } else if minutes < 60 {
        format!("{minutes} min ago")
    } else if minutes < 24 * 60 {
        format!("{} h ago", minutes / 60)
    } else {
        format!("{} d ago", minutes / (24 * 60))
    }
}

fn parse_timestamp(timestamp: &str) -> Option<DateTime<Utc>> {
    Some(DateTime::parse_from_rfc3339(timestamp).ok()?.to_utc())
}

/// Parses an ISO 8601 duration that has a fixed length. Months and years don't.
fn parse_window(window: &str) -> Option<TimeDelta> {
    let mut in_time = false;
    let mut digits = String::new();
    let mut total = TimeDelta::zero();
    let mut has_component = false;
    for character in window.strip_prefix('P')?.chars() {
        match character {
            '0'..='9' => digits.push(character),
            'T' if !in_time && digits.is_empty() => in_time = true,
            _ => {
                let seconds_per_unit = match (in_time, character) {
                    (false, 'W') => 7 * 24 * 60 * 60,
                    (false, 'D') => 24 * 60 * 60,
                    (true, 'H') => 60 * 60,
                    (true, 'M') => 60,
                    (true, 'S') => 1,
                    _ => return None,
                };
                let count = digits.parse::<i64>().ok()?;
                digits.clear();
                let component = TimeDelta::try_seconds(count.checked_mul(seconds_per_unit)?)?;
                total = total.checked_add(&component)?;
                has_component = true;
            }
        }
    }
    (has_component && digits.is_empty()).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v2::schema::{
        AuthAccount, AuthState, AuthStatusResponse, QuotaExceededErrorData, QuotaMeter,
        QuotaMeterStatus, QuotaPool, QuotaPoolId, QuotaPoolState, QuotaStatusResponse,
    };
    use gpui::{TestAppContext, UpdateGlobal as _};
    use std::{
        any::Any,
        cell::{Cell, RefCell},
    };
    use util::path_list::PathList;

    fn time(timestamp: &str) -> DateTime<Utc> {
        parse_timestamp(timestamp).expect("timestamp")
    }

    fn now() -> DateTime<Utc> {
        time("2026-12-24T12:00:00Z")
    }

    const FRIDAY: &str = "2026-12-25T22:00:00Z";
    const NEXT_FRIDAY: &str = "2027-01-01T22:00:00Z";

    fn weekly(used_percent: f64, resets_at: &str) -> QuotaMeter {
        QuotaMeter::new("seven_day")
            .label("Weekly limit".to_string())
            .window("P7D".to_string())
            .used_percent(used_percent)
            .resets_at(resets_at.to_string())
    }

    fn snapshot(pools: Vec<(&'static str, Vec<QuotaMeter>)>) -> QuotaStatusResponse {
        QuotaStatusResponse::new(
            pools
                .into_iter()
                .map(|(pool_id, meters)| QuotaPool::new(pool_id, meters))
                .collect(),
        )
    }

    fn plan(meter: QuotaMeter) -> QuotaStatusResponse {
        snapshot(vec![("plan", vec![meter])])
    }

    fn usage(snapshots: &[QuotaStatusResponse]) -> AccountUsage {
        let mut usage = AccountUsage::default();
        for snapshot in snapshots {
            usage.merge(snapshot, now());
        }
        usage
    }

    fn label_at(usage: &AccountUsage, now: DateTime<Utc>) -> Option<String> {
        usage.menu_suffix(now, &Utc)
    }

    fn label(usage: &AccountUsage) -> Option<String> {
        label_at(usage, now())
    }

    fn exceeded(pool: Option<&'static str>, meter: Option<&'static str>) -> QuotaExceededErrorData {
        QuotaExceededErrorData::new()
            .pool_id(pool.map(QuotaPoolId::new))
            .meter_id(meter.map(acp_v2::QuotaMeterId::new))
    }

    #[test]
    fn a_window_keeps_its_highest_usage() {
        let full = weekly(100., FRIDAY).status(QuotaMeterStatus::Exceeded);
        let stale = weekly(60., "2026-12-25T21:58:00Z").status(QuotaMeterStatus::Ok);
        let usage = usage(&[plan(full), plan(stale)]);
        let limit = &usage.pools[0].limits[0];
        assert_eq!(limit.used_percent, Some(100.));
        assert_eq!(limit.status, Some(QuotaMeterStatus::Exceeded));
        assert_eq!(limit.resets_at, Some(time(FRIDAY)));
    }

    #[test]
    fn a_new_window_replaces_and_an_old_one_is_ignored() {
        let full = weekly(100., FRIDAY).status(QuotaMeterStatus::Exceeded);
        let mut usage = usage(&[plan(full.clone()), plan(weekly(5., NEXT_FRIDAY))]);
        assert_eq!(label(&usage).as_deref(), Some("95% left this week"));
        let later = now() + TimeDelta::minutes(1);
        usage.merge(&plan(full), later);
        assert_eq!(label(&usage).as_deref(), Some("95% left this week"));
        assert_eq!(usage.pools[0].limits[0].received_at, later);
    }

    #[test]
    fn omitted_limits_and_empty_snapshots_change_nothing() {
        let first = snapshot(vec![(
            "plan",
            vec![
                weekly(40., FRIDAY),
                QuotaMeter::new("five_hour").used_percent(10.),
            ],
        )]);
        let before = usage(std::slice::from_ref(&first));
        assert_eq!(usage(&[first.clone(), snapshot(vec![])]), before);
        assert_eq!(usage(&[first, plan(weekly(40., FRIDAY))]), before);
    }

    #[test]
    fn a_missing_reset_time_replaces_the_limit() {
        let mut meter = weekly(20., FRIDAY).status(QuotaMeterStatus::Ok);
        meter.resets_at = None;
        let usage = usage(&[
            plan(weekly(100., FRIDAY).status(QuotaMeterStatus::Exceeded)),
            plan(meter),
        ]);
        assert_eq!(label(&usage).as_deref(), Some("80% left this week"));
    }

    #[test]
    fn meters_without_percentage_or_status_are_not_limits() {
        let usage = usage(&[snapshot(vec![(
            "plan",
            vec![QuotaMeter::new("balance").remaining(5.)],
        )])]);
        assert!(usage.pools[0].limits.is_empty());
    }

    #[test]
    fn a_model_limit_is_never_the_plan_limit() {
        let model = ("seven_day_fable", vec![weekly(18., FRIDAY)]);
        let with_plan = snapshot(vec![("plan", vec![weekly(44.2, FRIDAY)]), model.clone()]);
        let only_model = snapshot(vec![model]);
        assert_eq!(
            label(&usage(&[with_plan.clone(), only_model.clone()])).as_deref(),
            Some("55% left this week")
        );
        assert_eq!(label(&usage(std::slice::from_ref(&only_model))), None);
        let usage = usage(&[only_model, with_plan]);
        assert_eq!(usage.pools[0].pool_id, QuotaPoolId::new("plan"));
        assert_eq!(label(&usage).as_deref(), Some("55% left this week"));
    }

    #[test]
    fn labels_need_a_weekly_limit_in_the_plan_pool() {
        assert_eq!(label(&AccountUsage::default()), None);
        let usage = usage(&[snapshot(vec![
            ("codex", vec![QuotaMeter::new("primary").used_percent(3.)]),
            ("other", vec![weekly(10., FRIDAY)]),
        ])]);
        assert_eq!(label(&usage), None);
    }

    #[test]
    fn reached_limits_show_their_latest_reset() {
        let five_hour = QuotaMeter::new("five_hour").status(QuotaMeterStatus::Exceeded);
        let without_reset = usage(&[snapshot(vec![("plan", vec![five_hour.clone()])])]);
        assert_eq!(label(&without_reset).as_deref(), Some("limit reached"));

        let mut usage = usage(&[snapshot(vec![(
            "plan",
            vec![
                five_hour.resets_at("2026-12-24T15:00:00Z".to_string()),
                weekly(100., FRIDAY),
            ],
        )])]);
        let reached = Some("limit reached, resets Fri Dec 25, 22:00");
        assert_eq!(label(&usage).as_deref(), reached);

        // The state disappears with the limits that caused it, without a new snapshot.
        usage.pools[0].state = Some(QuotaPoolState::Exhausted);
        assert_eq!(label(&usage).as_deref(), reached);
        assert_eq!(label_at(&usage, time(FRIDAY)), None);
    }

    #[test]
    fn an_exhausted_pool_is_reached() {
        let mut response = plan(weekly(10., FRIDAY));
        response.pools[0].state = Some(QuotaPoolState::Exhausted);
        assert_eq!(label(&usage(&[response])).as_deref(), Some("limit reached"));
    }

    #[test]
    fn a_passed_reset_hides_old_values() {
        let usage = usage(&[plan(
            weekly(100., FRIDAY).status(QuotaMeterStatus::Exceeded),
        )]);
        let after = time(FRIDAY) + TimeDelta::minutes(1);
        assert_eq!(label_at(&usage, after), None);
        assert_eq!(
            usage.detail_lines(after, &Utc),
            [
                "Weekly limit: reset, not yet read again",
                "Received 1 d ago"
            ]
        );
    }

    #[test]
    fn a_marked_limit_is_reached_until_its_reset() {
        let mut usage = usage(&[plan(weekly(90., FRIDAY))]);
        assert!(usage.mark_reached(&exceeded(Some("plan"), Some("seven_day"))));
        let reached = Some("limit reached, resets Fri Dec 25, 22:00");
        assert_eq!(label(&usage).as_deref(), reached);
        usage.merge(&plan(weekly(91., FRIDAY)), now());
        assert_eq!(label(&usage).as_deref(), reached);
        assert_eq!(label_at(&usage, time(FRIDAY)), None);

        usage.merge(&plan(weekly(1., NEXT_FRIDAY)), now());
        assert_eq!(label(&usage).as_deref(), Some("99% left this week"));
    }

    #[test]
    fn a_marked_pool_is_reached_until_its_next_snapshot() {
        let mut usage = usage(&[plan(weekly(90., FRIDAY))]);
        assert!(usage.mark_reached(&exceeded(Some("plan"), None)));
        assert_eq!(label(&usage).as_deref(), Some("limit reached"));
        usage.merge(&snapshot(vec![]), now());
        assert_eq!(label(&usage).as_deref(), Some("limit reached"));
        usage.merge(&plan(weekly(90., FRIDAY)), now());
        assert_eq!(label(&usage).as_deref(), Some("10% left this week"));

        let with_reset = exceeded(Some("plan"), None).resets_at("2026-12-24T15:00:00Z".to_string());
        assert!(usage.mark_reached(&with_reset));
        usage.merge(&plan(weekly(90., FRIDAY)), now());
        assert_eq!(
            label(&usage).as_deref(),
            Some("limit reached, resets Thu Dec 24, 15:00")
        );
        assert_eq!(
            label_at(&usage, time("2026-12-24T15:00:00Z")).as_deref(),
            Some("10% left this week")
        );
        assert!(!usage.mark_reached(&exceeded(None, None)));
        assert!(!usage.mark_reached(&exceeded(Some("other"), Some("seven_day"))));
    }

    fn signed_in(accounts: &[(Option<&str>, Option<&str>)]) -> AuthStatusResponse {
        AuthStatusResponse::new(AuthState::Authenticated).accounts(
            accounts
                .iter()
                .map(|(email, organization)| {
                    AuthAccount::new("Subscription")
                        .active(true)
                        .email(email.map(str::to_string))
                        .organization(organization.map(str::to_string))
                })
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn only_another_account_clears_usage() {
        let first = signed_in(&[(Some("a@example.com"), None)]);
        for (statuses, clears) in [
            (vec![signed_in(&[(Some("b@example.com"), None)])], true),
            (
                vec![signed_in(&[(Some("a@example.com"), Some("Org"))])],
                false,
            ),
            (
                vec![
                    signed_in(&[(Some("a@example.com"), Some("Org"))]),
                    signed_in(&[(Some("a@example.com"), None)]),
                    signed_in(&[(Some("a@example.com"), Some("Other"))]),
                ],
                true,
            ),
            (vec![signed_in(&[(None, None)])], true),
            (vec![AuthStatusResponse::new(AuthState::Unknown)], false),
            (
                vec![AuthStatusResponse::new(AuthState::Unauthenticated)],
                false,
            ),
            (
                vec![signed_in(&[
                    (Some("b@example.com"), None),
                    (Some("c@example.com"), None),
                ])],
                false,
            ),
            (
                vec![
                    AuthStatusResponse::new(AuthState::Unauthenticated),
                    signed_in(&[(Some("b@example.com"), None)]),
                ],
                true,
            ),
        ] {
            let mut usage = AccountUsage::default();
            assert!(!usage.observe_login(&first));
            usage.merge(&plan(weekly(40., FRIDAY)), now());
            let cleared = statuses
                .iter()
                .map(|status| usage.observe_login(status))
                .collect::<Vec<_>>();
            assert_eq!(cleared.last(), Some(&clears), "{statuses:?}");
            assert_eq!(usage.pools.is_empty(), clears, "{statuses:?}");
        }
    }

    #[test]
    fn details_list_every_limit() {
        let mut usage = usage(&[snapshot(vec![
            ("plan", vec![weekly(44.2, FRIDAY)]),
            (
                "extra",
                vec![QuotaMeter::new("cap").status(QuotaMeterStatus::Warning)],
            ),
        ])]);
        usage.observe_login(&signed_in(&[(Some("a@example.com"), None)]));
        assert_eq!(
            usage.detail_lines(now() + TimeDelta::minutes(3), &Utc),
            [
                "Weekly limit: 55% left, resets Fri Dec 25, 22:00",
                "cap: usage unknown",
                "Received 3 min ago",
                "a@example.com",
            ]
        );
        assert_eq!(
            AccountUsage::default().detail_lines(now(), &Utc),
            ["Usage is not available"]
        );
    }

    #[test]
    fn windows_are_compared_by_length() {
        for window in ["P7D", "P1W", "PT168H", "P6DT24H"] {
            assert_eq!(parse_window(window), Some(WEEK), "{window}");
        }
        assert_eq!(parse_window("PT5H"), Some(TimeDelta::hours(5)));
        for window in ["", "P", "PT", "P1M", "7D", "P7", "P99999999999999999999D"] {
            assert_eq!(parse_window(window), None, "{window}");
        }
    }

    #[derive(Clone)]
    struct QuotaConnection {
        stub: StubAgentConnection,
        login: Rc<RefCell<watch::Sender<Option<AuthStatusResponse>>>>,
        quota: Rc<RefCell<watch::Sender<Option<QuotaStatusResponse>>>>,
        reads: Rc<Cell<usize>>,
        temporary_reads: Rc<Cell<usize>>,
        has_open_session: Rc<Cell<bool>>,
        hangs: Rc<Cell<bool>>,
    }

    impl QuotaConnection {
        fn new() -> Self {
            Self {
                stub: StubAgentConnection::new(),
                login: Rc::new(RefCell::new(watch::channel(None).0)),
                quota: Rc::new(RefCell::new(watch::channel(None).0)),
                reads: Rc::default(),
                temporary_reads: Rc::default(),
                has_open_session: Rc::default(),
                hangs: Rc::default(),
            }
        }

        fn report(&self, snapshot: QuotaStatusResponse) {
            self.quota.borrow_mut().send(Some(snapshot)).ok();
        }

        fn sign_in(&self, email: &str) {
            self.login
                .borrow_mut()
                .send(Some(signed_in(&[(Some(email), None)])))
                .ok();
        }
    }

    impl AgentConnection for QuotaConnection {
        fn agent_id(&self) -> AgentId {
            self.stub.agent_id()
        }

        fn telemetry_id(&self) -> SharedString {
            self.stub.telemetry_id()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<anyhow::Result<Entity<AcpThread>>> {
            Rc::new(self.stub.clone()).new_session(project, work_dirs, cx)
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            self.stub.auth_methods()
        }

        fn authenticate(
            &self,
            method: acp_v2::AuthMethodId,
            cx: &mut App,
        ) -> Task<anyhow::Result<()>> {
            self.stub.authenticate(method, cx)
        }

        fn auth_status(&self) -> Option<watch::Receiver<Option<AuthStatusResponse>>> {
            Some(self.login.borrow().receiver())
        }

        fn quota_status(&self) -> Option<watch::Receiver<Option<QuotaStatusResponse>>> {
            Some(self.quota.borrow().receiver())
        }

        fn refresh_quota_status(&self, cx: &App) -> Task<anyhow::Result<QuotaStatusResponse>> {
            self.reads.set(self.reads.get() + 1);
            if self.hangs.get() {
                return cx.foreground_executor().spawn(futures::future::pending());
            }
            let snapshot = self
                .quota
                .borrow()
                .receiver()
                .borrow()
                .clone()
                .unwrap_or_else(|| snapshot(vec![]));
            self.report(snapshot.clone());
            Task::ready(Ok(snapshot))
        }

        fn has_open_session(&self) -> bool {
            self.has_open_session.get()
        }

        fn read_quota_in_temporary_session(
            self: Rc<Self>,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<anyhow::Result<QuotaStatusResponse>> {
            self.temporary_reads.set(self.temporary_reads.get() + 1);
            let snapshot = plan(weekly(10. * self.temporary_reads.get() as f64, FRIDAY));
            self.report(snapshot.clone());
            Task::ready(Ok(snapshot))
        }

        fn cancel(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> anyhow::Result<()> {
            self.stub.cancel(session_id, cx)
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    fn key(remote: Option<u64>) -> AccountKey {
        AccountKey {
            agent_id: AgentId::new("claude"),
            remote: remote.map(|id| RemoteConnectionIdentity::Mock { id }),
        }
    }

    async fn test_project(cx: &mut TestAppContext) -> Entity<Project> {
        crate::conversation_view::tests::init_test(cx);
        cx.update(init);
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        Project::test(fs, [std::path::Path::new("/project")], cx).await
    }

    fn observe(
        key: AccountKey,
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> (
        Entity<AccountUsageStore>,
        QuotaConnection,
        Rc<dyn AgentConnection>,
    ) {
        let store = cx.read(AccountUsageStore::try_global).expect("store");
        let agent = QuotaConnection::new();
        let connection: Rc<dyn AgentConnection> = Rc::new(agent.clone());
        store.update(cx, |store, cx| {
            store.observe_connection(key, project, &connection, cx)
        });
        cx.run_until_parked();
        (store, agent, connection)
    }

    fn used(
        store: &Entity<AccountUsageStore>,
        key: &AccountKey,
        cx: &TestAppContext,
    ) -> Option<f64> {
        store.read_with(cx, |store, _| {
            store
                .usage(key)?
                .pools
                .first()?
                .limits
                .first()?
                .used_percent
        })
    }

    #[gpui::test]
    async fn projects_share_a_local_account_but_not_a_remote_one(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        let (store, first, _first) = observe(key(None), &project, cx);
        let (_, second, _second) = observe(key(None), &project, cx);
        let (_, remote, _remote) = observe(key(Some(1)), &project, cx);
        first.report(plan(weekly(40., FRIDAY)));
        cx.run_until_parked();
        second.report(plan(weekly(45., FRIDAY)));
        remote.report(plan(weekly(3., FRIDAY)));
        cx.run_until_parked();
        assert_eq!(used(&store, &key(None), cx), Some(45.));
        assert_eq!(used(&store, &key(Some(1)), cx), Some(3.));
    }

    #[gpui::test]
    async fn another_login_clears_usage_and_reads_once(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        let (store, agent, _connection) = observe(key(None), &project, cx);
        agent.sign_in("a@example.com");
        agent.report(plan(weekly(40., FRIDAY)));
        cx.run_until_parked();
        assert_eq!(
            (used(&store, &key(None), cx), agent.reads.get()),
            (Some(40.), 0)
        );

        agent.quota.borrow_mut().send(None).ok();
        agent.hangs.set(true);
        agent.sign_in("b@example.com");
        cx.run_until_parked();
        assert_eq!((used(&store, &key(None), cx), agent.reads.get()), (None, 1));

        // Another change during that read is followed by exactly one more.
        agent.sign_in("c@example.com");
        cx.run_until_parked();
        assert_eq!(agent.reads.get(), 1);
        agent.hangs.set(false);
        cx.executor().advance_clock(REFRESH_TIMEOUT);
        cx.run_until_parked();
        assert_eq!(agent.reads.get(), 2);
    }

    #[gpui::test]
    async fn an_error_that_names_no_limit_requests_a_read(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        let (store, agent, _connection) = observe(key(None), &project, cx);
        agent.report(plan(weekly(40., FRIDAY)));
        cx.run_until_parked();
        for expected in [1, 1, 2] {
            store.update(cx, |store, cx| {
                store.quota_exceeded(&key(None), &exceeded(None, None), cx)
            });
            cx.run_until_parked();
            assert_eq!(agent.reads.get(), expected);
            if expected == 1 {
                cx.executor()
                    .advance_clock(REFRESH_INTERVAL / 2 + Duration::from_secs(1));
            }
        }
    }

    fn install_claude(cx: &mut TestAppContext) {
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.agent_servers.get_or_insert_default().insert(
                        "claude".to_string(),
                        settings::CustomAgentServerSettings::Custom {
                            path: "/usr/bin/fake-agent".into(),
                            args: Vec::new(),
                            env: Default::default(),
                            default_mode: None,
                            default_config_options: Default::default(),
                            favorite_config_option_values: Default::default(),
                        },
                    );
                });
            });
        });
        cx.run_until_parked();
    }

    fn refresh(
        store: &Entity<AccountUsageStore>,
        project: &Entity<Project>,
        connected: Result<Rc<dyn AgentConnection>, LoadError>,
        cx: &mut TestAppContext,
    ) -> usize {
        let connects = Cell::new(0);
        store.update(cx, |store, cx| {
            store.refresh_project(
                project,
                |_, _| {
                    connects.set(connects.get() + 1);
                    let connected = connected.clone();
                    Task::ready(connected.map(|connection| AgentConnectedState { connection }))
                        .shared()
                },
                cx,
            )
        });
        connects.get()
    }

    fn pass_refresh_interval(cx: &mut TestAppContext) {
        cx.executor()
            .advance_clock(REFRESH_INTERVAL + Duration::from_secs(1));
    }

    #[gpui::test]
    async fn an_idle_agent_is_read_in_a_temporary_session(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        let reads = || (agent.reads.get(), agent.temporary_reads.get());

        // A second request shares the running read, and a third one is too soon.
        assert_eq!(refresh(&store, &project, Ok(connection.clone()), cx), 1);
        assert_eq!(refresh(&store, &project, Ok(connection.clone()), cx), 0);
        cx.run_until_parked();
        assert_eq!(refresh(&store, &project, Ok(connection.clone()), cx), 0);
        assert_eq!(reads(), (1, 1));
        assert_eq!(used(&store, &key(None), cx), Some(10.));

        // The agent would now answer the plain call with its old values.
        pass_refresh_interval(cx);
        refresh(&store, &project, Ok(connection.clone()), cx);
        cx.run_until_parked();
        assert_eq!(reads(), (1, 2));
        assert_eq!(used(&store, &key(None), cx), Some(20.));

        agent.has_open_session.set(true);
        pass_refresh_interval(cx);
        refresh(&store, &project, Ok(connection), cx);
        cx.run_until_parked();
        assert_eq!(reads(), (2, 2));
        let threads = cx.read(crate::thread_metadata_store::ThreadMetadataStore::global);
        assert!(threads.read_with(cx, |threads, _| threads.is_empty()));
    }

    #[gpui::test]
    async fn a_failed_read_keeps_usage_and_is_not_repeated_soon(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        agent.report(plan(weekly(40., FRIDAY)));
        cx.run_until_parked();

        let offline = || Err(LoadError::Other("offline".into()));
        assert_eq!(refresh(&store, &project, offline(), cx), 1);
        cx.run_until_parked();
        assert_eq!(refresh(&store, &project, offline(), cx), 0);
        assert_eq!(used(&store, &key(None), cx), Some(40.));

        pass_refresh_interval(cx);
        agent.hangs.set(true);
        assert_eq!(refresh(&store, &project, Ok(connection.clone()), cx), 1);
        cx.run_until_parked();
        cx.executor().advance_clock(REFRESH_TIMEOUT);
        cx.run_until_parked();
        assert_eq!(refresh(&store, &project, Ok(connection), cx), 0);
        assert_eq!(used(&store, &key(None), cx), Some(40.));
    }
}
