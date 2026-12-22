use acp_thread::AcpThread;
use agent::{ManagedThread, ManagedThreadReport, ManagedThreadStatus};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result, anyhow, bail};
use collections::IndexMap;
use gpui::{AnyWindowHandle, App, Entity, Global, SharedString, Subscription, WeakEntity};
use util::ResultExt as _;

use crate::{
    Agent,
    agent_panel::{AgentPanel, AgentPanelSiblingHost},
    conversation_view::ConversationView,
    thread_metadata_store::ThreadId,
};

/// Stops agents that create each other from using resources without end.
const MAX_CREATION_DEPTH: usize = 3;
const MAX_OPEN_THREADS_PER_FAMILY: usize = 16;

/// Tracks which agent thread created which, across every agent panel.
///
/// Agents may only see and message threads in their own creation tree. Without that
/// limit, one thread could inject prompts into any other conversation the user has open,
/// including ones running with broader tool permissions.
#[derive(Default)]
pub(crate) struct ThreadFamilies {
    /// In creation order.
    members: IndexMap<ThreadId, Member>,
}

impl Global for ThreadFamilies {}

struct Member {
    view: WeakEntity<ConversationView>,
    panel: WeakEntity<AgentPanel>,
    window: AnyWindowHandle,
    creator: Option<ThreadId>,
    /// Kept so that a closed thread can still be identified.
    title: SharedString,
    agent: Agent,
    /// Keeps the creator's list of threads current.
    _subscriptions: Vec<Subscription>,
}

impl ThreadFamilies {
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
        // Reopening a closed thread must not detach it from its creator.
        let creator = members.get(&thread_id).and_then(|member| member.creator);
        members.insert(
            thread_id,
            Member {
                view: view.downgrade(),
                panel,
                window,
                creator,
                title,
                agent,
                _subscriptions: Vec::new(),
            },
        );
        if creator.is_some() {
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
            member.creator = Some(creator);
            member.title = title;
            Self::observe_for_creator(thread_id, cx);
        }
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
            let families = cx.global::<Self>();
            let view = families
                .members
                .get(&thread_id)
                .and_then(|member| families.members.get(&member.creator?))
                .and_then(|creator| creator.view.upgrade());
            if let Some(thread_view) = view.and_then(|view| view.read(cx).root_thread_view()) {
                thread_view.update(cx, |_, cx| cx.notify());
            }
        });
    }

    /// The threads that `thread_id` created itself, oldest first.
    pub(crate) fn created_by(thread_id: ThreadId, cx: &App) -> Vec<(ThreadId, ManagedThread)> {
        let Some(families) = cx.try_global::<Self>() else {
            return Vec::new();
        };
        families
            .members
            .iter()
            .filter(|(_, member)| member.creator == Some(thread_id))
            .filter_map(|(id, _)| Some((*id, describe(*id, thread_id, cx).log_err()?)))
            .collect()
    }

    pub(crate) fn check_can_create(caller: &acp_v2::SessionId, cx: &App) -> Result<()> {
        // Threads outside every panel aren't tracked, so they have no family to limit.
        let Some(caller) = Self::thread_for_session(caller, cx) else {
            return Ok(());
        };
        let families = cx.global::<Self>();
        if families.creators(caller).count() >= MAX_CREATION_DEPTH {
            bail!(
                "Threads can only be nested {MAX_CREATION_DEPTH} levels deep, so this thread \
                 can't create any. Do the work here, or report back to the creator."
            );
        }
        let open = families
            .members
            .iter()
            .filter(|(id, member)| {
                member.creator.is_some()
                    && member.view.upgrade().is_some()
                    && families.is_family(caller, **id)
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
            let Some(member) = cx.global::<Self>().members.get(&thread_id) else {
                return;
            };
            let Some(panel) = member.panel.upgrade() else {
                return;
            };
            let agent = member.agent.clone();
            let title = member.title.clone();
            member
                .window
                .update(cx, |_, window, cx| {
                    AgentPanel::show_thread(&panel, agent, thread_id, title, window, cx)
                })
                .log_err();
        });
    }

    pub(crate) fn can_open(thread_id: ThreadId, cx: &App) -> bool {
        cx.try_global::<Self>()
            .and_then(|families| families.members.get(&thread_id))
            .is_some_and(|member| member.panel.upgrade().is_some())
    }

    /// Whether the thread's creator is still open and may come back for its result.
    pub(crate) fn has_open_creator(thread_id: ThreadId, cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|families| {
            families
                .members
                .get(&thread_id)
                .and_then(|member| families.members.get(&member.creator?))
                .is_some_and(|creator| creator.view.upgrade().is_some())
        })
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

    fn creators(&self, thread_id: ThreadId) -> impl Iterator<Item = ThreadId> + '_ {
        std::iter::successors(Some(thread_id), |id| self.members.get(id)?.creator).skip(1)
    }

    fn root(&self, thread_id: ThreadId) -> ThreadId {
        self.creators(thread_id).last().unwrap_or(thread_id)
    }

    fn is_family(&self, first: ThreadId, second: ThreadId) -> bool {
        self.root(first) == self.root(second)
    }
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
    let families = cx.global::<ThreadFamilies>();
    families
        .members
        .keys()
        .copied()
        .find(|id| id.to_key_string() == thread_id && families.is_family(caller, *id))
        .ok_or_else(|| {
            anyhow!(
                "No related thread with ID {thread_id:?}. Call `list_threads` to see the \
                 threads you can access."
            )
        })
}

