use acp_thread::AcpThread;
use agent::{ManagedThread, ManagedThreadReport, ManagedThreadStatus};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use gpui::{AnyWindowHandle, App, Entity, Global, SharedString, Subscription, WeakEntity};
use util::ResultExt as _;
use workspace::PathList;

use crate::{
    Agent, DEFAULT_THREAD_TITLE,
    agent_panel::{AgentPanel, AgentPanelSiblingHost},
    conversation_view::ConversationView,
    thread_metadata_store::{ThreadCreator, ThreadId, ThreadMetadataStore},
};

/// Stops agents that create each other from using resources without end.
const MAX_CREATION_DEPTH: usize = 3;
const MAX_OPEN_THREADS_PER_FAMILY: usize = 16;

/// Finds the open threads across every agent panel. Which thread created which is kept in
/// [`ThreadMetadataStore`], so that it survives restarts.
///
/// Agents may only see and message threads in their own creation tree. Without that
/// limit, one thread could inject prompts into any other conversation the user has open,
/// including ones running with broader tool permissions.
#[derive(Default)]
pub(crate) struct ThreadFamilies {
    members: HashMap<ThreadId, Member>,
    panels: Vec<(WeakEntity<AgentPanel>, AnyWindowHandle)>,
}

impl Global for ThreadFamilies {}

struct Member {
    view: WeakEntity<ConversationView>,
    panel: WeakEntity<AgentPanel>,
    window: AnyWindowHandle,
    /// Kept so that a closed thread can still be identified.
    title: SharedString,
    agent: Agent,
    /// Keeps the creator's list of threads current.
    _subscriptions: Vec<Subscription>,
}

impl ThreadFamilies {
    pub(crate) fn register_panel(
        panel: WeakEntity<AgentPanel>,
        window: AnyWindowHandle,
        cx: &mut App,
    ) {
        let panels = &mut cx.default_global::<Self>().panels;
        panels.retain(|(panel, _)| panel.upgrade().is_some());
        panels.push((panel, window));
    }

    /// Leaves only what is saved, like a restart does.
    #[cfg(test)]
    pub(crate) fn forget_open_threads(cx: &mut App) {
        cx.default_global::<Self>().members.clear();
    }

    pub(crate) fn register(
        view: &Entity<ConversationView>,
        panel: WeakEntity<AgentPanel>,
        window: AnyWindowHandle,
        cx: &mut App,
    ) {
        let conversation = view.read(cx);
        let thread_id = conversation.thread_id;
        let title = conversation.title(cx);
        let agent = conversation.agent_key().clone();
        let members = &mut cx.default_global::<Self>().members;
        members.insert(
            thread_id,
            Member {
                view: view.downgrade(),
                panel,
                window,
                title,
                agent,
                _subscriptions: Vec::new(),
            },
        );
        if creator(thread_id, cx).is_some() {
            Self::observe_for_creator(thread_id, cx);
        }
    }

