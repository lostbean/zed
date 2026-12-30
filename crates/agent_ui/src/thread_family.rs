use acp_thread::{AcpThread, BackgroundActivity, MentionUri};
use agent::{ManagedThread, ManagedThreadReport, ManagedThreadStatus};
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use feature_flags::{CreateThreadToolFeatureFlag, FeatureFlagAppExt as _};
use gpui::{
    AnyWindowHandle, App, AsyncApp, ClipboardItem, Entity, Focusable as _, Global, SharedString,
    Subscription, Task, WeakEntity,
};
use project::Project;
use settings::Settings as _;
use std::time::Duration;
use util::{ResultExt as _, paths::PathStyle};
use workspace::PathList;

use crate::{
    Agent, DEFAULT_THREAD_TITLE,
    account_usage::AccountKey,
    agent_panel::{AgentPanel, AgentPanelSiblingHost},
    agent_pools::Place,
    conversation_view::{ConversationView, ThreadView},
    message_editor::SessionCapabilities,
    thread_metadata_store::{ThreadCreator, ThreadId, ThreadMetadataStore},
};

/// Stops agents that create each other from using resources without end.
const MAX_CREATION_DEPTH: usize = 3;
const MAX_OPEN_THREADS_PER_FAMILY: usize = 16;

const MAX_CONVERSATION_BYTES: usize = 32 * 1024;
const MAX_CONNECTION_WAIT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Finds the open threads across every agent panel. Which thread created which is kept in
/// [`ThreadMetadataStore`], so that it survives restarts.
///
/// Agents may only see and message threads in their own creation tree. Without that
/// limit, one thread could inject prompts into any other conversation the user has open,
/// including ones running with broader tool permissions. The exception is a thread that the
/// user linked to: an agent may read it, and message it with the user's approval.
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
    account: AccountKey,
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

    pub(crate) fn panels(cx: &App) -> impl Iterator<Item = (Entity<AgentPanel>, AnyWindowHandle)> {
        cx.try_global::<Self>()
            .into_iter()
            .flat_map(|families| &families.panels)
            .filter_map(|(panel, window)| Some((panel.upgrade()?, *window)))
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
        project: &Entity<Project>,
        cx: &mut App,
    ) {
        let conversation = view.read(cx);
        let thread_id = conversation.thread_id;
        let title = conversation.title(cx);
        let agent = conversation.agent_key().clone();
        let account = AccountKey::new(agent.id(), project, cx);
        let members = &mut cx.default_global::<Self>().members;
        members.insert(
            thread_id,
            Member {
                view: view.downgrade(),
                panel,
                window,
                title,
                agent,
                account,
                _subscriptions: Vec::new(),
            },
        );
        if creator(thread_id, cx).is_some() {
            Self::observe_for_creator(thread_id, cx);
        }
    }

    /// How many threads are using the account right now, in any window, or will in a moment.
    pub(crate) fn running_threads(account: &AccountKey, cx: &App) -> usize {
        let Some(families) = cx.try_global::<Self>() else {
            return 0;
        };
        let running = families
            .members
            .values()
            .filter(|member| {
                member.account == *account
                    && member.view.upgrade().is_some_and(|view| {
                        let view = view.read(cx);
                        matches!(
                            view.managed_status(cx),
                            ManagedThreadStatus::Running | ManagedThreadStatus::WaitingForInput
                        ) || view.background_activity(cx).has_subagents()
                    })
            })
            .count();
        running + Place::count(account, cx)
    }

    /// What a thread that `caller` creates should follow.
    pub(crate) fn thread_and_agent(
        caller: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<(ThreadId, Agent)> {
        let thread_id = Self::thread_for_session(caller, cx)?;
        let member = cx.try_global::<Self>()?.members.get(&thread_id)?;
        Some((thread_id, member.agent.clone()))
    }

    pub(crate) fn set_creator(
        thread_id: ThreadId,
        creator: ThreadId,
        title: Option<SharedString>,
        cx: &mut App,
    ) {
        if let Some(title) = title.clone()
            && let Some(member) = cx.default_global::<Self>().members.get_mut(&thread_id)
        {
            member.title = title;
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

    /// Whether the user started this thread from another one, instead of an agent.
    pub(crate) fn is_side_chat(thread_id: ThreadId, cx: &App) -> bool {
        ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).creator(thread_id))
            .is_some_and(|creator| creator.title.is_none())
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

    /// The panel that holds the open thread.
    pub(crate) fn panel_of(thread_id: ThreadId, cx: &App) -> Option<Entity<AgentPanel>> {
        let member = cx.try_global::<Self>()?.members.get(&thread_id)?;
        member.panel.upgrade()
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
    let root = creators(caller, cx).last().unwrap_or(caller);
    let mut family = vec![root];
    if let Some(store) = ThreadMetadataStore::try_global(cx) {
        family.extend(store.read(cx).created_below(root));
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

fn references(caller: ThreadId, cx: &App) -> impl Iterator<Item = ThreadId> + '_ {
    ThreadMetadataStore::try_global(cx)
        .into_iter()
        .flat_map(move |store| store.read(cx).references(caller))
}

/// Resolves a model-provided ID or link, treating threads the caller can't access as unknown.
fn resolve(caller: ThreadId, thread_id: &str, cx: &App) -> Result<ThreadId> {
    // Agents that can't embed context only see the link of a thread the user mentioned.
    let linked = MentionUri::parse(thread_id, PathStyle::local())
        .ok()
        .and_then(|uri| linked_thread(&uri, cx));
    family(caller, cx)
        .into_iter()
        .chain(references(caller, cx))
        .find(|id| linked == Some(*id) || id.to_key_string() == thread_id)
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
    let mut background = BackgroundActivity::default();
    let status = match open_view(thread_id, cx) {
        Some(view) => {
            let view = view.read(cx);
            // Threads are saved when they get a title, so a new one may not be yet. Before the
            // agent connects, the view's title describes the loading state.
            if title == DEFAULT_THREAD_TITLE && view.as_connected().is_some() {
                title = view.title(cx);
            }
            background = view.background_activity(cx);
            view.managed_status(cx)
        }
        None => ManagedThreadStatus::Closed,
    };
    Ok(ManagedThread {
        thread_id: thread_id.to_key_string(),
        title,
        agent_id: agent.id().0.to_string(),
        status,
        background,
        creator_thread_id: creator(thread_id, cx).map(|creator| creator.to_key_string()),
        is_current: thread_id == caller,
        is_reference: !is_family(caller, thread_id, cx),
    })
}

pub(crate) fn open_view(thread_id: ThreadId, cx: &App) -> Option<Entity<ConversationView>> {
    cx.try_global::<ThreadFamilies>()?
        .members
        .get(&thread_id)?
        .view
        .upgrade()
}

pub(crate) fn list_threads(caller: &acp_v2::SessionId, cx: &App) -> Result<Vec<ManagedThread>> {
    let caller = caller_thread(caller, cx)?;
    let family = family(caller, cx);
    let references = references(caller, cx).filter(|id| !family.contains(id));
    Ok(family
        .iter()
        .copied()
        .chain(references)
        // Fails for threads that were deleted, or never got as far as being saved.
        .filter_map(|id| describe(id, caller, cx).ok())
        .collect())
}

pub(crate) fn find_thread(
    caller: &acp_v2::SessionId,
    thread_id: &str,
    cx: &App,
) -> Result<ManagedThread> {
    let caller = caller_thread(caller, cx)?;
    describe(resolve(caller, thread_id, cx)?, caller, cx)
}

pub(crate) fn read_thread(
    caller: &acp_v2::SessionId,
    thread_id: &str,
    include_conversation: bool,
    cx: &mut App,
) -> Result<ManagedThreadReport> {
    let caller = caller_thread(caller, cx)?;
    let thread_id = resolve(caller, thread_id, cx)?;
    if thread_id == caller {
        bail!("A thread can't read itself");
    }
    let (last_response, conversation, error) = match open_or_reopen(thread_id, cx) {
        Ok(view) => {
            let view = view.read(cx);
            let conversation = include_conversation
                .then(|| view.root_thread(cx))
                .flatten()
                .map(|thread| recent_part(thread.read(cx).to_markdown(cx)));
            (
                view.last_agent_response(cx),
                conversation,
                view.managed_error(cx),
            )
        }
        Err(error) => (None, None, Some(error.to_string())),
    };
    Ok(ManagedThreadReport {
        thread: describe(thread_id, caller, cx)?,
        last_response,
        conversation,
        error,
    })
}

/// Shortens a conversation from the start, so that it doesn't fill the reader's context.
fn recent_part(mut conversation: String) -> String {
    if conversation.len() > MAX_CONVERSATION_BYTES {
        let start = conversation.ceil_char_boundary(conversation.len() - MAX_CONVERSATION_BYTES);
        conversation.replace_range(..start, "[Earlier messages were left out]\n\n");
    }
    conversation
}

/// Loads a closed thread in the background, without changing what the user is looking at.
pub(crate) fn open_or_reopen(
    thread_id: ThreadId,
    cx: &mut App,
) -> Result<Entity<ConversationView>> {
    if let Some(view) = open_view(thread_id, cx) {
        return Ok(view);
    }
    let (panel, window) = ThreadFamilies::panel_for(thread_id, cx).context(
        "The thread is closed, and no open window has its project. Ask the user to open it.",
    )?;
    reopen_in(thread_id, &panel, window, cx)
}

/// Loads a closed thread in the background in the given panel.
pub(crate) fn reopen_in(
    thread_id: ThreadId,
    panel: &Entity<AgentPanel>,
    window: AnyWindowHandle,
    cx: &mut App,
) -> Result<Entity<ConversationView>> {
    let (agent, title) =
        agent_and_title(thread_id, cx).context("The thread is no longer tracked")?;
    window.update(cx, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.load_thread_in_background(agent, thread_id, title, window, cx)
        })
    })
}

