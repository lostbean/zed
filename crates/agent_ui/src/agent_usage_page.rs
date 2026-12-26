use std::{cmp::Reverse, time::Duration};

use chrono::{DateTime, Local, Utc};
use collections::HashSet;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, ScrollHandle,
    SharedString, Subscription, Task, WeakEntity, Window,
};
use itertools::Itertools as _;
use project::{AgentId, Project};
use ui::{Chip, ColumnWidthConfig, Table, Tooltip, WithScrollbar as _, prelude::*};
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
};

use crate::{
    AgentPanel, ThreadId,
    account_usage::{self, AccountKey, AccountUsageStore, format_reset},
    agent_pools::{self, CandidateScore, PoolPick, Standing},
    thread_metadata_store::ThreadMetadataStore,
};

/// Threads that start or end don't announce it to anything that this page could observe.
const REDRAW_INTERVAL: Duration = Duration::from_secs(2);
const MAX_RECENT_PICKS: usize = 20;
const UNKNOWN: &str = "–";

/// Shows how much is left of every account, in the order in which the pools would use them.
pub struct AgentUsagePage {
    project: Entity<Project>,
    panel: WeakEntity<AgentPanel>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    _redraw: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl AgentUsagePage {
    /// Shows the page of the workspace, and reads the usage that wasn't read recently.
    pub(crate) fn open(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
            return;
        };
        panel.update(cx, |panel, cx| {
            panel.refresh_usage(account_usage::REFRESH_INTERVAL, cx)
        });
        let existing = workspace.items_of_type::<Self>(cx).next();
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            return;
        }
        let project = workspace.project().clone();
        let page = cx.new(|cx| Self::new(project, panel.downgrade(), cx));
        workspace.add_item_to_active_pane(Box::new(page), None, true, window, cx);
    }

    fn new(
        project: Entity<Project>,
        panel: WeakEntity<AgentPanel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        if let Some(store) = AccountUsageStore::try_global(cx) {
            subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
        }
        if let Some(store) = ThreadMetadataStore::try_global(cx) {
            subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
        }
        let redraw = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REDRAW_INTERVAL).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            project,
            panel,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            _redraw: redraw,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn report(&self, cx: &App) -> Report {
        Report::read(&self.project, cx)
    }
}