    pub(crate) fn set_creator(
        thread_id: ThreadId,
        creator: ThreadId,
        title: SharedString,
        cx: &mut App,
    ) {
        if let Some(member) = cx.default_global::<Self>().members.get_mut(&thread_id) {
            member.title = title.clone();
        }
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.set_creator(
                thread_id,
                ThreadCreator {
                    thread_id: creator,
                    title,
                },
                cx,
            )
        });
        Self::observe_for_creator(thread_id, cx);
    }

    fn observe_for_creator(thread_id: ThreadId, cx: &mut App) {
        let Some(view) = cx
            .global::<Self>()
            .members
            .get(&thread_id)
            .and_then(|member| member.view.upgrade())
        else {
            return;
        };
        let mut last_seen = None;
        let changed = cx.observe(&view, move |view, cx| {
            // A streaming thread notifies constantly, but few updates show in the list.
            let view = view.read(cx);
            let seen = Some((view.title_override(cx), view.managed_status(cx)));
            if last_seen != seen {
                last_seen = seen;
                Self::refresh_creator(thread_id, cx);
            }
        });
        let closed = cx.observe_release(&view, move |_, cx| Self::refresh_creator(thread_id, cx));
        if let Some(member) = cx.global_mut::<Self>().members.get_mut(&thread_id) {
            member._subscriptions = vec![changed, closed];
        }
        Self::refresh_creator(thread_id, cx);
    }

    fn refresh_creator(thread_id: ThreadId, cx: &mut App) {
        // Deferred because this can run while the creator's view is being updated.
        cx.defer(move |cx| {
            let view = creator(thread_id, cx)
                .and_then(|creator| cx.global::<Self>().members.get(&creator)?.view.upgrade());
            if let Some(thread_view) = view.and_then(|view| view.read(cx).root_thread_view()) {
                thread_view.update(cx, |_, cx| cx.notify());
            }
        });
    }

    /// The threads that `thread_id` created itself, oldest first.
    pub(crate) fn created_by(thread_id: ThreadId, cx: &App) -> Vec<(ThreadId, ManagedThread)> {
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            return Vec::new();
        };
        let store = store.read(cx);
        store
            .created_by(thread_id)
            .filter(|id| store.entry(*id).is_none_or(|metadata| !metadata.archived))
            .filter_map(|id| Some((id, describe(id, thread_id, cx).ok()?)))
            .collect()
    }

    /// The thread that `thread_id` was created from, unless it has been deleted.
    pub(crate) fn creator_of(thread_id: ThreadId, cx: &App) -> Option<(ThreadId, ManagedThread)> {
        let creator = creator(thread_id, cx)?;
        Some((creator, describe(creator, thread_id, cx).ok()?))
    }

    pub(crate) fn check_can_create(caller: &acp_v2::SessionId, cx: &App) -> Result<()> {
        // Threads outside every panel aren't tracked, so they have no family to limit.
        let Some(caller) = Self::thread_for_session(caller, cx) else {
            return Ok(());
        };
        let families = cx.global::<Self>();
        if creators(caller, cx).count() >= MAX_CREATION_DEPTH {
            bail!(
                "Threads can only be nested {MAX_CREATION_DEPTH} levels deep, so this thread \
                 can't create any. Do the work here, or report back to the creator."
            );
        }
        let open = families
            .members
            .iter()
            .filter(|(id, member)| {
                member.view.upgrade().is_some()
                    && creator(**id, cx).is_some()
                    && is_family(caller, **id, cx)
            })
            .count();
        if open >= MAX_OPEN_THREADS_PER_FAMILY {
            bail!(
                "There are already {open} open threads in this family, which is the limit. \
                 Reuse one with `send_message_to_thread`, or ask the user to archive some."
            );
        }
        Ok(())
    }

    /// Shows a thread in the panel it belongs to, reopening it if it was closed.
    pub(crate) fn open(thread_id: ThreadId, cx: &mut App) {
        // Deferred because the panel updates the view that this is called from.
        cx.defer(move |cx| {
            let Some((panel, window)) = Self::panel_for(thread_id, cx) else {
                return;
            };
            let Some((agent, title)) = agent_and_title(thread_id, cx) else {
                return;
            };
            window
                .update(cx, |_, window, cx| {
                    AgentPanel::show_thread(&panel, agent, thread_id, title, window, cx)
                })
                .log_err();
        });
    }

    pub(crate) fn can_open(thread_id: ThreadId, cx: &App) -> bool {
        Self::panel_for(thread_id, cx).is_some()
    }

    /// The panel showing a thread, or one for the same project if it hasn't been opened yet.
    fn panel_for(thread_id: ThreadId, cx: &App) -> Option<(Entity<AgentPanel>, AnyWindowHandle)> {
        let families = cx.try_global::<Self>()?;
        if let Some(member) = families.members.get(&thread_id)
            && let Some(panel) = member.panel.upgrade()
        {
            return Some((panel, member.window));
        }
        let store = ThreadMetadataStore::try_global(cx)?.read(cx);
        let metadata = store.entry(thread_id)?;
        // This goes through the panels' projects because callers may be updating a workspace,
        // or drawing its window, and neither can be read during that.
        families.panels.iter().find_map(|(panel, window)| {
            let panel = panel.upgrade()?;
            let project = panel.read(cx).project().read(cx);
            let folders = project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path())
                .collect::<Vec<_>>();
            (PathList::new(&folders) == *metadata.folder_paths()
                && project.remote_connection_options(cx) == metadata.remote_connection.as_ref())
            .then_some((panel, *window))
        })
    }

    /// Whether the thread's creator is still open and may come back for its result.
    pub(crate) fn has_open_creator(thread_id: ThreadId, cx: &App) -> bool {
        let Some(creator) = creator(thread_id, cx) else {
            return false;
        };
        cx.try_global::<Self>()
            .and_then(|families| families.members.get(&creator))
            .is_some_and(|creator| creator.view.upgrade().is_some())
    }

    /// Finds the thread that owns `session_id`, which may be one of its subagents.
    pub(crate) fn thread_for_session(session_id: &acp_v2::SessionId, cx: &App) -> Option<ThreadId> {
        cx.try_global::<Self>()?
            .members
            .iter()
            .find(|(_, member)| {
                member
                    .view
                    .upgrade()
                    .is_some_and(|view| view.read(cx).thread_view(session_id).is_some())
            })
            .map(|(thread_id, _)| *thread_id)
    }
}

