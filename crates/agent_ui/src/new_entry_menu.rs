//! The part of a menu that shows what a new thread starts from, and lets the user change it.

use std::{cell::RefCell, rc::Rc};

use gpui::{DismissEvent, Div, Entity, WeakEntity};
use project::{AgentId, Project};
use ui::{ContextMenu, ContextMenuEntry, ContextMenuSubmenu, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

use crate::{
    Agent, AgentPanel,
    account_usage::{AccountUsageStore, MenuUsage},
    agent_pools::{self, AccountLine},
};

pub use crate::agent_pools::AgentChoice;

const EXTERNAL_AGENTS: &str = "External Agents";

/// What a new entry of the agent panel is.
#[derive(Clone, Debug, PartialEq)]
pub enum NewEntry {
    Thread(AgentChoice),
    Terminal,
}

impl NewEntry {
    fn label(&self, project: &Entity<Project>, cx: &App) -> SharedString {
        match self {
            Self::Thread(choice) => format!("Agent: {}", choice.label(project, cx)).into(),
            Self::Terminal => "Terminal".into(),
        }
    }
}

/// Lets the user choose what the next new entry is, for that entry only.
#[derive(Clone)]
pub struct NewEntryChooser {
    panel: WeakEntity<AgentPanel>,
    chosen: Rc<RefCell<Option<NewEntry>>>,
    change_project_default: Rc<dyn Fn(&mut Window, &mut App)>,
}

impl NewEntryChooser {
    /// Also reads usage that is old, as opening the panel's own menu does.
    pub fn new(
        panel: &Entity<AgentPanel>,
        change_project_default: impl Fn(&mut Window, &mut App) + 'static,
        cx: &mut App,
    ) -> Self {
        AgentPanel::refresh_old_usage(panel, cx);
        Self {
            panel: panel.downgrade(),
            chosen: Rc::default(),
            change_project_default: Rc::new(change_project_default),
        }
    }

    /// What the user chose in this menu.
    pub fn chosen(&self) -> Option<NewEntry> {
        self.chosen.borrow().clone()
    }

    fn shown(&self, cx: &App) -> Option<NewEntry> {
        self.chosen()
            .or_else(|| Some(self.panel.upgrade()?.read(cx).next_entry(cx)))
    }

    /// What to start in this workspace. `None` when the workspace would start what the menu shows
    /// by itself.
    pub fn entry_for(&self, workspace: &Entity<Workspace>, cx: &App) -> Option<NewEntry> {
        let shown = self.shown(cx)?;
        let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
        (self.chosen().is_some() || panel.read(cx).next_entry(cx) != shown).then_some(shown)
    }

    pub fn add_to_menu(&self, menu: ContextMenu, cx: &Context<ContextMenu>) -> ContextMenu {
        let Some((panel, shown)) = self.panel.upgrade().zip(self.shown(cx)) else {
            return menu;
        };
        let panel = panel.read(cx);
        let project = panel.project().clone();
        let mut entries = AgentChoice::all(&project, cx)
            .into_iter()
            .map(NewEntry::Thread)
            .collect::<Vec<_>>();
        if panel.supports_terminal(cx) {
            entries.insert(1, NewEntry::Terminal);
        }

        // Agents can't be chosen in a shared project.
        if project.read(cx).is_via_collab() || entries.len() < 2 {
            return menu;
        }

        let label = shown.label(&project, cx);
        let icon = match &shown {
            NewEntry::Thread(choice) => ChoiceIcon::new(choice, &project, cx),
            NewEntry::Terminal => ChoiceIcon::Named(IconName::Terminal),
        };
        let trigger_label = label.clone();
        let chooser = self.clone();
        let main_menu = cx.weak_entity();
        let menu = menu.item(
            ContextMenuSubmenu::new(label, {
                let project = project.clone();
                let shown = shown.clone();
                move |menu, _, cx| {
                    let menu = menu
                        .keep_open_on_confirm(true)
                        .rebuild_parent_on_confirm(true);
                    let menu = chooser.add_entries(menu, &entries, &shown, &project, cx);
                    if !agent_pools::can_have_default(&project, cx) {
                        return menu;
                    }
                    let change_project_default = chooser.change_project_default.clone();
                    let main_menu = main_menu.clone();
                    menu.separator()
                        .entry("Change Project Default…", None, move |window, cx| {
                            // Choosing keeps this menu open, but here the user goes on in the
                            // agent panel. Closing the menu moves the focus, so that goes first.
                            let change_project_default = change_project_default.clone();
                            let main_menu = main_menu.clone();
                            window.defer(cx, move |window, cx| {
                                main_menu
                                    .update(cx, |_, cx| cx.emit(DismissEvent))
                                    .log_err();
                                window.defer(cx, move |window, cx| {
                                    change_project_default(window, cx)
                                });
                            });
                        })
                }
            })
            .id("new-entry-chooser")
            .custom_trigger(move |_, _| {
                h_flex()
                    .debug_selector(|| "NEW_ENTRY_CHOOSER".into())
                    .w_full()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(icon.render())
                            .child(Label::new(trigger_label.clone())),
                    )
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }),
        );
        let lines = match &shown {
            NewEntry::Thread(choice) => agent_pools::describe_choice(choice, &project, cx),
            NewEntry::Terminal => Vec::new(),
        };
        if lines.is_empty() {
            return menu.separator();
        }
        menu.custom_row(move |_, _| div().pl_5().child(render_lines(&lines)).into_any_element())
            .separator()
    }

    fn add_entries(
        &self,
        mut menu: ContextMenu,
        entries: &[NewEntry],
        shown: &NewEntry,
        project: &Entity<Project>,
        cx: &App,
    ) -> ContextMenu {
        let mut last_header = None;
        for entry in entries {
            let (header, item) = match entry {
                NewEntry::Terminal => (None, ContextMenuEntry::new("Terminal")),
                NewEntry::Thread(choice) => (
                    match choice {
                        AgentChoice::Agent(Agent::Custom { .. }) => Some(EXTERNAL_AGENTS),
                        AgentChoice::Agent(_) => None,
                        AgentChoice::Pool(_) => Some("Pools"),
                    },
                    choice_entry(choice, project, cx),
                ),
            };
            if let Some(header) = header
                && last_header != Some(header)
            {
                menu = menu.separator();
                menu = if header == EXTERNAL_AGENTS {
                    external_agents_header(menu)
                } else {
                    menu.header(header)
                };
                last_header = Some(header);
            }
            let chosen = self.chosen.clone();
            let value = entry.clone();
            menu = menu.item(
                item.toggle(IconPosition::Start, entry == shown)
                    .handler(move |_, _| *chosen.borrow_mut() = Some(value.clone())),
            );
        }
        menu
    }
}

