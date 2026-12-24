//! Starting threads from a remote page.

use crate::{
    Agent, AgentPanel, AgentThreadSource,
    agent_panel::CreateThreadOptions,
    thread_family::{self, ThreadFamilies},
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};
use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, EntityId, Global};
use serde::Serialize;

/// The last thread that a page started for each project and agent. It is used again as long as
/// it is empty, because the page asks again when it got no answer, or the user when they
/// changed their mind before.
#[derive(Default)]
struct StartedThreads(HashMap<(EntityId, Agent), ThreadId>);

impl Global for StartedThreads {}

#[derive(Debug, Serialize)]
pub(super) struct ProjectChoice {
    id: String,
    name: String,
    agents: Vec<AgentChoice>,
    /// The agent that the user chose last in Zed.
    selected_agent: String,
}

#[derive(Debug, Serialize)]
struct AgentChoice {
    id: String,
    name: String,
}

pub(super) fn choices(cx: &App) -> Vec<ProjectChoice> {
    let mut projects = projects(cx)
        .map(|(panel, _, name)| {
            let id = panel.entity_id().to_string();
            let panel = panel.read(cx);
            ProjectChoice {
                id,
                name,
                agents: agents(panel, cx)
                    .into_iter()
                    .map(|(agent, name)| AgentChoice {
                        id: agent.id().to_string(),
                        name,
                    })
                    .collect(),
                selected_agent: panel.selected_agent(cx).id().to_string(),
            }
        })
        .collect::<Vec<_>>();
    projects.sort_by(|first, second| first.name.cmp(&second.name));
    projects
}

fn projects(cx: &App) -> impl Iterator<Item = (Entity<AgentPanel>, AnyWindowHandle, String)> {
    ThreadFamilies::panels(cx).filter_map(|(panel, window)| {
        let project = panel.read(cx).project().read(cx);
        let name = project
            .worktree_paths(cx)
            .main_worktree_path_list()
            .paths()
            .iter()
            .filter_map(|path| Some(path.file_name()?.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(", ");
        // Threads without a folder aren't listed, so the user would never find them again.
        (!name.is_empty() && !project.is_via_collab()).then_some((panel, window, name))
    })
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

pub(super) async fn start(project: &str, agent: &str, cx: &mut AsyncApp) -> Result<ThreadId> {
    let (thread_id, view) = cx.update(|cx| {
        let (panel, window, _) = projects(cx)
            .find(|(panel, _, _)| panel.entity_id().to_string() == project)
            .context("This project is no longer open in Zed.")?;
        let (agent, _) = agents(panel.read(cx), cx)
            .into_iter()
            .find(|(choice, _)| choice.id().0.as_ref() == agent)
            .context("This agent is no longer available.")?;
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
