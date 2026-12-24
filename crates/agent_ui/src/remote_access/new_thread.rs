//! Starting threads from a remote page.

use crate::{
    Agent, AgentPanel, AgentThreadSource,
    agent_panel::CreateThreadOptions,
    remote_access::projects,
    thread_family::{self, ThreadFamilies},
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};
use anyhow::{Context as _, Result, anyhow, ensure};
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

/// The last thread that a page started for each project and agent. It is used again as long as
/// it is empty, because the page asks again when it got no answer, or the user when they
/// changed their mind before.
#[derive(Default)]
struct StartedThreads(HashMap<(EntityId, Agent), ThreadId>);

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
    agents: Vec<AgentChoice>,
    /// The agent that the user chose last in Zed.
    selected_agent: String,
}

#[derive(Clone, Debug, Serialize)]
struct AgentChoice {
    id: String,
    name: String,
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
                    agents: agent_choices(panel, cx),
                    selected_agent: panel.selected_agent(cx).id().to_string(),
                }
            })
            .collect::<Vec<_>>();
        choices.sort_by(|first, second| first.name.cmp(&second.name));

        // Which agents a closed project has is only known once it is open, but they rarely
        // differ.
        let (agents, selected_agent) = match ThreadFamilies::panels(cx).next() {
            Some((panel, _)) => {
                let panel = panel.read(cx);
                let selected_agent = panel.selected_agent(cx).id().to_string();
                (agent_choices(panel, cx), selected_agent)
            }
            None => {
                let agent = Agent::NativeAgent;
                let id = agent.id().to_string();
                let name = agent.label().to_string();
                (
                    vec![AgentChoice {
                        id: id.clone(),
                        name,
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

fn agent_choices(panel: &AgentPanel, cx: &App) -> Vec<AgentChoice> {
    agents(panel, cx)
        .into_iter()
        .map(|(agent, name)| AgentChoice {
            id: agent.id().to_string(),
            name,
        })
        .collect()
}

fn agents(panel: &AgentPanel, cx: &App) -> Vec<(Agent, String)> {
    let store = panel.project().read(cx).agent_server_store().read(cx);
    let mut agents = store
        .external_agents()
        .map(|id| {
            let agent = Agent::from(id.clone());
            let name = store
                .agent_display_name(id)
                .unwrap_or_else(|| agent.label());
            (agent, name.to_string())
        })
        .collect::<Vec<_>>();
    agents.sort_by(|(_, first), (_, second)| first.cmp(second));
    agents.insert(
        0,
        (Agent::NativeAgent, Agent::NativeAgent.label().to_string()),
    );
    #[cfg(test)]
    agents.push((Agent::Stub, Agent::Stub.label().to_string()));
    agents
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
    ensure!(!folders.is_empty(), "Choose a folder.");
    let fs = cx.update(|cx| <dyn Fs>::global(cx));
    for folder in &folders {
        ensure!(
            folder.is_absolute() && fs.is_dir(folder).await,
            "Zed can't find this folder: {}",
            folder.display()
        );
    }
    let (panel, window) = cx
        .update(|cx| projects::open(PathList::new(&folders), cx))
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let panel = panel
        .upgrade()
        .context("The project was closed in Zed. Try again.")?;
    Ok((panel, window))
}

async fn find_agent(panel: &Entity<AgentPanel>, id: &str, cx: &mut AsyncApp) -> Result<Agent> {
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + MAX_AGENT_WAIT;
    loop {
        let agent = panel.read_with(cx, |panel, cx| {
            agents(panel, cx)
                .into_iter()
                .map(|(agent, _)| agent)
                .find(|agent| agent.id().0.as_ref() == id)
        });
        if let Some(agent) = agent {
            return Ok(agent);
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
    let agent = find_agent(&panel, agent, cx).await?;
    let (thread_id, view) = cx.update(|cx| {
        let key = (panel.entity_id(), agent.clone());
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
                panel.create_thread_with_options(
                    CreateThreadOptions {
                        agent: Some(agent),
                        ..Default::default()
                    },
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        })?;
        cx.default_global::<StartedThreads>()
            .0
            .insert(key, thread_id);
        let view =
            thread_family::open_view(thread_id, cx).context("Zed couldn't start the thread.")?;
        anyhow::Ok((thread_id, view))
    })?;
    thread_family::wait_for_connection(thread_id, view.clone(), cx).await?;
    // A thread is otherwise only recorded once it has something in it, and then the page
    // couldn't open it.
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.record(&view, cx));
    });
    Ok(thread_id)
}