/// Redraws the menu when the usage that it shows changes.
pub fn rebuild_when_usage_changes(menu: &Entity<ContextMenu>, window: &mut Window, cx: &mut App) {
    if let Some(usage_store) = AccountUsageStore::try_global(cx) {
        menu.update(cx, |_, cx| {
            cx.observe_in(&usage_store, window, |menu, _, window, cx| {
                menu.rebuild(window, cx);
            })
            .detach();
        });
    }
}

#[derive(Clone)]
enum ChoiceIcon {
    Named(IconName),
    External(SharedString),
}

impl ChoiceIcon {
    fn new(choice: &AgentChoice, project: &Entity<Project>, cx: &App) -> Self {
        match choice {
            AgentChoice::Pool(_) => Self::Named(IconName::Split),
            AgentChoice::Agent(Agent::Custom { id }) => project
                .read(cx)
                .agent_server_store()
                .read(cx)
                .agent_icon(id)
                .or_else(|| {
                    let registry = project::AgentRegistryStore::try_global(cx)?;
                    registry.read(cx).agent(id)?.icon_path().cloned()
                })
                .map_or(Self::Named(IconName::Sparkle), Self::External),
            AgentChoice::Agent(_) => Self::Named(IconName::ZedAgent),
        }
    }

    fn render(&self) -> Icon {
        match self {
            Self::Named(icon) => Icon::new(*icon),
            Self::External(path) => Icon::from_external_svg(path.clone()),
        }
        .size(IconSize::Small)
        .color(Color::Muted)
    }
}