fn describe(thread_id: ThreadId, caller: ThreadId, cx: &App) -> Result<ManagedThread> {
    let member = cx
        .global::<ThreadFamilies>()
        .members
        .get(&thread_id)
        .context("The thread is no longer tracked")?;
    let view = member.view.upgrade();
    let (title, status) = match &view {
        Some(view) => {
            let view = view.read(cx);
            // Agents aren't told the title that a thread was created with, so theirs is only
            // the start of the prompt. Before they connect, it describes the loading state.
            let title = if let Some(title) = view.title_override(cx) {
                title
            } else if member.creator.is_some() || view.as_connected().is_none() {
                member.title.clone()
            } else {
                view.title(cx)
            };
            (title, view.managed_status(cx))
        }
        None => (member.title.clone(), ManagedThreadStatus::Closed),
    };
    Ok(ManagedThread {
        thread_id: thread_id.to_key_string(),
        title,
        agent_id: member.agent.id().0.to_string(),
        status,
        creator_thread_id: member.creator.map(|creator| creator.to_key_string()),
        is_current: thread_id == caller,
    })
}

pub(crate) fn list_threads(caller: &acp_v2::SessionId, cx: &App) -> Result<Vec<ManagedThread>> {
    let caller = caller_thread(caller, cx)?;
    let families = cx.global::<ThreadFamilies>();
    let mut thread_ids = families
        .members
        .keys()
        .copied()
        .filter(|id| families.is_family(caller, *id))
        .collect::<Vec<_>>();
    thread_ids.sort_by_key(|id| (families.creators(*id).count(), id.to_key_string()));
    thread_ids
        .into_iter()
        .map(|id| describe(id, caller, cx))
        .collect()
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
    let view = cx
        .global::<ThreadFamilies>()
        .members
        .get(&thread_id)
        .and_then(|member| member.view.upgrade());
    let (last_response, error) = match view {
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
        .context("The thread is no longer tracked")?;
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
    let families = cx.global::<ThreadFamilies>();
    if !families
        .creators(thread_id)
        .any(|creator| creator == caller)
    {
        bail!("Only threads created by this thread can be stopped");
    }
    let thread_view = families
        .members
        .get(&thread_id)
        .and_then(|member| member.view.upgrade())
        .and_then(|view| view.read(cx).root_thread_view())
        .context("The thread isn't running")?;
    thread_view.update(cx, |thread_view, cx| thread_view.cancel_generation(cx));
    Ok(())
}