pub(crate) fn send_message_to_thread(
    caller: &acp_v2::SessionId,
    thread_id: &str,
    message: String,
    cx: &mut App,
) -> Task<Result<()>> {
    let prepare = |cx: &App| {
        let caller = caller_thread(caller, cx)?;
        let thread_id = resolve(caller, thread_id, cx)?;
        if thread_id == caller {
            bail!("A thread can't message itself");
        }
        let sender = describe(caller, caller, cx)?;
        Ok((sender, thread_id))
    };
    let (sender, thread_id) = match prepare(cx) {
        Ok(prepared) => prepared,
        Err(error) => return Task::ready(Err(error)),
    };

    // Labelled so that neither the recipient nor the user mistakes this for a prompt the
    // user typed.
    let text = format!(
        "Message from the agent in thread \"{}\" (thread_id: {}):\n\n{message}",
        sender.title, sender.thread_id
    );
    let content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text))];
    let removed_worktrees = ThreadMetadataStore::try_global(cx).and_then(|store| {
        let store = store.read(cx);
        store
            .entry(thread_id)
            .is_some_and(|metadata| metadata.archived)
            .then(|| store.get_archived_worktrees_for_thread(thread_id, cx))
    });
    cx.spawn(async move |cx| {
        if let Some(removed_worktrees) = removed_worktrees
            && !removed_worktrees.await?.is_empty()
        {
            bail!(
                "The thread is archived and its Git worktree was removed. Ask the user to \
                 restore it from the thread history."
            );
        }
        let view = cx.update(|cx| open_or_reopen(thread_id, cx))?;
        let (thread_view, window) = wait_for_connection(thread_id, view, cx).await?;
        window.update(cx, |_, window, cx| {
            thread_view.update(cx, |thread_view, cx| {
                thread_view.receive_message(content, window, cx)
            })?;
            // Otherwise, the user wouldn't see that the thread is working again.
            if let Some(store) = ThreadMetadataStore::try_global(cx) {
                store.update(cx, |store, cx| {
                    if store
                        .entry(thread_id)
                        .is_some_and(|metadata| metadata.archived)
                    {
                        store.unarchive(thread_id, cx);
                    }
                });
            }
            anyhow::Ok(())
        })?
    })
}