/// What the page shows.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Report {
    pub pools: Vec<PoolReport>,
    pub other_agents: Vec<AccountRow>,
    pub picks: Vec<PickRow>,
    pub is_reading: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct PoolReport {
    pub name: SharedString,
    pub available: usize,
    /// In the order in which the pool would use them.
    pub accounts: Vec<AccountRow>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AccountRow {
    pub id: AgentId,
    pub name: SharedString,
    pub left: SharedString,
    pub resets: SharedString,
    pub running: usize,
    pub pace: SharedString,
    pub score: SharedString,
    pub at_limit: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PickRow {
    pub time: SharedString,
    pub thread: SharedString,
    pub pool: SharedString,
    pub account: SharedString,
    pub reason: &'static str,
    pub scores: SharedString,
}

impl Report {
    fn read(project: &Entity<Project>, cx: &App) -> Self {
        if project.read(cx).is_via_collab() {
            return Self::default();
        }
        let now = Utc::now();
        let row = |standing: Standing| AccountRow::new(standing, now, project, cx);
        let pools = agent_pools::pool_names(project, cx)
            .into_iter()
            .map(|name| {
                let accounts = Standing::in_pool(&name, project, cx)
                    .into_iter()
                    .map(row)
                    .collect::<Vec<_>>();
                PoolReport {
                    available: accounts.iter().filter(|account| !account.at_limit).count(),
                    name,
                    accounts,
                }
            })
            .collect::<Vec<_>>();
        let in_pools = pools
            .iter()
            .flat_map(|pool| pool.accounts.iter().map(|account| account.id.clone()))
            .collect::<HashSet<_>>();
        let agents = project.read(cx).agent_server_store().read(cx);
        let other_agents = agents
            .external_agents()
            .filter(|id| !in_pools.contains(*id))
            .map(|id| row(Standing::of_account(id.clone(), project, cx)))
            .sorted_by_cached_key(|account| account.name.to_lowercase())
            .collect();
        let is_reading = AccountUsageStore::try_global(cx).is_some_and(|store| {
            let store = store.read(cx);
            agents
                .external_agents()
                .any(|id| store.is_refreshing(&AccountKey::new(id.clone(), project, cx)))
        });
        Self {
            pools,
            other_agents,
            picks: recent_picks(project, cx),
            is_reading,
        }
    }
}

impl AccountRow {
    fn new(standing: Standing, now: DateTime<Utc>, project: &Entity<Project>, cx: &App) -> Self {
        let week = standing.allowance.week.as_ref();
        let reached = standing.allowance.reached.as_ref();
        let reports_quota = AccountUsageStore::try_global(cx).and_then(|store| {
            let key = AccountKey::new(standing.account.clone(), project, cx);
            store.read(cx).reports_quota(&key)
        });
        let left = match (reached, week) {
            (Some(_), _) => "Limit reached".into(),
            (None, Some(week)) => format!("{:.0}%", week.percent_left.floor()).into(),
            (None, None) if reports_quota == Some(false) => "Not reported".into(),
            (None, None) => "Not known".into(),
        };
        let resets_at = match reached {
            // Another limit than the weekly one can be the one that was reached.
            Some(reached) => reached.usable_at,
            None => week
                .filter(|week| !week.is_assumed)
                .map(|week| week.resets_at),
        };
        let pace = week
            .filter(|_| reached.is_none())
            .and_then(|week| week.pace(now));
        let score = standing.score.filter(|_| reached.is_none());
        Self {
            name: agent_pools::account_name(&standing.account, project, cx),
            left,
            resets: resets_at.map_or(UNKNOWN.into(), |time| format_reset(time, &Local).into()),
            running: standing.running,
            pace: pace.map_or(UNKNOWN.into(), describe_pace),
            score: score.map_or(UNKNOWN.into(), describe_score),
            at_limit: reached.is_some(),
            id: standing.account,
        }
    }
}

fn describe_pace(pace: f64) -> SharedString {
    let percent = pace.round();
    if percent > 0. {
        format!("{percent:.0}% ahead").into()
    } else if percent < 0. {
        format!("{:.0}% behind", percent.abs()).into()
    } else {
        "Even".into()
    }
}

fn describe_score(score: f64) -> SharedString {
    format!("{score:.1}").into()
}

/// The accounts that the latest threads from pools got, in any project.
fn recent_picks(project: &Entity<Project>, cx: &App) -> Vec<PickRow> {
    let Some(store) = ThreadMetadataStore::try_global(cx) else {
        return Vec::new();
    };
    let store = store.read(cx);
    store
        .pool_picks()
        .filter_map(|(thread_id, pick): (ThreadId, &PoolPick)| {
            // The account of a draft can still change.
            let thread = store.entry(thread_id).filter(|thread| !thread.is_draft())?;
            Some((thread, pick))
        })
        .sorted_by_key(|(_, pick)| Reverse(pick.picked_at))
        .take(MAX_RECENT_PICKS)
        .map(|(thread, pick)| PickRow {
            time: format_reset(pick.picked_at, &Local).into(),
            thread: store.display_title(thread),
            pool: pick.pool.clone(),
            account: agent_pools::account_name(&pick.account, project, cx),
            reason: pick.reason.label(),
            scores: describe_candidates(&pick.candidates, |id| {
                agent_pools::account_name(id, project, cx)
            }),
        })
        .collect()
}

fn describe_candidates(
    candidates: &[CandidateScore],
    name: impl Fn(&AgentId) -> SharedString,
) -> SharedString {
    let usable_score = |candidate: &CandidateScore| candidate.score.filter(|_| !candidate.at_limit);
    candidates
        .iter()
        .sorted_by(|a, b| {
            let score = |candidate| usable_score(candidate).unwrap_or(f64::NEG_INFINITY);
            (a.at_limit.cmp(&b.at_limit)).then(score(b).total_cmp(&score(a)))
        })
        .map(|candidate| {
            let name = name(&AgentId::new(candidate.account.clone()));
            match usable_score(candidate) {
                Some(score) => format!("{name} {}", describe_score(score)),
                None if candidate.at_limit => format!("{name} at limit"),
                None => format!("{name} not known"),
            }
        })
        .join(" · ")
        .into()
}

impl EventEmitter<ItemEvent> for AgentUsagePage {}

impl Focusable for AgentUsagePage {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for AgentUsagePage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Agent Usage".into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Agent Usage Page Opened")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

impl Render for AgentUsagePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let report = self.report(cx);
        let is_reading = report.is_reading;
        let panel = self.panel.clone();
        let header = h_flex()
            .justify_between()
            .child(Headline::new("Agent Usage"))
            .child(
                Button::new(
                    "read-usage",
                    if is_reading {
                        "Reading…"
                    } else {
                        "Read Again"
                    },
                )
                .style(ButtonStyle::Outlined)
                .disabled(is_reading)
                .on_click(move |_, _, cx| {
                    panel
                        .update(cx, |panel, cx| panel.refresh_usage(Duration::ZERO, cx))
                        .ok();
                }),
            );

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(
                div()
                    .id("agent-usage")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(
                        v_flex()
                            .p_4()
                            .gap_6()
                            .child(header)
                            .children(render_report(&report, &self.project)),
                    ),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}

fn render_report(report: &Report, project: &Entity<Project>) -> Vec<AnyElement> {
    let mut sections = Vec::new();
    for pool in &report.pools {
        let note = format!("{} of {} available", pool.available, pool.accounts.len());
        let content = if pool.accounts.is_empty() {
            Label::new("None of its agents are available in this project.")
                .color(Color::Muted)
                .into_any_element()
        } else {
            render_accounts(&pool.accounts, true, project)
        };
        sections.push(section(pool.name.clone(), note, content));
    }
    if !report.other_agents.is_empty() {
        let title = if report.pools.is_empty() {
            "Agents"
        } else {
            "Agents in No Pool"
        };
        let content = render_accounts(&report.other_agents, false, project);
        sections.push(section(title, "", content));
    }
    if sections.is_empty() {
        sections.push(
            Label::new("This project has no external agents.")
                .color(Color::Muted)
                .into_any_element(),
        );
    }
    if !report.picks.is_empty() {
        let content = render_picks(&report.picks);
        sections.push(section("Recent Picks", "In all projects", content));
    }
    sections
}

fn section(
    title: impl Into<SharedString>,
    note: impl Into<SharedString>,
    content: AnyElement,
) -> AnyElement {
    v_flex()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .child(Headline::new(title).size(HeadlineSize::Small))
                .child(Label::new(note).color(Color::Muted)),
        )
        .child(content)
        .into_any_element()
}

fn header_cell(title: &'static str, explanation: &'static str) -> AnyElement {
    div()
        .id(title)
        .child(Label::new(title).color(Color::Muted))
        .when(!explanation.is_empty(), |this| {
            this.tooltip(Tooltip::text(explanation))
        })
        .into_any_element()
}

fn render_accounts(
    accounts: &[AccountRow],
    is_pool: bool,
    project: &Entity<Project>,
) -> AnyElement {
    let ids = accounts
        .iter()
        .map(|account| account.id.clone())
        .collect::<Vec<_>>();
    let mut headers = vec![
        header_cell("Account", ""),
        header_cell("Left This Week", ""),
        header_cell(
            "Resets",
            "When the week ends. For an account at a limit, when it can be used again.",
        ),
        header_cell("Running", "Threads that are working on this account in Zed"),
        header_cell(
            "Pace",
            "Compared with using the week evenly. Behind means that allowance would be left at \
             the reset.",
        ),
    ];
    let mut widths = vec![0.28, 0.16, 0.22, 0.12, 0.22];
    if is_pool {
        headers.push(header_cell(
            "Priority",
            "Percent left per day until the reset, divided by the running threads plus one. The \
             pool uses the highest first.",
        ));
        widths = vec![0.26, 0.15, 0.2, 0.11, 0.16, 0.12];
    }
    let project = project.clone();
    let table = accounts.iter().enumerate().fold(
        Table::new(headers.len())
            .width_config(ColumnWidthConfig::explicit(
                widths.into_iter().map(relative).collect(),
            ))
            .header(headers),
        |table, (index, account)| {
            let color = if account.at_limit {
                Color::Muted
            } else {
                Color::Default
            };
            let cell = |text: SharedString| Label::new(text).color(color).into_any_element();
            let name = h_flex()
                .gap_2()
                .child(Label::new(account.name.clone()).color(color).truncate())
                .when(is_pool && index == 0 && !account.at_limit, |this| {
                    this.child(Chip::new("Next").label_color(Color::Accent))
                })
                .into_any_element();
            let mut cells = vec![
                name,
                cell(account.left.clone()),
                cell(account.resets.clone()),
                cell(account.running.to_string().into()),
                cell(account.pace.clone()),
            ];
            if is_pool {
                cells.push(cell(account.score.clone()));
            }
            table.row(cells)
        },
    );
    let table = table.map_row(move |(index, row), _, _| {
        let Some(id) = ids.get(index).cloned() else {
            return row.into_any_element();
        };
        let project = project.clone();
        row.tooltip(Tooltip::element(move |_, cx| {
            let key = AccountKey::new(id.clone(), &project, cx);
            let store = AccountUsageStore::try_global(cx);
            let usage = store.as_ref().and_then(|store| store.read(cx).usage(&key));
            account_usage::render_details(usage)
        }))
        .into_any_element()
    });
    div().child(table).into_any_element()
}

fn render_picks(picks: &[PickRow]) -> AnyElement {
    let headers = vec![
        header_cell("Time", ""),
        header_cell("Thread", ""),
        header_cell("Pool", ""),
        header_cell("Account", ""),
        header_cell("Why This Pool", ""),
        header_cell("Priorities Then", ""),
    ];
    // A narrow pane cuts off the cells, so hovering shows the whole row.
    let details = picks
        .iter()
        .map(|pick| {
            [
                pick.thread.clone(),
                format!("{}, picked {}", pick.account, pick.time).into(),
                format!("{}: {}", pick.pool, pick.reason).into(),
                format!("Priorities then: {}", pick.scores).into(),
            ]
        })
        .collect::<Vec<[SharedString; 4]>>();
    let table = picks.iter().fold(
        Table::new(headers.len())
            .width_config(ColumnWidthConfig::explicit(
                [0.14, 0.22, 0.12, 0.13, 0.16, 0.23]
                    .into_iter()
                    .map(relative)
                    .collect(),
            ))
            .header(headers),
        |table, pick| {
            table.row(vec![
                Label::new(pick.time.clone()).color(Color::Muted),
                Label::new(pick.thread.clone()).truncate(),
                Label::new(pick.pool.clone()).truncate(),
                Label::new(pick.account.clone()).truncate(),
                Label::new(pick.reason).truncate(),
                Label::new(pick.scores.clone())
                    .color(Color::Muted)
                    .truncate(),
            ])
        },
    );
    let table = table.map_row(move |(index, row), _, _| {
        let Some(lines) = details.get(index).cloned() else {
            return row.into_any_element();
        };
        row.tooltip(Tooltip::element(move |_, _| {
            v_flex()
                .gap_1()
                .children(
                    lines
                        .iter()
                        .map(|line| Label::new(line.clone()).size(LabelSize::Small)),
                )
                .into_any_element()
        }))
        .into_any_element()
    });
    div().child(table).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_described() {
        let described = [16.7, 0.4, -0.4, -45.9].map(describe_pace);
        assert_eq!(described, ["17% ahead", "Even", "Even", "46% behind"]);
        assert_eq!(describe_score(6.666), "6.7");
    }

    #[test]
    fn candidates_are_listed_by_their_priority_then() {
        let candidate = |account: &str, score, at_limit| CandidateScore {
            account: account.into(),
            percent_left: None,
            resets_at: None,
            running: 0,
            score,
            at_limit,
        };
        let candidates = [
            candidate("full", Some(30.), true),
            candidate("unknown", None, false),
            candidate("low", Some(6.7), false),
            candidate("high", Some(20.), false),
        ];
        assert_eq!(
            describe_candidates(&candidates, |id| id.0.clone()),
            "high 20.0 · low 6.7 · unknown not known · full at limit"
        );
        assert_eq!(describe_candidates(&[], |id| id.0.clone()), "");
    }
}