fn creator(thread_id: ThreadId, cx: &App) -> Option<ThreadId> {
    let store = ThreadMetadataStore::try_global(cx)?;
    Some(store.read(cx).creator(thread_id)?.thread_id)
}

fn creators(thread_id: ThreadId, cx: &App) -> impl Iterator<Item = ThreadId> + '_ {
    ThreadMetadataStore::try_global(cx)
        .into_iter()
        .flat_map(move |store| store.read(cx).creators(thread_id))
}

fn is_family(first: ThreadId, second: ThreadId, cx: &App) -> bool {
    let root = |thread_id| creators(thread_id, cx).last().unwrap_or(thread_id);
    root(first) == root(second)
}

/// The caller and the threads related to it, whether or not they are open.
fn family(caller: ThreadId, cx: &App) -> Vec<ThreadId> {
    let mut family = vec![creators(caller, cx).last().unwrap_or(caller)];
    let Some(store) = ThreadMetadataStore::try_global(cx) else {
        return family;
    };
    let store = store.read(cx);
    let mut index = 0;
    while let Some(thread_id) = family.get(index).copied() {
        family.extend(store.created_by(thread_id));
        index += 1;
    }
    family
}

fn agent_and_title(thread_id: ThreadId, cx: &App) -> Option<(Agent, SharedString)> {
    let store = ThreadMetadataStore::try_global(cx).map(|store| store.read(cx));
    if let Some(store) = store
        && let Some(metadata) = store.entry(thread_id)
    {
        return Some((
            metadata.agent_id.clone().into(),
            store.display_title(metadata),
        ));
    }
    let member = cx.try_global::<ThreadFamilies>()?.members.get(&thread_id)?;
    Some((member.agent.clone(), member.title.clone()))
}

/// The host that serves the thread owning `caller`.
pub(crate) fn host(caller: &acp_v2::SessionId, cx: &App) -> Result<AgentPanelSiblingHost> {
    let caller = caller_thread(caller, cx)?;
    let member = cx
        .global::<ThreadFamilies>()
        .members
        .get(&caller)
        .context("The thread is no longer tracked")?;
    Ok(AgentPanelSiblingHost::new(
        member.panel.clone(),
        member.window,
    ))
}

pub(crate) fn acp_thread(caller: &acp_v2::SessionId, cx: &App) -> Result<Entity<AcpThread>> {
    let caller = caller_thread(caller, cx)?;
    cx.global::<ThreadFamilies>()
        .members
        .get(&caller)
        .and_then(|member| member.view.upgrade())
        .and_then(|view| view.read(cx).root_thread(cx))
        .context("This thread is no longer open in the agent panel")
}

fn caller_thread(caller: &acp_v2::SessionId, cx: &App) -> Result<ThreadId> {
    ThreadFamilies::thread_for_session(caller, cx)
        .context("This thread is no longer open in the agent panel")
}

/// Resolves a model-provided ID, treating threads outside the caller's family as unknown.
fn resolve(caller: ThreadId, thread_id: &str, cx: &App) -> Result<ThreadId> {
    family(caller, cx)
        .into_iter()
        .find(|id| id.to_key_string() == thread_id)
        .ok_or_else(|| {
            anyhow!(
                "No related thread with ID {thread_id:?}. Call `list_threads` to see the \
                 threads you can access."
            )
        })
}