/// Sends a message as the user, unlike [`send_message_to_thread`], where an agent does.
pub(crate) fn send_user_message(
    thread_id: ThreadId,
    // What can be sent is only known once the agent is connected.
    content: impl FnOnce(&SessionCapabilities) -> Vec<acp_v2::ContentBlock> + 'static,
    cx: &mut App,
) -> Task<Result<()>> {
    let view = match open_or_reopen(thread_id, cx) {
        Ok(view) => view,
        Err(error) => return Task::ready(Err(error)),
    };
    cx.spawn(async move |cx| {
        let (thread_view, window) = wait_for_connection(thread_id, view, cx).await?;
        window.update(cx, |_, window, cx| {
            thread_view.update(cx, |thread_view, cx| {
                let content = content(&thread_view.session_capabilities.read());
                thread_view.receive_message(content, window, cx)
            })
        })?
    })
}

pub(crate) async fn wait_for_connection(
    thread_id: ThreadId,
    view: Entity<ConversationView>,
    cx: &mut AsyncApp,
) -> Result<(Entity<ThreadView>, AnyWindowHandle)> {
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + MAX_CONNECTION_WAIT;
    let thread_view = loop {
        let connected = view.read_with(cx, |view, cx| match view.managed_error(cx) {
            Some(error) if view.root_thread_view().is_none() => Err(anyhow!(error)),
            _ => Ok(view.root_thread_view()),
        })?;
        if let Some(thread_view) = connected {
            break thread_view;
        }
        if executor.now() >= deadline {
            bail!(
                "The thread isn't connected to its agent. Call `read_thread` to check its \
                 status."
            );
        }
        executor.timer(POLL_INTERVAL).await;
    };
    let window = cx.update(|cx| {
        let member = cx.global::<ThreadFamilies>().members.get(&thread_id);
        member
            .map(|member| member.window)
            .context("The thread is no longer tracked")
    })?;
    Ok((thread_view, window))
}