/// An agent or pool in a menu, with what is left of its allowance.
fn choice_entry(choice: &AgentChoice, project: &Entity<Project>, cx: &App) -> ContextMenuEntry {
    match choice {
        AgentChoice::Pool(pool) => {
            let description = agent_pools::describe_pool(pool, project, cx);
            ContextMenuEntry::new(pool.clone()).details(description.clone(), move |_, _| {
                muted(description.clone())
                    .debug_selector(|| format!("CHOICE_DETAILS-{description}"))
                    .into_any_element()
            })
        }
        AgentChoice::Agent(Agent::Custom { id }) => {
            let usage = agent_pools::usage_of_agent(id, project, cx);
            ContextMenuEntry::new(display_name(id, project, cx))
                .details(usage.describe(), move |_, _| {
                    render_usage(&usage).into_any_element()
                })
        }
        AgentChoice::Agent(_) => ContextMenuEntry::new("Zed Agent"),
    }
}

/// Names the columns that `choice_entry` fills.
pub(crate) fn external_agents_header(menu: ContextMenu) -> ContextMenu {
    menu.custom_row(|_, _| {
        h_flex()
            .w_full()
            .justify_between()
            .child(muted(EXTERNAL_AGENTS))
            .child(render_columns("Left".into(), Some("Resets".into())))
            .into_any_element()
    })
}

pub(crate) fn choice_entry_with_icon(
    choice: &AgentChoice,
    project: &Entity<Project>,
    cx: &App,
) -> ContextMenuEntry {
    let entry = choice_entry(choice, project, cx);
    match ChoiceIcon::new(choice, project, cx) {
        ChoiceIcon::Named(icon) => entry.icon(icon),
        ChoiceIcon::External(path) => entry.custom_icon_svg(path),
    }
    .icon_color(Color::Muted)
}

pub(crate) fn display_name(id: &AgentId, project: &Entity<Project>, cx: &App) -> SharedString {
    let agents = project.read(cx).agent_server_store().read(cx);
    agents
        .agent_display_name(id)
        .or_else(|| {
            let registry = project::AgentRegistryStore::try_global(cx)?;
            Some(registry.read(cx).agent(id)?.name().clone())
        })
        .unwrap_or_else(|| id.0.clone())
}

fn muted(text: impl Into<SharedString>) -> Div {
    div()
        .whitespace_nowrap()
        .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
}

/// The second column is as wide as the longest time, so that the first one lines up in every row.
fn render_columns(left: SharedString, resets: Option<SharedString>) -> Div {
    h_flex().flex_none().gap_3().child(muted(left)).child(
        h_flex()
            .w(rems(5.5))
            .justify_end()
            .child(muted(resets.unwrap_or("–".into()))),
    )
}

fn render_usage(usage: &MenuUsage) -> Div {
    let description = usage.describe();
    match usage {
        MenuUsage::Known { left, resets } => render_columns(left.clone(), resets.clone()),
        MenuUsage::Message(message) => muted(message.clone()),
        MenuUsage::Unknown => render_columns("–".into(), None),
    }
    .debug_selector(|| format!("CHOICE_DETAILS-{description}"))
}

fn render_lines(lines: &[AccountLine]) -> AnyElement {
    v_flex()
        .w_full()
        .gap_0p5()
        .children(lines.iter().map(|line| {
            let color = if line.is_next {
                Color::Default
            } else {
                Color::Muted
            };
            h_flex()
                .w_full()
                .gap_4()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Label::new(line.name.clone())
                                .size(LabelSize::Small)
                                .color(color),
                        )
                        .when(line.is_next, |this| {
                            this.child(
                                Label::new("next")
                                    .size(LabelSize::Small)
                                    .color(Color::Accent),
                            )
                        })
                        .when(line.running > 0, |this| {
                            this.child(muted(format!("{} running", line.running)))
                        }),
                )
                .child(render_usage(&line.usage))
        }))
        .into_any_element()
}