fn describe(thread_id: ThreadId, caller: ThreadId, cx: &App) -> Result<ManagedThread> {
    let (agent, mut title) =
        agent_and_title(thread_id, cx).context("The thread is no longer tracked")?;
    let status = match open_view(thread_id, cx) {
        Some(view) => {
            let view = view.read(cx);
            // Threads are saved when they get a title, so a new one may not be yet. Before the
            // agent connects, the view's title describes the loading state.
            if title == DEFAULT_THREAD_TITLE && view.as_connected().is_some() {
                title = view.title(cx);
            }
            view.managed_status(cx)
        }
        None => ManagedThreadStatus::Closed,
    };
    Ok(ManagedThread {
        thread_id: thread_id.to_key_string(),
        title,
        agent_id: agent.id().0.to_string(),
        status,
        creator_thread_id: creator(thread_id, cx).map(|creator| creator.to_key_string()),
        is_current: thread_id == caller,
    })
}

fn open_view(thread_id: ThreadId, cx: &App) -> Option<Entity<ConversationView>> {
    cx.try_global::<ThreadFamilies>()?
        .members
        .get(&thread_id)?
        .view
        .upgrade()
}

pub(crate) fn list_threads(caller: &acp_v2::SessionId, cx: &App) -> Result<Vec<ManagedThread>> {
    let caller = caller_thread(caller, cx)?;
    Ok(family(caller, cx)
        .into_iter()
        // Fails for threads that were deleted, or never got as far as being saved.
        .filter_map(|id| describe(id, caller, cx).ok())
        .collect())
}

pub(crate) fn read_thread(
    caller: &acp_v2::SessionId,
    thread_id: &str,
    cx: &App,
) -> Result<ManagedThreadReport> {
    let caller = caller_thread(caller, cx)?;
    let thread_id = resolve(caller, thread_id, cx)?;
    if thread_id == caller {
        bail!("A thread can't read itself");
    }
    let thread = describe(thread_id, caller, cx)?;
    let (last_response, error) = match open_view(thread_id, cx) {
        Some(view) => {
            let view = view.read(cx);
            (view.last_agent_response(cx), view.managed_error())
        }
        None => (None, None),
    };
    Ok(ManagedThreadReport {
        thread,
        last_response,
        error,
    })
}

pub(crate) fn send_message_to_thread(
    caller: &acp_v2::SessionId,
    thread_id: &str,
    message: String,
    cx: &mut App,
) -> Result<()> {
    let caller = caller_thread(caller, cx)?;
    let thread_id = resolve(caller, thread_id, cx)?;
    if thread_id == caller {
        bail!("A thread can't message itself");
    }
    let sender = describe(caller, caller, cx)?;
    let member = cx
        .global::<ThreadFamilies>()
        .members
        .get(&thread_id)
        .context("The thread was closed. Ask the user to reopen it from the sidebar.")?;
    let window = member.window;
    let view = member
        .view
        .upgrade()
        .context("The thread was closed. Ask the user to reopen it from the sidebar.")?;
    let thread_view = view.read(cx).root_thread_view().context(
        "The thread isn't connected to its agent. Call `read_thread` to check its status.",
    )?;

    // Labelled so that neither the recipient nor the user mistakes this for a prompt the
    // user typed.
    let text = format!(
        "Message from the agent in thread \"{}\" (thread_id: {}):\n\n{message}",
        sender.title, sender.thread_id
    );
    let content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text))];
    window.update(cx, |_, window, cx| {
        thread_view.update(cx, |thread_view, cx| {
            thread_view.receive_message(content, window, cx)
        })
    })?
}

pub(crate) fn cancel_thread(
    caller: &acp_v2::SessionId,
    thread_id: &str,
    cx: &mut App,
) -> Result<()> {
    let caller = caller_thread(caller, cx)?;
    let thread_id = resolve(caller, thread_id, cx)?;
    if !creators(thread_id, cx).any(|creator| creator == caller) {
        bail!("Only threads created by this thread can be stopped");
    }
    let thread_view = open_view(thread_id, cx)
        .and_then(|view| view.read(cx).root_thread_view())
        .context("The thread isn't running")?;
    thread_view.update(cx, |thread_view, cx| thread_view.cancel_generation(cx));
    Ok(())
}