/// The start of a side chat, for the user to finish with a question.
pub(crate) fn side_chat_prompt(
    original: Option<&Entity<ConversationView>>,
    quote: Option<&str>,
    project: &Entity<Project>,
    cx: &App,
) -> Vec<acp_v2::ContentBlock> {
    let mut blocks = Vec::new();
    if let Some(original) = original
        && let Some(uri) = thread_uri(original.read(cx).thread_id, cx)
    {
        let original = original.read(cx);
        let is_native = *original.agent_key() == Agent::NativeAgent;
        let link = has_thread_tools(is_native, project, cx)
            .then(|| describe_uri(&uri, cx))
            .flatten();
        // Without tools the agent can't follow a link, so it gets a copy instead.
        let content = link.or_else(|| {
            let thread = original.root_thread(cx)?.read(cx);
            Some(recent_part(thread.to_markdown(cx)))
        });
        if let Some(content) = content {
            blocks.extend([
                text_block("Side chat about "),
                mention_block(&uri, content),
                text_block(
                    ". Let's only discuss it here: don't change any files unless I ask you to.\n\n",
                ),
            ]);
        }
    }
    if let Some(quote) = quote {
        blocks.push(text_block(format!("{}\n\n", quoted(quote))));
    }
    blocks
}

/// Opens the thread that a side chat was started from, with the side chat's last answer added
/// to the message box. Nothing is sent, so that the user can edit it first.
pub(crate) fn bring_back(side_chat: ThreadId, cx: &mut App) -> Task<Result<()>> {
    let prepare = |cx: &mut App| {
        let answer = open_view(side_chat, cx)
            .and_then(|view| view.read(cx).last_agent_response(cx))
            .context("The side chat has no answer to bring back yet")?;
        let original = creator(side_chat, cx).context("The original thread was deleted")?;
        let view = open_or_reopen(original, cx)?;
        let is_native = *view.read(cx).agent_key() == Agent::NativeAgent;
        let (panel, _) = ThreadFamilies::panel_for(original, cx)
            .context("The original thread is no longer open in the agent panel")?;
        let project = panel.read(cx).project().clone();
        let link = has_thread_tools(is_native, &project, cx)
            .then(|| {
                let uri = thread_uri(side_chat, cx)?;
                Some(mention_block(&uri, describe_uri(&uri, cx)?))
            })
            .flatten();
        let mut blocks = vec![text_block("From the side chat")];
        if let Some(link) = link {
            blocks.extend([text_block(" "), link]);
        }
        blocks.push(text_block(format!(":\n\n{}\n\n", quoted(&answer))));
        anyhow::Ok((original, view, blocks))
    };
    let (original, view, blocks) = match prepare(cx) {
        Ok(prepared) => prepared,
        Err(error) => return Task::ready(Err(error)),
    };
    ThreadFamilies::open(original, cx);
    cx.spawn(async move |cx| {
        let (thread_view, window) = wait_for_connection(original, view, cx).await?;
        window.update(cx, |_, window, cx| {
            let editor = thread_view.read(cx).message_editor.clone();
            editor.update(cx, |editor, cx| {
                let end = editor.text(cx).len();
                editor.set_cursor_offset(end, window, cx);
                editor.append_message(blocks, Some("\n\n"), window, cx);
                editor.focus_handle(cx).focus(window, cx);
            })
        })
    })
}

