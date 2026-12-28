//! Starting threads from a remote page.

use crate::{
    Agent, AgentPanel, AgentThreadSource,
    agent_panel::{self, CreateThreadOptions},
    agent_pools::{AgentChoice, Blocked, PickReason},
    remote_access::projects,
    thread_family::{self, ThreadFamilies},
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};
use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use fs::Fs;
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, EntityId, Global};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};
use workspace::{PathList, SerializedWorkspaceLocation, WorkspaceDb};

const MAX_CLOSED_PROJECTS: usize = 50;
/// A project that was just opened doesn't know all agents right away.
const MAX_AGENT_WAIT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The last thread that a page started for each project and choice. It is used again as long as
/// it is empty, because the page asks again when it got no answer, or the user when they
/// changed their mind before.
#[derive(Default)]
struct StartedThreads(HashMap<(EntityId, AgentChoice), ThreadId>);

impl Global for StartedThreads {}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProjectTarget {
    Open(String),
    /// Opened first if necessary.
    Folders(Vec<PathBuf>),
}

#[derive(Debug, Serialize)]
pub(super) struct ProjectChoice {
    target: ProjectTarget,
    name: String,
    folders: Vec<PathBuf>,
    agents: Vec<ListedChoice>,
    /// The agent or pool that the user chose last in Zed.
    selected_agent: String,
}

#[derive(Clone, Debug, Serialize)]
struct ListedChoice {
    id: String,
    name: String,
    is_pool: bool,
}

/// The projects that are open in Zed, then the other ones that the user had open, latest first.
pub(super) async fn choices(cx: &mut AsyncApp) -> Result<Vec<ProjectChoice>> {
    let (db, fs) = cx.update(|cx| (WorkspaceDb::global(cx), <dyn Fs>::global(cx)));
    let recent = db.recent_project_workspaces_ungrouped(fs.as_ref()).await?;
    cx.update(|cx| {
        let mut choices = projects(cx)
            .map(|(panel, _, name)| {
                let panel_id = panel.entity_id().to_string();
                let panel = panel.read(cx);
                ProjectChoice {
                    target: ProjectTarget::Open(panel_id),
                    name,
                    folders: folders(panel, cx),
                    agents: listed_choices(panel, cx),
                    selected_agent: panel.selected_choice(cx).name(),
                }
            })
            .collect::<Vec<_>>();
        choices.sort_by(|first, second| first.name.cmp(&second.name));

        // Which agents a closed project has is only known once it is open, but they rarely
        // differ.
        let (agents, selected_agent) = match ThreadFamilies::panels(cx).next() {
            Some((panel, _)) => {
                let panel = panel.read(cx);
                let selected_agent = panel.selected_choice(cx).name();
                (listed_choices(panel, cx), selected_agent)
            }
            None => {
                let agent = Agent::NativeAgent;
                let id = agent.id().to_string();
                let name = agent.label().to_string();
                (
                    vec![ListedChoice {
                        id: id.clone(),
                        name,
                        is_pool: false,
                    }],
                    id,
                )
            }
        };
        let mut known = choices
            .iter()
            .map(|choice| PathList::new(&choice.folders))
            .collect::<HashSet<_>>();
        let closed = recent
            .into_iter()
            .filter(|project| matches!(project.location, SerializedWorkspaceLocation::Local))
            .filter(|project| known.insert(project.paths.clone()))
            .take(MAX_CLOSED_PROJECTS)
            .map(|project| {
                let folders = project.paths.ordered_paths().cloned().collect::<Vec<_>>();
                ProjectChoice {
                    target: ProjectTarget::Folders(folders.clone()),
                    name: projects::name(&folders),
                    folders,
                    agents: agents.clone(),
                    selected_agent: selected_agent.clone(),
                }
            });
        choices.extend(closed);
        Ok(choices)
    })
}

fn projects(cx: &App) -> impl Iterator<Item = (Entity<AgentPanel>, AnyWindowHandle, String)> {
    ThreadFamilies::panels(cx).filter_map(|(panel, window)| {
        let project = panel.read(cx).project().read(cx);
        let name = projects::name(project.worktree_paths(cx).main_worktree_path_list().paths());
        // Threads without a folder aren't listed, so the user would never find them again.
        (!name.is_empty() && !project.is_via_collab()).then_some((panel, window, name))
    })
}

fn folders(panel: &AgentPanel, cx: &App) -> Vec<PathBuf> {
    panel
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect()
}

