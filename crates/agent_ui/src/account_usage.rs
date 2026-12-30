use std::{
    fmt::Display,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use acp_thread::{AcpThread, AgentConnection, AuthRequired, LoadError, ProtocolErrorInfo};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Local, SecondsFormat, TimeDelta, TimeZone, Utc};
use collections::HashMap;
use db::{
    sqlez::{connection::Connection, domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use futures::{FutureExt as _, StreamExt as _, future::Shared};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, FutureExt as _, Global, SharedString, Task,
    WeakEntity,
};
use itertools::Itertools as _;
use project::{AgentId, Project};
use remote::RemoteConnectionIdentity;
use ui::prelude::*;

use crate::agent_connection_store::AgentConnectedState;
use util::{ResultExt as _, truncate_and_trailoff};

/// Providers report slightly different reset times for one window.
const RESET_TOLERANCE: TimeDelta = TimeDelta::minutes(5);
const WEEK: TimeDelta = TimeDelta::days(7);
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
/// Longer than `REFRESH_TIMEOUT`, because an agent may have to be downloaded before it starts.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// How long an account isn't picked when nothing says when it can be used again.
const SET_ASIDE_TIME: TimeDelta = TimeDelta::minutes(10);
const MAX_ERROR_LENGTH: usize = 200;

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

    pub(crate) fn agent_id(&self) -> &AgentId {
        &self.agent_id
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

    /// Unlike `percent_left`, this counts a week whose reset has passed as unused, because
    /// nothing has been read since that says otherwise.
    fn week_left(&self, now: DateTime<Utc>) -> Option<WeekLeft> {
        let Some(mut resets_at) = self.resets_at else {
            return Some(WeekLeft {
                percent_left: (100. - self.used_percent?).clamp(0., 100.),
                resets_at: now + WEEK,
                is_assumed: true,
            });
        };
        if resets_at > now {
            return Some(WeekLeft {
                percent_left: (100. - self.used_percent?).clamp(0., 100.),
                resets_at,
                is_assumed: false,
            });
        }
        while resets_at <= now {
            resets_at += WEEK;
        }
        Some(WeekLeft {
            percent_left: 100.,
            resets_at,
            is_assumed: true,
        })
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

/// What a pool compares between accounts. Only the limits of the plan count, because a limit of
/// a single model doesn't stop the others.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Allowance {
    /// `None` when unknown.
    pub week: Option<WeekLeft>,
    /// Set while the account can't be used.
    pub unusable: Option<Unusable>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WeekLeft {
    pub percent_left: f64,
    pub resets_at: DateTime<Utc>,
    /// Whether the agent hasn't reported this reset time.
    pub is_assumed: bool,
}

impl WeekLeft {
    /// How much more of the week is used than if it were used evenly, in percent of the week.
    /// Negative when allowance would be left at the reset.
    pub(crate) fn pace(&self, now: DateTime<Utc>) -> Option<f64> {
        if self.is_assumed {
            return None;
        }
        let time_left = (self.resets_at - now).as_seconds_f64() / WEEK.as_seconds_f64();
        Some(100. * time_left.clamp(0., 1.) - self.percent_left)
    }
}

/// Why an account can't be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Obstacle {
    Limit,
    NeedsSignIn,
    /// Holds what the agent said about it.
    FailedToStart(SharedString),
}

impl Obstacle {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Limit => "Limit reached",
            Self::NeedsSignIn => "Needs sign-in",
            Self::FailedToStart(_) => "Couldn't start",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Unusable {
    pub obstacle: Obstacle,
    /// When the provider said that the account can be used again.
    pub usable_at: Option<DateTime<Utc>>,
    /// When Zed picks the account again although nothing says that it can be used by then.
    pub retry_at: Option<DateTime<Utc>>,
}

/// What a start or a turn showed about an account, whatever its usage says.
#[derive(Clone, Debug, PartialEq)]
struct SetAside {
    obstacle: Obstacle,
    until: DateTime<Utc>,
    /// Whether the provider named this time.
    is_reported: bool,
}

impl SetAside {
    fn new(obstacle: Obstacle, usable_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Self {
        let usable_at = usable_at.filter(|usable_at| *usable_at > now);
        Self {
            obstacle,
            until: usable_at.unwrap_or(now + SET_ASIDE_TIME),
            is_reported: usable_at.is_some(),
        }
    }

    fn unusable(&self, now: DateTime<Utc>) -> Option<Unusable> {
        (now < self.until).then(|| Unusable {
            obstacle: self.obstacle.clone(),
            usable_at: self.is_reported.then_some(self.until),
            retry_at: (!self.is_reported).then_some(self.until),
        })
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

    pub(crate) fn allowance(&self, now: DateTime<Utc>) -> Allowance {
        let Some(plan) = self.plan_pool() else {
            return Allowance::default();
        };
        let weekly = plan.limits.iter().find(|limit| limit.window == Some(WEEK));
        Allowance {
            week: weekly.and_then(|limit| limit.week_left(now)),
            unusable: plan.is_reached(now).then(|| Unusable {
                obstacle: Obstacle::Limit,
                usable_at: plan.latest_reached_reset(now),
                retry_at: None,
            }),
        }
    }

    fn received_at(&self) -> Option<DateTime<Utc>> {
        self.pools
            .iter()
            .flat_map(|pool| &pool.limits)
            .map(|limit| limit.received_at)
            .min()
    }

    fn limits_for_agents(&self, now: DateTime<Utc>) -> Vec<agent::AgentUsageLimit> {
        self.pools
            .iter()
            .flat_map(|pool| {
                // A pool can be used up without saying which of its limits caused that.
                let without_cause =
                    pool.is_reached(now) && !pool.limits.iter().any(|limit| limit.is_reached(now));
                pool.limits.iter().map(move |limit| agent::AgentUsageLimit {
                    pool_id: pool.pool_id.to_string(),
                    meter_id: limit.meter_id.to_string(),
                    label: limit.label.clone(),
                    percent_left: limit.percent_left(now),
                    resets_at: limit.resets_at.map(format_timestamp),
                    reached: without_cause || limit.is_reached(now),
                    received_at: format_timestamp(limit.received_at),
                })
            })
            .collect()
    }

    fn weeks(&self) -> Vec<WeekUsage> {
        self.pools
            .iter()
            .flat_map(|pool| {
                pool.limits
                    .iter()
                    .filter(|limit| limit.window == Some(WEEK))
                    .filter_map(|limit| {
                        Some(WeekUsage {
                            pool_id: pool.pool_id.to_string(),
                            meter_id: limit.meter_id.to_string(),
                            resets_at: limit.resets_at?,
                            used_percent: limit.used_percent?,
                        })
                    })
            })
            .collect()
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
        match self.received_at() {
            Some(received_at) => lines.push(format!("Received {}", format_age(now - received_at))),
            None => lines.push("Usage is not available".into()),
        }
        lines.extend(self.login.as_ref().and_then(|login| login.email.clone()));
        lines
    }
}

#[derive(Clone, Debug, PartialEq)]
struct WeekUsage {
    pool_id: String,
    meter_id: String,
    resets_at: DateTime<Utc>,
    used_percent: f64,
}

/// The last reading of every week, to tell later how much of each week went unused. A domain of
/// its own keeps this fork's tables out of the migrations of upstream domains.
struct AccountUsageDb(ThreadSafeConnection);

impl Domain for AccountUsageDb {
    const NAME: &str = stringify!(AccountUsageDb);

    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE account_usage_weeks(
            agent_id TEXT NOT NULL,
            remote_identity TEXT NOT NULL,
            login_number INTEGER NOT NULL,
            pool_id TEXT NOT NULL,
            meter_id TEXT NOT NULL,
            resets_at INTEGER NOT NULL,
            used_percent REAL NOT NULL,
            received_at INTEGER NOT NULL,
            login_email TEXT,
            login_organization TEXT,
            PRIMARY KEY (agent_id, remote_identity, login_number, pool_id, meter_id, resets_at)
        ) STRICT;
    )];
}

db::static_connection!(AccountUsageDb, []);

impl AccountUsageDb {
    fn save_weeks(
        &self,
        key: AccountKey,
        login: Option<Login>,
        weeks: Vec<WeekUsage>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = ()> {
        self.write(move |connection| {
            let account = (
                key.agent_id.0.to_string(),
                remote_identity_text(key.remote.as_ref()),
            );
            for week in weeks {
                Self::save_week(connection, &account, login.as_ref(), &week, now).log_err();
            }
        })
    }

    fn save_week(
        connection: &Connection,
        account: &(String, String),
        login: Option<&Login>,
        week: &WeekUsage,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let (agent_id, remote_identity) = account;
        let latest_login = connection
            .select_row_bound::<(&str, &str), (i64, Option<String>, Option<String>)>(
                "SELECT login_number, login_email, login_organization FROM account_usage_weeks \
                 WHERE agent_id = ? AND remote_identity = ? \
                 ORDER BY login_number DESC, received_at DESC, rowid DESC LIMIT 1",
            )?((agent_id, remote_identity))?;
        let (login_number, login) = match (latest_login, login) {
            (None, login) => (0, login.cloned()),
            (Some((number, email, organization)), None) => (
                number,
                Some(Login {
                    email,
                    organization,
                }),
            ),
            (Some((number, email, organization)), Some(login)) => {
                let saved = Login {
                    email,
                    organization,
                };
                if saved.is_replaced_by(login) {
                    (number + 1, Some(login.clone()))
                } else {
                    let organization = login.organization.clone().or(saved.organization);
                    let email = login.email.clone();
                    (
                        number,
                        Some(Login {
                            email,
                            organization,
                        }),
                    )
                }
            }
        };
        let (email, organization) = login
            .map(|login| (login.email, login.organization))
            .unwrap_or_default();

        let limit = (
            agent_id.as_str(),
            remote_identity.as_str(),
            login_number,
            week.pool_id.as_str(),
            week.meter_id.as_str(),
        );
        let saved = connection
            .select_row_bound::<(&str, &str, i64, &str, &str), (i64, i64, f64)>(
                "SELECT rowid, resets_at, used_percent FROM account_usage_weeks \
                 WHERE agent_id = ? AND remote_identity = ? AND login_number = ? \
                 AND pool_id = ? AND meter_id = ? \
                 ORDER BY resets_at DESC LIMIT 1",
            )?(limit)?;
        let resets_at = week.resets_at.timestamp();
        let tolerance = RESET_TOLERANCE.num_seconds();
        let updated = match saved {
            Some((_, saved_reset, _)) if resets_at < saved_reset - tolerance => return Ok(()),
            Some((row, saved_reset, saved_percent)) if resets_at <= saved_reset + tolerance => {
                Some((
                    row,
                    resets_at.max(saved_reset),
                    week.used_percent.max(saved_percent),
                ))
            }
            // The window of an unused limit moves forward with the clock.
            Some((row, saved_reset, saved_percent))
                if saved_percent <= 0. && now.timestamp() < saved_reset =>
            {
                Some((row, resets_at, week.used_percent))
            }
            _ => None,
        };
        match updated {
            Some((row, resets_at, used_percent)) => {
                connection.exec_bound::<(i64, f64, i64, Option<String>, Option<String>, i64)>(
                    "UPDATE account_usage_weeks SET resets_at = ?, used_percent = ?, \
                     received_at = ?, login_email = ?, login_organization = ? WHERE rowid = ?",
                )?((
                    resets_at,
                    used_percent,
                    now.timestamp(),
                    email,
                    organization,
                    row,
                ))
            }
            None => connection.exec_bound::<(
                (&str, &str, i64, &str, &str),
                (i64, f64, i64, Option<String>, Option<String>),
            )>(
                "INSERT INTO account_usage_weeks(agent_id, remote_identity, login_number, \
                 pool_id, meter_id, resets_at, used_percent, received_at, login_email, \
                 login_organization) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?((
                limit,
                (
                    resets_at,
                    week.used_percent,
                    now.timestamp(),
                    email,
                    organization,
                ),
            )),
        }
    }
}

/// Tells hosts apart in saved data. Empty for this computer.
pub(crate) fn remote_identity_text(remote: Option<&RemoteConnectionIdentity>) -> String {
    match remote {
        None => String::new(),
        Some(RemoteConnectionIdentity::Ssh {
            host,
            username,
            port,
        }) => serde_json::json!(["ssh", host, username, port]).to_string(),
        Some(RemoteConnectionIdentity::Wsl { distro_name, user }) => {
            serde_json::json!(["wsl", distro_name, user]).to_string()
        }
        Some(RemoteConnectionIdentity::Docker {
            container_id,
            remote_user,
        }) => serde_json::json!(["docker", container_id, remote_user]).to_string(),
        #[cfg(any(test, feature = "test-support"))]
        Some(RemoteConnectionIdentity::Mock { id }) => serde_json::json!(["mock", id]).to_string(),
    }
}

struct ObservedConnection {
    connection: Weak<dyn AgentConnection>,
    project: WeakEntity<Project>,
    /// The agent only knows its usage while a session is open. Without one it repeats the last
    /// values, and doesn't say so.
    needs_session: bool,
}

struct Attempt {
    ended: Instant,
    ended_at: DateTime<Utc>,
}

/// A read that failed after the numbers that are known were received.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReadFailure {
    pub error: SharedString,
    pub numbers_from: Option<DateTime<Utc>>,
}

struct AccountRecord {
    usage: AccountUsage,
    set_aside: Option<SetAside>,
    read_error: Option<SharedString>,
    /// Whether Zed would ask the user to sign in when the agent says that nobody is.
    can_sign_in: bool,
    connections: Vec<ObservedConnection>,
    refresh: Option<Task<()>>,
    refresh_again: bool,
    last_attempt: Option<Attempt>,
    /// `None` until the agent has connected.
    reports_quota: Option<bool>,
}

impl AccountRecord {
    fn new() -> Self {
        Self {
            usage: AccountUsage::default(),
            set_aside: None,
            read_error: None,
            can_sign_in: false,
            connections: Vec::new(),
            refresh: None,
            refresh_again: false,
            last_attempt: None,
            reports_quota: None,
        }
    }
}

struct GlobalAccountUsageStore(Entity<AccountUsageStore>);

impl Global for GlobalAccountUsageStore {}

/// The last known usage of every account that external agents have reported. It is shared by all
/// projects, because they draw on the same subscriptions.
pub struct AccountUsageStore {
    accounts: HashMap<AccountKey, AccountRecord>,
    history: AccountUsageDb,
}

pub fn init(cx: &mut App) {
    let history = AccountUsageDb::global(cx);
    let store = cx.new(|_| AccountUsageStore {
        accounts: HashMap::default(),
        history,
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

    pub(crate) fn allowance(&self, key: &AccountKey, now: DateTime<Utc>) -> Allowance {
        let Some(record) = self.accounts.get(key) else {
            return Allowance::default();
        };
        let mut allowance = record.usage.allowance(now);
        let set_aside = record.set_aside.as_ref().and_then(|it| it.unusable(now));
        allowance.unusable = match (allowance.unusable, set_aside) {
            // A limit with a reported end says more than one without.
            (Some(limit), Some(set_aside))
                if set_aside.obstacle == Obstacle::Limit
                    && set_aside.usable_at <= limit.usable_at =>
            {
                Some(limit)
            }
            (limit, set_aside) => set_aside.or(limit),
        };
        allowance
    }

    pub(crate) fn read_failure(&self, key: &AccountKey) -> Option<ReadFailure> {
        let record = self.accounts.get(key)?;
        Some(ReadFailure {
            error: record.read_error.clone()?,
            numbers_from: record.usage.received_at(),
        })
    }

    /// Groups the accounts that are signed in to the same subscription.
    pub(crate) fn shared_logins<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a AccountKey>,
    ) -> Vec<Vec<&'a AccountKey>> {
        let mut groups: Vec<(&Login, Vec<&AccountKey>)> = Vec::new();
        for key in keys {
            let login = self
                .accounts
                .get(key)
                .and_then(|record| record.usage.login.as_ref())
                .filter(|login| login.email.is_some());
            let Some(login) = login else {
                continue;
            };
            match groups.iter_mut().find(|(known, _)| *known == login) {
                Some((_, group)) => group.push(key),
                None => groups.push((login, vec![key])),
            }
        }
        groups
            .into_iter()
            .map(|(_, group)| group)
            .filter(|group| group.len() > 1)
            .collect()
    }

    /// Keeps pools from picking the account until `usable_at`, or for a while if that isn't known.
    pub(crate) fn set_aside(
        &mut self,
        key: &AccountKey,
        obstacle: Obstacle,
        usable_at: Option<DateTime<Utc>>,
        cx: &mut Context<Self>,
    ) {
        if key.agent_id == *agent::ZED_AGENT_ID {
            return;
        }
        let now = Utc::now();
        let new = SetAside::new(obstacle, usable_at, now);
        let record = self
            .accounts
            .entry(key.clone())
            .or_insert_with(AccountRecord::new);
        let is_at_later_limit = record
            .set_aside
            .as_ref()
            .is_some_and(|known| known.obstacle == Obstacle::Limit && known.until > new.until);
        if !is_at_later_limit {
            log::info!("Not picking {} for now: {new:?}", key.agent_id);
            record.set_aside = Some(new);
            cx.notify();
        }
    }

    pub(crate) fn failed_to_start(
        &mut self,
        key: &AccountKey,
        error: &impl Display,
        cx: &mut Context<Self>,
    ) {
        let obstacle = Obstacle::FailedToStart(short_error(error));
        self.set_aside(key, obstacle, None, cx);
    }

    /// The account is signed in and starts, which says nothing about its limits.
    pub(crate) fn started(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        if let Some(record) = self.accounts.get_mut(key)
            && record
                .set_aside
                .take_if(|it| it.obstacle != Obstacle::Limit)
                .is_some()
        {
            cx.notify();
        }
    }

    /// `None` until the agent has connected.
    pub(crate) fn reports_quota(&self, key: &AccountKey) -> Option<bool> {
        self.accounts.get(key)?.reports_quota
    }

    /// The usage without the login. `None` when the agent is known not to report usage.
    pub fn usage_for_agents(&self, key: &AccountKey) -> Option<agent::AgentUsage> {
        let record = self.accounts.get(key)?;
        if record.reports_quota == Some(false) {
            return None;
        }
        Some(agent::AgentUsage {
            limits: record.usage.limits_for_agents(Utc::now()),
            refreshing: record.refresh.is_some(),
            last_attempt_at: record
                .last_attempt
                .as_ref()
                .map(|attempt| format_timestamp(attempt.ended_at)),
        })
    }

    #[cfg(test)]
    pub(crate) fn sign_in_for_test(&mut self, key: &AccountKey, email: &str) {
        if let Some(record) = self.accounts.get_mut(key) {
            record.usage.login = Some(Login {
                email: Some(email.to_string()),
                organization: None,
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_read_for_test(&mut self, key: &AccountKey, error: &str) {
        if let Some(record) = self.accounts.get_mut(key) {
            record.read_error = Some(error.to_string().into());
        }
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
        let record = self
            .accounts
            .entry(key.clone())
            .or_insert_with(AccountRecord::new);
        let quota = connection.quota_status();
        record.reports_quota = Some(quota.is_some());
        record.can_sign_in = connection
            .auth_methods()
            .iter()
            .any(acp_thread::auth_methods::is_supported);
        let Some(mut quota) = quota else {
            return;
        };
        let mut login = connection.auth_status();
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
        if account_changed {
            record.set_aside = None;
        }
        if snapshot.is_some() {
            record.read_error = None;
        }
        if let Some(snapshot) = snapshot {
            let now = Utc::now();
            let before = record.usage.weeks();
            record.usage.merge(snapshot, now);
            let mut changed = record.usage.weeks();
            changed.retain(|week| !before.contains(week));
            if !changed.is_empty() {
                // The write is queued by the call, which keeps the writes in order. The future
                // only tells when it ended.
                drop(self.history.save_weeks(
                    key.clone(),
                    record.usage.login.clone(),
                    changed,
                    now,
                ));
            }
        }
        if account_changed {
            if record.refresh.is_some() {
                record.refresh_again = true;
            } else {
                self.refresh_connected_account(key, cx);
            }
        }
        match login.map(|login| &login.state) {
            Some(acp_v2::AuthState::Authenticated) => {
                if let Some(record) = self.accounts.get_mut(key) {
                    record
                        .set_aside
                        .take_if(|it| it.obstacle == Obstacle::NeedsSignIn);
                }
            }
            Some(acp_v2::AuthState::Unauthenticated) => self.needs_sign_in(key, cx),
            _ => {}
        }
        cx.notify();
    }

    /// The agent says that nobody is signed in. Some agents work anyway, for example with a key
    /// from the environment, and can't be signed in to from Zed.
    fn needs_sign_in(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        if self.accounts.get(key).is_some_and(|it| it.can_sign_in) {
            self.set_aside(key, Obstacle::NeedsSignIn, None, cx);
        }
    }

    fn quota_exceeded(
        &mut self,
        key: &AccountKey,
        error: &acp_v2::QuotaExceededErrorData,
        cx: &mut Context<Self>,
    ) {
        let names_known_limit = self
            .accounts
            .get_mut(key)
            .is_some_and(|record| record.usage.mark_reached(error));
        if names_known_limit {
            cx.notify();
        } else {
            let usable_at = error.resets_at.as_deref().and_then(parse_timestamp);
            self.set_aside(key, Obstacle::Limit, usable_at, cx);
            self.refresh_connected_account_if_due(key, cx);
        }
    }

    /// Reads the usage of the given agents whose last read is older than `max_age`, and connects
    /// the ones that aren't connected yet. Without a `max_age`, pools can also pick accounts again
    /// that were set aside.
    pub fn refresh_agents(
        &mut self,
        agent_ids: impl IntoIterator<Item = AgentId>,
        project: &Entity<Project>,
        max_age: Duration,
        connect: impl Fn(AgentId, &mut App) -> Shared<Task<Result<AgentConnectedState, LoadError>>>,
        cx: &mut Context<Self>,
    ) {
        if project.read(cx).is_via_collab() {
            return;
        }
        for agent_id in agent_ids {
            let key = AccountKey::new(agent_id.clone(), project, cx);
            let record = self
                .accounts
                .entry(key.clone())
                .or_insert_with(AccountRecord::new);
            if max_age.is_zero() {
                record.set_aside = None;
            }
            if self.is_refresh_due(&key, max_age, cx) {
                let connecting = connect(agent_id, cx);
                self.start_refresh(&key, project.clone(), connecting, cx);
            }
        }
    }

    pub(crate) fn is_refreshing(&self, key: &AccountKey) -> bool {
        self.accounts
            .get(key)
            .is_some_and(|record| record.refresh.is_some())
    }

    /// Ends when none of the accounts is being read anymore.
    pub(crate) fn wait_for_refresh(
        this: &Entity<Self>,
        accounts: Vec<AccountKey>,
        cx: &mut App,
    ) -> impl Future<Output = ()> + use<> {
        let is_refreshing = move |store: &Self| accounts.iter().any(|it| store.is_refreshing(it));
        let must_wait = is_refreshing(this.read(cx));
        let (sender, mut ended) = futures::channel::mpsc::unbounded();
        let subscription = cx.observe(this, move |store, cx| {
            if !is_refreshing(store.read(cx)) {
                sender.unbounded_send(()).ok();
            }
        });
        async move {
            if must_wait {
                ended.next().await;
            }
            drop(subscription);
        }
    }

    fn is_refresh_due(&self, key: &AccountKey, max_age: Duration, cx: &App) -> bool {
        let now = cx.background_executor().now();
        self.accounts.get(key).is_some_and(|record| {
            record.refresh.is_none()
                && record
                    .last_attempt
                    .as_ref()
                    .is_none_or(|attempt| now.duration_since(attempt.ended) > max_age)
        })
    }

    fn refresh_connected_account_if_due(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        if self.is_refresh_due(key, REFRESH_INTERVAL, cx) {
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
            let read = async {
                let connected = connecting
                    .with_timeout(CONNECT_TIMEOUT, cx.background_executor())
                    .await
                    .map_err(|_| anyhow!("the agent didn't start in time"))?;
                Self::read_usage(this.clone(), &key, project, connected, cx.clone())
                    .with_timeout(REFRESH_TIMEOUT, cx.background_executor())
                    .await
                    .map_err(|_| anyhow!("the agent didn't answer in time"))?
            }
            .await;
            if let Err(error) = &read {
                log::warn!("Failed to read the usage of {}: {error:#}", key.agent_id);
            }
            this.update(cx, |this, cx| this.finish_refresh(&key, read, cx))
                .log_err();
        }));
        cx.notify();
    }

    async fn read_usage(
        this: WeakEntity<Self>,
        key: &AccountKey,
        project: Entity<Project>,
        connected: Result<AgentConnectedState, LoadError>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let cx = &mut cx;
        let AgentConnectedState { connection } = match connected {
            Ok(connected) => connected,
            Err(error) => {
                this.update(cx, |this, cx| this.failed_to_start(key, &error, cx))?;
                return Err(error.into());
            }
        };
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

    fn finish_refresh(&mut self, key: &AccountKey, read: Result<()>, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(record) = self.accounts.get_mut(key) else {
            return;
        };
        record.refresh = None;
        record.read_error = read.err().map(|error| short_error(&format!("{error:#}")));
        // An unchanged status isn't reported again.
        let is_signed_out = record.connections.iter().rev().find_map(|observed| {
            let mut status = observed.connection.upgrade()?.auth_status()?;
            let status = status.borrow();
            Some(status.as_ref()?.state == acp_v2::AuthState::Unauthenticated)
        });
        record.last_attempt = Some(Attempt {
            ended: now,
            ended_at: Utc::now(),
        });
        if std::mem::take(&mut record.refresh_again) {
            self.refresh_connected_account(key, cx);
        }
        if is_signed_out == Some(true) {
            self.needs_sign_in(key, cx);
        }
        cx.notify();
    }
}

/// Records what a failed turn says about its account. It has to run before the error is converted
/// for display, because that drops the error's data.
pub fn record_turn_error(thread: &Entity<AcpThread>, error: &anyhow::Error, cx: &mut App) {
    let Some(store) = AccountUsageStore::try_global(cx) else {
        return;
    };
    let key = {
        let thread = thread.read(cx);
        AccountKey::new(thread.connection().agent_id(), thread.project(), cx)
    };
    if AuthRequired::from_error(error).is_some() {
        store.update(cx, |store, cx| {
            store.set_aside(&key, Obstacle::NeedsSignIn, None, cx)
        });
        return;
    }
    let Some(error) = ProtocolErrorInfo::from_error(error)
        .filter(|error| error.code == i32::from(acp_v2::ErrorCode::QuotaExceeded))
    else {
        return;
    };
    let data = error
        .data
        .and_then(|data| serde_json::from_value(data.clone()).log_err())
        .unwrap_or_default();
    store.update(cx, |store, cx| store.quota_exceeded(&key, &data, cx));
}

/// Errors can hold the whole output of a process.
fn short_error(error: &impl Display) -> SharedString {
    let line = error.to_string().split_whitespace().join(" ");
    truncate_and_trailoff(line.trim_end_matches('.'), MAX_ERROR_LENGTH).into()
}

/// What a menu says about the allowance of an account, in as few words as possible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuUsage {
    Known {
        left: SharedString,
        resets: Option<SharedString>,
    },
    /// Why nothing is known, or why the account can't be used.
    Message(SharedString),
    Unknown,
}

impl MenuUsage {
    pub(crate) fn of_account(key: &AccountKey, allowance: &Allowance, cx: &App) -> Self {
        let is_reading = AccountUsageStore::try_global(cx)
            .is_some_and(|store| store.read(cx).is_refreshing(key));
        Self::new(allowance, is_reading, Utc::now(), &Local)
    }

    fn new<Zone: TimeZone>(
        allowance: &Allowance,
        is_reading: bool,
        now: DateTime<Utc>,
        timezone: &Zone,
    ) -> Self
    where
        Zone::Offset: Display,
    {
        let resets = |resets_at| format_short_reset(resets_at, now, timezone).into();
        match (&allowance.unusable, &allowance.week) {
            (Some(unusable), _) => match (&unusable.obstacle, unusable.usable_at) {
                (Obstacle::NeedsSignIn, _) => Self::Message("needs sign-in".into()),
                (Obstacle::FailedToStart(_), _) => Self::Message("couldn't start".into()),
                (Obstacle::Limit, Some(usable_at)) => Self::Known {
                    left: "limit reached".into(),
                    resets: Some(resets(usable_at)),
                },
                (Obstacle::Limit, None) => Self::Message("limit reached".into()),
            },
            (None, Some(week)) => Self::Known {
                left: format!("{:.0}%", week.percent_left.floor()).into(),
                resets: (!week.is_assumed).then(|| resets(week.resets_at)),
            },
            (None, None) if is_reading => Self::Message("reading…".into()),
            (None, None) => Self::Unknown,
        }
    }

    /// The same as a sentence, for screen readers.
    pub(crate) fn describe(&self) -> SharedString {
        match self {
            Self::Known { left, resets } => {
                let left = if left.ends_with('%') {
                    format!("{left} left")
                } else {
                    left.to_string()
                };
                match resets {
                    Some(resets) => format!("{left}, resets {resets}").into(),
                    None => left.into(),
                }
            }
            Self::Message(message) => message.clone(),
            Self::Unknown => "usage not known".into(),
        }
    }
}

pub(crate) fn render_details(usage: Option<&AccountUsage>) -> AnyElement {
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

pub(crate) fn format_reset<Zone: TimeZone>(resets_at: DateTime<Utc>, timezone: &Zone) -> String
where
    Zone::Offset: Display,
{
    resets_at
        .with_timezone(timezone)
        .format("%a %b %-d, %H:%M")
        .to_string()
}

/// The weekday is enough for the next six days. After that it would name today's weekday again.
fn format_short_reset<Zone: TimeZone>(
    resets_at: DateTime<Utc>,
    now: DateTime<Utc>,
    timezone: &Zone,
) -> String
where
    Zone::Offset: Display,
{
    let resets_at = resets_at.with_timezone(timezone);
    let days = resets_at.date_naive() - now.with_timezone(timezone).date_naive();
    let format = if days < WEEK {
        "%a %H:%M"
    } else {
        "%b %-d %H:%M"
    };
    resets_at.format(format).to_string()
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

pub(crate) fn format_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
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
        match MenuUsage::new(&usage.allowance(now), false, now, &Utc) {
            MenuUsage::Unknown => None,
            usage => Some(usage.describe().to_string()),
        }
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
        assert_eq!(
            label(&usage).as_deref(),
            Some("95% left, resets Jan 1 22:00")
        );
        let later = now() + TimeDelta::minutes(1);
        usage.merge(&plan(full), later);
        assert_eq!(
            label(&usage).as_deref(),
            Some("95% left, resets Jan 1 22:00")
        );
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
        assert_eq!(label(&usage).as_deref(), Some("80% left"));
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
            Some("55% left, resets Fri 22:00")
        );
        assert_eq!(label(&usage(std::slice::from_ref(&only_model))), None);
        let usage = usage(&[only_model, with_plan]);
        assert_eq!(usage.pools[0].pool_id, QuotaPoolId::new("plan"));
        assert_eq!(label(&usage).as_deref(), Some("55% left, resets Fri 22:00"));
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
        let reached = Some("limit reached, resets Fri 22:00");
        assert_eq!(label(&usage).as_deref(), reached);

        // The state disappears with the limits that caused it, without a new snapshot.
        usage.pools[0].state = Some(QuotaPoolState::Exhausted);
        assert_eq!(label(&usage).as_deref(), reached);
        assert_eq!(label_at(&usage, time(FRIDAY)).as_deref(), Some("100% left"));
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
        assert_eq!(label_at(&usage, after).as_deref(), Some("100% left"));
        assert_eq!(
            usage.detail_lines(after, &Utc),
            [
                "Weekly limit: reset, not yet read again",
                "Received 1 d ago"
            ]
        );
    }

    #[test]
    fn allowance_counts_only_the_plan() {
        let friday = time(FRIDAY);
        let allowance = |usage: &AccountUsage, now| {
            let allowance = usage.allowance(now);
            (
                allowance
                    .week
                    .map(|week| (week.percent_left, format_timestamp(week.resets_at))),
                allowance.unusable.and_then(|unusable| unusable.usable_at),
            )
        };
        let next_friday = || format_timestamp(friday + WEEK);

        let used = usage(&[plan(weekly(44., FRIDAY))]);
        assert_eq!(
            allowance(&used, now()),
            (Some((56., FRIDAY.to_string())), None)
        );
        // A passed reset without a new reading counts as an unused week.
        let after = friday + TimeDelta::minutes(1);
        assert_eq!(allowance(&used, after), (Some((100., next_friday())), None));
        assert_eq!(
            allowance(&used, after + WEEK).0,
            Some((100., format_timestamp(friday + WEEK * 2)))
        );
        assert_eq!(
            AccountUsage::default().allowance(now()),
            Allowance::default()
        );

        let five_hour = QuotaMeter::new("five_hour")
            .window("PT5H".to_string())
            .used_percent(100.)
            .resets_at("2026-12-24T15:00:00Z".to_string());
        let both = usage(&[snapshot(vec![(
            "plan",
            vec![weekly(10., FRIDAY), five_hour.clone()],
        )])]);
        assert_eq!(
            allowance(&both, now()).1,
            Some(time("2026-12-24T15:00:00Z"))
        );
        let both = usage(&[snapshot(vec![(
            "plan",
            vec![weekly(100., FRIDAY), five_hour],
        )])]);
        assert_eq!(allowance(&both, now()).1, Some(friday));
        let model = usage(&[snapshot(vec![
            ("plan", vec![weekly(10., FRIDAY)]),
            ("seven_day_opus", vec![weekly(100., FRIDAY)]),
        ])]);
        assert_eq!(allowance(&model, now()).1, None);
    }

    #[test]
    fn a_marked_limit_is_reached_until_its_reset() {
        let mut usage = usage(&[plan(weekly(90., FRIDAY))]);
        assert!(usage.mark_reached(&exceeded(Some("plan"), Some("seven_day"))));
        let reached = Some("limit reached, resets Fri 22:00");
        assert_eq!(label(&usage).as_deref(), reached);
        usage.merge(&plan(weekly(91., FRIDAY)), now());
        assert_eq!(label(&usage).as_deref(), reached);
        assert_eq!(label_at(&usage, time(FRIDAY)).as_deref(), Some("100% left"));

        usage.merge(&plan(weekly(1., NEXT_FRIDAY)), now());
        assert_eq!(
            label(&usage).as_deref(),
            Some("99% left, resets Jan 1 22:00")
        );
    }

    #[test]
    fn a_marked_pool_is_reached_until_its_next_snapshot() {
        let mut usage = usage(&[plan(weekly(90., FRIDAY))]);
        assert!(usage.mark_reached(&exceeded(Some("plan"), None)));
        assert_eq!(label(&usage).as_deref(), Some("limit reached"));
        usage.merge(&snapshot(vec![]), now());
        assert_eq!(label(&usage).as_deref(), Some("limit reached"));
        usage.merge(&plan(weekly(90., FRIDAY)), now());
        assert_eq!(label(&usage).as_deref(), Some("10% left, resets Fri 22:00"));

        let with_reset = exceeded(Some("plan"), None).resets_at("2026-12-24T15:00:00Z".to_string());
        assert!(usage.mark_reached(&with_reset));
        usage.merge(&plan(weekly(90., FRIDAY)), now());
        assert_eq!(
            label(&usage).as_deref(),
            Some("limit reached, resets Thu 15:00")
        );
        assert_eq!(
            label_at(&usage, time("2026-12-24T15:00:00Z")).as_deref(),
            Some("10% left, resets Fri 22:00")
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
    fn a_reset_names_the_weekday_until_it_repeats() {
        let format = |timestamp| format_short_reset(time(timestamp), now(), &Utc);
        assert_eq!(format("2026-12-24T15:00:00Z"), "Thu 15:00");
        assert_eq!(format("2026-12-30T23:59:00Z"), "Wed 23:59");
        assert_eq!(format("2026-12-31T04:00:00Z"), "Dec 31 04:00");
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
        auth_methods: Vec<acp_v2::AuthMethod>,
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
                auth_methods: vec![acp_v2::AuthMethod::Agent(acp_v2::AuthMethodAgent::new(
                    "login", "Log in",
                ))],
            }
        }

        fn report(&self, snapshot: QuotaStatusResponse) {
            self.quota.borrow_mut().send(Some(snapshot)).ok();
        }

        fn sign_out(&self) {
            self.login
                .borrow_mut()
                .send(Some(AuthStatusResponse::new(AuthState::Unauthenticated)))
                .ok();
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
            &self.auth_methods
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
                            protocol: None,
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
        refresh_older_than(REFRESH_INTERVAL, store, project, connected, cx)
    }

    fn refresh_older_than(
        max_age: Duration,
        store: &Entity<AccountUsageStore>,
        project: &Entity<Project>,
        connected: Result<Rc<dyn AgentConnection>, LoadError>,
        cx: &mut TestAppContext,
    ) -> usize {
        let connects = Cell::new(0);
        store.update(cx, |store, cx| {
            let agent_server_store = project.read(cx).agent_server_store().clone();
            let agent_ids = agent_server_store.read(cx).external_agents().cloned();
            store.refresh_agents(
                agent_ids.collect::<Vec<_>>(),
                project,
                max_age,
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

    #[gpui::test]
    async fn an_agent_that_is_still_being_installed_gets_more_time(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        let is_reading =
            |cx: &TestAppContext| store.read_with(cx, |store, _| store.is_refreshing(&key(None)));
        let error = |cx: &TestAppContext| {
            store.read_with(cx, |store, _| {
                Some(store.read_failure(&key(None))?.error.to_string())
            })
        };
        let refresh_after = |delay: Duration, cx: &mut TestAppContext| {
            let connected = AgentConnectedState {
                connection: connection.clone(),
            };
            let connecting = cx
                .foreground_executor
                .spawn({
                    let timer = cx.background_executor.timer(delay);
                    async move {
                        timer.await;
                        Ok(connected)
                    }
                })
                .shared();
            store.update(cx, |store, cx| {
                store.refresh_agents(
                    vec![key(None).agent_id],
                    &project,
                    Duration::ZERO,
                    |_, _| connecting.clone(),
                    cx,
                )
            });
            cx.run_until_parked();
        };

        // The time that the installation takes doesn't count as part of the read.
        agent.hangs.set(true);
        refresh_after(REFRESH_TIMEOUT * 2, cx);
        cx.executor().advance_clock(REFRESH_TIMEOUT * 2);
        cx.run_until_parked();
        assert!(is_reading(cx));
        assert_eq!(error(cx), None);
        cx.executor().advance_clock(REFRESH_TIMEOUT);
        cx.run_until_parked();
        assert_eq!(
            error(cx).as_deref(),
            Some("the agent didn't answer in time")
        );

        pass_refresh_interval(cx);
        refresh_after(CONNECT_TIMEOUT * 2, cx);
        cx.executor().advance_clock(CONNECT_TIMEOUT);
        cx.run_until_parked();
        assert!(!is_reading(cx));
        assert_eq!(error(cx).as_deref(), Some("the agent didn't start in time"));
    }

    fn unusable(store: &Entity<AccountUsageStore>, cx: &TestAppContext) -> Option<Unusable> {
        store.read_with(cx, |store, _| {
            store.allowance(&key(None), Utc::now()).unusable
        })
    }

    fn obstacle(store: &Entity<AccountUsageStore>, cx: &TestAppContext) -> Option<Obstacle> {
        unusable(store, cx).map(|unusable| unusable.obstacle)
    }

    #[test]
    fn an_account_is_set_aside_for_a_while() {
        let unknown = SetAside::new(Obstacle::NeedsSignIn, None, now());
        let end = now() + SET_ASIDE_TIME;
        assert_eq!(
            unknown.unusable(end - TimeDelta::seconds(1)),
            Some(Unusable {
                obstacle: Obstacle::NeedsSignIn,
                usable_at: None,
                retry_at: Some(end),
            })
        );
        assert_eq!(unknown.unusable(end), None);

        let known = SetAside::new(Obstacle::Limit, Some(time(FRIDAY)), now());
        let known = known.unusable(now()).expect("unusable");
        assert_eq!(
            (known.usable_at, known.retry_at),
            (Some(time(FRIDAY)), None)
        );
        // A time that has passed says nothing.
        let passed = SetAside::new(Obstacle::Limit, Some(now()), now());
        assert_eq!(passed.until, end);
    }

    #[gpui::test]
    async fn every_limit_error_sets_the_account_aside(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        let resets_at = format_timestamp(Utc::now() + TimeDelta::days(2));
        for (pool, reset) in [(None, None), (Some("extra_usage"), Some(resets_at))] {
            agent.report(plan(weekly(40., NEXT_FRIDAY)));
            cx.run_until_parked();
            assert_eq!(unusable(&store, cx), None);
            let error = exceeded(pool, None).resets_at(reset.clone());
            store.update(cx, |store, cx| store.quota_exceeded(&key(None), &error, cx));
            // Numbers that don't show the limit don't end it.
            agent.report(plan(weekly(40., NEXT_FRIDAY)));
            cx.run_until_parked();
            let found = unusable(&store, cx).expect("limit");
            assert_eq!(found.obstacle, Obstacle::Limit);
            assert_eq!(found.usable_at.map(format_timestamp), reset);
            store.update(cx, |store, cx| store.started(&key(None), cx));
            assert_eq!(obstacle(&store, cx), Some(Obstacle::Limit));

            pass_refresh_interval(cx);
            refresh(&store, &project, Ok(connection.clone()), cx);
            cx.run_until_parked();
            assert_eq!(obstacle(&store, cx), Some(Obstacle::Limit));
            refresh_older_than(Duration::ZERO, &store, &project, Ok(connection.clone()), cx);
            assert_eq!(unusable(&store, cx), None, "the user asked to read again");
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn a_signed_out_account_is_set_aside_until_it_signs_in(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        agent.sign_out();
        cx.run_until_parked();
        assert_eq!(obstacle(&store, cx), Some(Obstacle::NeedsSignIn));
        refresh_older_than(Duration::ZERO, &store, &project, Ok(connection.clone()), cx);
        cx.run_until_parked();
        assert_eq!(
            obstacle(&store, cx),
            Some(Obstacle::NeedsSignIn),
            "reading again doesn't sign in"
        );
        agent.sign_in("first@example.com");
        cx.run_until_parked();
        assert_eq!(obstacle(&store, cx), None);
    }

    #[gpui::test]
    async fn an_agent_that_fails_to_connect_is_set_aside(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        agent.report(plan(weekly(40., NEXT_FRIDAY)));
        cx.run_until_parked();
        let failure =
            |cx: &TestAppContext| store.read_with(cx, |store, _| store.read_failure(&key(None)));

        let offline = Err(LoadError::Other("offline\nsecond line".into()));
        refresh(&store, &project, offline, cx);
        cx.run_until_parked();
        assert_eq!(
            obstacle(&store, cx),
            Some(Obstacle::FailedToStart("offline second line".into()))
        );
        let found = failure(cx).expect("failure");
        assert_eq!(found.error, "offline second line");
        assert!(found.numbers_from.is_some());
        store.update(cx, |store, cx| store.started(&key(None), cx));
        assert_eq!(obstacle(&store, cx), None);

        pass_refresh_interval(cx);
        agent.hangs.set(true);
        refresh(&store, &project, Ok(connection.clone()), cx);
        cx.run_until_parked();
        cx.executor().advance_clock(REFRESH_TIMEOUT);
        cx.run_until_parked();
        assert_eq!(
            failure(cx).expect("failure").error,
            "the agent didn't answer in time"
        );
        assert_eq!(
            obstacle(&store, cx),
            None,
            "a slow read isn't a failed start"
        );
        agent.report(plan(weekly(50., NEXT_FRIDAY)));
        cx.run_until_parked();
        assert_eq!(failure(cx), None);
    }

    #[test]
    fn agents_see_limits_without_the_login() {
        let mut usage = usage(&[plan(weekly(44.2, FRIDAY))]);
        usage.observe_login(&signed_in(&[(Some("a@example.com"), None)]));
        let limit = agent::AgentUsageLimit {
            pool_id: "plan".into(),
            meter_id: "seven_day".into(),
            label: Some("Weekly limit".into()),
            percent_left: Some(55),
            resets_at: Some(FRIDAY.into()),
            reached: false,
            received_at: "2026-12-24T12:00:00Z".into(),
        };
        assert_eq!(usage.limits_for_agents(now()), std::slice::from_ref(&limit));
        assert_eq!(
            usage.limits_for_agents(time(FRIDAY)),
            [agent::AgentUsageLimit {
                percent_left: None,
                ..limit.clone()
            }]
        );
        usage.pools[0].state = Some(QuotaPoolState::Exhausted);
        assert_eq!(
            usage.limits_for_agents(now()),
            [agent::AgentUsageLimit {
                reached: true,
                ..limit
            }]
        );
    }

    #[gpui::test]
    async fn agents_see_whether_usage_is_being_read(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        install_claude(cx);
        let (store, agent, connection) = observe(key(None), &project, cx);
        agent.sign_in("a@example.com");
        cx.run_until_parked();
        let seen = |cx: &mut TestAppContext| {
            store.read_with(cx, |store, _| store.usage_for_agents(&key(None)))
        };

        let before = seen(cx).expect("usage");
        assert!(before.limits.is_empty() && !before.refreshing);
        assert_eq!(before.last_attempt_at, None);
        refresh(&store, &project, Ok(connection), cx);
        assert!(seen(cx).expect("usage").refreshing);
        cx.run_until_parked();
        let after = seen(cx).expect("usage");
        assert!(!after.refreshing && after.last_attempt_at.is_some());
        assert_eq!(after.limits.len(), 1);
        let output = serde_json::to_string(&after).expect("output");
        assert!(!output.contains("example.com"), "{output}");

        let unsupported: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        store.update(cx, |store, cx| {
            store.observe_connection(key(Some(1)), &project, &unsupported, cx);
            assert_eq!(store.usage_for_agents(&key(Some(1))), None);
        });
    }

    fn login(email: &str) -> Option<Login> {
        Some(Login {
            email: Some(email.into()),
            organization: None,
        })
    }

    async fn save(
        history: &AccountUsageDb,
        login: Option<Login>,
        used_percent: f64,
        resets_at: &str,
        now: &str,
    ) {
        let week = WeekUsage {
            pool_id: "plan".into(),
            meter_id: "seven_day".into(),
            resets_at: time(resets_at),
            used_percent,
        };
        history
            .save_weeks(key(None), login, vec![week], time(now))
            .await;
    }

    fn saved_weeks(history: &AccountUsageDb) -> Vec<(i64, String, f64)> {
        history
            .select::<(i64, i64, f64)>(
                "SELECT login_number, resets_at, used_percent FROM account_usage_weeks \
                 ORDER BY login_number, resets_at",
            )
            .expect("statement")()
        .expect("rows")
        .into_iter()
        .map(|(number, resets_at, used_percent)| {
            let resets_at = DateTime::from_timestamp(resets_at, 0).expect("time");
            (number, format_timestamp(resets_at), used_percent)
        })
        .collect()
    }

    const NOW: &str = "2026-12-24T12:00:00Z";

    #[gpui::test]
    async fn a_week_has_one_row_with_its_last_usage() {
        let history = AccountUsageDb::open_test_db("account_usage_one_row").await;
        save(&history, None, 40., FRIDAY, NOW).await;
        save(&history, None, 45., "2026-12-25T22:03:00Z", NOW).await;
        save(&history, None, 44., FRIDAY, NOW).await;
        let first_week = (0, "2026-12-25T22:03:00Z".to_string(), 45.);
        assert_eq!(saved_weeks(&history), std::slice::from_ref(&first_week));

        // A provider can also reset a limit early, which starts a new week.
        save(&history, None, 1., NEXT_FRIDAY, NOW).await;
        save(&history, None, 46., FRIDAY, NOW).await;
        assert_eq!(
            saved_weeks(&history),
            [first_week, (0, NEXT_FRIDAY.to_string(), 1.)]
        );
    }

    #[gpui::test]
    async fn an_unused_window_moves_without_new_rows() {
        let history = AccountUsageDb::open_test_db("account_usage_unused").await;
        save(&history, None, 0., "2026-12-31T12:00:00Z", NOW).await;
        save(
            &history,
            None,
            0.,
            "2026-12-31T13:00:00Z",
            "2026-12-24T13:00:00Z",
        )
        .await;
        save(
            &history,
            None,
            2.,
            "2026-12-31T14:00:00Z",
            "2026-12-24T14:00:00Z",
        )
        .await;
        assert_eq!(
            saved_weeks(&history),
            [(0, "2026-12-31T14:00:00Z".to_string(), 2.)]
        );

        // A week that ended unused stays.
        let history = AccountUsageDb::open_test_db("account_usage_ended_unused").await;
        save(&history, None, 0., FRIDAY, NOW).await;
        save(&history, None, 0., NEXT_FRIDAY, "2026-12-26T12:00:00Z").await;
        assert_eq!(saved_weeks(&history).len(), 2);
    }

    #[gpui::test]
    async fn another_login_gets_its_own_rows() {
        let history = AccountUsageDb::open_test_db("account_usage_logins").await;
        save(&history, login("a@example.com"), 40., NEXT_FRIDAY, NOW).await;
        save(&history, None, 41., NEXT_FRIDAY, NOW).await;
        save(&history, login("b@example.com"), 5., FRIDAY, NOW).await;
        save(&history, login("b@example.com"), 6., FRIDAY, NOW).await;
        save(&history, login("a@example.com"), 42., NEXT_FRIDAY, NOW).await;
        assert_eq!(
            saved_weeks(&history),
            [
                (0, NEXT_FRIDAY.to_string(), 41.),
                (1, FRIDAY.to_string(), 6.),
                (2, NEXT_FRIDAY.to_string(), 42.),
            ]
        );
    }

    #[gpui::test]
    async fn reports_are_saved(cx: &mut TestAppContext) {
        let project = test_project(cx).await;
        let (_store, agent, _connection) = observe(key(None), &project, cx);
        let resets_at = format_timestamp(Utc::now() + TimeDelta::days(3));
        agent.report(plan(weekly(40., &resets_at)));
        cx.run_until_parked();
        agent.report(plan(weekly(42., &resets_at)));
        cx.run_until_parked();
        let history = cx.read(AccountUsageDb::global);
        assert_eq!(saved_weeks(&history), [(0, resets_at, 42.)]);
    }
}
