//! The part of a menu that shows what a new thread starts from, and lets the user change it.

use std::{cell::RefCell, rc::Rc};

use gpui::{DismissEvent, Entity, WeakEntity};
use project::{AgentId, Project};
use ui::{ContextMenu, ContextMenuEntry, ContextMenuSubmenu, DocumentationSide, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

use crate::{
    Agent, AgentPanel,
    account_usage::{self, AccountKey, AccountUsageStore},
    agent_pools::{self, AccountLine},
};

pub use crate::agent_pools::AgentChoice;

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
    aside_side: DocumentationSide,
    chosen: Rc<RefCell<Option<NewEntry>>>,
    change_project_default: Rc<dyn Fn(&mut Window, &mut App)>,
}

impl NewEntryChooser {
    /// Also reads usage that is old, as opening the panel's own menu does.
    pub fn new(
        panel: &Entity<AgentPanel>,
        aside_side: DocumentationSide,
        change_project_default: impl Fn(&mut Window, &mut App) + 'static,
        cx: &mut App,
    ) -> Self {
        AgentPanel::refresh_old_usage(panel, cx);
        Self {
            panel: panel.downgrade(),
            aside_side,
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
                        AgentChoice::Agent(Agent::Custom { .. }) => Some("External Agents"),
                        AgentChoice::Agent(_) => None,
                        AgentChoice::Pool(_) => Some("Pools"),
                    },
                    choice_entry(choice, project, self.aside_side, cx),
                ),
            };
            if let Some(header) = header
                && last_header != Some(header)
            {
                menu = menu.separator().header(header);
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
fn choice_entry(
    choice: &AgentChoice,
    project: &Entity<Project>,
    aside_side: DocumentationSide,
    cx: &App,
) -> ContextMenuEntry {
    match choice {
        AgentChoice::Pool(pool) => {
            let lines = agent_pools::describe_choice(choice, project, cx);
            ContextMenuEntry::new(agent_pools::menu_label(pool, project, cx))
                .documentation_aside(aside_side, move |_| render_lines(&lines))
        }
        AgentChoice::Agent(Agent::Custom { id }) => {
            let key = AccountKey::new(id.clone(), project, cx);
            let usage = AccountUsageStore::try_global(cx)
                .and_then(|store| store.read(cx).usage(&key).cloned());
            ContextMenuEntry::new(account_usage::menu_label(
                display_name(id, project, cx),
                &key,
                cx,
            ))
            .documentation_aside(aside_side, move |_| {
                account_usage::render_details(usage.as_ref())
            })
        }
        AgentChoice::Agent(_) => ContextMenuEntry::new("Zed Agent"),
    }
}

pub(crate) fn choice_entry_with_icon(
    choice: &AgentChoice,
    project: &Entity<Project>,
    aside_side: DocumentationSide,
    cx: &App,
) -> ContextMenuEntry {
    let entry = choice_entry(choice, project, aside_side, cx);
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

fn render_lines(lines: &[AccountLine]) -> AnyElement {
    v_flex()
        .w_full()
        .gap_0p5()
        .children(lines.iter().map(|line| {
            let name = if line.is_next {
                format!("{} (next)", line.name).into()
            } else {
                line.name.clone()
            };
            let color = if line.is_next {
                Color::Default
            } else {
                Color::Muted
            };
            h_flex()
                .w_full()
                .gap_4()
                .justify_between()
                .child(Label::new(name).size(LabelSize::Small).color(color))
                .child(
                    Label::new(line.status.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        }))
        .into_any_element()
}