fn listed_choices(panel: &AgentPanel, cx: &App) -> Vec<ListedChoice> {
    all_choices(panel, cx)
        .into_iter()
        .map(|choice| ListedChoice {
            id: choice.name(),
            name: choice.label(panel.project(), cx).to_string(),
            is_pool: matches!(choice, AgentChoice::Pool(_)),
        })
        .collect()
}

fn all_choices(panel: &AgentPanel, cx: &App) -> Vec<AgentChoice> {
    #[cfg_attr(not(test), expect(unused_mut))]
    let mut choices = AgentChoice::all(panel.project(), cx);
    #[cfg(test)]
    choices.push(AgentChoice::Agent(Agent::Stub));
    choices
}

async fn find_project(
    project: ProjectTarget,
    cx: &mut AsyncApp,
) -> Result<(Entity<AgentPanel>, AnyWindowHandle)> {
    let folders = match project {
        ProjectTarget::Open(id) => {
            return cx.update(|cx| {
                projects(cx)
                    .find(|(panel, _, _)| panel.entity_id().to_string() == id)
                    .map(|(panel, window, _)| (panel, window))
                    .context("This project is no longer open in Zed.")
            });
        }
        ProjectTarget::Folders(folders) => folders,
    };
    projects::open_folders(&folders, cx).await
}

/// Waits for the agent or pool, because a project that was just opened doesn't know them all.
pub(crate) async fn find_choice(
    panel: &Entity<AgentPanel>,
    name: &str,
    cx: &mut AsyncApp,
) -> Result<AgentChoice> {
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + MAX_AGENT_WAIT;
    loop {
        let choice = panel.read_with(cx, |panel, cx| {
            all_choices(panel, cx)
                .into_iter()
                .find(|choice| choice.name() == name)
        });
        if let Some(choice) = choice {
            return Ok(choice);
        }
        ensure!(
            executor.now() < deadline,
            "This agent isn't available in this project."
        );
        executor.timer(POLL_INTERVAL).await;
    }
}

pub(super) async fn start(
    project: ProjectTarget,
    agent: &str,
    cx: &mut AsyncApp,
) -> Result<ThreadId> {
    let (panel, window) = find_project(project, cx).await?;
    let choice = find_choice(&panel, agent, cx).await?;
    // The place of a pick is kept until the thread exists, so that others see it.
    let (agent, pick) = match choice.clone() {
        AgentChoice::Agent(agent) => (agent, None),
        AgentChoice::Pool(pool) => {
            let chosen = agent_panel::pick_from_pool(
                &panel.downgrade(),
                pool,
                PickReason::Selected,
                Blocked::describe,
                cx,
            )
            .await?;
            (chosen.agent, chosen.pick)
        }
    };
    let (thread_id, mut view) = cx.update(|cx| {
        let key = (panel.entity_id(), choice);
        if let Some(thread_id) = cx.default_global::<StartedThreads>().0.get(&key).copied()
            && let Some(view) = thread_family::open_view(thread_id, cx)
            && view.read(cx).managed_error(cx).is_none()
            && view
                .read(cx)
                .root_thread(cx)
                .is_none_or(|thread| thread.read(cx).is_draft_thread())
        {
            return Ok((thread_id, view));
        }
        let thread_id = window.update(cx, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                let thread_id = panel.create_thread_with_options(
                    CreateThreadOptions {
                        agent: Some(agent),
                        ..Default::default()
                    },
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                if let Some((pick, _place)) = pick {
                    panel.save_pool_pick(thread_id, Some(pick), cx);
                }
                thread_id
            })
        })?;
        cx.default_global::<StartedThreads>()
            .0
            .insert(key, thread_id);
        let view =
            thread_family::open_view(thread_id, cx).context("Zed couldn't start the thread.")?;
        anyhow::Ok((thread_id, view))
    })?;
    loop {
        let connected = thread_family::wait_for_connection(thread_id, view.clone(), cx).await;
        // When an account doesn't start, its pool moves the thread to the next one in a new view.
        match cx.update(|cx| thread_family::open_view(thread_id, cx)) {
            Some(current) if current != view => view = current,
            _ => {
                connected?;
                break;
            }
        }
    }
    // A thread is otherwise only recorded once it has something in it, and then the page
    // couldn't open it.
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.record(&view, cx));
    });
    Ok(thread_id)
}