pub(crate) fn text_block(text: impl Into<String>) -> acp_v2::ContentBlock {
    acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text))
}

fn mention_block(uri: &MentionUri, content: String) -> acp_v2::ContentBlock {
    acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
        acp_v2::EmbeddedResourceResource::TextResourceContents(acp_v2::TextResourceContents::new(
            content,
            uri.to_uri().to_string(),
        )),
    ))
}

pub(crate) fn quoted(text: &str) -> String {
    text.trim()
        .lines()
        .map(|line| format!("> {line}").trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether an agent has the tools to read a thread it is given a link to.
pub(crate) fn has_thread_tools(is_native: bool, project: &Entity<Project>, cx: &App) -> bool {
    if is_native {
        cx.has_flag::<CreateThreadToolFeatureFlag>()
    } else {
        AgentSettings::get_global(cx).external_agent_thread_tools && project.read(cx).is_local()
    }
}

fn linked_thread(uri: &MentionUri, cx: &App) -> Option<ThreadId> {
    let MentionUri::Thread { id, .. } = uri else {
        return None;
    };
    let store = ThreadMetadataStore::try_global(cx)?.read(cx);
    Some(store.entry_by_session(id)?.thread_id)
}

/// Gives the agent of `thread_id` access to the threads that `content` links to. Only call
/// this for messages from the user, or agents could give each other access to any thread.
pub(crate) fn grant_linked_threads(
    thread_id: ThreadId,
    content: &[acp_v2::ContentBlock],
    cx: &mut App,
) {
    for block in content {
        let uri = match block {
            acp_v2::ContentBlock::ResourceLink(link) => &link.uri,
            acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                ..
            }) => &resource.uri,
            _ => continue,
        };
        let Some(linked) = MentionUri::parse(uri, PathStyle::local())
            .ok()
            .and_then(|uri| linked_thread(&uri, cx))
        else {
            continue;
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.add_reference(thread_id, linked, cx);
        });
    }
}

/// Only Zed's own agent can summarize a thread, and only its own threads.
pub(crate) fn can_summarize(session_id: &acp_v2::SessionId, cx: &App) -> bool {
    ThreadMetadataStore::try_global(cx)
        .and_then(|store| store.read(cx).entry_by_session(session_id))
        .is_none_or(|metadata| metadata.agent_id == *agent::ZED_AGENT_ID)
}

/// What an agent is told about a thread that the user mentioned.
pub(crate) fn describe_link(session_id: &acp_v2::SessionId, cx: &App) -> Option<String> {
    let store = ThreadMetadataStore::try_global(cx)?.read(cx);
    let metadata = store.entry_by_session(session_id)?;
    Some(format!(
        "The user linked to another agent thread. This is only a link, not its content.\n\
         Title: {}\n\
         Agent: {}\n\
         thread_id: {}\n\
         Call `read_thread` with this thread_id to see its latest response, and set \
         `include_conversation` if you need more. You can also message it with \
         `send_message_to_thread`, which may ask the user first.",
        store.display_title(metadata),
        metadata.agent_id,
        metadata.thread_id.to_key_string(),
    ))
}

fn describe_uri(uri: &MentionUri, cx: &App) -> Option<String> {
    let MentionUri::Thread { id, .. } = uri else {
        return None;
    };
    describe_link(id, cx)
}

fn thread_uri(thread_id: ThreadId, cx: &App) -> Option<MentionUri> {
    let store = ThreadMetadataStore::try_global(cx)?.read(cx);
    let metadata = store.entry(thread_id)?;
    Some(MentionUri::Thread {
        id: metadata.session_id.clone()?,
        // Unbalanced brackets would end the link early.
        name: store.display_title(metadata).replace(['[', ']'], ""),
    })
}

/// Copies a link that can be pasted into another thread, to let its agent read this one.
pub fn copy_thread_reference(thread_id: ThreadId, cx: &mut App) {
    if let Some(uri) = thread_uri(thread_id, cx) {
        cx.write_to_clipboard(ClipboardItem::new_string(uri.as_link().to_string()));
    }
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
