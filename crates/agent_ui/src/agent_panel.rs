use std::{
    cell::Cell,
    fmt,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use acp_thread::{AcpThread, AcpThreadEvent, ExistingSession, MentionUri, line_range_suffix};
use agent::{ContextServerRegistry, SharedThread, ThreadStore};
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::AgentServer;
use agent_settings::UserAgentsMd;
use collections::HashSet;
use db::kvp::{Dismissable, KeyValueStore};
use itertools::Itertools;
use project::agent_server_store::AllAgentServersSettings;
use project::{AgentId, AgentServersUpdated, ProjectGroupKey, ProjectItem};
use serde::{Deserialize, Serialize};

use zed_actions::{
    DecreaseBufferFontSize, IncreaseBufferFontSize, ResetBufferFontSize,
    agent::{
        AddSelectionToThread, ConflictContent, LogoutAgent, OpenSettings, ReauthenticateAgent,
        ResetAgentZoom, ResetOnboarding, ResolveConflictedFilesWithAgent,
        ResolveConflictsWithAgent, ReviewBranchDiff, SelectAgent, StartSideChat,
    },
    assistant::{
        FocusAgent, ManageSkills, OpenGlobalAgentsMdRules, OpenProjectAgentsMdRules, Toggle,
        ToggleFocus,
    },
};

use crate::ExpandMessageEditor;
use crate::ManageProfiles;
use crate::account_usage::{self, AccountKey, AccountUsageStore};
use crate::agent_connection_store::AgentConnectionStore;
use crate::agent_pools::{self, AgentChoice, Blocked, ChosenAgent, PickReason, Place, PoolPick};
use crate::completion_provider::{AgentContextSelection, AgentContextSource};
use crate::new_entry_menu::{
    NewEntry, choice_entry_with_icon, display_name, external_agents_header,
    rebuild_when_usage_changes,
};
use crate::remote_access;
use crate::system_notifications::NotificationTag;
use crate::terminal_thread_metadata_store::{
    TerminalThreadMetadata, TerminalThreadMetadataStore, compose_terminal_thread_title,
    normalize_terminal_custom_title, terminal_title_without_prefix,
};
use crate::thread_family::{self, ThreadFamilies};
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore, ThreadMetadataStoreEvent};
use crate::{
    Agent, AgentInitialContent, AgentThreadSource, ExternalSourcePrompt, NewExternalAgentThread,
    NewNativeAgentThreadFromSummary,
};
use crate::{
    AgentDiffPane, ConversationView, CopyThreadToClipboard, Follow, LoadThreadFromClipboard,
    NewTerminalThread, NewThread, OpenActiveThreadAsMarkdown, OpenAgentDiff, RenameSelectedThread,
    ResetFastModeWarnings, ResetTrialEndUpsell, ResetTrialUpsell, ShowAllSidebarThreadMetadata,
    ShowThreadMetadata, ToggleNewThreadMenu, ToggleOptionsMenu,
    conversation_view::{
        AcpThreadViewEvent, RootThreadUpdated, StartFailed, ThreadView, reset_fast_mode_warnings,
    },
    ui::EndTrialUpsell,
};
use agent_settings::AgentSettings;
use ai_onboarding::AgentPanelOnboarding;
use anyhow::{Context as _, Result, anyhow};
#[cfg(feature = "audio")]
use audio::{Audio, Sound};
use chrono::{DateTime, Utc};
use client::UserStore;
use cloud_api_types::Plan;
use collections::HashMap;
use editor::{Editor, MultiBuffer};
use extension_host::ExtensionStore;
use feature_flags::{AcpBetaFeatureFlag, CreateThreadToolFeatureFlag, FeatureFlagAppExt as _};

use fs::Fs;
use futures::{FutureExt as _, StreamExt as _};
use gpui::{
    Action, Anchor, Animation, AnimationExt, AnyElement, App, AsyncWindowContext, ClipboardItem,
    Entity, EntityId, EventEmitter, ExternalPaths, FocusHandle, Focusable, FutureExt as _,
    KeyContext, Pixels, Subscription, Task, TaskExt, WeakEntity, prelude::*, pulsating_between,
};
use language::LanguageRegistry;
use language_model::LanguageModelRegistry;
use notifications::status_toast::StatusToast;
use project::{Project, ProjectPath, Worktree};
use settings::{NotifyWhenAgentWaiting, Settings, SettingsStore, update_settings_file};

use search::{BufferSearchBar, buffer_search::Deploy as DeployBufferSearch};
use terminal::Event as TerminalEvent;
#[cfg(any(test, feature = "test-support"))]
use terminal::terminal_settings::TerminalSettings;
use terminal_view::TerminalView;
use text::OffsetRangeExt;
use theme_settings::ThemeSettings;
use ui::{
    ContextMenu, ContextMenuEntry, GradientFade, IconButton, KeyBinding, PopoverMenu,
    PopoverMenuHandle, ProjectEmptyState, Tab, Tooltip, prelude::*, utils::WithRemSize,
};
use util::ResultExt as _;
use workspace::{
    CollaboratorId, DraggedSelection, DraggedTab, MultiWorkspace, PathList, SerializedPathList,
    ToggleWorkspaceSidebar, ToggleZoom, ToolbarItemView, Workspace, WorkspaceId,
    dock::{DockPosition, Panel, PanelEvent},
    item::{ItemEvent, ItemHandle},
    notifications::NotifyTaskExt as _,
};

struct AgentAccountLabels {
    status: watch::Receiver<Option<acp_v2::AuthStatusResponse>>,
    _updates: Task<()>,
}

impl AgentAccountLabels {
    fn new(
        status: watch::Receiver<Option<acp_v2::AuthStatusResponse>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut updates = status.clone();
        Self {
            status,
            _updates: cx.spawn(async move |this, cx| {
                while updates.changed().await.is_ok() {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }),
        }
    }
}

impl Render for AgentAccountLabels {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let status = self.status.borrow();
        let mut rows = v_flex().px_2();
        if let Some(status) = status.as_ref() {
            let has_active = status
                .accounts
                .iter()
                .any(|account| account.active == Some(true));
            for account in &status.accounts {
                if has_active && account.active != Some(true) {
                    continue;
                }
                let detail = [
                    &account.organization,
                    &account.name,
                    &account.email,
                    &account.description,
                ]
                .into_iter()
                .filter_map(|field| field.as_deref())
                .find(|text| !text.is_empty());
                let label = match detail {
                    Some(detail) => format!("{} · {detail}", account.label),
                    None => account.label.clone(),
                };
                rows = rows.child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                );
            }
        }
        rows
    }
}

const AGENT_PANEL_KEY: &str = "agent_panel";
const MIN_PANEL_WIDTH: Pixels = px(300.);
const LAST_USED_AGENT_KEY: &str = "agent_panel__last_used_external_agent";
const LAST_CREATED_ENTRY_KIND_KEY: &str = "agent_panel__last_created_entry_kind";
const TERMINAL_AGENT_TELEMETRY_ID: &str = "terminal";
const TERMINAL_INIT_COMMAND_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a pick for an empty draft is used before it's repeated.
const MAX_PICK_AGE: chrono::TimeDelta = chrono::TimeDelta::hours(1);
/// How long a draft waits for another account before it goes back to its own.
const ACCOUNT_SWITCH_TIMEOUT: Duration = Duration::from_secs(20);
/// How long creating a thread from a pool waits for the usage of its accounts.
const MAX_REFRESH_WAIT: Duration = Duration::from_secs(5);
const OPTIONS_SETTLE_TIME: Duration = Duration::from_millis(500);
const KNOWN_TERMINAL_AGENT_COMMANDS: &[&str] = &[
    "agent", // Unfortunately, both Cursor cli + grok
    "agy",
    "aider",
    "amp",
    "claude",
    "codex",
    "copilot",
    "crush",
    "devin",
    "droid",
    "gemini",
    "goose",
    "grok",
    "openhands",
    "opencode",
    "pi",
    "qwen",
];

fn is_known_terminal_agent_command(command: &str) -> bool {
    KNOWN_TERMINAL_AGENT_COMMANDS.contains(&command)
}

fn terminal_program_to_report(
    last_observed_program: &mut Option<String>,
    current_program: Option<String>,
) -> Option<String> {
    let current_program =
        current_program.filter(|program| is_known_terminal_agent_command(program));
    let program_to_report =
        if current_program.is_some() && current_program != *last_observed_program {
            current_program.clone()
        } else {
            None
        };
    *last_observed_program = current_program;
    program_to_report
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct TerminalId(uuid::Uuid);

impl TerminalId {
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new() -> Self {
        Self::new()
    }

    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    pub(crate) fn to_key_string(self) -> String {
        self.0.hyphenated().to_string()
    }

    pub(crate) fn from_key_string(key: &str) -> anyhow::Result<Self> {
        Ok(Self(uuid::Uuid::parse_str(key)?))
    }
}

impl fmt::Display for TerminalId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Clone, Debug)]
pub struct AgentPanelTerminalInfo {
    pub id: TerminalId,
    pub title: SharedString,
    pub created_at: DateTime<Utc>,
    pub has_notification: bool,
    pub custom_title: Option<SharedString>,
    pub working_directory: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct LastUsedAgent {
    agent: Agent,
}

#[derive(Serialize, Deserialize)]
struct LastCreatedEntryKind {
    entry_kind: AgentPanelEntryKind,
}

/// The pool that gave the panel its selected agent. It only counts while that agent is selected.
#[derive(Clone)]
struct SelectedPool {
    name: SharedString,
    account: AgentId,
    reason: PickReason,
}

/// The question which agent new threads in the project should use, with the answer selected so far.
struct OpenQuestion {
    thread_id: ThreadId,
    answer: Option<AgentChoice>,
    /// The user asked to change the default, so the question is shown although there is one.
    is_change: bool,
}

/// What a new thread shows to ask for the project's default.
pub(crate) struct DefaultQuestion {
    pub project_name: SharedString,
    pub choices: Vec<(AgentChoice, SharedString)>,
    pub selected: AgentChoice,
    pub can_cancel: bool,
}

struct SourcePanelInitialization {
    agent: Agent,
    selected_pool: Option<SelectedPool>,
    is_draft: bool,
    project_group: ProjectGroupKey,
    initial_content: Option<AgentInitialContent>,
}

/// Reads the most recently used agent across all workspaces. Used as a fallback
/// when opening a workspace that has no per-workspace agent preference yet.
fn read_global_last_used_agent(kvp: &KeyValueStore) -> Option<Agent> {
    kvp.read_kvp(LAST_USED_AGENT_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<LastUsedAgent>(&json).log_err())
        .map(|entry| entry.agent)
}

async fn write_global_last_used_agent(kvp: KeyValueStore, agent: Agent) {
    if let Some(json) = serde_json::to_string(&LastUsedAgent { agent }).log_err() {
        kvp.write_kvp(LAST_USED_AGENT_KEY.to_string(), json)
            .await
            .log_err();
    }
}

fn read_global_last_created_entry_kind(kvp: &KeyValueStore) -> Option<AgentPanelEntryKind> {
    kvp.read_kvp(LAST_CREATED_ENTRY_KIND_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<LastCreatedEntryKind>(&json).log_err())
        .map(|entry| entry.entry_kind)
}

fn project_agents_md_path(
    project: &Entity<Project>,
    require_existing_file: bool,
    cx: &App,
) -> Option<PathBuf> {
    let rel_path = util::rel_path::RelPath::from_unix_str("AGENTS.md").ok()?;
    project
        .read(cx)
        .visible_worktrees(cx)
        .next()
        .and_then(|worktree| {
            let worktree = worktree.read(cx);

            if require_existing_file {
                let entry = worktree.entry_for_path(rel_path)?;
                if !entry.is_file() {
                    return None;
                }
            }

            Some(worktree.absolutize(rel_path))
        })
}

pub(crate) fn open_global_rules(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let agents_file = paths::agents_file().clone();
    if workspace.project().read(cx).is_local() {
        workspace
            .open_abs_path(
                agents_file,
                workspace::OpenOptions {
                    focus: Some(true),
                    ..Default::default()
                },
                window,
                cx,
            )
            .detach_and_log_err(cx);
        return;
    }

    // The global rules are on this machine, and `open_abs_path` would look for
    // them on the project's machine, so show them read-only.
    let fs = workspace.app_state().fs.clone();
    cx.spawn_in(window, async move |workspace, cx| {
        // A local project opens the missing file so it can be created, but a
        // read-only buffer can't create it.
        if !fs.is_file(&agents_file).await {
            return workspace.update(cx, |workspace, cx| {
                struct NoGlobalRulesToast;
                workspace.show_toast(
                    workspace::Toast::new(
                        workspace::notifications::NotificationId::unique::<NoGlobalRulesToast>(),
                        format!(
                            "No global rules yet. Create {} on this machine to add them.",
                            agents_file.display()
                        ),
                    )
                    .autohide(),
                    cx,
                );
            });
        }
        let content = fs.load(&agents_file).await?;
        let title = agents_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        workspace.update_in(cx, |workspace, window, cx| {
            crate::ui::open_read_only_markdown_buffer(workspace, title, content, window, cx);
        })
    })
    .detach_and_notify_err(workspace.weak_handle(), window, cx);
}

fn open_project_rules(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(path) = project_agents_md_path(workspace.project(), false, cx) {
        workspace
            .open_abs_path(
                path,
                workspace::OpenOptions {
                    focus: Some(true),
                    ..Default::default()
                },
                window,
                cx,
            )
            .detach_and_log_err(cx);
    }
}

async fn write_global_last_created_entry_kind(kvp: KeyValueStore, entry_kind: AgentPanelEntryKind) {
    if let Some(json) = serde_json::to_string(&LastCreatedEntryKind { entry_kind }).log_err() {
        kvp.write_kvp(LAST_CREATED_ENTRY_KIND_KEY.to_string(), json)
            .await
            .log_err();
    }
}

fn read_serialized_panel(
    workspace_id: workspace::WorkspaceId,
    kvp: &KeyValueStore,
) -> Option<SerializedAgentPanel> {
    let scope = kvp.scoped(AGENT_PANEL_KEY);
    let key = i64::from(workspace_id).to_string();
    scope
        .read(&key)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<SerializedAgentPanel>(&json).log_err())
}

async fn save_serialized_panel(
    workspace_id: workspace::WorkspaceId,
    panel: SerializedAgentPanel,
    kvp: KeyValueStore,
) -> Result<()> {
    let scope = kvp.scoped(AGENT_PANEL_KEY);
    let key = i64::from(workspace_id).to_string();
    scope.write(key, serde_json::to_string(&panel)?).await?;
    Ok(())
}

/// Migration: reads the original single-panel format stored under the
/// `"agent_panel"` KVP key before per-workspace keying was introduced.
fn read_legacy_serialized_panel(kvp: &KeyValueStore) -> Option<SerializedAgentPanel> {
    kvp.read_kvp(AGENT_PANEL_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<SerializedAgentPanel>(&json).log_err())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadTitleRegenerationResult {
    NotOpen,
    Started,
    NoModel,
    AlreadyGenerating,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
enum AgentPanelEntryKind {
    #[default]
    Thread,
    Terminal,
}

#[derive(Serialize, Deserialize, Debug)]
struct SerializedAgentPanel {
    selected_agent: Option<Agent>,
    #[serde(default)]
    last_created_entry_kind: AgentPanelEntryKind,
    #[serde(default)]
    last_active_thread: Option<SerializedActiveThread>,
    #[serde(default)]
    last_active_terminal_id: Option<String>,
    #[serde(default)]
    new_draft_thread_id: Option<ThreadId>,
}

#[derive(Serialize, Deserialize, Debug)]
struct SerializedActiveThread {
    /// For drafts this is `None`; use `thread_id` to address them instead.
    session_id: Option<String>,
    /// Optional for back-compat with older serialized payloads that only carried `session_id`.
    #[serde(default)]
    thread_id: Option<ThreadId>,
    agent_type: Agent,
    title: Option<String>,
    work_dirs: Option<SerializedPathList>,
}

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _cx: &mut Context<Workspace>| {
            workspace
                .register_action(|workspace, _: &NewThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.new_thread_with_workspace(Some(workspace), window, cx)
                        });
                        workspace.focus_panel::<AgentPanel>(window, cx);
                    }
                })
                .register_action(|workspace, _: &NewTerminalThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.new_terminal(
                                Some(workspace),
                                AgentThreadSource::AgentPanel,
                                window,
                                cx,
                            )
                        });
                        workspace.focus_panel::<AgentPanel>(window, cx);
                    }
                })
                .register_action(
                    |workspace, action: &NewNativeAgentThreadFromSummary, window, cx| {
                        if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                            panel.update(cx, |panel, cx| {
                                panel.new_native_agent_thread_from_summary(action, window, cx)
                            });
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        }
                    },
                )
                .register_action(|workspace, _: &ExpandMessageEditor, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.expand_message_editor(window, cx));
                    }
                })
                .register_action(|workspace, _: &OpenSettings, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.open_configuration(window, cx));
                    }
                })
                .register_action(|workspace, action: &NewExternalAgentThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.new_external_agent_thread(action, window, cx);
                        });
                    }
                })
                .register_action(|workspace, action: &SelectAgent, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            let agent = AgentId::new(action.agent.clone()).into();
                            panel.select_agent(agent, window, cx);
                        });
                    }
                })
                .register_action(|workspace, action: &ManageSkills, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.manage_skills(action, window, cx));
                    }
                })
                .register_action(|workspace, _: &OpenGlobalAgentsMdRules, window, cx| {
                    open_global_rules(workspace, window, cx);
                })
                .register_action(|workspace, _: &OpenProjectAgentsMdRules, window, cx| {
                    open_project_rules(workspace, window, cx);
                })
                .register_action(|workspace, _: &Follow, window, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .register_action(|workspace, _: &OpenAgentDiff, window, cx| {
                    let thread = workspace
                        .panel::<AgentPanel>(cx)
                        .and_then(|panel| panel.read(cx).active_conversation_view().cloned())
                        .and_then(|conversation| {
                            conversation
                                .read(cx)
                                .root_thread_view()
                                .map(|r| r.read(cx).thread.clone())
                        });

                    if let Some(thread) = thread {
                        AgentDiffPane::deploy_in_workspace(thread, workspace, window, cx);
                    }
                })
                .register_action(|workspace, _: &ToggleOptionsMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_options_menu(&ToggleOptionsMenu, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ToggleNewThreadMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
                        });
                    }
                })
                .register_action(|_workspace, _: &ResetOnboarding, window, cx| {
                    window.dispatch_action(workspace::RestoreBanner.boxed_clone(), cx);
                    window.refresh();
                })
                .register_action(|workspace, _: &ResetTrialUpsell, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, _| {
                            panel
                                .new_user_onboarding_upsell_dismissed
                                .store(false, Ordering::Release);
                        });
                    }
                    OnboardingUpsell::set_dismissed(false, cx);
                })
                .register_action(|_workspace, _: &ResetTrialEndUpsell, _window, cx| {
                    TrialEndUpsell::set_dismissed(false, cx);
                })
                .register_action(|_workspace, _: &ResetFastModeWarnings, _window, cx| {
                    reset_fast_mode_warnings(cx);
                })
                .register_action(|workspace, _: &ResetAgentZoom, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.reset_agent_zoom(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &CopyThreadToClipboard, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.copy_thread_to_clipboard(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &LoadThreadFromClipboard, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.load_thread_from_clipboard(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ShowThreadMetadata, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.show_thread_metadata(&ShowThreadMetadata, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ShowAllSidebarThreadMetadata, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.show_all_sidebar_thread_metadata(
                                &ShowAllSidebarThreadMetadata,
                                window,
                                cx,
                            );
                        });
                    }
                })
                .register_action(|workspace, action: &ReviewBranchDiff, window, cx| {
                    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                        return;
                    };

                    let mention_uri = MentionUri::GitDiff {
                        base_ref: action.base_ref.to_string(),
                    };
                    let diff_uri = mention_uri.to_uri().to_string();

                    let content_blocks = vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                            "Please review this branch diff carefully. Point out any issues, \
                             potential bugs, or improvement opportunities you find.\n\n"
                                .to_string(),
                        )),
                        acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                            acp_v2::EmbeddedResourceResource::TextResourceContents(
                                acp_v2::TextResourceContents::new(
                                    action.diff_text.to_string(),
                                    diff_uri,
                                ),
                            ),
                        )),
                    ];

                    workspace.focus_panel::<AgentPanel>(window, cx);

                    panel.update(cx, |panel, cx| {
                        panel.external_thread(
                            None,
                            None,
                            None,
                            None,
                            Some(AgentInitialContent::ContentBlock {
                                blocks: content_blocks,
                                auto_submit: true,
                            }),
                            true,
                            AgentThreadSource::GitPanel,
                            window,
                            cx,
                        );
                    });
                })
                .register_action(
                    |workspace, action: &ResolveConflictsWithAgent, window, cx| {
                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let content_blocks = build_conflict_resolution_prompt(&action.conflicts);

                        workspace.focus_panel::<AgentPanel>(window, cx);

                        panel.update(cx, |panel, cx| {
                            panel.external_thread(
                                None,
                                None,
                                None,
                                None,
                                Some(AgentInitialContent::ContentBlock {
                                    blocks: content_blocks,
                                    auto_submit: true,
                                }),
                                true,
                                AgentThreadSource::GitPanel,
                                window,
                                cx,
                            );
                        });
                    },
                )
                .register_action(
                    |workspace, action: &ResolveConflictedFilesWithAgent, window, cx| {
                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let content_blocks =
                            build_conflicted_files_resolution_prompt(&action.conflicted_file_paths);

                        workspace.focus_panel::<AgentPanel>(window, cx);

                        panel.update(cx, |panel, cx| {
                            panel.external_thread(
                                None,
                                None,
                                None,
                                None,
                                Some(AgentInitialContent::ContentBlock {
                                    blocks: content_blocks,
                                    auto_submit: true,
                                }),
                                true,
                                AgentThreadSource::GitPanel,
                                window,
                                cx,
                            );
                        });
                    },
                )
                .register_action(
                    |workspace: &mut Workspace, _: &AddSelectionToThread, window, cx| {
                        let Some(agent_panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let source = AgentContextSource::from_focused(workspace, window, cx);
                        let source = source.or_else(|| {
                            let cached = agent_panel.read(cx).last_context_source.clone()?;
                            cached.exists(workspace, cx).then_some(cached)
                        });
                        let source =
                            source.or_else(|| AgentContextSource::from_active(workspace, cx));

                        let Some(source) = source else {
                            return;
                        };

                        let Some(selection) = source.read_selection(workspace, true, cx) else {
                            return;
                        };

                        if !agent_panel.focus_handle(cx).contains_focused(window, cx) {
                            workspace.toggle_panel_focus::<AgentPanel>(window, cx);
                        }

                        agent_panel.update(cx, |panel, cx| {
                            panel.last_context_source = Some(source);
                            if let Some(conversation_view) = panel.active_conversation_view() {
                                conversation_view.update(cx, |conversation_view, cx| {
                                    if conversation_view.active_thread().is_some() {
                                        cx.defer_in(
                                            window,
                                            move |conversation_view, window, cx| {
                                                conversation_view
                                                    .insert_selection(selection, window, cx);
                                            },
                                        );
                                    } else {
                                        conversation_view.insert_selection(selection, window, cx);
                                    }
                                });
                                return;
                            }

                            cx.defer_in(window, move |panel, window, cx| {
                                if let Some(terminal_id) = panel.active_terminal_id()
                                    && let Some(agent_terminal) = panel.terminals.get(&terminal_id)
                                {
                                    // Resolve mentions against the cwd: live cwd, else spawn dir.
                                    let working_directory = agent_terminal
                                        .view
                                        .read(cx)
                                        .terminal()
                                        .read(cx)
                                        .working_directory()
                                        .or_else(|| agent_terminal.working_directory.clone());
                                    let text = format_selection_for_terminal(
                                        &selection,
                                        &panel.project,
                                        working_directory.as_deref(),
                                        cx,
                                    );
                                    if !text.is_empty() {
                                        let view = agent_terminal.view.clone();
                                        view.update(cx, |view, cx| {
                                            view.terminal().update(cx, |terminal, _| {
                                                terminal.paste(&text);
                                            });
                                            window.focus(&view.focus_handle(cx), cx);
                                        });
                                    }
                                }
                            });
                        });
                    },
                )
                .register_action(|workspace, _: &StartSideChat, window, cx| {
                    let Some(agent_panel) = workspace.panel::<AgentPanel>(cx) else {
                        return;
                    };
                    let selection = AgentContextSource::from_focused(workspace, window, cx)
                        .and_then(|source| source.read_selection(workspace, false, cx));
                    if !agent_panel.focus_handle(cx).contains_focused(window, cx) {
                        workspace.toggle_panel_focus::<AgentPanel>(window, cx);
                    }
                    agent_panel.update(cx, |panel, cx| {
                        panel.start_side_chat(None, selection, window, cx)
                    });
                })
                .register_action(|workspace, _: &menu::Cancel, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        let dismissed =
                            panel.update(cx, |panel, cx| panel.dismiss_all_notifications(cx));
                        if dismissed {
                            return;
                        }
                    }
                    cx.propagate();
                });
        },
    )
    .detach();
}

fn format_selection_for_terminal(
    selection: &AgentContextSelection,
    project: &Entity<Project>,
    working_directory: Option<&std::path::Path>,
    cx: &App,
) -> String {
    match selection {
        AgentContextSelection::Editor(ranges) => {
            let path_style = project.read(cx).path_style(cx);
            let mut parts: Vec<String> = Vec::new();
            for (buffer, range) in ranges {
                let buffer = buffer.read(cx);
                let Some(project_path) = buffer.project_path(cx) else {
                    continue;
                };
                let snapshot = buffer.snapshot();
                let point_range = range.to_point(&snapshot);
                let line_range = point_range.start.row..=point_range.end.row;
                let path = mention_path_for_terminal(
                    project,
                    &project_path,
                    working_directory,
                    path_style,
                    cx,
                );
                parts.push(format!("{path}{}", line_range_suffix(&line_range)));
            }
            if parts.is_empty() {
                String::new()
            } else {
                // Trailing space so the mention doesn't fuse with the next input.
                format!("{} ", parts.join(" "))
            }
        }
        AgentContextSelection::Terminal(texts) => texts.join("\n"),
    }
}

/// Path for a terminal mention: relative to the terminal cwd if possible, else absolute.
fn mention_path_for_terminal(
    project: &Entity<Project>,
    project_path: &ProjectPath,
    working_directory: Option<&std::path::Path>,
    path_style: util::paths::PathStyle,
    cx: &App,
) -> String {
    let abs_path = project.read(cx).absolute_path(project_path, cx);
    match (abs_path, working_directory) {
        (Some(abs_path), Some(working_directory)) => path_style
            .strip_prefix(&abs_path, working_directory)
            .unwrap_or(&abs_path)
            .to_string_lossy()
            .into_owned(),
        (Some(abs_path), None) => abs_path.to_string_lossy().into_owned(),
        (None, _) => project_path.path.display(path_style).into_owned(),
    }
}

fn conflict_resource_block(conflict: &ConflictContent) -> acp_v2::ContentBlock {
    let mention_uri = MentionUri::MergeConflict {
        file_path: conflict.file_path.clone(),
    };
    acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
        acp_v2::EmbeddedResourceResource::TextResourceContents(acp_v2::TextResourceContents::new(
            conflict.conflict_text.clone(),
            mention_uri.to_uri().to_string(),
        )),
    ))
}

fn build_conflict_resolution_prompt(conflicts: &[ConflictContent]) -> Vec<acp_v2::ContentBlock> {
    if conflicts.is_empty() {
        return Vec::new();
    }

    let mut blocks = Vec::new();

    if conflicts.len() == 1 {
        let conflict = &conflicts[0];

        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "Please resolve the following merge conflict in ",
        )));
        let mention = MentionUri::File {
            abs_path: PathBuf::from(conflict.file_path.clone()),
        };
        blocks.push(acp_v2::ContentBlock::ResourceLink(
            acp_v2::ResourceLink::new(mention.name(), mention.to_uri()),
        ));

        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            indoc::formatdoc!(
                "\nThe conflict is between branch `{ours}` (ours) and `{theirs}` (theirs).

                Analyze both versions carefully and resolve the conflict by editing \
                the file directly. Choose the resolution that best preserves the intent \
                of both changes, or combine them if appropriate.

                ",
                ours = conflict.ours_branch_name,
                theirs = conflict.theirs_branch_name,
            ),
        )));
    } else {
        let n = conflicts.len();
        let unique_files: HashSet<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
        let ours = &conflicts[0].ours_branch_name;
        let theirs = &conflicts[0].theirs_branch_name;
        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            indoc::formatdoc!(
                "Please resolve all {n} merge conflicts below.

                The conflicts are between branch `{ours}` (ours) and `{theirs}` (theirs).

                For each conflict, analyze both versions carefully and resolve them \
                by editing the file{suffix} directly. Choose resolutions that best preserve \
                the intent of both changes, or combine them if appropriate.

                ",
                suffix = if unique_files.len() > 1 { "s" } else { "" },
            ),
        )));
    }

    for conflict in conflicts {
        blocks.push(conflict_resource_block(conflict));
    }

    blocks
}

fn build_conflicted_files_resolution_prompt(
    conflicted_file_paths: &[String],
) -> Vec<acp_v2::ContentBlock> {
    if conflicted_file_paths.is_empty() {
        return Vec::new();
    }

    let instruction = indoc::indoc!(
        "The following files have unresolved merge conflicts. Please open each \
         file, find the conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`), \
         and resolve every conflict by editing the files directly.

         Choose resolutions that best preserve the intent of both changes, \
         or combine them if appropriate.

         Files with conflicts:
         ",
    );

    let mut content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
        instruction,
    ))];
    for path in conflicted_file_paths {
        let mention = MentionUri::File {
            abs_path: PathBuf::from(path),
        };
        content.push(acp_v2::ContentBlock::ResourceLink(
            acp_v2::ResourceLink::new(mention.name(), mention.to_uri()),
        ));
        content.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new("\n")));
    }
    content
}

fn format_timestamp_human(dt: &DateTime<Utc>) -> String {
    let now = Utc::now();
    let duration = now.signed_duration_since(*dt);

    let relative = if duration.num_seconds() < 0 {
        "in the future".to_string()
    } else if duration.num_seconds() < 60 {
        let seconds = duration.num_seconds();
        format!("{seconds} seconds ago")
    } else if duration.num_minutes() < 60 {
        let minutes = duration.num_minutes();
        format!("{minutes} minutes ago")
    } else if duration.num_hours() < 24 {
        let hours = duration.num_hours();
        format!("{hours} hours ago")
    } else {
        let days = duration.num_days();
        format!("{days} days ago")
    };

    format!("{} ({})", dt.to_rfc3339(), relative)
}

/// Used for `dev: show thread metadata` action
fn thread_metadata_to_debug_json(
    metadata: &crate::thread_metadata_store::ThreadMetadata,
) -> serde_json::Value {
    serde_json::json!({
        "thread_id": metadata.thread_id,
        "session_id": metadata.session_id.as_ref().map(|s| s.0.to_string()),
        "agent_id": metadata.agent_id.0.to_string(),
        "title": metadata.title.as_ref().map(|t| t.to_string()),
        "title_override": metadata.title_override.as_ref().map(|t| t.to_string()),
        "updated_at": format_timestamp_human(&metadata.updated_at),
        "created_at": metadata.created_at.as_ref().map(format_timestamp_human),
        "interacted_at": metadata.interacted_at.as_ref().map(format_timestamp_human),
        "worktree_paths": format!("{:?}", metadata.worktree_paths),
        "archived": metadata.archived,
    })
}

/// Optional parameters for `AgentPanel::create_thread_with_options`. All
/// fields default to the panel's current selection so the agent tool only
/// needs to override what it actually cares about.
#[derive(Default)]
pub struct CreateThreadOptions {
    /// Title to assign to the new thread up front.
    pub title: Option<SharedString>,
    /// Initial content to populate in the thread (optionally auto-submitted).
    pub initial_content: Option<AgentInitialContent>,
    /// Agent to use. Defaults to the panel's selected agent.
    pub agent: Option<Agent>,
    /// Model override, as `provider/model-id`. Only applied when the thread
    /// uses the native Zed agent.
    pub model: Option<String>,
    /// Working directories to attach to the new thread (e.g., the path of a
    /// freshly-created sibling worktree). When `None`, the thread inherits
    /// the project's default path list.
    pub work_dirs: Option<PathList>,
}

pub(crate) struct AgentThread {
    conversation_view: Entity<ConversationView>,
}

struct AgentTerminal {
    view: Entity<TerminalView>,
    title_editor: Option<Entity<Editor>>,
    title_editor_initial_title: Option<String>,
    title_editor_subscription: Option<Subscription>,
    last_known_title: String,
    last_known_terminal_title: String,
    last_observed_program: Option<String>,
    working_directory: Option<PathBuf>,
    created_at: DateTime<Utc>,
    has_notification: bool,
    search_bar: Option<Entity<BufferSearchBar>>,
    notification_tag: Option<NotificationTag>,
    notification_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl AgentTerminal {
    fn terminal_title_for_view(view: &TerminalView, cx: &App) -> SharedString {
        let terminal = view.terminal().read(cx);
        if terminal.breadcrumb_text.is_empty() {
            let title = terminal.title(true);
            if title == "Terminal" {
                SharedString::from("")
            } else {
                title.into()
            }
        } else {
            terminal.breadcrumb_text.clone().into()
        }
    }

    fn current_terminal_title(&self, cx: &App) -> SharedString {
        let view = self.view.read(cx);
        Self::terminal_title_for_view(view, cx)
    }

    fn terminal_title(&self, cx: &App) -> SharedString {
        let title = self.current_terminal_title(cx);
        if title.is_empty() && !self.last_known_terminal_title.is_empty() {
            SharedString::from(self.last_known_terminal_title.clone())
        } else {
            title
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        let terminal_title = self.terminal_title(cx);
        let custom_title = self.custom_title(cx);
        compose_terminal_thread_title(
            terminal_title.as_ref(),
            custom_title.as_ref().map(|title| title.as_ref()),
        )
    }

    fn editable_title(&self, cx: &App) -> SharedString {
        if let Some(custom_title) = self.custom_title(cx) {
            custom_title
        } else {
            let terminal_title = self.terminal_title(cx);
            SharedString::from(terminal_title_without_prefix(terminal_title.as_ref()).to_string())
        }
    }

    fn refresh_title(&mut self, cx: &mut App) -> bool {
        let terminal_title = self.current_terminal_title(cx);
        if !terminal_title.is_empty() {
            self.last_known_terminal_title = terminal_title.to_string();
        }

        let title = self.title(cx);
        let changed = self.last_known_title != title.as_ref();
        if changed {
            self.last_known_title = title.to_string();
        }
        changed
    }

    fn refresh_metadata(&mut self, cx: &mut App) -> bool {
        let title_changed = self.refresh_title(cx);
        let current_working_directory = self.view.read(cx).terminal().read(cx).working_directory();
        let working_directory_changed = current_working_directory
            .as_ref()
            .is_some_and(|current| self.working_directory.as_ref() != Some(current));
        if working_directory_changed {
            self.working_directory = current_working_directory;
        }
        title_changed || working_directory_changed
    }

    fn custom_title(&self, cx: &App) -> Option<SharedString> {
        self.view.read(cx).custom_title().map(SharedString::from)
    }

    fn report_started_terminal_program(
        &mut self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        cx: &App,
    ) {
        let current_program = self
            .view
            .read(cx)
            .terminal()
            .read(cx)
            .foreground_process_command_name();

        if let Some(program) =
            terminal_program_to_report(&mut self.last_observed_program, current_program)
        {
            telemetry::event!(
                "Agent Terminal Program Started",
                agent = TERMINAL_AGENT_TELEMETRY_ID,
                terminal_id = terminal_id.to_key_string(),
                program = program,
                source = source.as_str(),
                side = crate::agent_sidebar_side(cx),
                thread_location = "current_worktree",
            );
        }
    }
}

enum BaseView {
    Uninitialized,
    AgentThread {
        conversation_view: Entity<ConversationView>,
    },
    Terminal {
        terminal_id: TerminalId,
    },
}

impl From<AgentThread> for BaseView {
    fn from(thread: AgentThread) -> Self {
        BaseView::AgentThread {
            conversation_view: thread.conversation_view,
        }
    }
}

enum VisibleSurface<'a> {
    Uninitialized,
    AgentThread(&'a Entity<ConversationView>),
    Terminal(&'a Entity<TerminalView>),
}

enum WhichFontSize {
    AgentFont,
    None,
}

impl BaseView {
    pub fn which_font_size_used(&self) -> WhichFontSize {
        match self {
            BaseView::AgentThread { .. } => WhichFontSize::AgentFont,
            BaseView::Terminal { .. } | BaseView::Uninitialized => WhichFontSize::None,
        }
    }
}

pub struct AgentPanel {
    workspace: WeakEntity<Workspace>,
    /// Workspace id is used as a database key
    workspace_id: Option<WorkspaceId>,
    user_store: Entity<UserStore>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    language_registry: Arc<LanguageRegistry>,
    thread_store: Entity<ThreadStore>,
    connection_store: Entity<AgentConnectionStore>,
    context_server_registry: Entity<ContextServerRegistry>,
    focus_handle: FocusHandle,
    base_view: BaseView,
    last_created_entry_kind: AgentPanelEntryKind,
    draft_thread: Option<Entity<ConversationView>>,
    retained_threads: HashMap<ThreadId, Entity<ConversationView>>,
    terminals: HashMap<TerminalId, AgentTerminal>,
    pending_terminal_spawn: Option<TerminalId>,
    #[cfg(test)]
    test_terminal_spawn_gate: Option<futures::channel::oneshot::Receiver<()>>,
    new_thread_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_panel_menu_handle: PopoverMenuHandle<ContextMenu>,
    _extension_subscription: Option<Subscription>,
    _project_subscription: Subscription,
    zoomed: bool,
    pending_serialization: Option<Task<Result<()>>>,
    persist_selected_agent_task: Task<()>,
    new_user_onboarding: Entity<AgentPanelOnboarding>,
    new_user_onboarding_upsell_dismissed: AtomicBool,
    selected_agent: Agent,
    selected_pool: Option<SelectedPool>,
    /// The selected agent came with a draft from another workspace, so the next new thread uses it
    /// instead of the project's default.
    has_taken_over_choice: bool,
    has_project_default: bool,
    open_question: Option<OpenQuestion>,
    /// Drafts that are being moved to another account of their pool.
    account_switches: HashMap<ThreadId, Task<()>>,
    /// Picks the account of a new draft again when its pool's usage has been read.
    _repick_subscription: Option<Subscription>,
    _thread_view_subscription: Option<Subscription>,
    _active_thread_focus_subscription: Option<Subscription>,
    _base_view_observation: Option<Subscription>,
    _draft_editor_observation: Option<Subscription>,
    _active_draft_reclaim_observation: Option<Subscription>,
    _thread_metadata_store_subscription: Subscription,
    _settings_subscription: Subscription,
    _agent_servers_subscription: Subscription,
    retained_thread_subscriptions: HashMap<ThreadId, Subscription>,
    last_context_source: Option<AgentContextSource>,

    is_active: bool,
}

impl AgentPanel {
    fn serialize(&mut self, cx: &mut App) {
        let Some(workspace_id) = self.workspace_id else {
            return;
        };

        let selected_agent = self.selected_agent.clone();
        let last_created_entry_kind = self.last_created_entry_kind;
        let last_active_terminal_id = self
            .active_terminal_id()
            .map(|terminal_id| terminal_id.to_key_string());

        let last_active_thread = if last_active_terminal_id.is_some() {
            None
        } else {
            let is_draft_active = self.active_thread_is_draft(cx);
            let active_thread_id = self.active_thread_id(cx);
            let active_thread_agent = self
                .active_conversation_view()
                .map(|cv| cv.read(cx).agent_key().clone())
                .unwrap_or_else(|| self.selected_agent.clone());
            self.active_agent_thread(cx)
                .map(|thread| {
                    let thread = thread.read(cx);

                    let title = thread.title();
                    let work_dirs = thread.work_dirs().cloned();
                    SerializedActiveThread {
                        session_id: (!is_draft_active).then(|| thread.session_id().0.to_string()),
                        thread_id: active_thread_id,
                        agent_type: active_thread_agent.clone(),
                        title: title.map(|t| t.to_string()),
                        work_dirs: work_dirs.map(|dirs| dirs.serialize()),
                    }
                })
                .or_else(|| {
                    // The active view may be in `Loading` or `LoadError` — for
                    // example, while a restored thread is waiting for a custom
                    // agent to finish registering. Without this fallback, a
                    // stray `serialize()` triggered during that window would
                    // write `session_id=None` and wipe the restored session
                    if is_draft_active {
                        return None;
                    }
                    let conversation_view = self.active_conversation_view()?;
                    let session_id = conversation_view.read(cx).root_session_id.clone()?;
                    let metadata = ThreadMetadataStore::try_global(cx)
                        .and_then(|store| store.read(cx).entry_by_session(&session_id).cloned());
                    Some(SerializedActiveThread {
                        session_id: Some(session_id.0.to_string()),
                        thread_id: active_thread_id,
                        agent_type: active_thread_agent.clone(),
                        title: metadata
                            .as_ref()
                            .and_then(|m| m.title.as_ref())
                            .map(|t| t.to_string()),
                        work_dirs: metadata.map(|m| m.folder_paths().serialize()),
                    })
                })
        };

        let new_draft_thread_id = self
            .draft_thread
            .as_ref()
            .map(|draft| draft.read(cx).thread_id);

        let kvp = KeyValueStore::global(cx);
        self.pending_serialization = Some(cx.background_spawn(async move {
            save_serialized_panel(
                workspace_id,
                SerializedAgentPanel {
                    selected_agent: Some(selected_agent),
                    last_created_entry_kind,
                    last_active_thread,
                    last_active_terminal_id,
                    new_draft_thread_id,
                },
                kvp,
            )
            .await?;
            anyhow::Ok(())
        }));
    }

    pub fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx)).ok();
        cx.spawn(async move |cx| {
            let workspace_id = workspace
                .read_with(cx, |workspace, _| workspace.database_id())
                .ok()
                .flatten();

            let (serialized_panel, global_last_used_agent, global_last_created_entry_kind) = cx
                .background_spawn(async move {
                    match kvp {
                        Some(kvp) => {
                            let panel = workspace_id
                                .and_then(|id| read_serialized_panel(id, &kvp))
                                .or_else(|| read_legacy_serialized_panel(&kvp));
                            let global_agent = read_global_last_used_agent(&kvp);
                            let global_entry_kind = read_global_last_created_entry_kind(&kvp);
                            (panel, global_agent, global_entry_kind)
                        }
                        None => (None, None, None),
                    }
                })
                .await;

            let has_open_project = workspace
                .read_with(cx, |workspace, cx| !workspace.root_paths(cx).is_empty())
                .unwrap_or(false);
            let terminal_id_to_restore = if has_open_project {
                serialized_panel
                    .as_ref()
                    .and_then(|panel| panel.last_active_terminal_id.as_deref())
                    .and_then(|terminal_id| {
                        match TerminalId::from_key_string(terminal_id) {
                            Ok(terminal_id) => Some(terminal_id),
                            Err(error) => {
                                log::warn!("failed to parse last active terminal id: {error}");
                                None
                            }
                        }
                    })
            } else {
                None
            };
            let terminal_to_restore = if let Some(terminal_id) = terminal_id_to_restore {
                match cx.update(|_window, cx| {
                    TerminalThreadMetadataStore::try_global(cx).map(|store| {
                        let reload_task = store.read(cx).reload_task();
                        (store, reload_task)
                    })
                }) {
                    Ok(Some((store, reload_task))) => {
                        reload_task.await;
                        match store
                            .read_with(cx, |store, _cx| store.entry(terminal_id).cloned())
                        {
                            Some(metadata) => Some(metadata),
                            None => {
                                log::info!(
                                    "last active terminal is missing, skipping restoration"
                                );
                                None
                            }
                        }
                    }
                    Ok(None) => {
                        log::warn!("failed to restore active terminal: metadata store missing");
                        None
                    }
                    Err(err) => {
                        log::warn!("failed to access terminal metadata store: {err}");
                        None
                    }
                }
            } else {
                None
            };

            let thread_to_restore = if has_open_project && terminal_to_restore.is_none() {
                if let Some(info) = serialized_panel
                    .as_ref()
                    .and_then(|panel| panel.last_active_thread.as_ref())
                {
                    match cx.update(|_window, cx| {
                        ThreadMetadataStore::try_global(cx).map(|store| {
                            let reload_task = store.read(cx).reload_task();
                            (store, reload_task)
                        })
                    }) {
                        Ok(Some((store, reload_task))) => {
                            reload_task.await;
                            let thread_id = store.read_with(cx, |store, _cx| {
                                let primary = info.thread_id.and_then(|tid| store.entry(tid));
                                let fallback = info.session_id.as_ref().and_then(|sid| {
                                    store.entry_by_session(&acp_v2::SessionId::new(sid.clone()))
                                });
                                primary
                                    .or(fallback)
                                    .filter(|entry| !entry.archived)
                                    .map(|entry| entry.thread_id)
                            });
                            match thread_id {
                                Some(thread_id) => Some((info, thread_id)),
                                None => {
                                    log::info!(
                                        "last active thread is archived or missing, skipping restoration"
                                    );
                                    None
                                }
                            }
                        }
                        Ok(None) => {
                            log::warn!("failed to restore active thread: metadata store missing");
                            None
                        }
                        Err(err) => {
                            log::warn!("failed to access thread metadata store: {err}");
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let panel = workspace.update_in(cx, |workspace, window, cx| {
                let panel = cx.new(|cx| Self::new(workspace, window, cx));

                panel.update(cx, |panel, cx| {
                    let is_via_collab = panel.project.read(cx).is_via_collab();
                    // Collab workspaces only support NativeAgent; clamp any
                    // non-native choice so `set_active` can't bypass the
                    // collab guard in `external_thread`.
                    let clamp = |agent: Agent| {
                        if is_via_collab && !agent.is_native() {
                            Agent::NativeAgent
                        } else {
                            agent
                        }
                    };
                    let global_fallback =
                        global_last_used_agent.filter(|agent| !is_via_collab || agent.is_native());

                    if let Some(serialized_panel) = &serialized_panel {
                        panel.last_created_entry_kind = serialized_panel.last_created_entry_kind;
                    } else if let Some(entry_kind) = global_last_created_entry_kind {
                        panel.last_created_entry_kind = entry_kind;
                    }

                    // The thread being restored may have been bound to an
                    // agent different from the panel's last selected one
                    // (e.g. a draft created while a different agent was
                    // active). When restoring a thread, prefer its agent
                    // so the draft survives reload bound to the right
                    // backend; otherwise fall back to the serialized
                    // selection, then the global last-used agent.
                    // Keep a session's agent so users can resume it after reinstalling the agent.
                    let restored_thread_agent = thread_to_restore.as_ref().and_then(|(info, _)| {
                        let agent = clamp(info.agent_type.clone());
                        (info.session_id.is_some() || panel.should_restore_agent(&agent, cx))
                            .then_some(agent)
                    });
                    let initial_agent = restored_thread_agent.or_else(|| {
                        serialized_panel
                            .as_ref()
                            .and_then(|p| p.selected_agent.clone())
                            .map(clamp)
                            .filter(|agent| panel.should_restore_agent(agent, cx))
                            .or_else(|| {
                                global_fallback
                                    .filter(|agent| panel.should_restore_agent(agent, cx))
                            })
                    });
                    if let Some(agent) = initial_agent {
                        panel.selected_agent = agent;
                    }

                    if let Some(metadata) = terminal_to_restore {
                        panel.restore_terminal_for_panel_load(
                            metadata,
                            false,
                            AgentThreadSource::AgentPanel,
                            Some(workspace),
                            window,
                            cx,
                        );
                    } else if let Some((info, thread_id)) = thread_to_restore {
                        let agent = panel.selected_agent.clone();
                        panel.load_agent_thread(
                            agent,
                            thread_id,
                            info.work_dirs.as_ref().map(PathList::deserialize),
                            info.title.clone().map(Into::into),
                            false,
                            AgentThreadSource::AgentPanel,
                            window,
                            cx,
                        );
                    }
                    if let Some(new_draft_thread_id) = serialized_panel
                        .as_ref()
                        .and_then(|p| p.new_draft_thread_id)
                    {
                        panel.restore_new_draft(new_draft_thread_id, window, cx);
                    }
                    cx.notify();
                });

                panel
            })?;

            Ok(panel)
        })
    }

    pub(crate) fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        ThreadFamilies::register_panel(cx.weak_entity(), window.window_handle(), cx);
        let fs = workspace.app_state().fs.clone();
        let user_store = workspace.app_state().user_store.clone();
        let project = workspace.project();
        let language_registry = project.read(cx).languages().clone();
        let client = workspace.client().clone();
        let workspace_id = workspace.database_id();
        let workspace = workspace.weak_handle();

        let context_server_registry =
            cx.new(|cx| ContextServerRegistry::new(project.read(cx).context_server_store(), cx));

        let thread_store = ThreadStore::global(cx);

        let base_view = BaseView::Uninitialized;

        let weak_panel = cx.entity().downgrade();
        let onboarding = cx.new(|cx| {
            AgentPanelOnboarding::new(
                user_store.clone(),
                client,
                move |_window, cx| {
                    weak_panel
                        .update(cx, |panel, cx| {
                            panel.dismiss_ai_onboarding(cx);
                        })
                        .ok();
                },
                cx,
            )
        });

        // Subscribe to extension events to sync agent servers when extensions change
        let extension_subscription = ExtensionStore::try_global(cx).map(|store| {
            cx.subscribe(&store, |this, _source, event, cx| match event {
                extension_host::Event::ExtensionUninstalled(id) => {
                    this.migrate_agent_server_from_extensions(id.clone(), cx);
                }
                _ => {}
            })
        });

        let connection_store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
        let _project_subscription =
            cx.subscribe(&project, |this, _project, event, cx| match event {
                project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreeOrderChanged
                | project::Event::WorktreePathsChanged { .. } => {
                    this.ensure_native_agent_connection(cx);
                    this.update_thread_work_dirs(cx);
                    this.persist_all_terminal_metadata(cx);
                    cx.notify();
                }
                _ => {}
            });

        let _thread_metadata_store_subscription = cx.subscribe(
            &ThreadMetadataStore::global(cx),
            |this, _store, event, cx| {
                let ThreadMetadataStoreEvent::ThreadArchived(thread_id) = event;
                if this.remove_retained_thread(thread_id).is_some() {
                    cx.notify();
                }
            },
        );

        let _settings_subscription = cx.observe_global::<SettingsStore>(|this, cx| {
            this.cleanup_retained_threads(cx);
            this.has_project_default = agent_pools::project_default(&this.project, cx).is_some();
            cx.notify();
        });

        let agent_server_store = project.read(cx).agent_server_store().clone();
        let _agent_servers_subscription = cx.subscribe_in(
            &agent_server_store,
            window,
            |this, _, _: &AgentServersUpdated, window, cx| {
                this.apply_late_project_default(window, cx);
                cx.notify();
            },
        );
        let has_project_default = agent_pools::project_default(&project, cx).is_some();

        cx.on_release(|this, cx| {
            this.dismiss_all_terminal_notifications(cx);
        })
        .detach();

        let panel = Self {
            workspace_id,
            base_view,
            last_created_entry_kind: AgentPanelEntryKind::Thread,
            workspace,
            user_store,
            project: project.clone(),
            fs: fs.clone(),
            language_registry,
            connection_store,
            focus_handle: cx.focus_handle(),
            context_server_registry,
            draft_thread: None,
            persist_selected_agent_task: Task::ready(()),
            retained_threads: HashMap::default(),
            terminals: HashMap::default(),
            pending_terminal_spawn: None,
            #[cfg(test)]
            test_terminal_spawn_gate: None,
            new_thread_menu_handle: PopoverMenuHandle::default(),
            agent_panel_menu_handle: PopoverMenuHandle::default(),

            _extension_subscription: extension_subscription,
            _project_subscription,
            zoomed: false,
            pending_serialization: None,
            new_user_onboarding: onboarding,
            thread_store,
            selected_agent: Agent::default(),
            selected_pool: None,
            has_taken_over_choice: false,
            has_project_default,
            open_question: None,
            account_switches: HashMap::default(),
            _repick_subscription: None,
            _thread_view_subscription: None,
            _active_thread_focus_subscription: None,
            new_user_onboarding_upsell_dismissed: AtomicBool::new(OnboardingUpsell::dismissed(cx)),
            _base_view_observation: None,
            _draft_editor_observation: None,
            _active_draft_reclaim_observation: None,
            _thread_metadata_store_subscription,
            _settings_subscription,
            _agent_servers_subscription,
            retained_thread_subscriptions: HashMap::default(),
            last_context_source: None,
            is_active: false,
        };

        panel.ensure_native_agent_connection(cx);
        panel
    }

    pub fn toggle_focus(
        workspace: &mut Workspace,
        _: &ToggleFocus,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            workspace.toggle_panel_focus::<Self>(window, cx);
        }
    }

    pub fn focus(
        workspace: &mut Workspace,
        _: &FocusAgent,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            workspace.focus_panel::<Self>(window, cx);
        }
    }

    pub fn toggle(
        workspace: &mut Workspace,
        _: &Toggle,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            if !workspace.toggle_panel_focus::<Self>(window, cx) {
                workspace.close_panel::<Self>(window, cx);
            }
        }
    }

    pub fn thread_store(&self) -> &Entity<ThreadStore> {
        &self.thread_store
    }

    pub fn connection_store(&self) -> &Entity<AgentConnectionStore> {
        &self.connection_store
    }

    pub fn selected_agent(&self, cx: &App) -> Agent {
        if self.project.read(cx).is_via_collab() {
            Agent::NativeAgent
        } else {
            self.selected_agent.clone()
        }
    }

    /// What the next new thread starts from.
    pub(crate) fn selected_choice(&self, cx: &App) -> AgentChoice {
        let agent = self.selected_agent(cx);
        match &self.selected_pool {
            Some(pool)
                if pool.account == agent.id()
                    && !agent_pools::accounts(&pool.name, &self.project, cx).is_empty() =>
            {
                AgentChoice::Pool(pool.name.clone())
            }
            _ => AgentChoice::Agent(agent),
        }
    }

    /// Selects what new threads of this project start from. Returns whether the project has a
    /// default that can be used.
    fn select_project_default(&mut self, cx: &mut Context<Self>) -> bool {
        if std::mem::take(&mut self.has_taken_over_choice) {
            return false;
        }
        let Some(choice) = agent_pools::project_default(&self.project, cx) else {
            return false;
        };
        self.select_choice(choice, PickReason::ProjectDefault, cx)
    }

    /// Returns false for a pool without any account in this project, and changes nothing then.
    fn select_choice(&mut self, choice: AgentChoice, reason: PickReason, cx: &App) -> bool {
        self.has_taken_over_choice = false;
        match choice {
            AgentChoice::Agent(agent) => {
                self.selected_agent = agent;
                self.selected_pool = None;
            }
            AgentChoice::Pool(name) => {
                let accounts = agent_pools::accounts(&name, &self.project, cx);
                let Some(account) = accounts.into_iter().next() else {
                    return false;
                };
                self.selected_agent = account.clone().into();
                self.selected_pool = Some(SelectedPool {
                    name,
                    account,
                    reason,
                });
            }
        }
        true
    }

    /// The agents of a remote project are only known a while after it was opened, and its default
    /// can't be used before.
    fn apply_late_project_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default = agent_pools::project_default(&self.project, cx);
        let had_default = std::mem::replace(&mut self.has_project_default, default.is_some());
        if !had_default && let Some(default) = default {
            self.apply_to_empty_draft(default, window, cx);
        }
    }

    /// Moves the draft on screen to the project's default, unless it has content.
    fn apply_to_empty_draft(
        &mut self,
        choice: AgentChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.active_conversation_view().cloned() else {
            return;
        };
        if !self.is_empty_draft(&draft, cx)
            || self.choice_of(&draft, cx) == choice
            || !self.select_choice(choice, PickReason::ProjectDefault, cx)
        {
            return;
        }
        let (agent, pick) = self.agent_for_new_thread(cx);
        let thread_id = draft.read(cx).thread_id;
        self.save_empty_draft_pick(thread_id, pick, window, cx);
        self.rebuild_draft_on(agent, &draft, window, cx);
    }

    /// What the draft of a new thread asks. Doesn't read the draft's view, which is being drawn.
    pub(crate) fn default_question(
        &self,
        thread_id: ThreadId,
        agent: AgentId,
        is_empty: bool,
        cx: &App,
    ) -> Option<DefaultQuestion> {
        if !agent_pools::can_have_default(&self.project, cx) {
            return None;
        }
        let question = self
            .open_question
            .as_ref()
            .filter(|question| question.thread_id == thread_id);
        let is_change = question.is_some_and(|question| question.is_change);
        let default = agent_pools::project_default(&self.project, cx);
        if !is_change && (default.is_some() || !is_empty) {
            return None;
        }
        let can_cancel = is_change && default.is_some();
        let choices = AgentChoice::all(&self.project, cx);
        let selected = question
            .and_then(|question| question.answer.clone())
            .filter(|answer| choices.contains(answer))
            .or(default)
            .unwrap_or_else(|| {
                AgentChoice::of_thread(thread_id, Agent::from(agent), &self.project, cx)
            });
        let project_name = self
            .project
            .read(cx)
            .project_group_key(cx)
            .display_name(&Default::default());
        Some(DefaultQuestion {
            project_name,
            choices: choices
                .into_iter()
                .map(|choice| {
                    let label = choice.label(&self.project, cx);
                    (choice, label)
                })
                .collect(),
            selected,
            can_cancel,
        })
    }

    pub(crate) fn select_project_default_answer(
        &mut self,
        thread_id: ThreadId,
        answer: AgentChoice,
        cx: &mut Context<Self>,
    ) {
        let is_change = self
            .open_question
            .as_ref()
            .is_some_and(|question| question.thread_id == thread_id && question.is_change);
        self.open_question = Some(OpenQuestion {
            thread_id,
            answer: Some(answer),
            is_change,
        });
        cx.notify();
    }

    pub(crate) fn save_project_default(
        &mut self,
        choice: AgentChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = agent_pools::save_project_default(&choice, &self.project, self.fs.clone(), cx);
        cx.background_spawn(async move { saved.await? })
            .detach_and_notify_err(self.workspace.clone(), window, cx);
        self.open_question = None;
        self.apply_to_empty_draft(choice, window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_project_default_change(&mut self, cx: &mut Context<Self>) {
        self.open_question = None;
        cx.notify();
    }

    pub fn change_project_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_new_thread(true, AgentThreadSource::AgentPanel, window, cx);
        self.open_question = self.active_thread_id(cx).map(|thread_id| OpenQuestion {
            thread_id,
            answer: None,
            is_change: true,
        });
        cx.notify();
    }

    fn choice_of(&self, conversation_view: &Entity<ConversationView>, cx: &App) -> AgentChoice {
        let conversation_view = conversation_view.read(cx);
        AgentChoice::of_thread(
            conversation_view.thread_id,
            conversation_view.agent_key().clone(),
            &self.project,
            cx,
        )
    }

    /// The agent for a new thread, with the pick that chose it when a pool is selected.
    fn agent_for_new_thread(&mut self, cx: &mut Context<Self>) -> (Agent, Option<PoolPick>) {
        let pool = match self.selected_choice(cx) {
            AgentChoice::Agent(agent) => return (agent, None),
            AgentChoice::Pool(pool) => pool,
        };
        let reason = self
            .selected_pool
            .as_ref()
            .map_or(PickReason::Selected, |pool| pool.reason);
        match self.pick_for_new_thread(pool, reason, cx) {
            Some((agent, pick)) => (agent, Some(pick)),
            None => (self.selected_agent(cx), None),
        }
    }

    fn pick_for_new_thread(
        &mut self,
        pool: SharedString,
        reason: PickReason,
        cx: &mut Context<Self>,
    ) -> Option<(Agent, PoolPick)> {
        let pick = agent_pools::pick_account(&pool, &self.project, cx)?;
        self.selected_pool = Some(SelectedPool {
            name: pool.clone(),
            account: pick.account.clone(),
            reason,
        });
        let agent = Agent::from(pick.account.clone());
        if self.selected_agent != agent {
            self.selected_agent = agent.clone();
            self.serialize(cx);
        }
        Some((agent, pick.into_record(pool, reason)))
    }

    /// Saves the pick of a draft without content, which is repeated when newer usage is known.
    fn save_empty_draft_pick(
        &mut self,
        thread_id: ThreadId,
        pick: Option<PoolPick>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pool = pick.as_ref().map(|pick| pick.pool.clone());
        self.save_pool_pick(thread_id, pick, cx);
        if let Some(pool) = pool {
            self.repick_after_refresh(thread_id, &pool, window, cx);
        }
    }

    /// Reads the usage of the project's external agents whose last read is older than `max_age`.
    pub(crate) fn refresh_usage(&self, max_age: Duration, cx: &mut App) {
        refresh_account_usage(
            external_agents(&self.project, cx),
            &self.project,
            max_age,
            &self.connection_store,
            &self.fs,
            &self.thread_store,
            cx,
        );
    }

    /// Shows a new thread on this account, which offers the sign-in that it needs.
    pub(crate) fn sign_in_to(
        &mut self,
        account: AgentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    if let Some(panel) = workspace.focus_panel::<Self>(window, cx) {
                        panel.update(cx, |panel, cx| {
                            let action = NewExternalAgentThread { agent: account };
                            panel.new_external_agent_thread(&action, window, cx)
                        });
                    }
                })
                .log_err();
        });
    }

    /// Reads the usage of the pool's accounts that weren't read recently.
    fn refresh_pool(&self, pool: &str, cx: &mut App) -> Vec<AccountKey> {
        let accounts = agent_pools::accounts(pool, &self.project, cx);
        let keys = accounts
            .iter()
            .map(|account| AccountKey::new(account.clone(), &self.project, cx))
            .collect();
        refresh_account_usage(
            accounts,
            &self.project,
            account_usage::REFRESH_INTERVAL,
            &self.connection_store,
            &self.fs,
            &self.thread_store,
            cx,
        );
        keys
    }

    fn repick_after_refresh(
        &mut self,
        thread_id: ThreadId,
        pool: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(usage_store) = AccountUsageStore::try_global(cx) else {
            return;
        };
        let keys = self.refresh_pool(pool, cx);
        let is_refreshing = move |usage_store: &Entity<AccountUsageStore>, cx: &App| {
            keys.iter()
                .any(|key| usage_store.read(cx).is_refreshing(key))
        };
        self._repick_subscription = is_refreshing(&usage_store, cx).then(|| {
            cx.observe_in(
                &usage_store,
                window,
                move |this, usage_store, window, cx| {
                    if !is_refreshing(&usage_store, cx) {
                        this._repick_subscription = None;
                        this.repick_empty_draft(thread_id, window, cx);
                    }
                },
            )
        });
    }

    /// Moves a draft without content to the account that its pool would pick now.
    fn repick_empty_draft(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.open_view(thread_id, cx).cloned() else {
            return;
        };
        let store = ThreadMetadataStore::global(cx).read(cx);
        let Some(old_pick) = store.pool_pick(thread_id).cloned() else {
            return;
        };
        if !self.is_empty_draft(&draft, cx) {
            return;
        }
        let Some(pick) = agent_pools::pick_account(&old_pick.pool, &self.project, cx) else {
            return;
        };
        // The user may be busy with the error or the sign-in that is shown there.
        let has_failed = matches!(draft.read(cx).start_result(), Some(Err(_)));
        if draft.read(cx).is_signing_in() || (has_failed && pick.blocked.is_some()) {
            return;
        }
        let agent = Agent::from(pick.account.clone());
        let pick = pick.into_record(old_pick.pool, old_pick.reason);
        self.save_pool_pick(thread_id, Some(pick), cx);
        self.rebuild_draft_on(agent, &draft, window, cx);
    }

    /// Replaces the view of a draft without content, when it runs on another agent.
    fn rebuild_draft_on(
        &mut self,
        agent: Agent,
        draft: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *draft.read(cx).agent_key() == agent {
            return;
        }
        let thread_id = draft.read(cx).thread_id;
        let work_dirs = self.work_dirs_of(draft, cx);
        let new_draft = self.build_conversation_view(
            agent,
            None,
            thread_id,
            None,
            work_dirs,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.replace_draft_view(draft.entity_id(), new_draft, window, cx);
    }

    /// Starts a new thread on another account of its pool, when its own one didn't start. The
    /// failed account was set aside by then, so this ends when no account is left.
    fn move_failed_start(
        &mut self,
        failed: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = failed.read(cx).thread_id;
        if self.open_view(thread_id, cx) != Some(failed) {
            return;
        }
        let store = ThreadMetadataStore::global(cx).read(cx);
        let Some(old_pick) = store.pool_pick(thread_id).cloned() else {
            return;
        };
        let Some(pick) = agent_pools::pick_account(&old_pick.pool, &self.project, cx)
            .filter(|pick| pick.blocked.is_none() && pick.account != old_pick.account)
        else {
            return;
        };
        let Some(unstarted) = failed.update(cx, |failed, _| failed.take_unstarted()) else {
            return;
        };

        let will_run = matches!(
            unstarted.content,
            Some(AgentInitialContent::ContentBlock {
                auto_submit: true,
                ..
            })
        );
        let account = AccountKey::new(pick.account.clone(), &self.project, cx);
        let new_view = self.build_conversation_view(
            pick.account.clone().into(),
            None,
            thread_id,
            None,
            unstarted.work_dirs,
            unstarted.title,
            unstarted.content,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        new_view.update(cx, |view, cx| {
            for selection in unstarted.selections {
                view.insert_selection(selection, window, cx);
            }
        });
        let pick = pick.into_record(old_pick.pool, old_pick.reason);
        self.save_pool_pick(thread_id, Some(pick), cx);
        if will_run {
            Place::reserve(account, cx).hold_until_first_turn(&new_view, cx);
        }
        self.replace_draft_view(failed.entity_id(), new_view, window, cx);
    }

    /// Usage that was read long ago says little about which account is the best one now.
    fn repick_old_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.active_conversation_view() else {
            return;
        };
        let thread_id = draft.read(cx).thread_id;
        let store = ThreadMetadataStore::global(cx).read(cx);
        let Some(pool) = store
            .pool_pick(thread_id)
            .filter(|pick| Utc::now() - pick.picked_at > MAX_PICK_AGE)
            .map(|pick| pick.pool.clone())
        else {
            return;
        };
        if self.is_empty_draft(draft, cx) {
            self.repick_empty_draft(thread_id, window, cx);
            self.repick_after_refresh(thread_id, &pool, window, cx);
        }
    }

    fn is_empty_draft(&self, view: &Entity<ConversationView>, cx: &App) -> bool {
        let conversation = view.read(cx);
        let thread_id = conversation.thread_id;
        let is_draft = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .is_none_or(|metadata| metadata.is_draft());
        // The content of a restored draft isn't in its view before the agent is connected.
        let has_unread_content = conversation.root_thread_view().is_none()
            && crate::draft_prompt_store::read(thread_id, cx)
                .is_some_and(|blocks| !blocks.is_empty());
        is_draft && !has_unread_content && !self.draft_has_content(view, cx)
    }

    fn open_view(&self, thread_id: ThreadId, cx: &App) -> Option<&Entity<ConversationView>> {
        self.conversation_view_for_id(&thread_id, cx).or_else(|| {
            self.draft_thread
                .as_ref()
                .filter(|draft| draft.read(cx).thread_id == thread_id)
        })
    }

    fn work_dirs_of(&self, view: &Entity<ConversationView>, cx: &App) -> Option<PathList> {
        view.read(cx).root_thread(cx)?.read(cx).work_dirs().cloned()
    }

    /// Puts a new view of the same draft where the old one is, on screen or not. Returns whether
    /// the old one was still there.
    fn replace_draft_view(
        &mut self,
        old_view: EntityId,
        new_view: Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let thread_id = new_view.read(cx).thread_id;
        let is_old = |view: &Entity<ConversationView>| view.entity_id() == old_view;
        let is_new_draft = self.draft_thread.as_ref().is_some_and(is_old);
        let is_retained = self.retained_threads.get(&thread_id).is_some_and(is_old);
        let old_active_view = self
            .active_conversation_view()
            .filter(|view| is_old(view))
            .cloned();
        if !is_new_draft && !is_retained && old_active_view.is_none() {
            return false;
        }

        self.track_conversation_view(&new_view, window, cx);
        if is_new_draft {
            self.draft_thread = Some(new_view.clone());
            self.observe_draft_editor(&new_view, cx);
        }
        if is_retained {
            self.insert_retained_thread(thread_id, new_view.clone(), cx);
        }
        if let Some(old_active_view) = old_active_view {
            let had_focus = old_active_view
                .focus_handle(cx)
                .contains_focused(window, cx);
            // Activating the new view must not retain the old one.
            self.base_view = BaseView::Uninitialized;
            self.set_base_view(
                BaseView::AgentThread {
                    conversation_view: new_view,
                },
                had_focus,
                window,
                cx,
            );
        } else {
            cx.emit(AgentPanelEvent::EntryChanged);
        }
        cx.notify();
        true
    }

    /// Sends a draft from another account of its pool. Until that one is ready, the draft stays
    /// as it is, so that a failure loses nothing.
    pub(crate) fn switch_draft_account(
        &mut self,
        draft: &Entity<ThreadView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (thread_id, old_account) = {
            let draft = draft.read(cx);
            (draft.root_thread_id, draft.agent_id.clone())
        };
        let old_pick = ThreadMetadataStore::global(cx)
            .read(cx)
            .pool_pick(thread_id)
            .cloned();
        let pick = old_pick.and_then(|old_pick| {
            let pick = agent_pools::pick_account(&old_pick.pool, &self.project, cx)?;
            Some((pick, old_pick))
        });
        let old_view = self
            .open_view(thread_id, cx)
            .filter(|view| view.read(cx).root_thread_view().as_ref() == Some(draft))
            .map(|view| view.entity_id());
        let (pick, old_view) = match (pick, old_view) {
            // The callout of the draft says when an account is usable again.
            (Some((pick, _)), _) if pick.blocked.is_some() => {
                draft.update(cx, |draft, cx| draft.set_switching_account(false, cx));
                return;
            }
            (Some((pick, old_pick)), Some(old_view)) if pick.account != old_account => {
                (pick.into_record(old_pick.pool, old_pick.reason), old_view)
            }
            // The limit has passed, or the pool is gone.
            _ => {
                draft.update(cx, |draft, cx| {
                    draft.set_switching_account(false, cx);
                    draft.send(window, cx);
                });
                return;
            }
        };

        let draft = draft.downgrade();
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut pick = pick;
            let mut tried = vec![old_account.clone()];
            let (new_account, moved) = loop {
                let account = pick.account.clone();
                let moved =
                    Self::start_draft_on(&this, &draft, thread_id, account.clone(), cx).await;
                tried.push(account.clone());
                let next = moved.is_err().then(|| {
                    this.read_with(cx, |this, cx| {
                        agent_pools::pick_account(&pick.pool, &this.project, cx)
                    })
                    .log_err()
                    .flatten()
                    .filter(|next| next.blocked.is_none() && !tried.contains(&next.account))
                });
                match next.flatten() {
                    Some(next) => pick = next.into_record(pick.pool, pick.reason),
                    None => break (account, moved),
                }
            };
            this.update_in(cx, |this, window, cx| {
                // This is the task itself, which must not be cancelled before it ends.
                if let Some(task) = this.account_switches.remove(&thread_id) {
                    task.detach();
                }
                let old_name = agent_pools::account_name(&old_account, &this.project, cx);
                let new_name = agent_pools::account_name(&new_account, &this.project, cx);
                let (new_view, new_draft, options) = match moved {
                    Ok(moved) => moved,
                    Err(error) => {
                        draft
                            .update(cx, |draft, cx| {
                                draft.set_switching_account(false, cx);
                                draft.handle_thread_error(
                                    anyhow!(
                                        "{old_name} is at its limit, and {new_name} can't be \
                                         used: {error:#}. Nothing was sent."
                                    ),
                                    cx,
                                );
                            })
                            .log_err();
                        return;
                    }
                };
                this.save_pool_pick(thread_id, Some(pick), cx);
                if !this.replace_draft_view(old_view, new_view, window, cx) {
                    return;
                }
                if let Err(error) = options {
                    new_draft.update(cx, |draft, cx| {
                        draft.handle_thread_error(
                            anyhow!(
                                "{old_name} is at its limit, so this draft moved to {new_name}. \
                                 It wasn't sent, because {error:#}. Check the settings below the \
                                 message, then send it again."
                            ),
                            cx,
                        );
                    });
                    return;
                }
                new_draft.update(cx, |draft, cx| draft.send(window, cx));
                this.show_account_switch(&old_name, &new_name, cx);
            })
            .log_err();
        });
        self.account_switches.insert(thread_id, task);
    }

    /// Prepares a draft's content on another account, without showing it. The last result tells
    /// whether the options that the user saw are set there too.
    async fn start_draft_on(
        this: &WeakEntity<Self>,
        draft: &WeakEntity<ThreadView>,
        thread_id: ThreadId,
        account: AgentId,
        cx: &mut AsyncWindowContext,
    ) -> Result<(Entity<ConversationView>, Entity<ThreadView>, Result<()>)> {
        let blocks = draft.update(cx, |draft, cx| {
            draft
                .message_editor
                .update(cx, |editor, cx| editor.draft_contents(cx))
        })?;
        let blocks = blocks.await?;
        cx.update(|_, cx| crate::draft_prompt_store::write(thread_id, &blocks, cx))?
            .await?;

        let (new_view, mut changes, _observation) = this.update_in(cx, |this, window, cx| {
            let draft = draft.upgrade().context("the draft was closed")?;
            let draft = draft.read(cx);
            let content = draft.initial_content(blocks);
            let thread = draft.thread.read(cx);
            let (work_dirs, title) = (thread.work_dirs().cloned(), thread.title());
            let new_view = this.build_conversation_view(
                account.clone().into(),
                None,
                thread_id,
                None,
                work_dirs,
                title,
                Some(content),
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            let (sender, changes) = futures::channel::mpsc::unbounded();
            let observation = cx.observe(&new_view, move |_, _, _| {
                sender.unbounded_send(()).log_err();
            });
            anyhow::Ok((new_view, changes, observation))
        })??;
        let executor = cx.background_executor().clone();
        let started = async {
            loop {
                if let Some(result) = new_view.read_with(cx, |view, _| view.start_result()) {
                    return result;
                }
                changes.next().await.context("the panel was closed")?;
            }
        }
        .with_timeout(ACCOUNT_SWITCH_TIMEOUT, &executor)
        .await;
        let new_draft = match started {
            Ok(started) => started?,
            Err(_) => {
                let error = format!(
                    "it didn't start within {} seconds",
                    ACCOUNT_SWITCH_TIMEOUT.as_secs()
                );
                this.update(cx, |this, cx| {
                    if let Some(store) = AccountUsageStore::try_global(cx) {
                        let key = AccountKey::new(account, &this.project, cx);
                        store.update(cx, |store, cx| store.failed_to_start(&key, &error, cx));
                    }
                })?;
                return Err(anyhow!(error));
            }
        };

        let options = cx.update(|_, cx| {
            let wanted = draft.upgrade()?.read(cx).session_options(cx)?;
            Some((
                wanted.config_options(),
                new_draft.read(cx).session_options(cx),
            ))
        })?;
        let options = match options {
            None => Ok(()),
            Some((wanted, offered)) => carry_options(&wanted, offered, cx)
                .with_timeout(ACCOUNT_SWITCH_TIMEOUT, &executor)
                .await
                .unwrap_or_else(|_| Err(anyhow!("its settings couldn't be copied in time"))),
        };
        Ok((new_view, new_draft, options))
    }

    fn show_account_switch(&self, old_name: &str, new_name: &str, cx: &mut App) {
        let message = format!("{old_name} is at its limit, so {new_name} got this message.");
        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            struct AccountSwitchToast;
            workspace
                .update(cx, |workspace, cx| {
                    let id =
                        workspace::notifications::NotificationId::unique::<AccountSwitchToast>();
                    workspace.show_toast(workspace::Toast::new(id, message).autohide(), cx);
                })
                .log_err();
        });
    }

    pub(crate) fn save_pool_pick(&self, thread_id: ThreadId, pick: Option<PoolPick>, cx: &mut App) {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.set_pool_pick(thread_id, pick, cx);
        });
    }

    /// Makes an empty draft follow the selected choice without rebuilding it. Returns whether
    /// that worked, which needs the choice to lead to the agent that the draft already has.
    fn retarget_empty_draft(
        &mut self,
        draft: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (agent, pick) = self.agent_for_new_thread(cx);
        let draft = draft.read(cx);
        if *draft.agent_key() != agent {
            return false;
        }
        self.save_empty_draft_pick(draft.thread_id, pick, window, cx);
        true
    }

    fn should_restore_agent(&self, agent: &Agent, cx: &App) -> bool {
        let Agent::Custom { id } = agent else {
            return true;
        };

        // Local settings do not list remote agents, and the remote list may not have loaded yet.
        self.project.read(cx).is_via_remote_server()
            || AllAgentServersSettings::get_global(cx).contains_key(id.0.as_ref())
    }

    fn restorable_agent_selection(&self, cx: &App) -> Agent {
        let agent = self.selected_agent(cx);
        if self.should_restore_agent(&agent, cx) {
            agent
        } else {
            Agent::NativeAgent
        }
    }

    pub fn open_thread(
        &mut self,
        session_id: acp_v2::SessionId,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Share links / clipboard imports enter with only a session id. If
        // this machine already has a metadata row for the session, route
        // through the normal thread-id path.
        let existing_thread = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry_by_session(&session_id)
                .map(|metadata| (metadata.thread_id, metadata.agent_id.clone()))
        });
        if let Some((thread_id, agent_id)) = existing_thread {
            self.load_agent_thread(
                agent_id.into(),
                thread_id,
                work_dirs,
                title,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        } else {
            // TODO(legacy-session-id): seed metadata for share links and clipboard imports
            // so they can use the normal thread ID path.
            self.open_existing_session(
                crate::Agent::NativeAgent,
                ExistingSession::ById(session_id),
                work_dirs,
                title,
                window,
                cx,
            );
        }
    }

    fn open_existing_session(
        &mut self,
        agent: Agent,
        session: ExistingSession,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.create_agent_thread_inner(
            agent,
            None,
            None,
            Some(session),
            work_dirs,
            title,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_base_view(thread.into(), true, window, cx);
    }

    pub(crate) fn context_server_registry(&self) -> &Entity<ContextServerRegistry> {
        &self.context_server_registry
    }

    pub fn is_visible(workspace: &Entity<Workspace>, cx: &App) -> bool {
        let workspace_read = workspace.read(cx);

        workspace_read
            .panel::<AgentPanel>(cx)
            .map(|panel| {
                let panel_id = Entity::entity_id(&panel);

                workspace_read.all_docks().iter().any(|dock| {
                    dock.read(cx)
                        .visible_panel()
                        .is_some_and(|visible_panel| visible_panel.panel_id() == panel_id)
                })
            })
            .unwrap_or(false)
    }

    /// Clear the active view, retaining any running thread in the background.
    pub fn clear_base_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let old_view = std::mem::replace(&mut self.base_view, BaseView::Uninitialized);
        self.retain_running_thread(old_view, cx);
        self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        self.serialize(cx);
        cx.emit(AgentPanelEvent::ActiveViewChanged);
        cx.notify();
    }

    pub fn new_thread(&mut self, _action: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_open_project(cx) {
            return;
        }

        self.new_thread_with_workspace(None, window, cx);
    }

    fn new_thread_with_workspace(
        &mut self,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.should_create_terminal_for_new_entry(cx) {
            self.new_terminal(workspace, AgentThreadSource::AgentPanel, window, cx);
        } else {
            self.activate_new_thread(true, AgentThreadSource::AgentPanel, window, cx);
        }
    }

    pub fn activate_new_thread(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }
        self.select_project_default(cx);
        self.activate_selected_thread(focus, source, window, cx);
    }

    /// What `activate_new_thread` or its counterpart for terminals would start now.
    pub(crate) fn next_entry(&self, cx: &App) -> NewEntry {
        if self.should_create_terminal_for_new_entry(cx) {
            return NewEntry::Terminal;
        }
        let default =
            agent_pools::project_default(&self.project, cx).filter(|_| !self.has_taken_over_choice);
        NewEntry::Thread(default.unwrap_or_else(|| self.selected_choice(cx)))
    }

    /// Makes the panel of a worktree that is created next open with a thread and not a terminal.
    pub fn prefer_threads(&mut self, cx: &mut Context<Self>) {
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Thread, cx);
    }

    pub(crate) fn refresh_old_usage(this: &Entity<Self>, cx: &mut App) {
        let panel = this.read(cx);
        let project = panel.project.clone();
        let connection_store = panel.connection_store.clone();
        let fs = panel.fs.clone();
        let thread_store = panel.thread_store.clone();
        refresh_account_usage(
            external_agents(&project, cx),
            &project,
            account_usage::REFRESH_INTERVAL,
            &connection_store,
            &fs,
            &thread_store,
            cx,
        );
    }

    /// Starts a new thread from a choice that was made for this thread only.
    pub fn new_thread_from(
        &mut self,
        choice: AgentChoice,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }
        if let AgentChoice::Pool(pool) = &choice
            && agent_pools::accounts(pool, &self.project, cx).is_empty()
        {
            self.show_empty_pool_error(pool, cx);
            return;
        }
        if self.select_choice(choice, PickReason::Selected, cx) {
            self.activate_selected_thread(true, source, window, cx);
        }
    }

    fn activate_selected_thread(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Thread, cx);

        if let Some(draft) = self.draft_thread.clone() {
            self.reset_empty_thread_only_draft(&draft, cx);
        }

        // If the user is viewing a *parked* draft and the ephemeral
        // new-draft slot is occupied, pressing `+` should just focus the
        // ephemeral draft — not park it and create yet another empty one.
        // This matches the mental model of `+` as "go to my new-thread
        // slot". The parked draft will be put back into `retained_threads`
        // by `set_base_view`'s `retain_running_thread` call.
        if let Some(draft) = self.draft_thread.clone()
            && self.active_thread_is_draft(cx)
            && !self.active_view_is_new_draft(cx)
            && self.choice_of(&draft, cx) == self.selected_choice(cx)
        {
            self.set_base_view(
                BaseView::AgentThread {
                    conversation_view: draft,
                },
                focus,
                window,
                cx,
            );
            return;
        }

        if let Some(draft) = self.draft_thread.clone() {
            if self.draft_has_content(&draft, cx) {
                let draft_id = draft.read(cx).thread_id;
                self.draft_thread = None;
                self._draft_editor_observation = None;
                self.insert_retained_thread(draft_id, draft, cx);
            } else if self.choice_of(&draft, cx) != self.selected_choice(cx)
                && !self.retarget_empty_draft(&draft, window, cx)
            {
                let old_draft_id = draft.read(cx).thread_id;
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.delete(old_draft_id, cx);
                });
                self.draft_thread = None;
                self._draft_editor_observation = None;
            }
        }
        self.show_draft(focus, source, window, cx);
    }

    /// An empty draft holds nothing worth keeping thread-only, and a new thread
    /// should start on the defaults.
    fn reset_empty_thread_only_draft(
        &self,
        draft: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if !self.draft_has_content(draft, cx)
            && let Some(thread) = draft.read(cx).as_native_thread(cx)
        {
            thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
        }
    }

    fn draft_has_content(&self, draft: &Entity<ConversationView>, cx: &App) -> bool {
        let cv = draft.read(cx);
        if cv.has_pending_selections() || cv.has_saved_input() {
            return true;
        }
        if let Some(thread_view) = cv.active_thread() {
            let text = thread_view.read(cx).message_editor.read(cx).text(cx);
            if !text.trim().is_empty() {
                return true;
            }
        }
        if let Some(acp_thread) = cv.root_thread(cx) {
            let thread = acp_thread.read(cx);
            if !thread.is_draft_thread() {
                return true;
            }
            if thread
                .draft_prompt()
                .is_some_and(|blocks| !blocks.is_empty())
            {
                return true;
            }
        }
        false
    }

    /// Reattaches the panel's new-draft slot to the persisted `thread_id`,
    /// seeding the editor with any prompt text from the draft-prompt kvp
    /// store.
    ///
    /// If the active view already holds this thread — because the user's
    /// last-active thread was the new-draft itself — we reuse that
    /// ConversationView instead of building a second one.
    fn restore_new_draft(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        let active_matching = match &self.base_view {
            BaseView::AgentThread { conversation_view }
                if conversation_view.read(cx).thread_id == thread_id =>
            {
                Some(conversation_view.clone())
            }
            _ => None,
        };
        if let Some(conversation_view) = active_matching {
            self.observe_draft_editor(&conversation_view, cx);
            self.draft_thread = Some(conversation_view);
            return;
        }

        let Some(metadata) = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry(thread_id).cloned())
            .filter(|m| m.is_draft())
        else {
            return;
        };

        let agent = if self.project.read(cx).is_via_collab() {
            Agent::NativeAgent
        } else {
            // Draft text is stored locally, so use the selected agent if the original was uninstalled.
            let agent = Agent::from(metadata.agent_id.clone());
            if self.should_restore_agent(&agent, cx) {
                agent
            } else {
                self.restorable_agent_selection(cx)
            }
        };
        let initial_content = crate::draft_prompt_store::read(thread_id, cx).map(|blocks| {
            AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            }
        });
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            Some(thread_id),
            Some(metadata.folder_paths().clone()),
            metadata.title.clone(),
            initial_content,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.observe_draft_editor(&thread.conversation_view, cx);
        self.draft_thread = Some(thread.conversation_view);
    }

    pub fn new_external_agent_thread(
        &mut self,
        action: &NewExternalAgentThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let choice = AgentChoice::Agent(action.agent.clone().into());
        self.new_thread_from(choice, AgentThreadSource::AgentPanel, window, cx);
    }

    pub(crate) fn new_pool_thread(
        &mut self,
        pool: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let choice = AgentChoice::Pool(pool);
        self.new_thread_from(choice, AgentThreadSource::AgentPanel, window, cx);
    }

    fn show_empty_pool_error(&self, pool: &str, cx: &mut App) {
        let message = format!("None of the agents in {pool} are available in this project.");
        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            struct EmptyPoolToast;
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_toast(
                        workspace::Toast::new(
                            workspace::notifications::NotificationId::unique::<EmptyPoolToast>(),
                            message,
                        )
                        .on_click("Open Settings", agent_pools::open_settings),
                        cx,
                    );
                })
                .log_err();
        });
    }

    fn set_selected_agent_and_persist(&mut self, agent: Agent, cx: &mut Context<Self>) {
        if self.selected_agent != agent {
            self.selected_agent = agent.clone();
            self.serialize(cx);
        }

        self.persist_selected_agent_task = cx.background_spawn({
            let kvp = KeyValueStore::global(cx);
            async move {
                write_global_last_used_agent(kvp, agent).await;
            }
        });
    }

    fn is_showing_draft_slot(&self) -> bool {
        matches!(
            (&self.base_view, &self.draft_thread),
            (BaseView::AgentThread { conversation_view }, Some(draft))
                if conversation_view.entity_id() == draft.entity_id()
        )
    }

    /// Sets the panel's selected agent without opening the panel or focusing
    /// it, so the agent is launched the next time the panel is opened (or
    /// right away, if the panel is already showing the empty new-thread
    /// draft).
    pub fn select_agent(&mut self, agent: Agent, window: &mut Window, cx: &mut Context<Self>) {
        if self.project.read(cx).is_via_collab() && !agent.is_native() {
            return;
        }

        if self.is_showing_draft_slot() {
            self.selected_pool = None;
            self.set_selected_agent_and_persist(agent, cx);
            self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            cx.notify();
        }
    }

    pub fn new_terminal(
        &mut self,
        workspace: Option<&Workspace>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_terminal(cx) {
            return;
        }
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Terminal, cx);
        let working_directory = self.terminal_working_directory(workspace, cx);
        self.spawn_terminal(
            TerminalId::new(),
            working_directory,
            None,
            None,
            None,
            true,
            true,
            true,
            source,
            window,
            cx,
        );
    }

    fn terminal_working_directory(
        &self,
        workspace: Option<&Workspace>,
        cx: &App,
    ) -> Option<PathBuf> {
        workspace
            .map(|workspace| terminal_view::default_working_directory(workspace, cx))
            .unwrap_or_else(|| self.default_terminal_working_directory(cx))
    }

    pub fn supports_terminal(&self, cx: &App) -> bool {
        self.has_open_project(cx) && self.project.read(cx).supports_terminal(cx)
    }

    pub fn should_create_terminal_for_new_entry(&self, cx: &App) -> bool {
        self.last_created_entry_kind == AgentPanelEntryKind::Terminal
            && self.project.read(cx).supports_terminal(cx)
    }

    fn set_last_created_entry_kind_from_user_action(
        &mut self,
        entry_kind: AgentPanelEntryKind,
        cx: &mut Context<Self>,
    ) {
        if self.last_created_entry_kind != entry_kind {
            self.last_created_entry_kind = entry_kind;
            self.serialize(cx);
        }

        cx.background_spawn({
            let kvp = KeyValueStore::global(cx);
            async move {
                write_global_last_created_entry_kind(kvp, entry_kind).await;
            }
        })
        .detach();
    }

    fn spawn_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        custom_title: Option<SharedString>,
        initial_title: Option<SharedString>,
        created_at: Option<DateTime<Utc>>,
        select: bool,
        focus: bool,
        run_init_command: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The spawn is async, so the panel keeps its current base view until
        // the terminal lands. Marking the spawn as pending stops
        // `ensure_thread_initialized` from treating a still-uninitialized panel
        // as empty and spawning a second, "initial" terminal on activation.
        self.pending_terminal_spawn = Some(terminal_id);
        let terminal_working_directory = working_directory.clone();
        let init_command = Self::terminal_init_command(run_init_command, cx);
        let terminal_task = self.create_terminal_shell(working_directory, cx);
        let workspace = self.workspace.clone();
        let workspace_id = self.workspace_id;
        let project = self.project.downgrade();

        cx.spawn_in(window, async move |this, cx| {
            let terminal = match terminal_task.await {
                Ok(terminal) => terminal,
                Err(error) => {
                    log::error!("failed to spawn agent panel terminal: {error:#}");
                    workspace
                        .update(cx, |workspace, cx| workspace.show_error(error, cx))
                        .log_err();
                    this.update(cx, |this, cx| {
                        if this.pending_terminal_spawn == Some(terminal_id) {
                            this.pending_terminal_spawn = None;
                            cx.notify();
                        }
                    })
                    .log_err();
                    return anyhow::Ok(());
                }
            };
            this.update_in(cx, |this, window, cx| {
                let terminal_for_init_command = terminal.clone();
                let terminal_view = cx.new(|cx| {
                    let mut view =
                        TerminalView::new(terminal, workspace, workspace_id, project, window, cx);
                    view.set_show_workspace_actions(false, cx);
                    view
                });
                this.insert_terminal(
                    terminal_id,
                    terminal_view,
                    terminal_working_directory,
                    custom_title,
                    initial_title,
                    created_at,
                    select,
                    focus,
                    source,
                    window,
                    cx,
                );
                Self::write_terminal_init_command(&terminal_for_init_command, init_command, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn create_terminal_shell(
        &mut self,
        working_directory: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<terminal::Terminal>>> {
        // A real shell ties the spawn's timing to the host, so a test that needs
        // to observe the panel mid-spawn installs a gate and gets a display-only
        // terminal when it releases it.
        #[cfg(test)]
        if let Some(gate) = self.test_terminal_spawn_gate.take() {
            return cx.spawn(async move |this, cx| {
                gate.await.ok();
                this.update(cx, |this, cx| this.build_display_only_terminal(cx))
            });
        }

        self.project.update(cx, |project, cx| {
            project.create_terminal_shell(working_directory, cx)
        })
    }

    fn terminal_init_command(run_init_command: bool, cx: &App) -> Option<String> {
        run_init_command
            .then(|| AgentSettings::get_global(cx).terminal_init_command.clone())
            .flatten()
            .filter(|command| !command.trim().is_empty())
    }

    fn write_terminal_init_command(
        terminal: &Entity<terminal::Terminal>,
        init_command: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = init_command else {
            return;
        };

        if !terminal.read(cx).is_pty() {
            terminal.update(cx, |terminal, _| {
                terminal.write_init_command(Self::terminal_init_command_input(command))
            });
            return;
        }

        let startup = terminal.update(cx, |terminal, _| {
            terminal.start_init_command_startup_handshake()
        });

        let terminal = terminal.downgrade();
        cx.spawn(async move |_this, cx| {
            // Fall back to the timeout so the init command is still delivered if
            // the shell never echoes the marker.
            let timeout = cx
                .background_executor()
                .timer(TERMINAL_INIT_COMMAND_STARTUP_TIMEOUT);
            futures::select_biased! {
                _ = startup.fuse() => {}
                _ = timeout.fuse() => {}
            }

            let input = Self::terminal_init_command_input(command);
            if let Err(error) = terminal.update(cx, move |terminal, cx| {
                if !terminal.write_init_command_after_startup(input, cx) {
                    log::debug!(
                        "skipping terminal init command because the terminal is no longer eligible"
                    );
                }
            }) {
                log::debug!("skipping terminal init command because the terminal closed: {error}");
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn terminal_init_command_input(command: String) -> Vec<u8> {
        let mut input = command.into_bytes();
        // CR, not "\r\n": "\r\n" puts PowerShell into continuation
        // mode (same convention as the activation-script writes in
        // `TerminalBuilder::new`).
        input.push(b'\x0d');
        input
    }

    fn insert_terminal(
        &mut self,
        terminal_id: TerminalId,
        terminal_view: Entity<TerminalView>,
        working_directory: Option<PathBuf>,
        custom_title: Option<SharedString>,
        initial_title: Option<SharedString>,
        created_at: Option<DateTime<Utc>>,
        select: bool,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(custom_title) = custom_title {
            terminal_view.update(cx, |terminal_view, cx| {
                terminal_view.set_custom_title(Some(custom_title.to_string()), cx);
            });
        }
        let terminal_entity = terminal_view.read(cx).terminal().clone();
        let view_subscription = cx.subscribe(
            &terminal_view,
            move |this, _terminal_view, event: &ItemEvent, cx| match event {
                ItemEvent::UpdateTab | ItemEvent::UpdateBreadcrumbs => {
                    this.refresh_terminal_metadata(terminal_id, cx);
                }
                ItemEvent::CloseItem | ItemEvent::Edit => {}
            },
        );
        // Listen on the underlying `Terminal` entity for shell-driven metadata
        // changes and bell.
        let terminal_subscription = cx.subscribe_in(
            &terminal_entity,
            window,
            move |this, _terminal, event: &TerminalEvent, window, cx| match event {
                TerminalEvent::TitleChanged
                | TerminalEvent::Wakeup
                | TerminalEvent::BreadcrumbsChanged => {
                    this.refresh_terminal_metadata(terminal_id, cx);
                    this.report_terminal_program(terminal_id, source, cx);
                }
                TerminalEvent::Bell => this.mark_terminal_notification(terminal_id, window, cx),
                TerminalEvent::CloseTerminal => {
                    this.request_close_terminal_from_terminal_event(terminal_id, cx);
                }
                TerminalEvent::BlinkChanged(_)
                | TerminalEvent::OutputReplaced
                | TerminalEvent::SelectionsChanged
                | TerminalEvent::NewNavigationTarget(_)
                | TerminalEvent::Open(_) => {}
            },
        );

        let last_known_terminal_title = initial_title
            .map(|title| title.to_string())
            .unwrap_or_default();
        let mut terminal = AgentTerminal {
            view: terminal_view,
            title_editor: None,
            title_editor_initial_title: None,
            title_editor_subscription: None,
            last_known_title: last_known_terminal_title.clone(),
            last_known_terminal_title,
            last_observed_program: None,
            working_directory,
            created_at: created_at.unwrap_or_else(Utc::now),
            has_notification: false,
            search_bar: None,
            notification_tag: None,
            notification_subscriptions: Vec::new(),
            _subscriptions: vec![view_subscription, terminal_subscription],
        };
        if self.pending_terminal_spawn == Some(terminal_id) {
            self.pending_terminal_spawn = None;
        }
        terminal.refresh_metadata(cx);
        terminal.report_started_terminal_program(terminal_id, source, cx);
        self.terminals.insert(terminal_id, terminal);
        self.persist_terminal_metadata(terminal_id, cx);
        self.emit_terminal_thread_started(terminal_id, source, cx);
        if select {
            self.set_base_view(BaseView::Terminal { terminal_id }, focus, window, cx);
        }
        cx.emit(AgentPanelEvent::EntryChanged);
        cx.notify();
    }

    pub fn activate_terminal(
        &mut self,
        terminal_id: TerminalId,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let had_notification = terminal.has_notification;
        terminal.has_notification = false;
        if had_notification {
            self.dismiss_terminal_notifications(terminal_id, cx);
        }
        self.set_base_view(BaseView::Terminal { terminal_id }, focus, window, cx);
        if had_notification {
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
        }
    }

    pub fn close_terminal(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_terminal_internal(terminal_id, true, window, cx);
    }

    pub fn close_terminal_without_activating_draft(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_terminal_internal(terminal_id, false, window, cx);
    }

    fn close_terminal_internal(
        &mut self,
        terminal_id: TerminalId,
        activate_draft_after_close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.active_terminal_id() == Some(terminal_id);

        if self.pending_terminal_spawn == Some(terminal_id) {
            self.pending_terminal_spawn = None;
        }
        self.dismiss_terminal_notifications(terminal_id, cx);
        if self.terminals.remove(&terminal_id).is_none() {
            return;
        }
        if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
            store.update(cx, |store, cx| {
                store.delete(terminal_id, cx);
            });
        }
        if was_active {
            self.base_view = BaseView::Uninitialized;
            self.refresh_base_view_subscriptions(window, cx);
            if activate_draft_after_close {
                self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            }
        }

        cx.emit(AgentPanelEvent::EntryChanged);
        cx.notify();
    }

    fn request_close_terminal_from_terminal_event(
        &mut self,
        terminal_id: TerminalId,
        cx: &mut Context<Self>,
    ) {
        if let Some(metadata) = self.terminal_metadata(terminal_id, cx) {
            cx.emit(AgentPanelEvent::TerminalCloseRequested { metadata });
        }
    }

    fn emit_terminal_thread_started(
        &self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        cx: &App,
    ) {
        telemetry::event!(
            "Agent Thread Started",
            agent = TERMINAL_AGENT_TELEMETRY_ID,
            terminal_id = terminal_id.to_key_string(),
            source = source.as_str(),
            side = crate::agent_sidebar_side(cx),
            thread_location = "current_worktree",
        );
    }

    fn refresh_terminal_metadata(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        if let Some(terminal) = self.terminals.get_mut(&terminal_id)
            && terminal.refresh_metadata(cx)
        {
            self.persist_terminal_metadata(terminal_id, cx);
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
        }
    }

    fn report_terminal_program(
        &mut self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        cx: &mut Context<Self>,
    ) {
        if let Some(terminal) = self.terminals.get_mut(&terminal_id) {
            terminal.report_started_terminal_program(terminal_id, source, cx);
        }
    }

    fn persist_all_terminal_metadata(&self, cx: &mut Context<Self>) {
        let terminal_ids = self.terminals.keys().copied().collect::<Vec<_>>();
        for terminal_id in terminal_ids {
            self.persist_terminal_metadata(terminal_id, cx);
        }
    }

    fn persist_terminal_metadata(&self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let Some(store) = TerminalThreadMetadataStore::try_global(cx) else {
            return;
        };
        let Some(metadata) = self.terminal_metadata(terminal_id, cx) else {
            return;
        };
        store.update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    }

    fn terminal_metadata(
        &self,
        terminal_id: TerminalId,
        cx: &App,
    ) -> Option<TerminalThreadMetadata> {
        let terminal = self.terminals.get(&terminal_id)?;
        let project = self.project.read(cx);
        Some(TerminalThreadMetadata {
            terminal_id,
            title: terminal.terminal_title(cx),
            custom_title: terminal.custom_title(cx),
            created_at: terminal.created_at,
            worktree_paths: project.worktree_paths(cx),
            remote_connection: project.remote_connection_options(cx).cloned(),
            working_directory: terminal.working_directory.clone(),
        })
    }

    pub fn restore_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        focus: bool,
        source: AgentThreadSource,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_terminal(metadata.terminal_id) {
            self.activate_terminal(metadata.terminal_id, focus, window, cx);
            return;
        }

        if !self.supports_terminal(cx) {
            return;
        }

        let working_directory = self.terminal_restore_working_directory(&metadata, workspace, cx);
        let initial_title = Self::terminal_restore_initial_title(&metadata);
        self.spawn_terminal(
            metadata.terminal_id,
            working_directory,
            metadata.custom_title.clone(),
            initial_title,
            Some(metadata.created_at),
            true,
            focus,
            true,
            source,
            window,
            cx,
        );
    }

    fn restore_terminal_for_panel_load(
        &mut self,
        metadata: TerminalThreadMetadata,
        focus: bool,
        source: AgentThreadSource,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        self.restore_test_terminal(metadata, focus, source, workspace, window, cx)
            .log_err();

        #[cfg(not(test))]
        self.restore_terminal(metadata, focus, source, workspace, window, cx);
    }

    fn terminal_restore_working_directory(
        &self,
        metadata: &TerminalThreadMetadata,
        workspace: Option<&Workspace>,
        cx: &App,
    ) -> Option<PathBuf> {
        if let Some(working_directory) = metadata.working_directory.clone() {
            return Some(working_directory);
        }

        if let Some(workspace) = workspace {
            return terminal_view::default_working_directory(workspace, cx);
        }

        self.default_terminal_working_directory(cx)
    }

    fn terminal_restore_initial_title(metadata: &TerminalThreadMetadata) -> Option<SharedString> {
        (!metadata.title.is_empty()).then(|| metadata.title.clone())
    }

    fn edit_terminal_title(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };

        if let Some(title_editor) = terminal.title_editor.as_ref() {
            title_editor.focus_handle(cx).focus(window, cx);
            return;
        }

        let title = terminal.editable_title(cx).to_string();
        let title_editor_initial_title = title.clone();
        let title_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(title, window, cx);
            editor
        });
        let title_editor_subscription = cx.subscribe_in(
            &title_editor,
            window,
            move |this, title_editor, event: &editor::EditorEvent, window, cx| {
                this.handle_terminal_title_editor_event(
                    terminal_id,
                    title_editor,
                    event,
                    window,
                    cx,
                );
            },
        );
        title_editor.update(cx, |editor, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        terminal.title_editor = Some(title_editor);
        terminal.title_editor_initial_title = Some(title_editor_initial_title);
        terminal.title_editor_subscription = Some(title_editor_subscription);
        cx.notify();
    }

    fn stop_editing_terminal_title(
        &mut self,
        terminal_id: TerminalId,
        focus_terminal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let terminal_view = terminal.view.clone();
        terminal.title_editor = None;
        terminal.title_editor_initial_title = None;
        terminal.title_editor_subscription = None;
        let title_changed = terminal.refresh_title(cx);

        if focus_terminal {
            terminal_view.focus_handle(cx).focus(window, cx);
        }
        if title_changed {
            cx.emit(AgentPanelEvent::EntryChanged);
        }
        cx.notify();
    }

    fn handle_terminal_title_editor_event(
        &mut self,
        terminal_id: TerminalId,
        title_editor: &Entity<Editor>,
        event: &editor::EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            editor::EditorEvent::BufferEdited => {
                if !title_editor.read(cx).is_focused(window) {
                    return;
                }
                let Some((terminal_view, initial_title, terminal_title)) =
                    self.terminals.get(&terminal_id).and_then(|terminal| {
                        terminal
                            .title_editor
                            .as_ref()
                            .is_some_and(|current_editor| current_editor == title_editor)
                            .then(|| {
                                (
                                    terminal.view.clone(),
                                    terminal.title_editor_initial_title.clone(),
                                    terminal.terminal_title(cx),
                                )
                            })
                    })
                else {
                    return;
                };
                let new_title = title_editor.read(cx).text(cx);
                if initial_title.as_deref() == Some(new_title.as_str()) {
                    return;
                }
                let custom_title = normalize_terminal_custom_title(
                    terminal_title.as_ref(),
                    SharedString::from(new_title),
                );

                cx.defer(move |cx| {
                    terminal_view.update(cx, |terminal_view, cx| {
                        terminal_view
                            .set_custom_title(custom_title.map(|title| title.to_string()), cx);
                    });
                });
            }
            editor::EditorEvent::Blurred => {
                if self
                    .terminals
                    .get(&terminal_id)
                    .and_then(|terminal| terminal.title_editor.as_ref())
                    .is_some_and(|current_editor| current_editor == title_editor)
                {
                    self.stop_editing_terminal_title(terminal_id, false, window, cx);
                }
            }
            _ => {}
        }
    }

    fn mark_terminal_notification(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_terminal_visible(terminal_id, window, cx) {
            return;
        }
        let newly_notified = {
            let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
                return;
            };
            if terminal.has_notification {
                false
            } else {
                terminal.has_notification = true;
                true
            }
        };
        if newly_notified {
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
            #[cfg(feature = "audio")]
            self.play_terminal_notification_sound(
                self.terminal_status_visible(terminal_id, window, cx),
                cx,
            );
            self.show_terminal_notification(terminal_id, window, cx);
        }
    }

    fn show_terminal_notification(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get(&terminal_id) else {
            return;
        };
        if terminal.notification_tag.is_some() {
            return;
        }
        let title = terminal.title(cx);
        if self.terminal_status_visible(terminal_id, window, cx) {
            return;
        }
        let settings = AgentSettings::get_global(cx);
        if settings.notify_when_agent_waiting != NotifyWhenAgentWaiting::Never {
            window.request_attention();
            self.post_terminal_system_notification(terminal_id, &title, window, cx);
        }
    }

    fn post_terminal_system_notification(
        &mut self,
        terminal_id: TerminalId,
        title: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tag = NotificationTag::new(format!(
            "agent-terminal-{:?}-{terminal_id:?}",
            cx.entity_id()
        ));
        let workspace = self.workspace.clone();
        let panel = cx.weak_entity();
        let handle = window.window_handle().downcast::<MultiWorkspace>();
        let project_name = workspace.upgrade().and_then(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).root_name_str().to_string())
        });
        super::system_notifications::show(
            cx,
            tag.clone(),
            title.clone(),
            project_name.unwrap_or_default().into(),
            move |cx| {
                if let Some(panel) = panel.upgrade() {
                    panel.update(cx, |panel, cx| {
                        panel.dismiss_terminal_notifications(terminal_id, cx)
                    });
                }
                let Some(handle) = handle else { return };
                cx.activate(true);
                handle
                    .update(cx, |multi_workspace, window, cx| {
                        window.activate_window();
                        let Some(workspace) = workspace.upgrade() else {
                            return;
                        };
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        workspace.update(cx, |workspace, cx| {
                            workspace.reveal_panel::<AgentPanel>(window, cx);
                            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                panel.update(cx, |panel, cx| {
                                    panel.activate_terminal(terminal_id, true, window, cx)
                                });
                            }
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        });
                    })
                    .log_err();
            },
        );
        let this_panel = cx.entity();
        let window_activation_subscription =
            cx.observe_window_activation(window, move |this, window, cx| {
                this.dismiss_terminal_notification_if_visible(terminal_id, window, cx);
            });
        let multi_workspace_subscription =
            window
                .root::<MultiWorkspace>()
                .flatten()
                .map(|multi_workspace| {
                    cx.observe_in(&multi_workspace, window, move |this, _, window, cx| {
                        this.dismiss_terminal_notification_if_visible(terminal_id, window, cx);
                    })
                });
        let agent_panel_subscription = cx.subscribe_in(
            &this_panel,
            window,
            move |this, _, event: &AgentPanelEvent, window, cx| {
                if matches!(
                    event,
                    AgentPanelEvent::ActiveViewChanged | AgentPanelEvent::ActiveViewFocused
                ) {
                    this.dismiss_terminal_notification_if_visible(terminal_id, window, cx);
                }
            },
        );
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            super::system_notifications::dismiss(cx, &tag);
            return;
        };
        terminal.notification_tag = Some(tag);
        terminal
            .notification_subscriptions
            .push(window_activation_subscription);
        terminal
            .notification_subscriptions
            .push(agent_panel_subscription);
        if let Some(subscription) = multi_workspace_subscription {
            terminal.notification_subscriptions.push(subscription);
        }
    }

    fn dismiss_terminal_notifications(&mut self, terminal_id: TerminalId, cx: &mut App) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if let Some(tag) = terminal.notification_tag.take() {
            super::system_notifications::dismiss(cx, &tag);
        }
        terminal.notification_subscriptions.clear();
    }

    fn dismiss_all_terminal_notifications(&mut self, cx: &mut App) {
        let terminal_ids = self.terminals.keys().copied().collect::<Vec<_>>();
        for terminal_id in terminal_ids {
            self.dismiss_terminal_notifications(terminal_id, cx);
        }
    }

    pub fn dismiss_all_notifications(&mut self, cx: &mut Context<Self>) -> bool {
        let mut dismissed = false;
        for conversation_view in self.conversation_views() {
            dismissed |= conversation_view.update(cx, |view, cx| view.dismiss_notifications(cx));
        }
        let had_terminal_notifications = self
            .terminals
            .values()
            .any(|t| t.notification_tag.is_some());
        if had_terminal_notifications {
            self.dismiss_all_terminal_notifications(cx);
            dismissed = true;
        }
        dismissed
    }

    fn active_terminal_visible(&self, terminal_id: TerminalId, window: &Window, cx: &App) -> bool {
        if !window.is_window_active() {
            return false;
        }
        if !self.terminal_surface_visible(terminal_id) {
            return false;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            let multi_workspace = multi_workspace.read(cx);
            if multi_workspace.workspace() != &workspace {
                return false;
            }
        }
        AgentPanel::is_visible(&workspace, cx)
    }

    fn terminal_surface_visible(&self, terminal_id: TerminalId) -> bool {
        self.active_terminal_id() == Some(terminal_id)
            && matches!(self.visible_surface(), VisibleSurface::Terminal(_))
    }

    fn terminal_status_visible(&self, terminal_id: TerminalId, window: &Window, cx: &App) -> bool {
        if !window.is_window_active() {
            return false;
        }

        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            let multi_workspace = multi_workspace.read(cx);
            if multi_workspace.sidebar_open() && multi_workspace.is_threads_list_view_active(cx) {
                return true;
            }

            let Some(workspace) = self.workspace.upgrade() else {
                return false;
            };

            return multi_workspace.workspace() == &workspace
                && self.terminal_surface_visible(terminal_id)
                && AgentPanel::is_visible(&workspace, cx);
        }

        self.workspace.upgrade().is_some_and(|workspace| {
            self.terminal_surface_visible(terminal_id) && AgentPanel::is_visible(&workspace, cx)
        })
    }

    fn dismiss_terminal_notification_if_visible(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.terminal_status_visible(terminal_id, window, cx) {
            return;
        }
        if self.active_terminal_visible(terminal_id, window, cx)
            && let Some(terminal) = self.terminals.get_mut(&terminal_id)
            && terminal.has_notification
        {
            terminal.has_notification = false;
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
        }
        self.dismiss_terminal_notifications(terminal_id, cx);
    }

    #[cfg(feature = "audio")]
    fn play_terminal_notification_sound(&self, visible: bool, cx: &mut App) {
        let settings = AgentSettings::get_global(cx);
        if settings.play_sound_when_agent_done.should_play(visible) {
            Audio::play_sound(Sound::AgentDone, cx);
        }
    }

    fn default_terminal_working_directory(&self, cx: &App) -> Option<PathBuf> {
        // Reuse the workspace-based helper so behavior matches the regular
        // terminal panel (e.g. `WorkingDirectory::FirstProjectDirectory` falling
        // back to a file's parent directory when the worktree root is a file).
        self.workspace
            .upgrade()
            .and_then(|workspace| terminal_view::default_working_directory(workspace.read(cx), cx))
    }

    fn has_open_project(&self, cx: &App) -> bool {
        self.project.read(cx).visible_worktrees(cx).next().is_some()
    }

    fn ensure_native_agent_connection(&self, cx: &mut Context<Self>) {
        if !self.has_open_project(cx) {
            return;
        }

        let fs = self.fs.clone();
        let thread_store = self.thread_store.clone();
        self.connection_store.update(cx, |store, cx| {
            store.request_connection(
                Agent::NativeAgent,
                Agent::NativeAgent.server(fs, thread_store),
                cx,
            );
        });
    }

    pub fn activate_draft(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }
        if self.draft_thread.is_none() {
            self.select_project_default(cx);
        }
        self.show_draft(focus, source, window, cx);
    }

    fn show_draft(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = self.ensure_draft(source, window, cx);
        if let BaseView::AgentThread { conversation_view } = &self.base_view {
            if conversation_view.entity_id() == draft.entity_id() {
                if focus {
                    self.activation_focus_handle(cx).focus(window, cx);
                }
                self.repick_old_draft(window, cx);
                return;
            }
        }
        self.set_base_view(
            BaseView::AgentThread {
                conversation_view: draft,
            },
            focus,
            window,
            cx,
        );
    }

    fn ensure_draft(
        &mut self,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ConversationView> {
        if let Some(draft) = self.draft_thread.clone() {
            let draft_entity = draft.entity_id();
            let choice_matches = self.choice_of(&draft, cx) == self.selected_choice(cx);
            let has_editor_content = draft.read(cx).root_thread_view().is_some_and(|tv| {
                !tv.read(cx)
                    .message_editor
                    .read(cx)
                    .text(cx)
                    .trim()
                    .is_empty()
            });
            // Only retarget the empty draft when the user is actively
            // viewing it — that's the case where switching agents in the
            // toolbar should replace the draft with one bound to the
            // newly-selected agent. When the draft is parked in its slot
            // while the user is viewing a real thread, `selected_agent`
            // reflects that real thread's agent and must not be allowed
            // to silently rebuild the draft.
            let draft_is_active = matches!(
                &self.base_view,
                BaseView::AgentThread { conversation_view }
                    if conversation_view.entity_id() == draft_entity
            );

            if choice_matches
                || has_editor_content
                || draft.read(cx).has_pending_selections()
                || !draft_is_active
                || self.retarget_empty_draft(&draft, window, cx)
            {
                return draft;
            }

            // Clean up the old empty draft's metadata so it doesn't
            // linger as a ghost entry in the sidebar.
            let old_draft_id = draft.read(cx).thread_id;
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.delete(old_draft_id, cx);
            });

            self.draft_thread = None;
            self._draft_editor_observation = None;
        }

        let (agent, pick) = self.agent_for_new_thread(cx);
        let thread = self.create_agent_thread_with_server(
            agent, None, None, None, None, None, None, source, window, cx,
        );

        self.draft_thread = Some(thread.conversation_view.clone());
        self.observe_draft_editor(&thread.conversation_view, cx);
        let thread_id = thread.conversation_view.read(cx).thread_id;
        self.save_empty_draft_pick(thread_id, pick, window, cx);
        thread.conversation_view
    }

    fn observe_draft_editor(
        &mut self,
        conversation_view: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if let Some(acp_thread) = conversation_view.read(cx).root_thread(cx) {
            self._draft_editor_observation = Some(cx.subscribe(
                &acp_thread,
                |this, acp_thread, event: &AcpThreadEvent, cx| {
                    if !acp_thread.read(cx).is_draft_thread()
                        && this.draft_thread.as_ref().is_some_and(|draft| {
                            draft
                                .read(cx)
                                .root_thread(cx)
                                .is_some_and(|thread| thread.entity_id() == acp_thread.entity_id())
                        })
                    {
                        this.draft_thread = None;
                        this._draft_editor_observation = None;
                        this.serialize(cx);
                        return;
                    }

                    if let AcpThreadEvent::PromptUpdated = event {
                        this.serialize(cx);
                    }
                },
            ));
        } else {
            let cv = conversation_view.clone();
            self._draft_editor_observation = Some(cx.observe(&cv, |this, cv, cx| {
                if cv.read(cx).root_thread(cx).is_some() {
                    this.observe_draft_editor(&cv, cx);
                }
            }));
        }
    }

    /// Sets up an editor observation on the active view that reclaims
    /// it as ephemeral when the editor becomes empty. Only activates
    /// for non-ephemeral draft threads.
    fn observe_active_draft_for_empty_editor(
        &mut self,
        conversation_view: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        let thread_id = conversation_view.read(cx).thread_id;
        let is_ephemeral = self
            .draft_thread
            .as_ref()
            .is_some_and(|d| d.read(cx).thread_id == thread_id);
        if is_ephemeral {
            self._active_draft_reclaim_observation = None;
            return;
        }
        let is_draft = conversation_view
            .read(cx)
            .root_thread(cx)
            .is_some_and(|t| t.read(cx).is_draft_thread());
        if !is_draft {
            self._active_draft_reclaim_observation = None;
            return;
        }
        let Some(editor) = conversation_view
            .read(cx)
            .active_thread()
            .map(|tv| tv.read(cx).message_editor.clone())
        else {
            self._active_draft_reclaim_observation = None;
            return;
        };
        let cv = conversation_view.clone();
        self._active_draft_reclaim_observation =
            Some(cx.observe(&editor, move |this, _editor, cx| {
                let editor_has_text = cv.read(cx).active_thread().is_some_and(|tv| {
                    !tv.read(cx)
                        .message_editor
                        .read(cx)
                        .text(cx)
                        .trim()
                        .is_empty()
                });
                if editor_has_text {
                    return;
                }
                if this.ephemeral_draft_thread_id(cx) == Some(thread_id) {
                    return;
                }
                if this.active_thread_id(cx) != Some(thread_id) {
                    return;
                }
                if this.try_make_empty_draft_ephemeral(cv.clone(), cx) {
                    this._active_draft_reclaim_observation = None;
                    cx.emit(AgentPanelEvent::EntryChanged);
                    cx.notify();
                }
            }));
    }

    fn try_make_empty_draft_ephemeral(
        &mut self,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) -> bool {
        let (thread_id, is_draft, is_empty) = {
            let conversation = conversation_view.read(cx);
            let thread_id = conversation.thread_id;
            let is_draft = conversation
                .root_thread(cx)
                .is_some_and(|thread| thread.read(cx).is_draft_thread());
            let is_empty = if let Some(thread_view) = conversation.active_thread() {
                thread_view
                    .read(cx)
                    .message_editor
                    .read(cx)
                    .text(cx)
                    .trim()
                    .is_empty()
            } else {
                !self.draft_has_content(&conversation_view, cx)
            };

            (thread_id, is_draft, is_empty)
        };

        if !is_draft || !is_empty {
            return false;
        }

        self.remove_retained_thread(&thread_id);
        self.set_ephemeral_draft(conversation_view, cx);
        true
    }

    /// Moves a conversation view into the ephemeral `draft_thread` slot,
    /// cleaning up any previous ephemeral draft and deleting the thread's
    /// metadata so it no longer appears in the sidebar.
    fn set_ephemeral_draft(
        &mut self,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if let Some(old_draft) = self.draft_thread.take() {
            let old_id = old_draft.read(cx).thread_id;
            let new_id = conversation_view.read(cx).thread_id;
            if old_id != new_id {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.delete(old_id, cx);
                });
            }
            self._draft_editor_observation = None;
        }
        self.draft_thread = Some(conversation_view.clone());
        self.observe_draft_editor(&conversation_view, cx);
        self.serialize(cx);
    }

    /// Creates a new retained thread and inserts it into the sidebar without
    /// switching the active view to it. Used by the `create_thread` agent tool,
    /// which passes an initial prompt, and optionally an agent and model
    /// override.
    pub fn create_thread_with_options(
        &mut self,
        options: CreateThreadOptions,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ThreadId {
        let agent = if self.project.read(cx).is_via_collab() {
            Agent::NativeAgent
        } else {
            options.agent.unwrap_or_else(|| self.selected_agent.clone())
        };
        let thread_id = ThreadId::new();
        // This says nothing about which agent the user wants for their own next thread, so it
        // changes neither the selected nor the last used one.
        let conversation_view = self.build_conversation_view(
            agent,
            None,
            thread_id,
            None,
            options.work_dirs,
            options.title,
            options.initial_content,
            source,
            window,
            cx,
        );
        self.track_conversation_view(&conversation_view, window, cx);
        if let Some(model) = options.model {
            self.override_native_model(&conversation_view, model, cx);
        }
        self.insert_retained_thread(thread_id, conversation_view, cx);
        thread_id
    }

    pub fn active_thread_id(&self, cx: &App) -> Option<ThreadId> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                Some(conversation_view.read(cx).thread_id)
            }
            _ => None,
        }
    }

    /// Drops a thread — retained or the active ephemeral draft — from
    /// the panel and deletes its metadata row. Used by the sidebar when
    /// the user dismisses a parked draft.
    pub fn remove_thread(&mut self, id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        self.remove_thread_internal(id, true, window, cx);
    }

    pub fn remove_thread_without_activating_draft(
        &mut self,
        id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_thread_internal(id, false, window, cx);
    }

    fn remove_thread_internal(
        &mut self,
        id: ThreadId,
        activate_draft_after_remove: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.account_switches.remove(&id);
        self.remove_retained_thread(&id);
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.delete(id, cx);
        });

        if self
            .draft_thread
            .as_ref()
            .is_some_and(|d| d.read(cx).thread_id == id)
        {
            self.draft_thread = None;
            self._draft_editor_observation = None;
        }

        if self.active_thread_id(cx) == Some(id) {
            // Activating another view must not retain the thread that was explicitly removed
            self.base_view = BaseView::Uninitialized;
            if activate_draft_after_remove {
                self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            } else {
                self.refresh_base_view_subscriptions(window, cx);
            }
            self.serialize(cx);
            cx.emit(AgentPanelEvent::ActiveViewChanged);
            cx.notify();
        }
    }

    pub fn ephemeral_draft_thread_id(&self, cx: &App) -> Option<ThreadId> {
        let draft = self.draft_thread.as_ref()?;
        let draft = draft.read(cx);
        draft
            .root_thread(cx)
            .is_some_and(|thread| thread.read(cx).is_draft_thread())
            .then_some(draft.thread_id)
    }

    pub fn active_terminal_id(&self) -> Option<TerminalId> {
        match &self.base_view {
            BaseView::Terminal { terminal_id } => Some(*terminal_id),
            _ => None,
        }
    }

    pub fn has_terminal(&self, terminal_id: TerminalId) -> bool {
        self.terminals.contains_key(&terminal_id)
    }

    pub fn rename_terminal(
        &mut self,
        terminal_id: TerminalId,
        title: SharedString,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(terminal) = self.terminals.get(&terminal_id) else {
            return false;
        };
        let terminal_title = terminal.terminal_title(cx);
        let custom_title = normalize_terminal_custom_title(terminal_title.as_ref(), title);
        let terminal_view = terminal.view.clone();
        cx.defer(move |cx| {
            terminal_view.update(cx, |terminal_view, cx| {
                terminal_view.set_custom_title(custom_title.map(|title| title.to_string()), cx);
            });
        });
        true
    }

    pub fn terminals(&self, cx: &App) -> Vec<AgentPanelTerminalInfo> {
        self.terminals
            .iter()
            .map(|(id, terminal)| AgentPanelTerminalInfo {
                id: *id,
                title: terminal.title(cx),
                created_at: terminal.created_at,
                has_notification: terminal.has_notification,
                custom_title: terminal.custom_title(cx),
                working_directory: terminal.working_directory.clone(),
            })
            .collect()
    }

    pub fn editor_text(&self, id: ThreadId, cx: &App) -> Option<String> {
        self.editor_text_if_in_memory(id, cx).flatten()
    }

    pub fn editor_text_if_in_memory(&self, id: ThreadId, cx: &App) -> Option<Option<String>> {
        let cv = self
            .retained_threads
            .get(&id)
            .or_else(|| {
                self.draft_thread
                    .as_ref()
                    .filter(|draft| draft.read(cx).thread_id == id)
            })
            .or_else(|| match &self.base_view {
                BaseView::AgentThread { conversation_view }
                    if conversation_view.read(cx).thread_id == id =>
                {
                    Some(conversation_view)
                }
                _ => None,
            })?;
        let tv = cv.read(cx).root_thread_view()?;
        let text = tv.read(cx).message_editor.read(cx).text(cx);
        if text.trim().is_empty() {
            Some(None)
        } else {
            Some(Some(text))
        }
    }

    pub fn draft_prompt_blocks_if_in_memory(
        &self,
        id: ThreadId,
        cx: &App,
    ) -> Option<Vec<acp_v2::ContentBlock>> {
        let cv = self
            .retained_threads
            .get(&id)
            .or_else(|| {
                self.draft_thread
                    .as_ref()
                    .filter(|draft| draft.read(cx).thread_id == id)
            })
            .or_else(|| match &self.base_view {
                BaseView::AgentThread { conversation_view }
                    if conversation_view.read(cx).thread_id == id =>
                {
                    Some(conversation_view)
                }
                _ => None,
            })?;
        let thread_view = cv.read(cx).root_thread_view()?;
        let thread_view = thread_view.read(cx);
        if thread_view
            .message_editor
            .read(cx)
            .editor()
            .read(cx)
            .read_only(cx)
        {
            return Some(
                thread_view
                    .thread
                    .read(cx)
                    .draft_prompt()
                    .map(|blocks| blocks.to_vec())
                    .unwrap_or_default(),
            );
        }
        Some(
            thread_view
                .message_editor
                .read(cx)
                .draft_content_blocks_snapshot(cx),
        )
    }

    fn new_native_agent_thread_from_summary(
        &mut self,
        action: &NewNativeAgentThreadFromSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session_id = action.from_session_id.clone();

        let Some(content) = Self::initial_content_for_thread_summary(session_id.clone(), cx) else {
            log::error!("No session found for summarization with id {}", session_id);
            return;
        };

        cx.spawn_in(window, async move |this, cx| {
            this.update_in(cx, |this, window, cx| {
                this.external_thread(
                    Some(Agent::NativeAgent),
                    None,
                    None,
                    None,
                    Some(content),
                    true,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                anyhow::Ok(())
            })
        })
        .detach_and_log_err(cx);
    }

    /// Opens a new thread that refers to the active one, so that the user can discuss it without
    /// adding to its conversation. The user still has to write the question and send it.
    pub(crate) fn start_side_chat(
        &mut self,
        quote: Option<&str>,
        selection: Option<AgentContextSelection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }
        let original = self
            .active_conversation_view()
            .filter(|view| view.read(cx).has_user_submitted_prompt(cx))
            .cloned();
        let blocks = thread_family::side_chat_prompt(original.as_ref(), quote, &self.project, cx);
        let (agent, pick, work_dirs) = match &original {
            Some(original) => {
                let work_dirs = self.work_dirs_of(original, cx);
                let pick = match self.choice_of(original, cx) {
                    AgentChoice::Pool(pool) => {
                        self.pick_for_new_thread(pool, PickReason::Parent, cx)
                    }
                    AgentChoice::Agent(_) => None,
                };
                match pick {
                    Some((agent, pick)) => (agent, Some(pick), work_dirs),
                    None => (original.read(cx).agent_key().clone(), None, work_dirs),
                }
            }
            None => {
                self.select_project_default(cx);
                let (agent, pick) = self.agent_for_new_thread(cx);
                (agent, pick, None)
            }
        };
        let conversation_view = self
            .create_agent_thread_with_server(
                agent,
                None,
                None,
                work_dirs,
                None,
                (!blocks.is_empty()).then_some(AgentInitialContent::ContentBlock {
                    blocks,
                    auto_submit: false,
                }),
                None,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
            .conversation_view;
        self.save_pool_pick(conversation_view.read(cx).thread_id, pick, cx);
        if let Some(original) = original {
            let side_chat = conversation_view.read(cx).thread_id;
            let original = original.read(cx).thread_id;
            ThreadFamilies::set_creator(side_chat, original, None, cx);
        }
        if let Some(selection) = selection {
            conversation_view.update(cx, |view, cx| view.insert_selection(selection, window, cx));
        }
        self.set_base_view(
            BaseView::AgentThread { conversation_view },
            true,
            window,
            cx,
        );
    }

    fn initial_content_for_thread_summary(
        session_id: acp_v2::SessionId,
        cx: &App,
    ) -> Option<AgentInitialContent> {
        let thread = ThreadStore::global(cx)
            .read(cx)
            .entries()
            .find(|t| t.id == session_id)?;
        // The native thread store has no title for threads whose title was
        // never generated, e.g. with `auto_generate_thread_titles` off.
        let title = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry_by_session(&session_id)?.title())
            .unwrap_or(thread.title);

        Some(AgentInitialContent::ThreadSummary {
            session_id: thread.id,
            title: Some(title),
        })
    }

    fn external_thread(
        &mut self,
        agent_choice: Option<crate::Agent>,
        resume_thread_id: Option<ThreadId>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if resume_thread_id.is_none() && !self.has_open_project(cx) {
            return;
        }

        let is_new = agent_choice.is_none();
        // Only the caller knows these before the agent is connected, so such a thread can't be
        // rebuilt until then.
        let is_plain = initial_content.is_none() && work_dirs.is_none();
        let (agent, pick) = match agent_choice {
            Some(agent) => (agent, None),
            None => {
                self.select_project_default(cx);
                self.agent_for_new_thread(cx)
            }
        };
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            resume_thread_id,
            work_dirs,
            title,
            initial_content,
            None,
            source,
            window,
            cx,
        );
        let thread_id = thread.conversation_view.read(cx).thread_id;
        if is_new && is_plain {
            self.save_empty_draft_pick(thread_id, pick, window, cx);
        } else if is_new {
            self.save_pool_pick(thread_id, pick, cx);
        }
        self.set_base_view(thread.into(), focus, window, cx);
    }

    fn manage_skills(
        &mut self,
        _action: &ManageSkills,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.dispatch_action(
            Box::new(zed_actions::OpenSettingsAt {
                path: zed_actions::AGENT_SKILLS_SETTINGS_PATH.to_string(),
                target: None,
            }),
            cx,
        );
    }

    /// Refresh the native agent's view of available skills
    pub fn refresh_skills(&mut self, cx: &mut Context<Self>) {
        if !self.has_open_project(cx) {
            return;
        }

        self.ensure_native_agent_connection(cx);
        let Some(connect_task) = self.connection_store.update(cx, |store, cx| {
            store
                .entry(&Agent::NativeAgent)
                .map(|entry| entry.read(cx).wait_for_connection())
        }) else {
            return;
        };
        let project = self.project.clone();
        cx.spawn(async move |_this, cx| -> Result<()> {
            let connected = connect_task.await?;
            if let Some(native_connection) = connected
                .connection
                .downcast::<agent::NativeAgentConnection>()
            {
                cx.update(|cx| native_connection.refresh_skills_for_project(project, cx));
            }
            Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn expand_message_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation_view) = self.active_conversation_view() else {
            return;
        };

        let Some(active_thread) = conversation_view.read(cx).root_thread_view() else {
            return;
        };

        active_thread.update(cx, |active_thread, cx| {
            active_thread.expand_message_editor(&ExpandMessageEditor, window, cx);
            active_thread.activation_focus_handle(cx).focus(window, cx);
        })
    }

    pub fn toggle_options_menu(
        &mut self,
        _: &ToggleOptionsMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.agent_panel_menu_handle.toggle(window, cx);
    }

    pub fn toggle_new_thread_menu(
        &mut self,
        _: &ToggleNewThreadMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        self.new_thread_menu_handle.toggle(window, cx);
    }

    pub fn increase_font_size(
        &mut self,
        action: &IncreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(1.0), cx);
    }

    pub fn decrease_font_size(
        &mut self,
        action: &DecreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(-1.0), cx);
    }

    fn handle_font_size_action(&mut self, persist: bool, delta: Pixels, cx: &mut Context<Self>) {
        match self.visible_font_size() {
            WhichFontSize::AgentFont => {
                if persist {
                    update_settings_file(self.fs.clone(), cx, move |settings, cx| {
                        let agent_ui_font_size =
                            ThemeSettings::get_global(cx).agent_ui_font_size(cx) + delta;
                        let agent_buffer_font_size =
                            ThemeSettings::get_global(cx).agent_buffer_font_size(cx) + delta;

                        let _ = settings.theme.agent_ui_font_size.insert(
                            f32::from(theme_settings::clamp_font_size(agent_ui_font_size)).into(),
                        );
                        let _ = settings.theme.agent_buffer_font_size.insert(
                            f32::from(theme_settings::clamp_font_size(agent_buffer_font_size))
                                .into(),
                        );
                    });
                } else {
                    theme_settings::adjust_agent_ui_font_size(cx, |size| size + delta);
                    theme_settings::adjust_agent_buffer_font_size(cx, |size| size + delta);
                }
            }
            WhichFontSize::None => {
                // The agent panel does not own this font size (e.g. when a
                // terminal is the visible surface). Let the action bubble up
                // to the workspace handler so the global buffer font size is
                // adjusted instead.
                cx.propagate();
            }
        }
    }

    pub fn reset_font_size(
        &mut self,
        action: &ResetBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.visible_font_size() {
            WhichFontSize::AgentFont => {
                if action.persist {
                    update_settings_file(self.fs.clone(), cx, move |settings, _| {
                        settings.theme.agent_ui_font_size = None;
                        settings.theme.agent_buffer_font_size = None;
                    });
                } else {
                    theme_settings::reset_agent_ui_font_size(cx);
                    theme_settings::reset_agent_buffer_font_size(cx);
                }
            }
            WhichFontSize::None => {
                // Let the workspace handler reset the global buffer font size
                // that the terminal uses.
                cx.propagate();
            }
        }
    }

    pub fn reset_agent_zoom(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        theme_settings::reset_agent_ui_font_size(cx);
        theme_settings::reset_agent_buffer_font_size(cx);
    }

    pub fn toggle_zoom(&mut self, _: &ToggleZoom, window: &mut Window, cx: &mut Context<Self>) {
        if self.zoomed {
            cx.emit(PanelEvent::ZoomOut);
        } else {
            if !self.focus_handle(cx).contains_focused(window, cx) {
                self.activation_focus_handle(cx).focus(window, cx);
            }
            cx.emit(PanelEvent::ZoomIn);
        }
    }

    pub(crate) fn open_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(
            Box::new(zed_actions::OpenSettingsPage {
                page: "AI".to_string(),
                target: None,
            }),
            cx,
        );
    }

    pub(crate) fn open_active_thread_as_markdown(
        &mut self,
        _: &OpenActiveThreadAsMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(conversation_view) = self.active_conversation_view()
            && let Some(active_thread) = conversation_view.read(cx).active_thread().cloned()
        {
            active_thread.update(cx, |thread, cx| {
                thread
                    .open_thread_as_markdown(workspace, window, cx)
                    .detach_and_log_err(cx);
            });
        }
    }

    pub fn open_thread_as_markdown(
        &mut self,
        thread_id: ThreadId,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(conversation_view) = self.conversation_view_for_id(&thread_id, cx).cloned() else {
            return false;
        };
        let Some(thread_view) = conversation_view.read(cx).root_thread_view() else {
            return false;
        };
        thread_view.update(cx, |thread, cx| {
            thread
                .open_thread_as_markdown(workspace, window, cx)
                .detach_and_log_err(cx);
        });
        true
    }

    fn copy_thread_to_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.active_native_agent_thread(cx) else {
            Self::show_deferred_toast(&self.workspace, "No active native thread to copy", cx);
            return;
        };

        let workspace = self.workspace.clone();
        let load_task = thread.read(cx).to_db(cx);

        cx.spawn_in(window, async move |_this, cx| {
            let db_thread = load_task.await;
            let shared_thread = SharedThread::from_db_thread(&db_thread);
            let thread_data = shared_thread.to_bytes()?;
            let encoded = base64::Engine::encode(&base64::prelude::BASE64_STANDARD, &thread_data);

            cx.update(|_window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(encoded));
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct ThreadCopiedToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<ThreadCopiedToast>(),
                                "Thread copied to clipboard (base64 encoded)",
                            )
                            .autohide(),
                            cx,
                        );
                    });
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn show_deferred_toast(
        workspace: &WeakEntity<workspace::Workspace>,
        message: &'static str,
        cx: &mut App,
    ) {
        let workspace = workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    struct ClipboardToast;
                    workspace.show_toast(
                        workspace::Toast::new(
                            workspace::notifications::NotificationId::unique::<ClipboardToast>(),
                            message,
                        )
                        .autohide(),
                        cx,
                    );
                });
            }
        });
    }

    fn load_thread_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_open_project(cx) {
            Self::show_deferred_toast(&self.workspace, "Open a project to load a thread", cx);
            return;
        }

        let Some(clipboard) = cx.read_from_clipboard() else {
            Self::show_deferred_toast(&self.workspace, "No clipboard content available", cx);
            return;
        };

        let Some(encoded) = clipboard.text() else {
            Self::show_deferred_toast(&self.workspace, "Clipboard does not contain text", cx);
            return;
        };

        let thread_data = match base64::Engine::decode(&base64::prelude::BASE64_STANDARD, &encoded)
        {
            Ok(data) => data,
            Err(_) => {
                Self::show_deferred_toast(
                    &self.workspace,
                    "Failed to decode clipboard content (expected base64)",
                    cx,
                );
                return;
            }
        };

        let shared_thread = match SharedThread::from_bytes(&thread_data) {
            Ok(thread) => thread,
            Err(_) => {
                Self::show_deferred_toast(
                    &self.workspace,
                    "Failed to parse thread data from clipboard",
                    cx,
                );
                return;
            }
        };

        let db_thread = shared_thread.to_db_thread();
        let session_id = acp_v2::SessionId::new(uuid::Uuid::new_v4().to_string());
        let thread_store = self.thread_store.clone();
        let title = db_thread.title.clone();
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |this, cx| {
            thread_store
                .update(cx, |store, cx| {
                    store.save_thread(session_id.clone(), db_thread, Default::default(), cx)
                })
                .await?;

            this.update_in(cx, |this, window, cx| {
                this.open_thread(session_id, None, Some(title), window, cx);
            })?;

            this.update_in(cx, |_, _window, cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct ThreadLoadedToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<ThreadLoadedToast>(),
                                "Thread loaded from clipboard",
                            )
                            .autohide(),
                            cx,
                        );
                    });
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn show_thread_metadata(
        &mut self,
        _: &ShowThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.active_thread_id(cx) else {
            Self::show_deferred_toast(&self.workspace, "No active thread", cx);
            return;
        };

        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            Self::show_deferred_toast(&self.workspace, "Thread metadata store not available", cx);
            return;
        };

        let Some(metadata) = store.read(cx).entry(thread_id).cloned() else {
            Self::show_deferred_toast(&self.workspace, "No metadata found for active thread", cx);
            return;
        };

        let json = thread_metadata_to_debug_json(&metadata);
        let text = serde_json::to_string_pretty(&json).unwrap_or_default();
        let title = format!("Thread Metadata: {}", metadata.display_title());

        self.open_json_buffer(title, text, window, cx);
    }

    fn show_all_sidebar_thread_metadata(
        &mut self,
        _: &ShowAllSidebarThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            Self::show_deferred_toast(&self.workspace, "Thread metadata store not available", cx);
            return;
        };

        let entries: Vec<serde_json::Value> = store
            .read(cx)
            .entries()
            .filter(|t| !t.archived)
            .map(thread_metadata_to_debug_json)
            .collect();

        let json = serde_json::Value::Array(entries);
        let text = serde_json::to_string_pretty(&json).unwrap_or_default();

        self.open_json_buffer("All Sidebar Thread Metadata".to_string(), text, window, cx);
    }

    fn open_json_buffer(
        &self,
        title: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let json_language = self.language_registry.language_for_name("JSON");
        let project = self.project.clone();
        let workspace = self.workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let json_language = json_language.await.ok();

                let buffer = project
                    .update(cx, |project, cx| {
                        project.create_buffer(json_language, false, cx)
                    })
                    .await?;

                buffer.update(cx, |buffer, cx| {
                    buffer.set_text(text, cx);
                    buffer.set_capability(language::Capability::ReadWrite, cx);
                });

                workspace.update_in(cx, |workspace, window, cx| {
                    let buffer =
                        cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.clone()));

                    workspace.add_item_to_active_pane(
                        Box::new(cx.new(|cx| {
                            let mut editor =
                                Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                            editor.set_breadcrumb_header(title);
                            editor.disable_mouse_wheel_zoom();
                            editor
                        })),
                        None,
                        true,
                        window,
                        cx,
                    );
                })?;

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    pub fn workspace_id(&self) -> Option<WorkspaceId> {
        self.workspace_id
    }

    pub fn retained_threads(&self) -> &HashMap<ThreadId, Entity<ConversationView>> {
        &self.retained_threads
    }

    pub fn active_conversation_view(&self) -> Option<&Entity<ConversationView>> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => Some(conversation_view),
            _ => None,
        }
    }

    pub(crate) fn visible_conversation_view(&self) -> Option<&Entity<ConversationView>> {
        match self.visible_surface() {
            VisibleSurface::AgentThread(conversation_view) => Some(conversation_view),
            _ => None,
        }
    }

    fn toggle_terminal_thread_search(
        &mut self,
        _: &crate::ToggleSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self
            .active_terminal_id()
            .and_then(|terminal_id| self.terminals.get_mut(&terminal_id))
        else {
            cx.propagate();
            return;
        };

        let terminal_view = terminal.view.clone();
        let search_bar = terminal
            .search_bar
            .get_or_insert_with(|| cx.new(|cx| BufferSearchBar::new(None, window, cx)))
            .clone();
        let deployed = search_bar.update(cx, |search_bar, cx| {
            let terminal_item: &dyn ItemHandle = &terminal_view;
            search_bar.set_active_pane_item(Some(terminal_item), window, cx);
            search_bar.deploy(&DeployBufferSearch::find(), None, window, cx)
        });
        if deployed {
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }

    pub fn conversation_view_for_id(
        &self,
        thread_id: &ThreadId,
        cx: &App,
    ) -> Option<&Entity<ConversationView>> {
        self.retained_threads.get(thread_id).or_else(|| {
            if let Some(view) = self.active_conversation_view()
                && view.read(cx).thread_id == *thread_id
            {
                Some(view)
            } else {
                None
            }
        })
    }

    pub fn regenerate_thread_title(
        &mut self,
        thread_id: ThreadId,
        cx: &mut Context<Self>,
    ) -> ThreadTitleRegenerationResult {
        let Some(conversation_view) = self.conversation_view_for_id(&thread_id, cx).cloned() else {
            return ThreadTitleRegenerationResult::NotOpen;
        };
        Self::regenerate_conversation_thread_title(conversation_view, cx)
    }

    fn regenerate_conversation_thread_title(
        conversation_view: Entity<ConversationView>,
        cx: &mut App,
    ) -> ThreadTitleRegenerationResult {
        let Some(thread) = conversation_view.read(cx).as_native_thread(cx) else {
            return ThreadTitleRegenerationResult::NotOpen;
        };
        let thread_id = conversation_view.read(cx).parent_id();
        thread.update(cx, |thread, cx| {
            if thread.is_generating_title() {
                ThreadTitleRegenerationResult::AlreadyGenerating
            } else if thread.summarization_model().is_none() {
                ThreadTitleRegenerationResult::NoModel
            } else if thread.regenerate_title_with_callback(cx, move |title, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.set_generated_title(thread_id, title, cx);
                });
            }) {
                ThreadTitleRegenerationResult::Started
            } else {
                ThreadTitleRegenerationResult::AlreadyGenerating
            }
        })
    }

    pub fn conversation_views(&self) -> Vec<Entity<ConversationView>> {
        self.active_conversation_view()
            .into_iter()
            .cloned()
            .chain(self.retained_threads.values().cloned())
            .collect()
    }

    pub fn active_thread_view(&self, cx: &App) -> Option<Entity<ThreadView>> {
        let server_view = self.active_conversation_view()?;
        server_view.read(cx).root_thread_view()
    }

    pub fn active_agent_thread(&self, cx: &App) -> Option<Entity<AcpThread>> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.read(cx).root_thread(cx)
            }
            _ => None,
        }
    }

    pub fn is_retained_thread(&self, id: &ThreadId) -> bool {
        self.retained_threads.contains_key(id)
    }

    pub fn cancel_thread(&self, thread_id: &ThreadId, cx: &mut Context<Self>) -> bool {
        let conversation_views = self
            .active_conversation_view()
            .into_iter()
            .chain(self.retained_threads.values());

        for conversation_view in conversation_views {
            if *thread_id == conversation_view.read(cx).thread_id {
                if let Some(thread_view) = conversation_view.read(cx).root_thread_view() {
                    thread_view.update(cx, |view, cx| view.cancel_generation(cx));
                    return true;
                }
            }
        }
        false
    }

    fn update_thread_work_dirs(&self, cx: &mut Context<Self>) {
        let new_work_dirs = self.project.read(cx).default_path_list(cx);
        let new_worktree_paths = self.project.read(cx).worktree_paths(cx);

        if let Some(conversation_view) = self.active_conversation_view() {
            conversation_view.update(cx, |conversation_view, cx| {
                conversation_view.set_work_dirs(new_work_dirs.clone(), cx);
            });
        }

        for conversation_view in self.retained_threads.values() {
            conversation_view.update(cx, |conversation_view, cx| {
                conversation_view.set_work_dirs(new_work_dirs.clone(), cx);
            });
        }

        if self.project.read(cx).is_via_collab() {
            return;
        }

        // Update metadata store so threads' path lists stay in sync with
        // the project's current worktrees. Without this, threads saved
        // before a worktree was added would have stale paths and not
        // appear under the correct sidebar group.
        let mut thread_ids: Vec<ThreadId> = self.retained_threads.keys().copied().collect();
        if let Some(active_id) = self.active_thread_id(cx) {
            thread_ids.push(active_id);
        }
        if !thread_ids.is_empty() {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.update_worktree_paths(&thread_ids, new_worktree_paths, cx);
            });
        }
    }

    fn retain_running_thread(&mut self, old_view: BaseView, cx: &mut Context<Self>) {
        let BaseView::AgentThread { conversation_view } = old_view else {
            return;
        };

        if self
            .draft_thread
            .as_ref()
            .is_some_and(|d| d.entity_id() == conversation_view.entity_id())
        {
            if self.draft_has_content(&conversation_view, cx) {
                let thread_id = conversation_view.read(cx).thread_id;
                self.draft_thread = None;
                self._draft_editor_observation = None;
                self.insert_retained_thread(thread_id, conversation_view, cx);
                self.cleanup_retained_threads(cx);
            }
            return;
        }

        let thread_id = conversation_view.read(cx).thread_id;

        if self.retained_threads.contains_key(&thread_id) {
            return;
        }

        self.insert_retained_thread(thread_id, conversation_view, cx);
        self.cleanup_retained_threads(cx);
    }

    fn insert_retained_thread(
        &mut self,
        thread_id: ThreadId,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        self.retained_threads
            .insert(thread_id, conversation_view.clone());
        self.observe_retained_thread(thread_id, conversation_view, cx);
    }

    fn observe_retained_thread(
        &mut self,
        thread_id: ThreadId,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        let subscription = if let Some(acp_thread) = conversation_view.read(cx).root_thread(cx) {
            let subscription = cx.subscribe(&acp_thread, |this, acp_thread, event, cx| {
                if matches!(
                    event,
                    AcpThreadEvent::StatusChanged
                        | AcpThreadEvent::SubmissionUpdated(_)
                        | AcpThreadEvent::ToolAuthorizationReceived(_)
                        | AcpThreadEvent::ElicitationResponded(_)
                ) && acp_thread.read(cx).is_idle_for_retention()
                {
                    this.cleanup_retained_threads(cx);
                }
            });
            subscription
        } else {
            cx.observe(&conversation_view, move |this, conversation_view, cx| {
                if conversation_view.read(cx).root_thread(cx).is_some() {
                    this.observe_retained_thread(thread_id, conversation_view, cx);
                }
            })
        };
        self.retained_thread_subscriptions
            .insert(thread_id, subscription);
    }

    fn remove_retained_thread(&mut self, thread_id: &ThreadId) -> Option<Entity<ConversationView>> {
        self.retained_thread_subscriptions.remove(thread_id);
        self.retained_threads.remove(thread_id)
    }

    fn cleanup_retained_threads(&mut self, cx: &App) {
        let mut potential_removals = self
            .retained_threads
            .iter()
            .filter(|(id, view)| {
                if ThreadFamilies::has_open_creator(**id, cx) {
                    return false;
                }
                let view = view.read(cx);
                if view.has_pending_selections() || view.has_saved_input() {
                    return false;
                }
                let Some(thread_view) = view.root_thread_view() else {
                    return true;
                };
                let thread = thread_view.read(cx).thread.read(cx);
                // Closing a thread would end the work that goes on in the background.
                thread.connection().supports_load_session()
                    && thread.is_idle_for_retention()
                    && thread.background_activity(cx).is_empty()
            })
            .collect::<Vec<_>>();

        let max_idle = AgentSettings::get_global(cx).max_idle_retained_threads;

        potential_removals.sort_unstable_by_key(|(_, view)| view.read(cx).updated_at(cx));
        let n = potential_removals.len().saturating_sub(max_idle);
        let to_remove = potential_removals
            .into_iter()
            .map(|(id, _)| *id)
            .take(n)
            .collect::<Vec<_>>();
        for id in to_remove {
            self.remove_retained_thread(&id);
        }
    }

    pub(crate) fn active_native_agent_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.read(cx).as_native_thread(cx)
            }
            _ => None,
        }
    }

    fn set_base_view(
        &mut self,
        new_view: BaseView,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_view = std::mem::replace(&mut self.base_view, new_view);
        self.retain_running_thread(old_view, cx);

        if let BaseView::AgentThread { conversation_view } = &self.base_view {
            let conversation_view = conversation_view.read(cx);
            let thread_agent = conversation_view.agent_key().clone();
            self.selected_pool = ThreadMetadataStore::global(cx)
                .read(cx)
                .pool_pick(conversation_view.thread_id)
                .map(|pick| SelectedPool {
                    name: pick.pool.clone(),
                    account: pick.account.clone(),
                    reason: PickReason::Selected,
                });
            if self.selected_agent != thread_agent {
                self.selected_agent = thread_agent;
                self.serialize(cx);
            }
        }

        self.refresh_base_view_subscriptions(window, cx);

        if focus {
            self.activation_focus_handle(cx).focus(window, cx);
        }
        cx.emit(AgentPanelEvent::ActiveViewChanged);
        self.repick_old_draft(window, cx);
    }

    fn refresh_base_view_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._base_view_observation = match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                self._thread_view_subscription =
                    Self::subscribe_to_active_thread_view(conversation_view, window, cx);
                let focus_handle = conversation_view.focus_handle(cx);
                self._active_thread_focus_subscription =
                    Some(cx.on_focus_in(&focus_handle, window, |_this, _window, cx| {
                        cx.emit(AgentPanelEvent::ActiveViewFocused);
                        cx.notify();
                    }));
                let cv = conversation_view.clone();
                self.observe_active_draft_for_empty_editor(&cv, cx);
                Some(cx.observe_in(&cv, window, |this, server_view, window, cx| {
                    this._thread_view_subscription =
                        Self::subscribe_to_active_thread_view(&server_view, window, cx);
                    this.observe_active_draft_for_empty_editor(&server_view, cx);
                    cx.emit(AgentPanelEvent::ActiveViewChanged);
                    this.serialize(cx);
                    cx.notify();
                }))
            }
            BaseView::Terminal { terminal_id } => {
                self._thread_view_subscription = None;
                if let Some(terminal) = self.terminals.get(terminal_id) {
                    let terminal_id = *terminal_id;
                    let focus_handle = terminal.view.focus_handle(cx);
                    self._active_thread_focus_subscription =
                        Some(
                            cx.on_focus_in(&focus_handle, window, move |this, _window, cx| {
                                if let Some(terminal) = this.terminals.get_mut(&terminal_id) {
                                    terminal.has_notification = false;
                                }
                                cx.emit(AgentPanelEvent::ActiveViewFocused);
                                cx.notify();
                            }),
                        );
                } else {
                    self._active_thread_focus_subscription = None;
                }
                None
            }
            BaseView::Uninitialized => {
                self._thread_view_subscription = None;
                self._active_thread_focus_subscription = None;
                None
            }
        };
        self.serialize(cx);
    }

    fn visible_surface(&self) -> VisibleSurface<'_> {
        match &self.base_view {
            BaseView::Uninitialized => VisibleSurface::Uninitialized,
            BaseView::AgentThread { conversation_view } => {
                VisibleSurface::AgentThread(conversation_view)
            }
            BaseView::Terminal { terminal_id } => self
                .terminals
                .get(terminal_id)
                .map(|terminal| VisibleSurface::Terminal(&terminal.view))
                .unwrap_or(VisibleSurface::Uninitialized),
        }
    }

    fn visible_font_size(&self) -> WhichFontSize {
        self.base_view.which_font_size_used()
    }

    fn subscribe_to_active_thread_view(
        server_view: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        server_view.read(cx).root_thread_view().map(|tv| {
            cx.subscribe_in(
                &tv,
                window,
                |this, _view, event: &AcpThreadViewEvent, _window, cx| match event {
                    AcpThreadViewEvent::Interacted => {
                        let Some(thread_id) = this.active_thread_id(cx) else {
                            return;
                        };
                        // If the draft was the active thread, it has now been
                        // promoted to a real thread. Clear the ephemeral
                        // pointer; the ConversationView itself stays put as
                        // the active base view.
                        if this
                            .draft_thread
                            .as_ref()
                            .is_some_and(|draft| draft.read(cx).thread_id == thread_id)
                        {
                            this.draft_thread = None;
                            this._draft_editor_observation = None;
                        }
                        this.remove_retained_thread(&thread_id);
                        cx.emit(AgentPanelEvent::ThreadInteracted { thread_id });
                    }
                },
            )
        })
    }

    fn migrate_agent_server_from_extensions(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.project.update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store.migrate_agent_server_from_extensions(id, project.fs().clone(), cx);
            });
        });
    }

    pub fn new_agent_thread_with_external_source_prompt(
        &mut self,
        external_source_prompt: Option<ExternalSourcePrompt>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_thread(
            None,
            None,
            None,
            None,
            external_source_prompt.map(AgentInitialContent::from),
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
    }

    pub fn load_agent_thread(
        &mut self,
        agent: Agent,
        thread_id: ThreadId,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(store) = ThreadMetadataStore::try_global(cx) {
            store.update(cx, |store, cx| {
                store.unarchive(thread_id, cx);
            });
        }

        // Check if the active view already holds this thread.
        if let BaseView::AgentThread { conversation_view } = &self.base_view {
            if conversation_view.read(cx).thread_id == thread_id {
                cx.emit(AgentPanelEvent::ActiveViewChanged);
                return;
            }
        }

        // Check if the thread is already in memory — either as the
        // ephemeral draft pointer or in retained_threads. Either way we
        // can just reactivate without touching storage.
        if let Some(draft) = self.draft_thread.clone()
            && draft.read(cx).thread_id == thread_id
        {
            self.set_base_view(
                BaseView::AgentThread {
                    conversation_view: draft,
                },
                focus,
                window,
                cx,
            );
            return;
        }
        if let Some(conversation_view) = self.remove_retained_thread(&thread_id) {
            self.try_make_empty_draft_ephemeral(conversation_view.clone(), cx);
            self.set_base_view(
                BaseView::AgentThread { conversation_view },
                focus,
                window,
                cx,
            );
            return;
        }

        // Not in memory. Build a fresh ConversationView. For drafts we
        // also seed the message editor with any prompt text the user had
        // typed before closing the window (persisted in the scoped kvp
        // draft-prompt store).
        let (is_draft, saved_title) = ThreadMetadataStore::try_global(cx)
            .and_then(|store| {
                store
                    .read(cx)
                    .entry(thread_id)
                    .map(|metadata| (metadata.is_draft(), metadata.title.clone()))
            })
            .unwrap_or((false, None));
        // Callers such as thread mentions pass a title captured when they were
        // created, which can be stale or the default title. Restoring that on
        // load would overwrite the title this thread last showed.
        let title = saved_title.or(title);
        let initial_content = is_draft
            .then(|| crate::draft_prompt_store::read(thread_id, cx))
            .flatten()
            .map(|blocks| AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            });

        self.external_thread(
            Some(agent),
            Some(thread_id),
            work_dirs,
            title,
            initial_content,
            focus,
            source,
            window,
            cx,
        );
    }

    /// Reopens a closed thread like a thread created by an agent, leaving the active one alone.
    pub(crate) fn load_thread_in_background(
        &mut self,
        agent: Agent,
        thread_id: ThreadId,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ConversationView> {
        let work_dirs = ThreadMetadataStore::try_global(cx).and_then(|store| {
            let metadata = store.read(cx).entry(thread_id)?;
            Some(metadata.folder_paths().clone())
        });
        let selected_agent = self.selected_agent.clone();
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            Some(thread_id),
            work_dirs,
            Some(title),
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_selected_agent_and_persist(selected_agent, cx);
        self.insert_retained_thread(thread_id, thread.conversation_view.clone(), cx);
        thread.conversation_view
    }

    pub(crate) fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub(crate) fn show_thread(
        panel: &Entity<Self>,
        agent: Agent,
        thread_id: ThreadId,
        title: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        window.activate_window();
        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.activate(workspace.clone(), None, window, cx)
            });
        }
        let work_dirs = ThreadMetadataStore::try_global(cx).and_then(|store| {
            let metadata = store.read(cx).entry(thread_id)?;
            Some(metadata.folder_paths().clone())
        });
        panel.update(cx, |panel, cx| {
            panel.load_agent_thread(
                agent,
                thread_id,
                work_dirs,
                Some(title),
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });
        workspace.update(cx, |workspace, cx| {
            workspace.focus_panel::<Self>(window, cx);
        });
    }

    pub(crate) fn create_agent_thread_with_server(
        &mut self,
        agent: Agent,
        server_override: Option<Rc<dyn AgentServer>>,
        resume_thread_id: Option<ThreadId>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        model_override: Option<String>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AgentThread {
        let resume_session_id = resume_thread_id.and_then(|tid| {
            ThreadMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).entry(tid).and_then(|m| m.session_id.clone()))
        });
        self.create_agent_thread_inner(
            agent,
            server_override,
            resume_thread_id,
            resume_session_id.map(ExistingSession::ById),
            work_dirs,
            title,
            initial_content,
            model_override,
            source,
            window,
            cx,
        )
    }

    fn create_agent_thread_inner(
        &mut self,
        agent: Agent,
        server_override: Option<Rc<dyn AgentServer>>,
        resume_thread_id: Option<ThreadId>,
        existing_session: Option<ExistingSession>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        model_override: Option<String>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AgentThread {
        let thread_id = resume_thread_id.unwrap_or_else(ThreadId::new);

        let is_pool_pick = self
            .selected_pool
            .as_ref()
            .is_some_and(|pool| pool.account == agent.id());
        // The user chose the pool, not this account, so other projects shouldn't start with it.
        if !is_pool_pick {
            self.set_selected_agent_and_persist(agent.clone(), cx);
        }

        let conversation_view = self.build_conversation_view(
            agent,
            server_override,
            thread_id,
            existing_session,
            work_dirs,
            title,
            initial_content,
            source,
            window,
            cx,
        );
        self.track_conversation_view(&conversation_view, window, cx);

        if let Some(model) = model_override {
            self.override_native_model(&conversation_view, model, cx);
        }

        AgentThread { conversation_view }
    }

    fn override_native_model(
        &self,
        conversation_view: &Entity<ConversationView>,
        model: String,
        cx: &mut Context<Self>,
    ) {
        // The native thread is constructed asynchronously after the
        // connection establishes. Wait for the first `RootThreadUpdated`
        // event that yields a native thread, then apply the override once.
        let applied = Cell::new(false);
        cx.subscribe(
            conversation_view,
            move |_this, view, _event: &RootThreadUpdated, cx| {
                if applied.get() {
                    return;
                }
                let Some(native_thread) = view.read(cx).as_native_thread(cx) else {
                    return;
                };
                apply_native_model_override(&native_thread, &model, cx);
                applied.set(true);
            },
        )
        .detach();
    }

    /// Creates the view of a thread, which the panel doesn't know yet.
    fn build_conversation_view(
        &self,
        agent: Agent,
        server_override: Option<Rc<dyn AgentServer>>,
        thread_id: ThreadId,
        existing_session: Option<ExistingSession>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ConversationView> {
        let workspace = self.workspace.clone();
        let project = self.project.clone();
        let server = server_override
            .unwrap_or_else(|| agent.server(self.fs.clone(), self.thread_store.clone()));
        let thread_store = server
            .clone()
            .downcast::<agent::NativeAgentServer>()
            .is_some()
            .then(|| self.thread_store.clone());

        let connection_store = self.connection_store.clone();

        cx.new(|cx| {
            crate::ConversationView::new(
                server,
                connection_store,
                agent,
                existing_session,
                Some(thread_id),
                work_dirs,
                title,
                initial_content,
                workspace.clone(),
                project,
                thread_store,
                source,
                window,
                cx,
            )
        })
    }

    fn track_conversation_view(
        &self,
        conversation_view: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        ThreadFamilies::register(
            conversation_view,
            cx.weak_entity(),
            window.window_handle(),
            &self.project,
            cx,
        );

        cx.observe_in(
            conversation_view,
            window,
            |this, server_view, window, cx| {
                let is_active = this
                    .active_conversation_view()
                    .is_some_and(|active| active.entity_id() == server_view.entity_id());
                if is_active {
                    cx.emit(AgentPanelEvent::ActiveViewChanged);
                    this.serialize(cx);
                } else {
                    cx.emit(AgentPanelEvent::EntryChanged);
                }
                this.ensure_sibling_host_installed(&server_view, window, cx);
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            conversation_view,
            window,
            |this, view, _: &StartFailed, window, cx| this.move_failed_start(view, window, cx),
        )
        .detach();

        // Try installing the host eagerly as well, in case the connection is
        // already established by the time the observe fires.
        self.ensure_sibling_host_installed(conversation_view, window, cx);
    }

    fn ensure_sibling_host_installed(
        &self,
        conversation_view: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cx.has_flag::<CreateThreadToolFeatureFlag>() {
            return;
        }
        let Some(native_connection) = conversation_view.read(cx).as_native_connection(cx) else {
            return;
        };
        let host = Rc::new(AgentPanelSiblingHost::new(
            cx.weak_entity(),
            window.window_handle(),
        )) as Rc<dyn agent::SiblingThreadHost>;
        native_connection.0.update(cx, |native_agent, _cx| {
            native_agent.set_sibling_thread_host(host);
        });
    }

    fn active_thread_has_messages(&self, cx: &App) -> bool {
        self.active_agent_thread(cx)
            .is_some_and(|thread| !thread.read(cx).entries().is_empty())
    }

    /// Whether the active view is in the **ephemeral** new-draft slot
    pub fn active_view_is_new_draft(&self, cx: &App) -> bool {
        self.draft_thread.as_ref().is_some_and(|draft| {
            draft
                .read(cx)
                .root_thread(cx)
                .is_some_and(|thread| thread.read(cx).is_draft_thread())
                && self
                    .active_conversation_view()
                    .is_some_and(|active| active.entity_id() == draft.entity_id())
        })
    }
    /// Whether the active thread is any kind of draft
    pub fn active_thread_is_draft(&self, cx: &App) -> bool {
        self.active_agent_thread(cx)
            .is_some_and(|thread| thread.read(cx).is_draft_thread())
    }
}

/// Apply a `provider/model-id` model override to a freshly-created native thread.
/// Best-effort: logs an error and leaves the default model in place if the
/// string can't be parsed or the model isn't registered.
pub(crate) fn apply_native_model_override(
    thread: &Entity<agent::Thread>,
    model_id: &str,
    cx: &mut App,
) {
    let Some(selected) = parse_provider_slash_model(model_id) else {
        log::warn!(
            "create_thread: could not parse model override {model_id:?}; expected `provider/model-id`"
        );
        return;
    };
    let model = LanguageModelRegistry::global(cx)
        .update(cx, |registry, cx| registry.select_model(&selected, cx));
    let Some(model) = model else {
        log::warn!(
            "create_thread: no model registered for {model_id:?}; using thread's default model"
        );
        return;
    };
    thread.update(cx, |thread, cx| {
        thread.set_model(model, cx);
    });
}

fn parse_provider_slash_model(input: &str) -> Option<language_model::SelectedModel> {
    let (provider, model) = input.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(language_model::SelectedModel {
        provider: language_model::LanguageModelProviderId::from(provider.to_string()),
        model: language_model::LanguageModelId::from(model.to_string()),
    })
}

/// Picks an account once its usage is up to date, and fails if none can be used.
pub(crate) async fn pick_from_pool(
    panel: &WeakEntity<AgentPanel>,
    pool: SharedString,
    reason: PickReason,
    describe: fn(&Blocked, &str, &Entity<Project>, &App) -> String,
    cx: &mut gpui::AsyncApp,
) -> Result<ChosenAgent> {
    let refreshed = panel.update(cx, |panel, cx| {
        let accounts = panel.refresh_pool(&pool, cx);
        let usage_store = AccountUsageStore::try_global(cx)?;
        Some(AccountUsageStore::wait_for_refresh(
            &usage_store,
            accounts,
            cx,
        ))
    })?;
    if let Some(refreshed) = refreshed {
        let executor = cx.background_executor().clone();
        if refreshed
            .with_timeout(MAX_REFRESH_WAIT, &executor)
            .await
            .is_err()
        {
            log::info!("Picking from {pool} without waiting longer for its usage");
        }
    }
    // Reserving the place in the same step lets calls that run in parallel see each other.
    panel.update(cx, |panel, cx| {
        let project = &panel.project;
        let pick = agent_pools::pick_account(&pool, project, cx).with_context(|| {
            format!("None of the agents in {pool} are available in this project")
        })?;
        let name = agent_pools::account_name(&pick.account, project, cx);
        let blocked = pick.blocked.clone();
        let pick = pick.into_record(pool, reason);
        if let Some(blocked) = blocked {
            anyhow::bail!(describe(&blocked, &pick.pool, project, cx));
        }
        let account = AccountKey::new(pick.account.clone(), project, cx);
        Ok(ChosenAgent {
            agent: pick.account.clone().into(),
            name,
            pick: Some((pick, Place::reserve(account, cx))),
        })
    })?
}

/// Bridges agent-side `SiblingThreadHost` calls to `AgentPanel`. Constructed
/// and installed on a `NativeAgent` by the agent panel when a native-agent
/// thread is created.
pub(crate) struct AgentPanelSiblingHost {
    panel: WeakEntity<AgentPanel>,
    window: gpui::AnyWindowHandle,
}

impl AgentPanelSiblingHost {
    pub(crate) fn new(panel: WeakEntity<AgentPanel>, window: gpui::AnyWindowHandle) -> Self {
        Self { panel, window }
    }
}

impl AgentPanelSiblingHost {
    /// Decides what a new thread runs on: what the call names, or else what the calling thread
    /// uses. A pool's pick keeps its place until the choice is used or dropped.
    pub(crate) async fn choose_agent(
        &self,
        caller: Option<&acp_v2::SessionId>,
        name: Option<&str>,
        cx: &mut gpui::AsyncApp,
    ) -> Result<ChosenAgent> {
        if let Some(caller) = caller {
            cx.update(|cx| ThreadFamilies::check_can_create(caller, cx))?;
        }
        let (choice, reason) = self.panel.read_with(cx, |panel, cx| {
            let project = &panel.project;
            if let Some(name) = name {
                // The model gets this error at once, instead of a thread that silently fails to
                // launch in the user's sidebar.
                let choice = AgentChoice::named(name, project, cx).with_context(|| {
                    format!(
                        "Unknown agent id {name:?}. Call `list_agents_and_models` to see the \
                         agents and pools available for `create_thread`."
                    )
                })?;
                return anyhow::Ok((choice, PickReason::Named));
            }
            Ok(
                match caller.and_then(|caller| ThreadFamilies::thread_and_agent(caller, cx)) {
                    Some((thread_id, agent)) => (
                        AgentChoice::of_thread(thread_id, agent, project, cx),
                        PickReason::Parent,
                    ),
                    None => match agent_pools::project_default(project, cx) {
                        Some(default) => (default, PickReason::ProjectDefault),
                        None => (panel.selected_choice(cx), PickReason::Selected),
                    },
                },
            )
        })??;
        match choice {
            AgentChoice::Agent(agent) => self.panel.read_with(cx, |panel, cx| ChosenAgent {
                name: agent_pools::account_name(&agent.id(), &panel.project, cx),
                agent,
                pick: None,
            }),
            AgentChoice::Pool(pool) => {
                pick_from_pool(&self.panel, pool, reason, Blocked::describe_for_agents, cx).await
            }
        }
    }

    /// Opens the other project that a new thread should start in.
    async fn open_project(
        caller_panel: &WeakEntity<AgentPanel>,
        request: &agent::SiblingThreadRequest,
        chosen: &ChosenAgent,
        cx: &mut gpui::AsyncApp,
    ) -> Result<(WeakEntity<AgentPanel>, gpui::AnyWindowHandle)> {
        // The folders of a remote project are on another computer, where these paths would
        // mean something else.
        let is_local = caller_panel.read_with(cx, |panel, cx| panel.project.read(cx).is_local())?;
        anyhow::ensure!(
            is_local,
            "Threads in other projects can only be created from a local project"
        );
        let (panel, window) = remote_access::open_folders(&request.project_folders, cx).await?;
        remote_access::find_choice(&panel, chosen.agent.id().as_ref(), cx).await?;
        if request.use_new_worktree {
            // The repositories of a project that was just opened are only known after this.
            panel
                .read_with(cx, |panel, cx| {
                    panel.project.read(cx).wait_for_initial_scan(cx)
                })
                .await;
        }
        Ok((panel.downgrade(), window))
    }

    pub(crate) fn create_thread_on(
        &self,
        chosen: ChosenAgent,
        caller: Option<acp_v2::SessionId>,
        request: agent::SiblingThreadRequest,
        cx: &mut gpui::AsyncApp,
    ) -> Task<Result<agent::SiblingThreadInfo>> {
        let panel = self.panel.clone();
        let window = self.window;
        cx.spawn(async move |cx| {
            let (panel, window) = if request.project_folders.is_empty() {
                (panel, window)
            } else {
                Self::open_project(&panel, &request, &chosen, cx).await?
            };
            let initial_content = AgentInitialContent::ContentBlock {
                blocks: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    request.prompt.clone(),
                ))],
                auto_submit: true,
            };

            let title: SharedString = request.title.clone();
            let options = CreateThreadOptions {
                title: Some(title.clone()),
                initial_content: Some(initial_content),
                agent: Some(chosen.agent.clone()),
                model: request.model.clone(),
                work_dirs: None,
            };

            // If the caller asked for a fresh worktree, open a new workspace
            // backed by a linked git worktree of each git repo in the source
            // project — the same flow the user gets when they pick "Create
            // worktree" from the worktree picker. The sibling thread is then
            // created inside the new workspace's agent panel, so it lives
            // alongside any threads the user would create there manually.
            let mut worktree_warning: Option<String> = None;
            let target_panel = if request.use_new_worktree {
                let workspace = panel.read_with(cx, |panel, _cx| panel.workspace.clone())?;
                let workspace = workspace
                    .upgrade()
                    .ok_or_else(|| anyhow!("Source workspace is no longer available"))?;
                // The branch target follows the existing UI semantics: when
                // `base_ref` is set, treat it as the ref to base off of
                // (resolved like `git switch --detach <ref>`); otherwise base
                // off the current HEAD. Either way the new worktrees are in
                // detached HEAD state — the agent can attach to a branch via
                // git afterwards.
                let branch_target = match request.base_ref.as_ref() {
                    Some(ref_name) => zed_actions::NewWorktreeBranchTarget::ExistingBranch {
                        name: ref_name.clone(),
                    },
                    None => zed_actions::NewWorktreeBranchTarget::CurrentBranch,
                };
                let action = zed_actions::CreateWorktree {
                    worktree_name: request.worktree_name.clone(),
                    branch_target,
                };
                let creation = window.update(cx, |_root, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        git_ui_core::worktree_service::create_worktree_workspace(
                            workspace, &action, window, None, cx,
                        )
                    })
                })?;
                let created = creation
                    .await
                    .context("failed to create worktree workspace")?;
                // The creation flow tells us when the project had multiple
                // worktrees of the same underlying repo, which it consolidates
                // into one new worktree — flag it so the calling agent knows
                // the result may not reflect every source worktree's state.
                if created.consolidated_worktrees {
                    worktree_warning = Some(
                        "The project contained multiple worktrees backed by the same git \
                         repository, so they were consolidated into a single new worktree. \
                         The new thread's worktree is based on one of them and may not \
                         reflect the exact state of the others."
                            .to_string(),
                    );
                }
                // Locate the agent panel on the new workspace. We rely on
                // the panel having registered by the time
                // `create_worktree_workspace` returns — `open_worktree_workspace`
                // explicitly awaits `take_panels_task` and the initial scan.
                created
                    .workspace
                    .read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))
                    .ok_or_else(|| anyhow!("new workspace did not register an agent panel"))?
                    .downgrade()
            } else {
                panel.clone()
            };
            // Both the source panel and any newly-opened worktree workspace
            // live in the same OS window (the new workspace is a tab on the
            // existing MultiWorkspace), so the original window handle is
            // still the right context for the `create_thread_with_options`
            // call regardless of which panel ends up the target.
            let target_window = window;

            // Checked again because other threads may have been created during the awaits above.
            if let Some(caller) = &caller {
                cx.update(|cx| ThreadFamilies::check_can_create(caller, cx))?;
            }

            // We deliberately don't wait for the new thread's session to
            // become available here: other tools identify the thread by its
            // `ThreadId`, which exists before the agent has connected.
            let agent_id = chosen.agent.id();
            let pool = chosen.pick.as_ref().map(|(pick, _)| pick.pool.to_string());
            let thread_id = target_window.update(cx, |_root, window, cx| {
                target_panel.update(cx, |panel, cx| {
                    let thread_id = panel.create_thread_with_options(
                        options,
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    );
                    if let Some((pick, place)) = chosen.pick {
                        panel.save_pool_pick(thread_id, Some(pick), cx);
                        if let Some(view) = panel.retained_threads.get(&thread_id) {
                            place.hold_until_first_turn(view, cx);
                        }
                    }
                    thread_id
                })
            })??;

            cx.update(|cx| {
                if let Some(creator) =
                    caller.and_then(|caller| ThreadFamilies::thread_for_session(&caller, cx))
                {
                    ThreadFamilies::set_creator(thread_id, creator, Some(title.clone()), cx);
                }
            });

            Ok(agent::SiblingThreadInfo {
                thread_id: thread_id.to_key_string(),
                title,
                agent_id: agent_id.0.to_string(),
                pool,
                model: request.model,
                warning: worktree_warning,
            })
        })
    }
}

impl agent::SiblingThreadHost for AgentPanelSiblingHost {
    fn create_sibling_thread(
        &self,
        caller: Option<acp_v2::SessionId>,
        request: agent::SiblingThreadRequest,
        cx: &mut gpui::AsyncApp,
    ) -> Task<Result<agent::SiblingThreadInfo>> {
        let host = Self::new(self.panel.clone(), self.window);
        cx.spawn(async move |cx| {
            let chosen = host
                .choose_agent(caller.as_ref(), request.agent_id.as_deref(), cx)
                .await?;
            host.create_thread_on(chosen, caller, request, cx).await
        })
    }

    fn list_threads(
        &self,
        caller: &acp_v2::SessionId,
        cx: &mut App,
    ) -> Result<Vec<agent::ManagedThread>> {
        thread_family::list_threads(caller, cx)
    }

    fn find_thread(
        &self,
        caller: &acp_v2::SessionId,
        thread_id: &str,
        cx: &mut App,
    ) -> Result<agent::ManagedThread> {
        thread_family::find_thread(caller, thread_id, cx)
    }

    fn read_thread(
        &self,
        caller: &acp_v2::SessionId,
        thread_id: &str,
        include_conversation: bool,
        cx: &mut App,
    ) -> Result<agent::ManagedThreadReport> {
        thread_family::read_thread(caller, thread_id, include_conversation, cx)
    }

    fn send_message_to_thread(
        &self,
        caller: &acp_v2::SessionId,
        thread_id: &str,
        message: String,
        cx: &mut App,
    ) -> Task<Result<()>> {
        thread_family::send_message_to_thread(caller, thread_id, message, cx)
    }

    fn cancel_thread(
        &self,
        caller: &acp_v2::SessionId,
        thread_id: &str,
        cx: &mut App,
    ) -> Result<()> {
        thread_family::cancel_thread(caller, thread_id, cx)
    }

    fn list_available_agents(&self, cx: &mut App) -> Result<agent::AvailableAgents> {
        let panel = self
            .panel
            .upgrade()
            .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;

        let mut agents = vec![agent::available_native_agent(cx)];

        let (project, connection_store, fs, thread_store) = {
            let panel = panel.read(cx);
            (
                panel.project.clone(),
                panel.connection_store.clone(),
                panel.fs.clone(),
                panel.thread_store.clone(),
            )
        };
        let external_agents = external_agents(&project, cx);
        refresh_account_usage(
            external_agents,
            &project,
            account_usage::REFRESH_INTERVAL,
            &connection_store,
            &fs,
            &thread_store,
            cx,
        );
        let usage_store = AccountUsageStore::try_global(cx);
        let agent_server_store = project.read(cx).agent_server_store().clone();
        let store = agent_server_store.read(cx);
        for agent_id in store.external_agents() {
            let display = store
                .agent_display_name(agent_id)
                .unwrap_or_else(|| agent_id.0.clone());
            agents.push(agent::AvailableAgent {
                id: agent_id.0.to_string(),
                name: display,
                is_native: false,
                // External agents pick their own models dynamically; we don't
                // try to enumerate them ahead of time.
                models: Vec::new(),
                usage: usage_store.as_ref().and_then(|usage_store| {
                    let key = AccountKey::new(agent_id.clone(), &project, cx);
                    usage_store.read(cx).usage_for_agents(&key)
                }),
                pool_agents: None,
            });
        }
        for pool in agent_pools::pool_names(&project, cx) {
            let accounts = agent_pools::accounts(&pool, &project, cx);
            if accounts.is_empty() {
                continue;
            }
            agents.push(agent::AvailableAgent {
                id: pool.to_string(),
                name: pool,
                is_native: false,
                models: Vec::new(),
                usage: None,
                pool_agents: Some(accounts.iter().map(|id| id.0.to_string()).collect()),
            });
        }

        Ok(agent::AvailableAgents { agents })
    }
}

impl Focusable for AgentPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn external_agents(project: &Entity<Project>, cx: &App) -> Vec<AgentId> {
    let agents = project.read(cx).agent_server_store().read(cx);
    agents.external_agents().cloned().collect()
}

/// Sets the options of a draft's session on the session that replaces it, and waits until they
/// hold. An agent applies its own defaults after a session starts, which could undo them.
async fn carry_options(
    wanted: &[acp_v2::SessionConfigOption],
    offered: Option<Rc<dyn acp_thread::AgentSessionConfigOptions>>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let wanted = wanted
        .iter()
        .filter_map(|option| Some((option, option_value(option)?)))
        .collect::<Vec<_>>();
    let Some((first, _)) = wanted.first() else {
        return Ok(());
    };
    let offered = offered.with_context(|| format!("it has no setting \"{}\"", first.name))?;
    // Setting one option can change another, and conflicting options would do that forever.
    let mut attempts_left = wanted.len() * 3;
    loop {
        let options = offered.config_options();
        let missing = wanted.iter().find(|(option, value)| {
            !options.iter().any(|offered| {
                offered.config_id == option.config_id
                    && option_value(offered).as_ref() == Some(value)
            })
        });
        let Some((option, value)) = missing else {
            cx.background_executor().timer(OPTIONS_SETTLE_TIME).await;
            if offered.config_options() == options {
                return Ok(());
            }
            continue;
        };
        let failure = || format!("it doesn't offer the same choice for \"{}\"", option.name);
        if attempts_left == 0 {
            anyhow::bail!(failure());
        }
        attempts_left -= 1;
        cx.update(|_, cx| offered.set_config_option(option.config_id.clone(), value.clone(), cx))?
            .await
            .with_context(failure)?;
    }
}

fn option_value(option: &acp_v2::SessionConfigOption) -> Option<acp_v2::SessionConfigOptionValue> {
    match &option.kind {
        acp_v2::SessionConfigKind::Select(select) => Some(acp_v2::SessionConfigOptionValue::id(
            select.current_value.clone(),
        )),
        acp_v2::SessionConfigKind::Boolean(boolean) => Some(
            acp_v2::SessionConfigOptionValue::boolean(boolean.current_value),
        ),
        _ => None,
    }
}

fn refresh_account_usage(
    agent_ids: Vec<AgentId>,
    project: &Entity<Project>,
    max_age: Duration,
    connection_store: &Entity<AgentConnectionStore>,
    fs: &Arc<dyn Fs>,
    thread_store: &Entity<ThreadStore>,
    cx: &mut App,
) {
    let Some(usage_store) = AccountUsageStore::try_global(cx) else {
        return;
    };
    usage_store.update(cx, |usage_store, cx| {
        usage_store.refresh_agents(
            agent_ids,
            project,
            max_age,
            |agent_id, cx| {
                let agent = Agent::Custom { id: agent_id };
                let server = agent.server(fs.clone(), thread_store.clone());
                let entry = connection_store
                    .update(cx, |store, cx| store.request_connection(agent, server, cx));
                entry.read(cx).wait_for_connection()
            },
            cx,
        );
    });
}

fn agent_panel_dock_position(cx: &App) -> DockPosition {
    AgentSettings::get_global(cx).dock.into()
}

pub enum AgentPanelEvent {
    ActiveViewChanged,
    ActiveViewFocused,
    EntryChanged,
    TerminalCloseRequested { metadata: TerminalThreadMetadata },
    ThreadInteracted { thread_id: ThreadId },
}

impl EventEmitter<PanelEvent> for AgentPanel {}
impl EventEmitter<AgentPanelEvent> for AgentPanel {}

impl Panel for AgentPanel {
    fn persistent_name() -> &'static str {
        "AgentPanel"
    }

    fn panel_key() -> &'static str {
        AGENT_PANEL_KEY
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        match self.visible_surface() {
            VisibleSurface::Uninitialized => self.focus_handle.clone(),
            VisibleSurface::AgentThread(conversation_view) => {
                conversation_view.read(cx).activation_focus_handle(cx)
            }
            VisibleSurface::Terminal(terminal_view) => terminal_view.focus_handle(cx),
        }
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        agent_panel_dock_position(cx)
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position != DockPosition::Bottom
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let side = match position {
            DockPosition::Left => "left",
            DockPosition::Right | DockPosition::Bottom => "right",
        };
        telemetry::event!("Agent Panel Side Changed", side = side);
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings
                .agent
                .get_or_insert_default()
                .set_dock(position.into());
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = AgentSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => settings.default_width,
            DockPosition::Bottom => settings.default_height,
        }
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => Some(MIN_PANEL_WIDTH),
            DockPosition::Bottom => None,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, cx: &App) -> bool {
        AgentSettings::get_global(cx).flexible
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings
                .agent
                .get_or_insert_default()
                .set_flexible_size(flexible);
        });
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.is_active = active;
        if active {
            self.ensure_thread_initialized(window, cx);
            self.repick_old_draft(window, cx);
        }
    }

    fn remote_id() -> Option<proto::PanelId> {
        Some(proto::PanelId::AssistantPanel)
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        (self.enabled(cx) && AgentSettings::get_global(cx).button).then_some(IconName::ZedAssistant)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Agent Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        0
    }

    fn enabled(&self, cx: &App) -> bool {
        AgentSettings::get_global(cx).enabled(cx)
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.agent.get_or_insert_default().button = Some(false);
        }))
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }
}

impl AgentPanel {
    fn ensure_thread_initialized(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.base_view, BaseView::Uninitialized) {
            if self.pending_terminal_spawn.is_some() {
                return;
            }
            if self.should_create_terminal_for_new_entry(cx) {
                let terminal_id = TerminalId::new();
                self.pending_terminal_spawn = Some(terminal_id);
                cx.defer_in(window, move |this, window, cx| {
                    if matches!(this.base_view, BaseView::Uninitialized)
                        && this.pending_terminal_spawn == Some(terminal_id)
                        && this.should_create_terminal_for_new_entry(cx)
                    {
                        this.create_initial_terminal(
                            terminal_id,
                            AgentThreadSource::AgentPanel,
                            window,
                            cx,
                        );
                    } else if this.pending_terminal_spawn == Some(terminal_id) {
                        this.pending_terminal_spawn = None;
                    }
                });
            } else {
                self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            }
        }
    }

    fn create_initial_terminal(
        &mut self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_terminal(cx) {
            if self.pending_terminal_spawn == Some(terminal_id) {
                self.pending_terminal_spawn = None;
            }
            return;
        }
        let working_directory = self.terminal_working_directory(None, cx);
        self.spawn_initial_terminal(terminal_id, working_directory, source, window, cx);
    }

    #[cfg(not(test))]
    fn spawn_initial_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spawn_terminal(
            terminal_id,
            working_directory,
            None,
            None,
            None,
            true,
            false,
            true,
            source,
            window,
            cx,
        );
    }

    #[cfg(test)]
    fn spawn_initial_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.insert_display_only_terminal(
            terminal_id,
            working_directory,
            None,
            None,
            None,
            true,
            false,
            true,
            source,
            window,
            cx,
        ) {
            log::error!("failed to spawn test agent panel terminal: {error:#}");
            if self.pending_terminal_spawn == Some(terminal_id) {
                self.pending_terminal_spawn = None;
                cx.notify();
            }
        }
    }

    fn destination_has_meaningful_state(&self, cx: &App) -> bool {
        if !self.retained_threads.is_empty() || !self.terminals.is_empty() {
            return true;
        }

        match &self.base_view {
            BaseView::Uninitialized => false,
            BaseView::Terminal { .. } => true,
            BaseView::AgentThread { conversation_view } => {
                let has_entries = conversation_view
                    .read(cx)
                    .root_thread_view()
                    .is_some_and(|tv| !tv.read(cx).thread.read(cx).entries().is_empty());
                if has_entries {
                    return true;
                }

                conversation_view
                    .read(cx)
                    .root_thread_view()
                    .is_some_and(|thread_view| {
                        let thread_view = thread_view.read(cx);
                        thread_view
                            .thread
                            .read(cx)
                            .draft_prompt()
                            .is_some_and(|draft| !draft.is_empty())
                            || !thread_view
                                .message_editor
                                .read(cx)
                                .text(cx)
                                .trim()
                                .is_empty()
                    })
            }
        }
    }

    fn active_initial_content(&self, cx: &App) -> Option<AgentInitialContent> {
        let thread_view = self.active_thread_view(cx)?;
        let thread_view = thread_view.read(cx);
        let saved = thread_view
            .thread
            .read(cx)
            .draft_prompt()
            .map(|blocks| blocks.to_vec())
            .filter(|blocks| !blocks.is_empty());
        let blocks = saved.unwrap_or_else(|| {
            thread_view
                .message_editor
                .read(cx)
                .draft_content_blocks_snapshot(cx)
        });
        (!blocks.is_empty()).then(|| thread_view.initial_content(blocks))
    }

    fn source_panel_initialization(
        source_workspace: &WeakEntity<Workspace>,
        cx: &App,
    ) -> Option<SourcePanelInitialization> {
        let source_workspace = source_workspace.upgrade()?;
        let source_panel = source_workspace.read(cx).panel::<AgentPanel>(cx)?;
        let source_panel = source_panel.read(cx);
        let initial_content = source_panel.active_initial_content(cx);
        Some(SourcePanelInitialization {
            agent: source_panel.restorable_agent_selection(cx),
            selected_pool: source_panel.selected_pool.clone(),
            // A draft whose agent is still connecting has no thread yet.
            is_draft: source_panel.active_thread_is_draft(cx)
                || source_panel.is_showing_draft_slot()
                || initial_content.is_some(),
            project_group: source_panel.project.read(cx).project_group_key(cx),
            initial_content,
        })
    }

    pub fn initialize_from_source_workspace_if_needed(
        &mut self,
        source_workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.has_open_project(cx) {
            return false;
        }

        if self.destination_has_meaningful_state(cx) {
            return false;
        }

        let Some(initialization) = Self::source_panel_initialization(&source_workspace, cx) else {
            return false;
        };

        // A draft that moves to another worktree keeps its choice. Anything else that starts here
        // uses the default of this project, if it has one.
        let takes_over_choice = initialization.is_draft
            && initialization.project_group == self.project.read(cx).project_group_key(cx);
        let has_default = agent_pools::project_default(&self.project, cx).is_some();
        if has_default && !takes_over_choice && initialization.initial_content.is_none() {
            return false;
        }

        let mut initialized = false;
        let previous_choice = self.selected_choice(cx);
        let previous_agent = self.selected_agent.clone();
        if takes_over_choice || !self.select_project_default(cx) {
            self.selected_agent = initialization.agent;
            self.selected_pool = initialization.selected_pool;
            self.has_taken_over_choice = takes_over_choice
                && initialization.initial_content.is_none()
                && matches!(self.base_view, BaseView::Uninitialized);
        }
        if self.selected_agent != previous_agent || self.selected_choice(cx) != previous_choice {
            self.serialize(cx);
            initialized = true;
        }

        if let Some(initial_content) = initialization.initial_content {
            let (agent, pick) = self.agent_for_new_thread(cx);
            let thread = self.create_agent_thread_with_server(
                agent,
                None,
                None,
                None,
                None,
                Some(initial_content),
                None,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            self.save_pool_pick(thread.conversation_view.read(cx).thread_id, pick, cx);
            self.draft_thread = Some(thread.conversation_view.clone());
            self.observe_draft_editor(&thread.conversation_view, cx);
            self.set_base_view(thread.into(), false, window, cx);
            true
        } else {
            if initialized
                && matches!(
                    &self.base_view,
                    BaseView::AgentThread { conversation_view }
                        if self.draft_thread.as_ref().is_some_and(|draft| {
                            draft.entity_id() == conversation_view.entity_id()
                        })
                )
            {
                self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            } else if initialized {
                cx.notify();
            }
            initialized
        }
    }

    fn is_title_editor_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        match self.visible_surface() {
            VisibleSurface::AgentThread(conversation_view) => conversation_view
                .read(cx)
                .root_thread_view()
                .is_some_and(|view| view.read(cx).title_editor.read(cx).is_focused(window)),
            VisibleSurface::Terminal(_) => self
                .active_terminal_id()
                .and_then(|id| self.terminals.get(&id))
                .and_then(|terminal| terminal.title_editor.as_ref())
                .is_some_and(|editor| editor.read(cx).is_focused(window)),
            _ => false,
        }
    }

    fn should_show_title_edit(&self, window: &Window, cx: &Context<Self>) -> bool {
        matches!(
            self.visible_surface(),
            VisibleSurface::AgentThread(_) | VisibleSurface::Terminal(_)
        ) && self.has_open_project(cx)
            && !self.is_title_editor_focused(window, cx)
    }

    fn render_title_view(&self, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        let content = match self.visible_surface() {
            VisibleSurface::AgentThread(conversation_view) => {
                let server_view_ref = conversation_view.read(cx);
                let native_thread = server_view_ref.as_native_thread(cx);
                let is_generating_title = native_thread
                    .as_ref()
                    .is_some_and(|thread| thread.read(cx).is_generating_title());
                let title_generation_error = native_thread
                    .as_ref()
                    .and_then(|thread| thread.read(cx).title_generation_error());

                if let Some(title_editor) = server_view_ref
                    .root_thread_view()
                    .map(|r| r.read(cx).title_editor.clone())
                {
                    if is_generating_title {
                        Label::new(server_view_ref.title(cx))
                            .color(Color::Muted)
                            .truncate()
                            .with_animation(
                                "generating_title",
                                Animation::new(Duration::from_secs(2))
                                    .repeat()
                                    .with_easing(pulsating_between(0.4, 0.8)),
                                |label, delta| label.alpha(delta),
                            )
                            .into_any_element()
                    } else {
                        let editable_title = div()
                            .flex_1()
                            .on_action({
                                let conversation_view = conversation_view.downgrade();
                                move |_: &menu::Confirm, window, cx| {
                                    if let Some(conversation_view) = conversation_view.upgrade() {
                                        conversation_view
                                            .read(cx)
                                            .activation_focus_handle(cx)
                                            .focus(window, cx);
                                    }
                                }
                            })
                            .on_action({
                                let conversation_view = conversation_view.downgrade();
                                move |_: &editor::actions::Cancel, window, cx| {
                                    if let Some(conversation_view) = conversation_view.upgrade() {
                                        conversation_view
                                            .read(cx)
                                            .activation_focus_handle(cx)
                                            .focus(window, cx);
                                    }
                                }
                            })
                            .child(title_editor);

                        if let Some(title_generation_error) = title_generation_error {
                            h_flex()
                                .w_full()
                                .gap_1()
                                .child(editable_title)
                                .child(
                                    IconButton::new("retry-thread-title", IconName::XCircle)
                                        .icon_color(Color::Error)
                                        .icon_size(IconSize::Small)
                                        .tooltip(move |_window, cx| {
                                            Tooltip::with_meta(
                                                "Title generation failed. Click to retry.",
                                                None,
                                                title_generation_error.clone(),
                                                cx,
                                            )
                                        })
                                        .on_click({
                                            let conversation_view = conversation_view.clone();
                                            let workspace = self.workspace.clone();
                                            move |_event, _window, cx| {
                                                Self::handle_regenerate_thread_title(
                                                    conversation_view.clone(),
                                                    workspace.clone(),
                                                    cx,
                                                );
                                            }
                                        }),
                                )
                                .into_any_element()
                        } else {
                            editable_title.w_full().into_any_element()
                        }
                    }
                } else {
                    Label::new(conversation_view.read(cx).title(cx))
                        .color(Color::Muted)
                        .truncate()
                        .into_any_element()
                }
            }
            VisibleSurface::Terminal(_) => {
                if let Some((terminal_id, title_editor, title)) =
                    self.active_terminal_id().and_then(|terminal_id| {
                        self.terminals.get(&terminal_id).map(|terminal| {
                            (
                                terminal_id,
                                terminal.title_editor.clone(),
                                terminal.title(cx),
                            )
                        })
                    })
                {
                    if let Some(title_editor) = title_editor {
                        div()
                            .flex_1()
                            .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                                this.stop_editing_terminal_title(terminal_id, true, window, cx);
                            }))
                            .on_action(cx.listener(
                                move |this, _: &editor::actions::Cancel, window, cx| {
                                    this.stop_editing_terminal_title(terminal_id, true, window, cx);
                                },
                            ))
                            .child(title_editor)
                            .into_any_element()
                    } else {
                        div()
                            .id("terminal-title")
                            .flex_1()
                            .cursor_text()
                            .overflow_x_scroll()
                            .child(Label::new(title).color(Color::Muted).single_line())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_terminal_title(terminal_id, window, cx);
                            }))
                            .into_any_element()
                    }
                } else {
                    Label::new("Terminal").into_any_element()
                }
            }

            VisibleSurface::Uninitialized => Label::new("Agent").truncate().into_any_element(),
        };

        let toolbar_bg = cx.theme().colors().tab_bar_background;
        let gradient_overlay = GradientFade::new(toolbar_bg, toolbar_bg, toolbar_bg)
            .width(px(64.0))
            .right(px(0.0))
            .gradient_stop(0.75);
        // The fade gradient renders as a visible patch on transparent windows
        // (the title already truncates).
        let opaque_window =
            cx.theme().window_background_appearance() == gpui::WindowBackgroundAppearance::Opaque;

        h_flex()
            .key_context("TitleEditor")
            .group("title_editor")
            .flex_grow_1()
            .w_full()
            .min_w_0()
            .max_w_full()
            .overflow_x_hidden()
            .child(content)
            .when(self.should_show_title_edit(window, cx), |this| {
                this.when(opaque_window, |this| this.child(gradient_overlay))
                    .child(
                        h_flex()
                            .visible_on_hover("title_editor")
                            .absolute()
                            .right_0()
                            .h_full()
                            .bg(cx.theme().colors().tab_bar_background)
                            .child(
                                IconButton::new("edit_tile", IconName::Pencil)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Edit Thread Title")),
                            ),
                    )
            })
            .into_any()
    }

    fn show_no_thread_summary_model_toast(workspace: Entity<Workspace>, cx: &mut App) {
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(
                "No model is configured for summarizing thread titles.",
                cx,
                |this, _cx| {
                    this.icon(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .dismiss_button(true)
                },
            );
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn handle_regenerate_thread_title(
        conversation_view: Entity<ConversationView>,
        workspace: WeakEntity<Workspace>,
        cx: &mut App,
    ) {
        match Self::regenerate_conversation_thread_title(conversation_view, cx) {
            ThreadTitleRegenerationResult::NoModel => {
                if let Some(workspace) = workspace.upgrade() {
                    Self::show_no_thread_summary_model_toast(workspace, cx);
                }
            }
            ThreadTitleRegenerationResult::NotOpen
            | ThreadTitleRegenerationResult::Started
            | ThreadTitleRegenerationResult::AlreadyGenerating => {}
        }
    }

    fn fork_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation_view) = self.active_conversation_view() else {
            return;
        };
        let conversation_view = conversation_view.read(cx);
        let Some(source) = conversation_view.root_thread(cx) else {
            return;
        };
        let agent = conversation_view.agent_key().clone();
        let thread = source.read(cx);
        let connection = thread.connection().clone();
        let cursor_id = thread.fork_cursor_at_end();
        let title = thread.title();
        let work_dirs = thread
            .work_dirs()
            .cloned()
            .unwrap_or_else(|| self.project.read(cx).default_path_list(cx));
        let fork = connection.fork_session(&source, cursor_id, work_dirs.clone(), cx);
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| match fork.await {
            Ok(session) => this.update_in(cx, |this, window, cx| {
                this.open_existing_session(agent, session, Some(work_dirs), title, window, cx);
            }),
            Err(error) => workspace.update(cx, |workspace, cx| workspace.show_error(error, cx)),
        })
        .detach_and_log_err(cx);
    }

    fn render_panel_options_menu(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);
        // Resolve menu shortcuts at the thread root; the active editor can
        // shadow panel-level commands such as ManageSkills.
        let menu_action_context = match &self.base_view {
            BaseView::AgentThread { conversation_view } => conversation_view
                .read(cx)
                .active_thread()
                .map(|thread| thread.read(cx).focus_handle.clone())
                .unwrap_or_else(|| focus_handle.clone()),
            _ => focus_handle.clone(),
        };
        let showing_terminal = matches!(self.visible_surface(), VisibleSurface::Terminal(_));

        let conversation_view = match &self.base_view {
            BaseView::AgentThread { conversation_view } => Some(conversation_view.clone()),
            _ => None,
        };

        let can_regenerate_thread_title =
            conversation_view.as_ref().is_some_and(|conversation_view| {
                let conversation_view = conversation_view.read(cx);
                conversation_view.has_user_submitted_prompt(cx)
                    && conversation_view
                        .as_native_thread(cx)
                        .is_some_and(|thread| !thread.read(cx).is_generating_title())
            });

        let has_thread_messages = conversation_view.as_ref().is_some_and(|conversation_view| {
            conversation_view.read(cx).has_user_submitted_prompt(cx)
        });

        let can_fork_thread = cx.has_flag::<AcpBetaFeatureFlag>()
            && conversation_view.as_ref().is_some_and(|conversation_view| {
                conversation_view
                    .read(cx)
                    .root_thread(cx)
                    .is_some_and(|thread| thread.read(cx).connection().supports_fork_session())
            });
        let agent_panel = cx.weak_entity();

        let has_auth_methods = match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.read(cx).has_auth_methods()
            }
            _ => false,
        };
        let supports_logout = self
            .active_conversation_view()
            .is_some_and(|conversation_view| conversation_view.read(cx).supports_logout());

        let project_agents_md_path = project_agents_md_path(&self.project, true, cx);

        let global_agents_md_loaded = UserAgentsMd::global(cx)
            .and_then(|md| md.content())
            .is_some();

        let workspace = self.workspace.clone();

        PopoverMenu::new("agent-options-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-options-menu", IconName::Ellipsis)
                    .icon_size(IconSize::Small),
                move |_window, cx| {
                    Tooltip::for_action_in(
                        "Toggle Agent Menu",
                        &ToggleOptionsMenu,
                        &focus_handle,
                        cx,
                    )
                },
            )
            .anchor(Anchor::TopRight)
            .with_handle(self.agent_panel_menu_handle.clone())
            .menu({
                move |window, cx| {
                    Some(ContextMenu::build(window, cx, |mut menu, _window, cx| {
                        menu = menu.context(menu_action_context.clone());

                        if has_thread_messages {
                            menu = menu.header("Current Thread");

                            if let Some(conversation_view) = conversation_view.as_ref() {
                                if can_regenerate_thread_title {
                                    menu = menu.entry("Regenerate Thread Title", None, {
                                        let conversation_view = conversation_view.clone();
                                        let workspace = workspace.clone();
                                        move |_, cx| {
                                            Self::handle_regenerate_thread_title(
                                                conversation_view.clone(),
                                                workspace.clone(),
                                                cx,
                                            );
                                        }
                                    });
                                }

                                let root_thread_view =
                                    conversation_view.read(cx).root_thread_view();
                                if let Some(thread_view) = root_thread_view {
                                    let workspace = workspace.clone();
                                    menu = menu.entry("Open Thread as Markdown", None, {
                                        move |window, cx| {
                                            if let Some(workspace) = workspace.upgrade() {
                                                thread_view.update(cx, |thread_view, cx| {
                                                    thread_view
                                                        .open_thread_as_markdown(
                                                            workspace, window, cx,
                                                        )
                                                        .detach_and_log_err(cx);
                                                });
                                            }
                                        }
                                    });
                                }

                                let thread_id = conversation_view.read(cx).thread_id;
                                menu = menu.entry("Copy Thread Reference", None, move |_, cx| {
                                    thread_family::copy_thread_reference(thread_id, cx)
                                });

                                let side_chat_panel = agent_panel.clone();
                                menu = menu.entry("Start Side Chat", None, move |window, cx| {
                                    side_chat_panel
                                        .update(cx, |agent_panel, cx| {
                                            agent_panel.start_side_chat(None, None, window, cx)
                                        })
                                        .log_err();
                                });

                                if can_fork_thread {
                                    let agent_panel = agent_panel.clone();
                                    menu = menu.entry("Fork Thread", None, move |window, cx| {
                                        agent_panel
                                            .update(cx, |agent_panel, cx| {
                                                agent_panel.fork_thread(window, cx)
                                            })
                                            .log_err();
                                    });
                                }

                                menu = menu.separator();
                            }
                        }

                        if !showing_terminal {
                            menu = menu
                                .header("MCP Servers")
                                .action(
                                    "Add Server…",
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: "context_servers".to_string(),
                                        target: None,
                                    }),
                                )
                                .action(
                                    "Install New Servers…",
                                    Box::new(zed_actions::Extensions {
                                        category_filter: Some(
                                            zed_actions::ExtensionCategoryFilter::ContextServers,
                                        ),
                                        id: None,
                                    }),
                                )
                                .separator()
                                .header("Context")
                                .action("Skills", Box::new(ManageSkills));

                            if project_agents_md_path.is_some() || global_agents_md_loaded {
                                if global_agents_md_loaded {
                                    let workspace = workspace.clone();

                                    menu = menu.custom_entry(
                                        |_window, _cx| {
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .child(Label::new("Open Global Rules"))
                                                .child(
                                                    Label::new("(AGENTS.md)")
                                                        .color(Color::Muted)
                                                        .size(LabelSize::Small),
                                                )
                                                .into_any_element()
                                        },
                                        move |window, cx| {
                                            workspace
                                                .update(cx, |workspace, cx| {
                                                    open_global_rules(workspace, window, cx);
                                                })
                                                .log_err();
                                        },
                                    );
                                }

                                if project_agents_md_path.is_some() {
                                    let workspace = workspace.clone();
                                    menu = menu.custom_entry(
                                        |_window, _cx| {
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .child(Label::new("Open Project Rules"))
                                                .child(
                                                    Label::new("(AGENTS.md)")
                                                        .color(Color::Muted)
                                                        .size(LabelSize::Small),
                                                )
                                                .into_any_element()
                                        },
                                        move |window, cx| {
                                            workspace
                                                .update(cx, |workspace, cx| {
                                                    open_project_rules(workspace, window, cx);
                                                })
                                                .log_err();
                                        },
                                    );
                                }
                            }

                            menu = menu
                                .separator()
                                .action("Profiles", Box::new(ManageProfiles::default()));
                        }

                        menu = menu
                            .action("Settings", Box::new(OpenSettings))
                            .separator()
                            .action("Toggle Threads Sidebar", Box::new(ToggleWorkspaceSidebar));

                        let auth_status = conversation_view
                            .as_ref()
                            .and_then(|view| view.read(cx).agent_auth_status());
                        if has_auth_methods || supports_logout || auth_status.is_some() {
                            menu = menu.separator()
                        }
                        if let Some(status) = auth_status {
                            menu = menu
                                .embedded_view(cx.new(|cx| AgentAccountLabels::new(status, cx)));
                        }
                        if has_auth_methods {
                            menu = menu.action("Reauthenticate", Box::new(ReauthenticateAgent))
                        }
                        if supports_logout {
                            menu = menu.action("Log Out", Box::new(LogoutAgent))
                        }

                        if let Some(conversation_view) = conversation_view.as_ref() {
                            menu = menu.entry("Reload Agent", None, {
                                let conversation_view = conversation_view.clone();
                                move |window, cx| {
                                    conversation_view.update(cx, |conversation_view, cx| {
                                        conversation_view.retry_connection(window, cx);
                                    });
                                }
                            });
                        }

                        menu
                    }))
                }
            })
    }

    fn render_no_project_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);

        ProjectEmptyState::new(
            "Agent Panel",
            focus_handle.clone(),
            KeyBinding::for_action_in(&workspace::Open::default(), &focus_handle, cx),
        )
        .on_open_project(|_, window, cx| {
            telemetry::event!("Agent Panel Add Project Clicked");
            window.dispatch_action(workspace::Open::default().boxed_clone(), cx);
        })
        .on_clone_repo(|_, window, cx| {
            telemetry::event!("Agent Panel Clone Repo Clicked");
            window.dispatch_action(git::Clone.boxed_clone(), cx);
        })
    }

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let agent_server_store = self.project.read(cx).agent_server_store().clone();

        let focus_handle = self.focus_handle(cx);

        let can_create_entries = self.has_open_project(cx);
        let supports_terminal = self.supports_terminal(cx);
        let showing_terminal = matches!(self.visible_surface(), VisibleSurface::Terminal(_));

        let (selected_agent_custom_icon, selected_agent_label) = if showing_terminal {
            (None, SharedString::from("Terminal"))
        } else if let Agent::Custom { id, .. } = &self.selected_agent {
            let store = agent_server_store.read(cx);
            let icon = store.agent_icon(&id);

            let label = store
                .agent_display_name(&id)
                .unwrap_or_else(|| self.selected_agent.label());
            (icon, label)
        } else {
            (None, self.selected_agent.label())
        };

        let new_thread_menu_builder: Rc<
            dyn Fn(&mut Window, &mut App) -> Option<Entity<ContextMenu>>,
        > = {
            let selected_choice = agent_pools::project_default(&self.project, cx)
                .unwrap_or_else(|| self.selected_choice(cx));
            let is_agent_selected = {
                let selected_choice = selected_choice.clone();
                move |agent: Agent| selected_choice == AgentChoice::Agent(agent)
            };

            let workspace = self.workspace.clone();
            let is_via_collab = workspace
                .update(cx, |workspace, cx| {
                    workspace.project().read(cx).is_via_collab()
                })
                .unwrap_or_default();

            let focus_handle = focus_handle.clone();
            let project = self.project.clone();
            let connection_store = self.connection_store.clone();
            let fs = self.fs.clone();
            let thread_store = self.thread_store.clone();

            Rc::new(move |window, cx| {
                let agent_ids = external_agents(&project, cx);
                refresh_account_usage(
                    agent_ids,
                    &project,
                    account_usage::REFRESH_INTERVAL,
                    &connection_store,
                    &fs,
                    &thread_store,
                    cx,
                );
                let focus_handle = focus_handle.clone();
                let workspace = workspace.clone();
                let is_agent_selected = is_agent_selected.clone();
                let selected_choice = selected_choice.clone();
                let project = project.clone();
                let menu = ContextMenu::build_persistent(window, cx, move |menu, _window, cx| {
                    menu.keep_open_on_confirm(false)
                        .context(focus_handle.clone())
                        .item(
                            ContextMenuEntry::new("Zed Agent")
                                .when(
                                    !showing_terminal && is_agent_selected(Agent::NativeAgent),
                                    |this| this.action(Box::new(NewThread)),
                                )
                                .icon(IconName::ZedAgent)
                                .icon_color(Color::Muted)
                                .handler({
                                    let workspace = workspace.clone();
                                    move |window, cx| {
                                        if let Some(workspace) = workspace.upgrade() {
                                            workspace.update(cx, |workspace, cx| {
                                                if let Some(panel) =
                                                    workspace.panel::<AgentPanel>(cx)
                                                {
                                                    panel.update(cx, |panel, cx| {
                                                        panel.new_thread_from(
                                                            AgentChoice::Agent(Agent::NativeAgent),
                                                            AgentThreadSource::AgentPanel,
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            });
                                        }
                                    }
                                }),
                        )
                        .when(supports_terminal, |menu| {
                            menu.item(
                                ContextMenuEntry::new("Terminal")
                                    .when(showing_terminal, |this| this.action(Box::new(NewThread)))
                                    .when(!showing_terminal, |this| {
                                        this.action(Box::new(NewTerminalThread))
                                    })
                                    .icon(IconName::Terminal)
                                    .icon_color(Color::Muted)
                                    .handler({
                                        let workspace = workspace.clone();
                                        move |window, cx| {
                                            if let Some(workspace) = workspace.upgrade() {
                                                workspace.update(cx, |workspace, cx| {
                                                    if let Some(panel) =
                                                        workspace.panel::<AgentPanel>(cx)
                                                    {
                                                        panel.update(cx, |panel, cx| {
                                                            panel.new_terminal(
                                                                Some(workspace),
                                                                AgentThreadSource::AgentPanel,
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                });
                                            }
                                        }
                                    }),
                            )
                        })
                        .map(|mut menu| {
                            let agent_ids = external_agents(&project, cx)
                                .into_iter()
                                .sorted_by_cached_key(|id| {
                                    display_name(id, &project, cx).to_lowercase()
                                })
                                .collect::<Vec<_>>();

                            let pools = agent_pools::pool_names(&project, cx);
                            if !pools.is_empty() {
                                menu = menu.separator().header("Pools");
                            }
                            for pool in pools {
                                let entry = choice_entry_with_icon(
                                    &AgentChoice::Pool(pool.clone()),
                                    &project,
                                    cx,
                                )
                                .when(
                                    !showing_terminal
                                        && selected_choice == AgentChoice::Pool(pool.clone()),
                                    |this| this.action(Box::new(NewThread)),
                                )
                                .disabled(is_via_collab)
                                .handler({
                                    let workspace = workspace.clone();
                                    move |window, cx| {
                                        let panel = workspace.upgrade().and_then(|workspace| {
                                            workspace.read(cx).panel::<AgentPanel>(cx)
                                        });
                                        if let Some(panel) = panel {
                                            panel.update(cx, |panel, cx| {
                                                panel.new_pool_thread(pool.clone(), window, cx);
                                            });
                                        }
                                    }
                                });
                                menu = menu.item(entry);
                            }

                            if !agent_ids.is_empty() {
                                menu = external_agents_header(menu.separator());
                            }
                            for agent_id in agent_ids {
                                let choice = AgentChoice::Agent(Agent::Custom {
                                    id: agent_id.clone(),
                                });
                                let entry = choice_entry_with_icon(&choice, &project, cx)
                                    .when(!showing_terminal && selected_choice == choice, |this| {
                                        this.action(Box::new(NewThread))
                                    })
                                    .disabled(is_via_collab)
                                    .handler({
                                        let workspace = workspace.clone();
                                        move |window, cx| {
                                            if let Some(workspace) = workspace.upgrade() {
                                                workspace.update(cx, |workspace, cx| {
                                                    if let Some(panel) =
                                                        workspace.panel::<AgentPanel>(cx)
                                                    {
                                                        panel.update(cx, |panel, cx| {
                                                            panel.new_external_agent_thread(
                                                                &NewExternalAgentThread {
                                                                    agent: agent_id.clone(),
                                                                },
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                });
                                            }
                                        }
                                    });

                                menu = menu.item(entry);
                            }

                            menu
                        })
                        .separator()
                        .item(
                            ContextMenuEntry::new("Add More Agents")
                                .icon(IconName::Plus)
                                .icon_color(Color::Muted)
                                .handler({
                                    move |window, cx| {
                                        window
                                            .dispatch_action(Box::new(zed_actions::AcpRegistry), cx)
                                    }
                                }),
                        )
                        .when(agent_pools::can_have_default(&project, cx), |menu| {
                            let workspace = workspace.clone();
                            let menu = menu.action("View Usage", Box::new(crate::ViewUsage));
                            menu.entry("Change Project Default…", None, move |window, cx| {
                                let panel = workspace.upgrade().and_then(|workspace| {
                                    workspace.read(cx).panel::<AgentPanel>(cx)
                                });
                                if let Some(panel) = panel {
                                    panel.update(cx, |panel, cx| {
                                        panel.change_project_default(window, cx);
                                    });
                                }
                            })
                        })
                });
                rebuild_when_usage_changes(&menu, window, cx);
                Some(menu)
            })
        };

        let is_thread_loading = self
            .active_conversation_view()
            .map(|thread| thread.read(cx).is_loading())
            .unwrap_or(false);

        let has_custom_icon = selected_agent_custom_icon.is_some();
        let selected_agent_builtin_icon = if showing_terminal {
            Some(IconName::Terminal)
        } else {
            self.selected_agent.icon()
        };
        let selected_agent_label_for_tooltip = selected_agent_label.clone();
        let selected_agent_meta = match self.selected_choice(cx) {
            AgentChoice::Pool(pool) if !showing_terminal => format!("Picked by {pool}").into(),
            _ => SharedString::from("Selected Agent"),
        };

        let selected_agent = div()
            .id("selected_agent_icon")
            .px_0p5()
            .when_some(selected_agent_custom_icon, |this, icon_path| {
                this.child(
                    Icon::from_external_svg(icon_path)
                        .color(Color::Muted)
                        .size(IconSize::Small),
                )
            })
            .when(!has_custom_icon, |this| {
                this.when_some(selected_agent_builtin_icon, |this, icon| {
                    this.child(Icon::new(icon).color(Color::Muted))
                })
            })
            .tooltip(move |_, cx| {
                Tooltip::with_meta(
                    selected_agent_label_for_tooltip.clone(),
                    None,
                    selected_agent_meta.clone(),
                    cx,
                )
            });

        let selected_agent = if is_thread_loading {
            selected_agent
                .with_animation(
                    "pulsating-icon",
                    Animation::new(Duration::from_secs(1))
                        .repeat()
                        .with_easing(pulsating_between(0.2, 0.6)),
                    |icon, delta| icon.opacity(delta),
                )
                .into_any_element()
        } else {
            selected_agent.into_any_element()
        };

        enum ToolbarMode {
            Terminal,
            EmptyThread,
            ActiveThread,
        }

        let mode = if matches!(self.base_view, BaseView::Terminal { .. }) {
            ToolbarMode::Terminal
        } else if self.active_thread_has_messages(cx) {
            ToolbarMode::ActiveThread
        } else {
            ToolbarMode::EmptyThread
        };

        let is_full_screen = self.is_zoomed(window, cx);
        let (icon_name, tooltip_text) = if is_full_screen {
            (IconName::Minimize, "Disable Full Screen")
        } else {
            (IconName::Maximize, "Enable Full Screen")
        };
        let full_screen_button = IconButton::new("toggle-full-screen", icon_name)
            .icon_size(IconSize::Small)
            .toggle_state(is_full_screen)
            .tooltip(move |_, cx| Tooltip::for_action(tooltip_text, &ToggleZoom, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_zoom(&ToggleZoom, window, cx);
            }));

        let max_content_width = AgentSettings::get_global(cx).max_content_width;

        let base_container = h_flex()
            .size_full()
            .when(
                matches!(mode, ToolbarMode::EmptyThread | ToolbarMode::ActiveThread),
                |this| this.when_some(max_content_width, |this, max_w| this.max_w(max_w).mx_auto()),
            )
            .flex_none()
            .justify_between();

        let empty_thread_title = matches!(mode, ToolbarMode::EmptyThread).then(|| {
            Label::new(format!("New {} Thread", selected_agent_label))
                .color(Color::Muted)
                .truncate()
                .into_any_element()
        });

        let toolbar_content = {
            let new_thread_menu = PopoverMenu::new("new_thread_menu")
                .trigger_with_tooltip(
                    IconButton::new("new_thread_menu_btn", IconName::Plus)
                        .icon_size(IconSize::Small),
                    {
                        move |_window, cx| {
                            Tooltip::for_action_in(
                                "New Thread\u{2026}",
                                &ToggleNewThreadMenu,
                                &focus_handle,
                                cx,
                            )
                        }
                    },
                )
                .anchor(Anchor::TopRight)
                .with_handle(self.new_thread_menu_handle.clone())
                .menu(move |window, cx| new_thread_menu_builder(window, cx));

            let sandbox_status = self
                .active_conversation_view()
                .and_then(|conversation_view| conversation_view.read(cx).root_thread_view())
                .and_then(|thread_view| {
                    thread_view.update(cx, |thread_view, cx| thread_view.render_sandbox_status(cx))
                });

            base_container
                .child(
                    h_flex()
                        .relative()
                        .h_full()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .gap(DynamicSpacing::Base04.rems(cx))
                        .pl(DynamicSpacing::Base04.rems(cx))
                        .child(selected_agent.into_any_element())
                        .child(match empty_thread_title {
                            Some(title) => title,
                            None => self.render_title_view(window, cx),
                        }),
                )
                .child(
                    h_flex()
                        .px_1()
                        .h_full()
                        .flex_none()
                        .gap_1()
                        .children(sandbox_status)
                        .when(can_create_entries, |this| this.child(new_thread_menu))
                        .child(full_screen_button)
                        .child(self.render_panel_options_menu(window, cx)),
                )
                .into_any_element()
        };

        h_flex()
            .id("agent-panel-toolbar")
            .h(Tab::container_height(cx))
            .flex_shrink_0()
            .max_w_full()
            .bg(cx.theme().colors().tab_bar_background)
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(toolbar_content)
    }

    fn should_render_trial_end_upsell(&self, cx: &mut Context<Self>) -> bool {
        if TrialEndUpsell::dismissed(cx) {
            return false;
        }

        match &self.base_view {
            BaseView::AgentThread { .. } => {
                if LanguageModelRegistry::global(cx)
                    .read(cx)
                    .default_model()
                    .is_some_and(|model| model.provider_id != language_model::ZED_CLOUD_PROVIDER_ID)
                {
                    return false;
                }
            }
            BaseView::Terminal { .. } | BaseView::Uninitialized => {
                return false;
            }
        }

        let plan = self.user_store.read(cx).plan();
        let has_previous_trial = self.user_store.read(cx).trial_started_at().is_some();

        plan.is_some_and(|plan| plan == Plan::ZedFree) && has_previous_trial
    }

    fn dismiss_ai_onboarding(&mut self, cx: &mut Context<Self>) {
        self.new_user_onboarding_upsell_dismissed
            .store(true, Ordering::Release);
        OnboardingUpsell::set_dismissed(true, cx);
        cx.notify();
    }

    fn should_render_new_user_onboarding(&mut self, cx: &mut Context<Self>) -> bool {
        if self
            .new_user_onboarding_upsell_dismissed
            .load(Ordering::Acquire)
        {
            return false;
        }

        let user_store = self.user_store.read(cx);

        if user_store.plan().is_some_and(|plan| plan == Plan::ZedPro)
            && user_store
                .subscription_period()
                .and_then(|period| period.0.checked_add_days(chrono::Days::new(1)))
                .is_some_and(|date| date < chrono::Utc::now())
        {
            if !self
                .new_user_onboarding_upsell_dismissed
                .load(Ordering::Acquire)
            {
                self.dismiss_ai_onboarding(cx);
            }
            return false;
        }

        let has_configured_non_zed_providers = LanguageModelRegistry::read_global(cx)
            .providers()
            .iter()
            .any(|provider| {
                provider.is_authenticated(cx)
                    && provider.id() != language_model::ZED_CLOUD_PROVIDER_ID
            });

        match &self.base_view {
            BaseView::Uninitialized | BaseView::Terminal { .. } => false,
            BaseView::AgentThread { conversation_view } => {
                if conversation_view.read(cx).as_native_thread(cx).is_some() {
                    let history_is_empty = ThreadStore::global(cx).read(cx).is_empty();
                    history_is_empty || !has_configured_non_zed_providers
                } else {
                    false
                }
            }
        }
    }

    fn render_new_user_onboarding(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.should_render_new_user_onboarding(cx) {
            return None;
        }

        Some(
            div()
                .bg(cx.theme().colors().editor_background)
                .child(self.new_user_onboarding.clone()),
        )
    }

    fn render_trial_end_upsell(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.should_render_trial_end_upsell(cx) {
            return None;
        }

        Some(
            v_flex()
                .absolute()
                .inset_0()
                .size_full()
                .bg(cx.theme().colors().panel_background)
                .opacity(0.85)
                .block_mouse_except_scroll()
                .child(EndTrialUpsell::new(Arc::new({
                    let this = cx.entity();
                    move |_, cx| {
                        this.update(cx, |_this, cx| {
                            TrialEndUpsell::set_dismissed(true, cx);
                            cx.notify();
                        });
                    }
                }))),
        )
    }

    fn render_drag_target(&self, cx: &Context<Self>) -> Div {
        let is_local = self.project.read(cx).is_local();
        div()
            .invisible()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .left_0()
            .bg(cx.theme().colors().drop_target_background)
            .drag_over::<DraggedTab>(|this, _, _, _| this.visible())
            .drag_over::<DraggedSelection>(|this, _, _, _| this.visible())
            .when(is_local, |this| {
                this.drag_over::<ExternalPaths>(|this, _, _, _| this.visible())
            })
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                if this.handle_dragged_terminal_tab(tab, window, cx) {
                    return;
                }

                let item = tab.pane.read(cx).item_for_index(tab.ix);
                let project_paths = item
                    .and_then(|item| item.project_path(cx))
                    .into_iter()
                    .collect::<Vec<_>>();
                this.handle_drop(project_paths, vec![], window, cx);
            }))
            .on_drop(
                cx.listener(move |this, selection: &DraggedSelection, window, cx| {
                    let project_paths = selection
                        .items()
                        .filter_map(|item| this.project.read(cx).path_for_entry(item.entry_id, cx))
                        .collect::<Vec<_>>();
                    this.handle_drop(project_paths, vec![], window, cx);
                }),
            )
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.handle_external_paths_drop(paths, window, cx);
            }))
    }

    fn handle_external_paths_drop(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(&self.base_view, BaseView::Terminal { .. }) {
            // Terminal drops should match normal terminal views by pasting raw OS paths.
            // The agent-thread path below converts paths to project paths, which can add
            // worktrees and is only needed when attaching files to a conversation.
            self.paste_external_paths_into_active_terminal(paths, window, cx);
            return;
        }

        let BaseView::AgentThread { conversation_view } = &self.base_view else {
            return;
        };
        let conversation_view = conversation_view.clone();
        let tasks = paths
            .paths()
            .iter()
            .map(|path| Workspace::project_path_for_path(self.project.clone(), path, false, cx))
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |_this, cx| {
            let mut paths = vec![];
            let mut added_worktrees = vec![];
            let opened_paths = futures::future::join_all(tasks).await;
            for entry in opened_paths {
                if let Some((worktree, project_path)) = entry.log_err() {
                    added_worktrees.push(worktree);
                    paths.push(project_path);
                }
            }
            conversation_view
                .update_in(cx, |conversation_view, window, cx| {
                    conversation_view.insert_dragged_files(paths, added_worktrees, window, cx);
                })
                .log_err();
        })
        .detach();
    }

    fn paste_external_paths_into_active_terminal(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BaseView::Terminal { terminal_id } = &self.base_view else {
            return;
        };

        if !self.project.read(cx).is_local() {
            return;
        }

        let Some(terminal_view) = self
            .terminals
            .get(terminal_id)
            .map(|terminal| terminal.view.clone())
        else {
            return;
        };

        terminal_view.update(cx, |terminal_view, cx| {
            terminal_view.add_paths_to_terminal(paths.paths(), window, cx);
        });
    }

    fn handle_dragged_terminal_tab(
        &mut self,
        tab: &DraggedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.supports_terminal(cx) {
            return false;
        }

        let Some(terminal_view) = tab
            .pane
            .read(cx)
            .item_for_index(tab.ix)
            .and_then(|item| item.downcast::<TerminalView>())
        else {
            return false;
        };

        if let Some((&terminal_id, _)) = self
            .terminals
            .iter()
            .find(|(_, terminal)| terminal.view == terminal_view)
        {
            self.activate_terminal(terminal_id, true, window, cx);
            return true;
        }

        let (working_directory, custom_title, initial_title) = {
            let terminal_view = terminal_view.read(cx);
            let working_directory = terminal_view.terminal().read(cx).working_directory();
            let custom_title = terminal_view
                .custom_title()
                .map(|title| SharedString::from(title.to_string()));
            let initial_title = Some(AgentTerminal::terminal_title_for_view(terminal_view, cx));
            (working_directory, custom_title, initial_title)
        };

        let item_id = terminal_view.item_id();
        tab.pane.update(cx, |pane, cx| {
            pane.remove_item(item_id, false, true, window, cx);
        });

        terminal_view.update(cx, |terminal_view, cx| {
            terminal_view.set_show_workspace_actions(false, cx);
        });

        let terminal_id = TerminalId::new();
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Terminal, cx);
        self.insert_terminal(
            terminal_id,
            terminal_view,
            working_directory,
            custom_title,
            initial_title,
            None,
            true,
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        true
    }

    fn handle_drop(
        &mut self,
        paths: Vec<ProjectPath>,
        added_worktrees: Vec<Entity<Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.update(cx, |conversation_view, cx| {
                    conversation_view.insert_dragged_files(paths, added_worktrees, window, cx);
                });
            }
            BaseView::Terminal { terminal_id } => {
                let paths = {
                    let project = self.project.read(cx);
                    paths
                        .iter()
                        .filter_map(|project_path| project.absolute_path(project_path, cx))
                        .collect::<Vec<_>>()
                };

                if paths.is_empty() {
                    return;
                }

                if let Some(terminal_view) = self
                    .terminals
                    .get(terminal_id)
                    .map(|terminal| terminal.view.clone())
                {
                    terminal_view.update(cx, |terminal_view, cx| {
                        terminal_view.add_paths_to_terminal(&paths, window, cx);
                    });
                }
            }
            BaseView::Uninitialized => {}
        }
    }

    fn key_context(&self, cx: &App) -> KeyContext {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("AgentPanel");
        key_context
    }
}

impl Render for AgentPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // WARNING: Changes to this element hierarchy can have
        // non-obvious implications to the layout of children.
        //
        // If you need to change it, please confirm:
        // - The message editor expands (cmd-option-esc) correctly
        // - When expanded, the buttons at the bottom of the panel are displayed correctly
        // - Font size works as expected and can be changed with cmd-+/cmd-
        // - Scrolling in all views works as expected
        // - Files can be dropped into the panel
        let content = v_flex()
            .key_context(self.key_context(cx))
            .relative()
            .size_full()
            .justify_between()
            .track_focus(&self.focus_handle)
            .bg(cx.theme().colors().panel_background)
            .on_action(cx.listener(|this, action: &NewThread, window, cx| {
                this.new_thread(action, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewTerminalThread, window, cx| {
                cx.stop_propagation();
                this.new_terminal(None, AgentThreadSource::AgentPanel, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RenameSelectedThread, window, cx| {
                let Some(terminal_id) = this.active_terminal_id() else {
                    return;
                };
                this.edit_terminal_title(terminal_id, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_configuration(window, cx);
            }))
            .on_action(cx.listener(Self::open_active_thread_as_markdown))
            .on_action(cx.listener(Self::manage_skills))
            .on_action(cx.listener(Self::toggle_options_menu))
            .on_action(cx.listener(Self::increase_font_size))
            .on_action(cx.listener(Self::decrease_font_size))
            .on_action(cx.listener(Self::reset_font_size))
            .on_action(cx.listener(Self::toggle_zoom))
            .on_action(cx.listener(Self::toggle_terminal_thread_search))
            .on_action(cx.listener(|this, _: &ReauthenticateAgent, window, cx| {
                if let Some(conversation_view) = this.active_conversation_view() {
                    conversation_view.update(cx, |conversation_view, cx| {
                        conversation_view.reauthenticate(window, cx)
                    })
                }
            }))
            .on_action(cx.listener(|this, _: &LogoutAgent, window, cx| {
                if let Some(conversation_view) = this.active_conversation_view() {
                    conversation_view.update(cx, |conversation_view, cx| {
                        conversation_view.logout(window, cx)
                    })
                }
            }))
            .child(self.render_toolbar(window, cx))
            .children(self.render_new_user_onboarding(window, cx))
            .map(|parent| match self.visible_surface() {
                VisibleSurface::Uninitialized if !self.has_open_project(cx) => {
                    parent.child(self.render_no_project_state(cx))
                }
                VisibleSurface::Uninitialized => parent,
                VisibleSurface::AgentThread(conversation_view) => parent
                    .child(conversation_view.clone())
                    .child(self.render_drag_target(cx)),
                VisibleSurface::Terminal(terminal_view) => {
                    let search_bar = self
                        .active_terminal_id()
                        .and_then(|terminal_id| self.terminals.get(&terminal_id))
                        .and_then(|terminal| terminal.search_bar.clone());
                    let terminal_content = v_flex()
                        .size_full()
                        .when_some(search_bar, |this, search_bar| {
                            this.when(!search_bar.read(cx).is_dismissed(), |this| {
                                this.child(
                                    v_flex()
                                        .group("toolbar")
                                        .relative()
                                        .py(DynamicSpacing::Base06.rems(cx))
                                        .px(DynamicSpacing::Base08.rems(cx))
                                        .border_b_1()
                                        .border_color(cx.theme().colors().border_variant)
                                        .bg(cx.theme().colors().toolbar_background)
                                        .child(search_bar),
                                )
                            })
                        })
                        .child(terminal_view.clone());

                    parent
                        .child(terminal_content)
                        .child(self.render_drag_target(cx))
                }
            })
            .children(self.render_trial_end_upsell(window, cx));

        match self.visible_font_size() {
            WhichFontSize::AgentFont => {
                let theme_settings = ThemeSettings::get_global(cx);
                WithRemSize::new(theme_settings.agent_ui_font_size(cx))
                    .size_full()
                    .font_family(theme_settings.agent_ui_font_family().clone())
                    .child(content)
                    .into_any()
            }
            _ => content.into_any(),
        }
    }
}

struct OnboardingUpsell;

impl Dismissable for OnboardingUpsell {
    const KEY: &'static str = "dismissed-trial-upsell";
}

struct TrialEndUpsell;

impl Dismissable for TrialEndUpsell {
    const KEY: &'static str = "dismissed-trial-end-upsell";
}

/// Test-only helper methods
#[cfg(any(test, feature = "test-support"))]
impl AgentPanel {
    pub fn test_new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new(workspace, window, cx)
    }

    pub fn is_asked_to_change_project_default(&self) -> bool {
        self.open_question
            .as_ref()
            .is_some_and(|question| question.is_change)
    }

    /// Drops a thread's `ConversationView` from `retained_threads` without
    /// deleting its metadata or kvp state. Simulates the post-restart
    pub fn test_unload_retained_thread(&mut self, id: ThreadId) -> bool {
        self.remove_retained_thread(&id).is_some()
    }

    /// Opens an external thread using an arbitrary AgentServer.
    ///
    /// This is a test-only helper that allows visual tests and integration tests
    /// to inject a stub server without modifying production code paths.
    /// Not compiled into production builds.
    pub fn open_external_thread_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ext_agent = Agent::Custom {
            id: server.agent_id(),
        };

        let thread = self.create_agent_thread_with_server(
            ext_agent,
            Some(server),
            None,
            None,
            None,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_base_view(thread.into(), true, window, cx);
    }

    /// Opens a restored external thread with an arbitrary AgentServer and
    /// a specific `resume_session_id` — as if we just restored from the KVP.
    ///
    /// Test-only helper. Not compiled into production builds.
    pub fn open_restored_thread_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        resume_session_id: acp_v2::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ext_agent = Agent::Custom {
            id: server.agent_id(),
        };

        // The panel addresses threads by `ThreadId` after the draft work;
        // map the test-provided `session_id` back through the metadata
        // store so this helper still resumes the right thread.
        let resume_thread_id = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry_by_session(&resume_session_id)
                .map(|m| m.thread_id)
        });

        let thread = self.create_agent_thread_with_server(
            ext_agent,
            Some(server),
            resume_thread_id,
            None,
            None,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_base_view(thread.into(), true, window, cx);
    }

    /// Returns the currently active thread view, if any.
    ///
    /// This is a test-only accessor that exposes the private `active_thread_view()`
    /// method for test assertions. Not compiled into production builds.
    pub fn active_thread_view_for_tests(&self) -> Option<&Entity<ConversationView>> {
        self.active_conversation_view()
    }

    /// Creates a draft thread using a stub server and sets it as the active view.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_draft_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ext_agent = Agent::Custom {
            id: server.agent_id(),
        };
        let thread = self.create_agent_thread_with_server(
            ext_agent,
            Some(server),
            None,
            None,
            None,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.draft_thread = Some(thread.conversation_view.clone());
        self.set_base_view(thread.into(), true, window, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn insert_test_terminal(
        &mut self,
        title: impl Into<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<TerminalId> {
        let terminal_id = TerminalId::new();
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Terminal, cx);
        self.insert_display_only_terminal(
            terminal_id,
            None,
            Some(SharedString::from(title.into())),
            None,
            None,
            focus,
            focus,
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        )?;
        Ok(terminal_id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn restore_test_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        focus: bool,
        source: AgentThreadSource,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if self.has_terminal(metadata.terminal_id) {
            self.activate_terminal(metadata.terminal_id, focus, window, cx);
            return Ok(());
        }

        if !self.supports_terminal(cx) {
            return Ok(());
        }

        let working_directory = self.terminal_restore_working_directory(&metadata, workspace, cx);
        let initial_title = Self::terminal_restore_initial_title(&metadata);
        self.insert_display_only_terminal(
            metadata.terminal_id,
            working_directory,
            metadata.custom_title.clone(),
            initial_title,
            Some(metadata.created_at),
            true,
            focus,
            true,
            source,
            window,
            cx,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    fn build_display_only_terminal(&self, cx: &mut Context<Self>) -> Entity<terminal::Terminal> {
        let settings = TerminalSettings::get_global(cx).clone();
        let path_style = self.project.read(cx).path_style(cx);
        let builder = terminal::TerminalBuilder::new_display_only(
            settings.cursor_shape,
            settings.alternate_scroll,
            settings.max_scroll_history_lines,
            cx.entity_id().as_u64(),
            cx.background_executor(),
            path_style,
        );
        cx.new(|cx| builder.subscribe(cx))
    }

    #[cfg(any(test, feature = "test-support"))]
    fn insert_display_only_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        custom_title: Option<SharedString>,
        initial_title: Option<SharedString>,
        created_at: Option<DateTime<Utc>>,
        select: bool,
        focus: bool,
        run_init_command: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let init_command = Self::terminal_init_command(run_init_command, cx);
        let terminal = self.build_display_only_terminal(cx);
        let terminal_for_init_command = terminal.clone();
        let terminal_view = cx.new(|cx| {
            let mut view = TerminalView::new(
                terminal,
                self.workspace.clone(),
                self.workspace_id,
                self.project.downgrade(),
                window,
                cx,
            );
            view.set_show_workspace_actions(false, cx);
            view
        });
        self.insert_terminal(
            terminal_id,
            terminal_view,
            working_directory,
            custom_title,
            initial_title,
            created_at,
            select,
            focus,
            source,
            window,
            cx,
        );
        Self::write_terminal_init_command(&terminal_for_init_command, init_command, cx);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn emit_test_terminal_bell(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let Some(terminal_entity) = self
            .terminals
            .get(&terminal_id)
            .map(|terminal| terminal.view.read(cx).terminal().clone())
        else {
            return;
        };
        terminal_entity.update(cx, |_terminal, cx| {
            cx.emit(TerminalEvent::Bell);
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn emit_test_terminal_close(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let Some(terminal_entity) = self
            .terminals
            .get(&terminal_id)
            .map(|terminal| terminal.view.read(cx).terminal().clone())
        else {
            return;
        };
        terminal_entity.update(cx, |_terminal, cx| {
            cx.emit(TerminalEvent::CloseTerminal);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NewWorktreeBranchTarget;
    use crate::conversation_view::tests::{StubAgentServer, init_test};
    use crate::test_support::{
        active_session_id, active_thread_id, open_thread_with_connection,
        open_thread_with_custom_connection, register_test_sidebar, send_message,
        set_stub_agent_connection,
    };
    use acp_thread::{AgentConnection, StubAgentConnection, ThreadStatus};
    use action_log::ActionLog;
    use agent_client_protocol::v1::schema as acp;
    use anyhow::{Result, anyhow};
    use feature_flags::FeatureFlagAppExt;
    use fs::FakeFs;
    use gpui::{App, Modifiers, TestAppContext, UpdateGlobal, VisualTestContext, px, size};
    use parking_lot::Mutex;
    use project::{Project, WorktreePaths};
    use settings::{SettingsStore, WorkingDirectory};
    use std::any::Any;

    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Instant;

    fn install_custom_agent(id: &str, cx: &mut App) {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                content.agent_servers.get_or_insert_default().insert(
                    id.to_string(),
                    settings::CustomAgentServerSettings::Custom {
                        path: PathBuf::from("/usr/bin/fake-agent"),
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
    }

    fn uninstall_custom_agent(id: &str, cx: &mut App) {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                if let Some(agent_servers) = content.agent_servers.as_mut() {
                    agent_servers.remove(id);
                }
            });
        });
    }

    #[gpui::test]
    async fn test_new_thread_menu_shows_usage_while_open(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            account_usage::init(cx);
            install_custom_agent("claude", cx);
        });
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("CHOICE_DETAILS-couldn't start").is_some());

        cx.update(|_, cx| {
            let key = AccountKey::new(AgentId::new("claude"), &panel.read(cx).project, cx);
            let weekly = acp_v2::QuotaMeter::new("seven_day")
                .window("P7D".to_string())
                .used_percent(44.2);
            let snapshot = acp_v2::QuotaStatusResponse::new(vec![acp_v2::QuotaPool::new(
                "plan",
                vec![weekly],
            )]);
            AccountUsageStore::try_global(cx)
                .expect("store")
                .update(cx, |store, cx| {
                    store.started(&key, cx);
                    store.report_for_test(key, &snapshot, cx)
                });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("CHOICE_DETAILS-55% left").is_some());

        let zed_agent = cx.debug_bounds("MENU_ITEM-Zed Agent").expect("Zed Agent");
        cx.simulate_click(zed_agent.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(!panel.read_with(cx, |panel, _| panel.new_thread_menu_handle.is_deployed()));
    }

    #[gpui::test]
    async fn test_listed_agents_have_their_usage(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            account_usage::init(cx);
            install_custom_agent("claude", cx);
        });
        cx.run_until_parked();
        let host = cx.update(|window, _| {
            AgentPanelSiblingHost::new(panel.downgrade(), window.window_handle())
        });
        let list = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| agent::SiblingThreadHost::list_available_agents(&host, cx))
                .expect("agents")
                .agents
        };

        let agents = list(cx);
        assert!(agents[0].is_native && agents[0].usage.is_none());
        let unread = agents[1].usage.as_ref().expect("usage");
        assert!(unread.refreshing && unread.limits.is_empty());

        cx.update(|_, cx| {
            let key = AccountKey::new(AgentId::new("claude"), &panel.read(cx).project, cx);
            let snapshot = acp_v2::QuotaStatusResponse::new(vec![acp_v2::QuotaPool::new(
                "plan",
                vec![acp_v2::QuotaMeter::new("seven_day").used_percent(44.2)],
            )]);
            AccountUsageStore::try_global(cx)
                .expect("store")
                .update(cx, |store, cx| store.report_for_test(key, &snapshot, cx));
        });
        let agents = list(cx);
        let usage = agents[1].usage.as_ref().expect("usage");
        assert_eq!(usage.limits[0].percent_left, Some(55));
    }

    const FIRST: &str = "claude-acp";
    const SECOND: &str = "Claude Dash";

    fn custom(id: &str) -> Agent {
        Agent::Custom {
            id: AgentId::new(id.to_string()),
        }
    }

    fn set_pool(name: &str, agents: Option<&[&str]>, cx: &mut App) {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                let pools = content.agent_pools.get_or_insert_default();
                match agents {
                    Some(agents) => pools.insert(
                        name.to_string(),
                        settings::AgentPoolContent {
                            agents: Some(agents.iter().map(|id| id.to_string()).collect()),
                        },
                    ),
                    None => pools.remove(name),
                };
            });
        });
    }

    /// A panel with a pool of two connected accounts.
    async fn setup_pool(
        cx: &mut TestAppContext,
    ) -> (
        Entity<AgentPanel>,
        [StubAgentConnection; 2],
        VisualTestContext,
    ) {
        let connections = [FIRST, SECOND].map(|_| StubAgentConnection::new());
        let servers = connections.clone().map(StubAgentServer::new);
        let (panel, cx) = setup_pool_with(servers, cx).await;
        (panel, connections, cx)
    }

    async fn setup_pool_with<C: 'static + AgentConnection + Send + Clone>(
        servers: [StubAgentServer<C>; 2],
        cx: &mut TestAppContext,
    ) -> (Entity<AgentPanel>, VisualTestContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        cx.update(|_, cx| {
            account_usage::init(cx);
            install_custom_agent(FIRST, cx);
            install_custom_agent(SECOND, cx);
            set_pool("Claude Pool", Some(&[FIRST, SECOND]), cx);
        });
        cx.run_until_parked();
        for (id, server) in [FIRST, SECOND].into_iter().zip(servers) {
            panel.update(&mut cx, |panel, cx| {
                panel.connection_store.update(cx, |store, cx| {
                    store.request_connection(custom(id), Rc::new(server), cx);
                })
            });
        }
        cx.run_until_parked();
        (panel, cx)
    }

    /// How the next sessions of an [`AccountConnection`] start.
    #[derive(Clone, Copy, Debug)]
    enum Start {
        Ready,
        /// Waits until `AccountConnection::release` is called.
        Waits,
        Fails,
        NeedsSignIn,
    }

    /// An agent whose sessions, usage and options are controlled by the test.
    #[derive(Clone)]
    struct AccountConnection {
        id: AgentId,
        start: Arc<Mutex<Start>>,
        released: async_channel::Receiver<()>,
        release: async_channel::Sender<()>,
        reads_usage: Arc<Mutex<bool>>,
        options: Arc<Mutex<Vec<acp_v2::SessionConfigOption>>>,
        prompts: Arc<Mutex<Vec<String>>>,
        next_error: Arc<Mutex<Option<acp_v2::Error>>>,
    }

    impl AccountConnection {
        fn new(id: &str) -> Self {
            let (release, released) = async_channel::unbounded();
            Self {
                id: AgentId::new(id.to_string()),
                start: Arc::new(Mutex::new(Start::Ready)),
                released,
                release,
                reads_usage: Arc::default(),
                options: Arc::default(),
                prompts: Arc::default(),
                next_error: Arc::default(),
            }
        }

        fn release(&self, cx: &mut VisualTestContext) {
            self.release.try_send(()).expect("release");
            cx.run_until_parked();
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().clone()
        }
    }

    fn mode_option(current: &str, offered: &[&str]) -> acp_v2::SessionConfigOption {
        let offered = offered
            .iter()
            .map(|id| acp_v2::SessionConfigSelectOption::new(id.to_string(), id.to_string()))
            .collect::<Vec<_>>();
        acp_v2::SessionConfigOption::new(
            "mode",
            "Mode",
            acp_v2::SessionConfigKind::Select(acp_v2::SessionConfigSelect::new(
                current.to_string(),
                offered,
            )),
        )
    }

    impl acp_thread::AgentSessionConfigOptions for AccountConnection {
        fn config_options(&self) -> Vec<acp_v2::SessionConfigOption> {
            self.options.lock().clone()
        }

        fn set_config_option(
            &self,
            config_id: acp_v2::SessionConfigId,
            value: acp_v2::SessionConfigOptionValue,
            _cx: &mut App,
        ) -> Task<Result<Vec<acp_v2::SessionConfigOption>>> {
            let mut options = self.options.lock();
            for option in options.iter_mut().filter(|it| it.config_id == config_id) {
                if let acp_v2::SessionConfigKind::Select(select) = &mut option.kind
                    && let acp_v2::SessionConfigOptionValue::Id { value } = &value
                    && let acp_v2::SessionConfigSelectOptions::Ungrouped(offered) = &select.options
                    && offered.iter().any(|offered| offered.value == *value)
                {
                    select.current_value = value.clone();
                    return Task::ready(Ok(options.clone()));
                }
            }
            Task::ready(Err(anyhow!("not offered")))
        }
    }

    impl AgentConnection for AccountConnection {
        fn agent_id(&self) -> AgentId {
            self.id.clone()
        }

        fn telemetry_id(&self) -> SharedString {
            self.id.0.clone()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let start = *self.start.lock();
            cx.spawn(async move |cx| {
                match start {
                    Start::Ready => {}
                    Start::Waits => self.released.recv().await?,
                    Start::Fails => anyhow::bail!("no network"),
                    Start::NeedsSignIn => return Err(acp_thread::AuthRequired::new().into()),
                }
                let session_id = cx.update(|cx| acp_thread::StubSessionCounter::next(cx));
                let action_log = cx.new(|_| ActionLog::new(project.clone()));
                Ok(cx.new(|cx| {
                    AcpThread::new(
                        None,
                        None,
                        Some(work_dirs),
                        self,
                        project,
                        action_log,
                        acp_v2::SessionId::new(session_id.to_string()),
                        watch::Receiver::constant(acp_v2::PromptCapabilities::new()),
                        cx,
                    )
                }))
            })
        }

        fn quota_status(&self) -> Option<watch::Receiver<Option<acp_v2::QuotaStatusResponse>>> {
            self.reads_usage
                .lock()
                .then(|| watch::Receiver::constant(None))
        }

        /// Doesn't end before `AccountConnection::release` is called.
        fn refresh_quota_status(&self, cx: &App) -> Task<Result<acp_v2::QuotaStatusResponse>> {
            let released = self.released.clone();
            cx.background_spawn(async move {
                released.recv().await?;
                Ok(acp_v2::QuotaStatusResponse::new(Vec::new()))
            })
        }

        fn has_open_session(&self) -> bool {
            true
        }

        fn session_config_options(
            &self,
            _session_id: &acp_v2::SessionId,
            _cx: &App,
        ) -> Option<Rc<dyn acp_thread::AgentSessionConfigOptions>> {
            (!self.options.lock().is_empty()).then(|| Rc::new(self.clone()) as _)
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(&self, _: acp_v2::AuthMethodId, _: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<Result<acp::PromptResponse>> {
            self.prompts
                .lock()
                .extend(params.prompt.iter().map(|block| {
                    let acp_v2::ContentBlock::Text(text) = block else {
                        panic!("only text is expected");
                    };
                    text.text.clone()
                }));
            if let Some(error) = self.next_error.lock().take() {
                return Task::ready(Err(anyhow!(error)));
            }
            Task::ready(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
        }

        fn cancel(&self, _: &acp_v2::SessionId, _: &mut App) -> Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    async fn setup_accounts(
        cx: &mut TestAppContext,
    ) -> (
        Entity<AgentPanel>,
        [AccountConnection; 2],
        VisualTestContext,
    ) {
        let accounts = [FIRST, SECOND].map(AccountConnection::new);
        let servers = accounts
            .clone()
            .map(|account| StubAgentServer::new(account));
        let (panel, cx) = setup_pool_with(servers, cx).await;
        (panel, accounts, cx)
    }

    /// A draft with text on the first account, which is then at its limit.
    async fn setup_draft_at_limit(
        cx: &mut TestAppContext,
    ) -> (
        Entity<AgentPanel>,
        [AccountConnection; 2],
        VisualTestContext,
    ) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        start_pool_thread(&panel, &mut cx);
        assert_eq!(active_agent(&panel, &cx), custom(FIRST));
        crate::test_support::type_draft_prompt(&panel, "hello", &mut cx);
        report_week(&panel, FIRST, 100., &mut cx);
        (panel, accounts, cx)
    }

    fn active_draft(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> Entity<ThreadView> {
        panel.read_with(cx, |panel, cx| {
            panel.active_thread_view(cx).expect("thread view")
        })
    }

    fn send_draft(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        active_draft(panel, cx).update_in(cx, |draft, window, cx| draft.send(window, cx));
        cx.run_until_parked();
    }

    fn draft_text(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> String {
        active_draft(panel, cx).read_with(cx, |draft, cx| draft.message_editor.read(cx).text(cx))
    }

    fn draft_error(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> Option<String> {
        active_draft(panel, cx).read_with(cx, |draft, _| draft.error_message_for_test())
    }

    fn is_read_only(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> bool {
        active_draft(panel, cx).read_with(cx, |draft, cx| {
            let editor = draft.message_editor.read(cx).editor();
            editor.read(cx).read_only(cx)
        })
    }

    fn view_id(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> EntityId {
        panel.read_with(cx, |panel, _| {
            let view = panel.active_conversation_view().expect("active thread");
            view.entity_id()
        })
    }

    fn pass_settle_time(cx: &mut VisualTestContext) {
        cx.executor().advance_clock(OPTIONS_SETTLE_TIME);
        cx.run_until_parked();
    }

    /// Lets pools pick accounts again that were set aside.
    fn read_again(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        panel.update(cx, |panel, cx| panel.refresh_usage(Duration::ZERO, cx));
        cx.run_until_parked();
    }

    fn blocked_pool_message(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> Option<String> {
        cx.update(|_, cx| {
            let panel = panel.read(cx);
            let thread_id = panel.active_thread_id(cx)?;
            agent_pools::describe_blocked_pool(thread_id, &panel.project, cx)
                .map(|message| message.to_string())
        })
    }

    #[gpui::test]
    async fn test_pool_draft_leaves_an_account_that_does_not_start(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        for start in [Start::Fails, Start::NeedsSignIn] {
            read_again(&panel, cx);
            *accounts[0].start.lock() = start;
            start_pool_thread(&panel, cx);
            assert_eq!(active_agent(&panel, cx), custom(SECOND), "{start:?}");
            assert_eq!(
                active_pick(&panel, cx).expect("pick").account.0.as_ref(),
                SECOND
            );
            assert_eq!(blocked_pool_message(&panel, cx), None);

            // The next thread doesn't try the account again.
            *accounts[0].start.lock() = Start::Ready;
            send_message(&panel, cx);
            start_pool_thread(&panel, cx);
            assert_eq!(active_agent(&panel, cx), custom(SECOND), "{start:?}");
            send_message(&panel, cx);
        }

        // A thread that starts on the account ends this.
        panel.update_in(cx, |panel, window, cx| {
            let agent = AgentId::new(FIRST);
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
        });
        cx.run_until_parked();
        send_message(&panel, cx);
        start_pool_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
    }

    #[gpui::test]
    async fn test_pool_without_an_account_that_starts_says_why(cx: &mut TestAppContext) {
        use agent::SiblingThreadHost as _;

        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        *accounts[0].start.lock() = Start::Fails;
        *accounts[1].start.lock() = Start::NeedsSignIn;
        start_pool_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(
            blocked_pool_message(&panel, cx).expect("message"),
            format!(
                "No account in Claude Pool can be used now. {SECOND} needs a sign-in. \
                 {FIRST} couldn't start: no network."
            )
        );

        let error = sibling_host(&panel, cx)
            .create_sibling_thread(
                None,
                sub_thread_request(Some("Claude Pool")),
                &mut cx.to_async(),
            )
            .await
            .expect_err("no account");
        assert_eq!(
            error.to_string(),
            format!(
                "No account in Claude Pool can be used now. {SECOND} needs a sign-in. \
                 {FIRST} couldn't start."
            )
        );

        // An account that the user opened stays on screen, also when others can be used.
        read_again(&panel, cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.sign_in_to(AgentId::new(SECOND), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(blocked_pool_message(&panel, cx), None);
    }

    #[gpui::test]
    async fn test_failed_start_keeps_the_prompt(cx: &mut TestAppContext) {
        use agent::SiblingThreadHost as _;

        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        *accounts[0].start.lock() = Start::Fails;
        for (prompt, auto_submit) in [("submitted", true), ("only written", false)] {
            read_again(&panel, cx);
            let content = AgentInitialContent::ContentBlock {
                blocks: vec![acp_v2::ContentBlock::from(prompt.to_string())],
                auto_submit,
            };
            panel.update_in(cx, |panel, window, cx| {
                panel.external_thread(
                    None,
                    None,
                    None,
                    None,
                    Some(content),
                    true,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            });
            cx.run_until_parked();
            assert_eq!(active_agent(&panel, cx), custom(SECOND), "{prompt}");
        }
        assert_eq!(accounts[1].prompts(), ["submitted"]);
        assert_eq!(draft_text(&panel, cx), "only written");

        read_again(&panel, cx);
        let created = sibling_host(&panel, cx)
            .create_sibling_thread(
                None,
                sub_thread_request(Some("Claude Pool")),
                &mut cx.to_async(),
            )
            .await
            .expect("create thread");
        assert_eq!(created.agent_id, FIRST);
        cx.run_until_parked();
        assert_eq!(accounts[1].prompts(), ["submitted", "Do the work"]);
        assert_eq!(accounts[0].prompts(), Vec::<String>::new());
        assert_eq!(places(&panel, cx), [0, 0]);
    }

    #[gpui::test]
    async fn test_limit_error_without_details_sets_the_account_aside(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        report_week(&panel, FIRST, 40., cx);
        report_week(&panel, SECOND, 90., cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        *accounts[0].next_error.lock() = Some(acp_v2::Error::quota_exceeded());
        send_message(&panel, cx);

        active_draft(&panel, cx).update_in(cx, |thread, window, cx| {
            thread.start_pool_thread("Claude Pool".into(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
    }

    #[gpui::test]
    async fn test_usage_page_shows_what_is_wrong(cx: &mut TestAppContext) {
        use crate::agent_usage_page::AgentUsagePage;

        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| set_pool("Claude Pool", Some(&[FIRST, SECOND, "claude-tset"]), cx));
        report_week(&panel, FIRST, 80., cx);
        report_week(&panel, SECOND, 30., cx);
        let workspace = panel.read_with(cx, |panel, _| panel.workspace.upgrade().expect("open"));
        workspace.update_in(cx, AgentUsagePage::open);
        cx.run_until_parked();
        let page = workspace.read_with(cx, |workspace, cx| {
            workspace
                .items_of_type::<AgentUsagePage>(cx)
                .next()
                .expect("page")
        });
        let report = |cx: &mut VisualTestContext| {
            let mut pools = page.read_with(cx, |page, cx| page.report(cx)).pools;
            let pool = pools.remove(0);
            let rows = pool
                .accounts
                .iter()
                .map(|account| format!("{}: {}", account.name, account.left))
                .collect::<Vec<_>>();
            (pool.available, rows, pool.warnings)
        };
        let (available, rows, warnings) = report(cx);
        assert_eq!(available, 2);
        assert_eq!(
            rows,
            [
                format!("{SECOND}: 70%"),
                format!("{FIRST}: 20%"),
                "claude-tset: Not found".to_string()
            ]
        );
        assert_eq!(warnings, Vec::<SharedString>::new());

        cx.update(|_, cx| {
            let project = panel.read(cx).project.clone();
            let store = AccountUsageStore::try_global(cx).expect("store");
            store.update(cx, |store, cx| {
                for id in [FIRST, SECOND] {
                    let key = AccountKey::new(AgentId::new(id), &project, cx);
                    store.sign_in_for_test(&key, "someone@example.com");
                }
                let key = AccountKey::new(AgentId::new(FIRST), &project, cx);
                store.fail_read_for_test(&key, "offline");
            });
        });
        let (_, _, warnings) = report(cx);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].starts_with(&format!(
                "The last read of {FIRST} failed, so its numbers are from "
            )) && warnings[0].ends_with(": offline."),
            "{warnings:?}"
        );
        assert_eq!(
            warnings[1],
            format!("{SECOND} and {FIRST} use the same login, so they share one allowance.")
        );

        *accounts[0].start.lock() = Start::Fails;
        *accounts[1].start.lock() = Start::NeedsSignIn;
        start_pool_thread(&panel, cx);
        let (available, rows, warnings) = report(cx);
        assert_eq!(available, 0);
        assert_eq!(
            rows,
            [
                format!("{SECOND}: Needs sign-in"),
                format!("{FIRST}: Couldn't start"),
                "claude-tset: Not found".to_string()
            ]
        );
        assert!(
            warnings[0].starts_with(&format!(
                "{FIRST} couldn't start: no network. The pool picks it again after "
            )),
            "{warnings:?}"
        );
    }

    #[gpui::test]
    async fn test_empty_pool_draft_moves_once_after_refresh(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        for account in &accounts {
            *account.reads_usage.lock() = true;
        }

        start_pool_thread(&panel, cx);
        let draft = active_thread_id(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        report_week(&panel, FIRST, 90., cx);
        report_week(&panel, SECOND, 10., cx);
        accounts[0].release(cx);
        assert_eq!(
            active_agent(&panel, cx),
            custom(FIRST),
            "the other account is still being read"
        );
        accounts[1].release(cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(active_thread_id(&panel, cx), draft);
        assert_eq!(
            active_pick(&panel, cx).expect("pick").account.0.as_ref(),
            SECOND
        );

        report_week(&panel, SECOND, 99., cx);
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
    }

    #[gpui::test]
    async fn test_pool_draft_with_text_stays_after_refresh(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        *accounts[0].reads_usage.lock() = true;

        // The menu already started the refresh that the pick then waits for.
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx)
        });
        cx.run_until_parked();
        start_pool_thread(&panel, cx);
        let view = view_id(&panel, cx);
        assert!(panel.read_with(cx, |panel, _| panel._repick_subscription.is_some()));
        crate::test_support::type_draft_prompt(&panel, "hello", cx);
        report_week(&panel, SECOND, 10., cx);
        accounts[0].release(cx);
        assert!(panel.read_with(cx, |panel, _| panel._repick_subscription.is_none()));
        assert_eq!(view_id(&panel, cx), view);
    }

    #[gpui::test]
    async fn test_old_pick_of_empty_draft_is_repeated_when_shown(cx: &mut TestAppContext) {
        let (panel, _accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        let draft = active_thread_id(&panel, cx);
        let view = view_id(&panel, cx);
        report_week(&panel, SECOND, 10., cx);
        let show_after = |minutes, cx: &mut VisualTestContext| {
            let mut pick = active_pick(&panel, cx).expect("pick");
            pick.picked_at = Utc::now() - chrono::TimeDelta::minutes(minutes);
            panel.update_in(cx, |panel, window, cx| {
                panel.save_pool_pick(draft, Some(pick), cx);
                panel.set_active(true, window, cx);
            });
            cx.run_until_parked();
        };

        show_after(59, cx);
        assert_eq!(view_id(&panel, cx), view);
        show_after(61, cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(active_thread_id(&panel, cx), draft);

        let view = view_id(&panel, cx);
        show_after(61, cx);
        assert_eq!(view_id(&panel, cx), view, "the account is the same");
        crate::test_support::type_draft_prompt(&panel, "hello", cx);
        report_week(&panel, SECOND, 100., cx);
        show_after(61, cx);
        assert_eq!(view_id(&panel, cx), view, "the draft has text");
    }

    #[gpui::test]
    async fn test_sending_at_limit_uses_another_account(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_draft_at_limit(cx).await;
        let cx = &mut cx;
        let draft = active_thread_id(&panel, cx);
        *accounts[1].start.lock() = Start::Waits;

        send_draft(&panel, cx);
        assert!(is_read_only(&panel, cx));
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        send_draft(&panel, cx);
        active_draft(&panel, cx).update_in(cx, |draft, window, cx| {
            draft.interrupt_and_send(window, cx);
        });
        accounts[1].release(cx);

        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(active_thread_id(&panel, cx), draft);
        assert_eq!(accounts[0].prompts(), Vec::<String>::new());
        assert_eq!(accounts[1].prompts(), ["hello"]);
        assert_eq!(
            active_pick(&panel, cx).expect("pick").account.0.as_ref(),
            SECOND
        );
        assert_eq!(draft_error(&panel, cx), None);
        panel.read_with(cx, |panel, _| {
            assert!(panel.draft_thread.is_none());
            let retained = panel.retained_threads.keys().collect::<Vec<_>>();
            assert!(!retained.contains(&&draft), "{retained:?} {draft:?}");
            assert!(panel.account_switches.is_empty());
        });

        // A thread with messages stays where it is.
        report_week(&panel, SECOND, 100., cx);
        report_week(&panel, FIRST, 10., cx);
        crate::test_support::type_draft_prompt(&panel, "more", cx);
        send_draft(&panel, cx);
        assert_eq!(accounts[1].prompts(), ["hello", "more"]);
    }

    #[gpui::test]
    async fn test_sending_with_every_account_at_limit(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_draft_at_limit(cx).await;
        let cx = &mut cx;
        report_week(&panel, SECOND, 100., cx);
        send_draft(&panel, cx);

        assert_eq!(draft_text(&panel, cx), "hello");
        assert!(!is_read_only(&panel, cx));
        assert!(accounts.iter().all(|account| account.prompts().is_empty()));
        let message = cx.update(|_, cx| {
            let draft = panel.read(cx).active_thread_id(cx).expect("draft");
            agent_pools::describe_blocked_pool(draft, &panel.read(cx).project, cx)
        });
        let message = message.expect("message");
        assert!(
            message.starts_with(&format!(
                "Every account in Claude Pool is at its limit. {FIRST} is usable again on "
            )),
            "{message}"
        );
    }

    #[gpui::test]
    async fn test_failed_account_switch_keeps_the_draft(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_draft_at_limit(cx).await;
        let cx = &mut cx;
        let view = view_id(&panel, cx);
        for (start, reason) in [
            (Start::Fails, "no network"),
            (Start::NeedsSignIn, "it needs you to sign in"),
            (Start::Waits, "it didn't start within 20 seconds"),
        ] {
            read_again(&panel, cx);
            *accounts[1].start.lock() = start;
            send_draft(&panel, cx);
            cx.executor()
                .advance_clock(ACCOUNT_SWITCH_TIMEOUT + Duration::from_secs(1));
            cx.run_until_parked();

            assert_eq!(view_id(&panel, cx), view, "{start:?}");
            assert_eq!(draft_text(&panel, cx), "hello", "{start:?}");
            assert!(!is_read_only(&panel, cx), "{start:?}");
            let error = draft_error(&panel, cx).expect("error");
            assert!(error.contains(reason), "{start:?}: {error}");
            assert_eq!(
                active_pick(&panel, cx).expect("pick").account.0.as_ref(),
                FIRST
            );
            assert!(accounts.iter().all(|account| account.prompts().is_empty()));
        }

        read_again(&panel, cx);
        *accounts[1].start.lock() = Start::Ready;
        send_draft(&panel, cx);
        assert_eq!(accounts[1].prompts(), ["hello"]);
    }

    #[gpui::test]
    async fn test_closing_a_draft_cancels_its_account_switch(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_draft_at_limit(cx).await;
        let cx = &mut cx;
        let draft = active_thread_id(&panel, cx);
        *accounts[1].start.lock() = Start::Waits;
        send_draft(&panel, cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.remove_thread(draft, window, cx)
        });
        cx.run_until_parked();
        accounts[1].release(cx);

        assert!(accounts.iter().all(|account| account.prompts().is_empty()));
        cx.update(|_, cx| {
            assert!(
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(draft)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn test_account_switch_continues_off_screen(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_draft_at_limit(cx).await;
        let cx = &mut cx;
        let draft = active_thread_id(&panel, cx);
        *accounts[1].start.lock() = Start::Waits;
        send_draft(&panel, cx);
        *accounts[0].start.lock() = Start::Ready;
        panel.update_in(cx, |panel, window, cx| {
            let agent = AgentId::new(FIRST);
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
        });
        cx.run_until_parked();
        let shown = active_thread_id(&panel, cx);
        assert_ne!(shown, draft);
        accounts[1].release(cx);

        assert_eq!(active_thread_id(&panel, cx), shown);
        assert_eq!(accounts[1].prompts(), ["hello"]);
        panel.read_with(cx, |panel, cx| {
            let view = panel.conversation_view_for_id(&draft, cx).expect("thread");
            assert_eq!(*view.read(cx).agent_key(), custom(SECOND));
            assert_eq!(panel.selected_agent(cx), custom(FIRST));
            assert!(ThreadFamilies::panel_of(draft, cx).is_some());
        });
    }

    #[gpui::test]
    async fn test_account_switch_keeps_the_options_that_were_shown(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        *accounts[0].options.lock() = vec![mode_option("plan", &["ask", "plan"])];
        *accounts[1].options.lock() = vec![mode_option("ask", &["ask", "plan"])];
        start_pool_thread(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "hello", cx);
        report_week(&panel, FIRST, 100., cx);

        send_draft(&panel, cx);
        assert_eq!(accounts[1].prompts(), Vec::<String>::new());
        // The agent applies its own default late, which is undone before the message is sent.
        *accounts[1].options.lock() = vec![mode_option("ask", &["ask", "plan"])];
        pass_settle_time(cx);
        assert_eq!(accounts[1].prompts(), Vec::<String>::new());
        pass_settle_time(cx);
        assert_eq!(accounts[1].prompts(), ["hello"]);
        assert_eq!(
            *accounts[1].options.lock(),
            [mode_option("plan", &["ask", "plan"])]
        );
    }

    #[gpui::test]
    async fn test_account_switch_without_the_same_mode_does_not_send(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        *accounts[0].options.lock() = vec![mode_option("plan", &["ask", "plan"])];
        *accounts[1].options.lock() = vec![mode_option("ask", &["ask"])];
        start_pool_thread(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "hello", cx);
        report_week(&panel, FIRST, 100., cx);
        send_draft(&panel, cx);

        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(draft_text(&panel, cx), "hello");
        assert!(!is_read_only(&panel, cx));
        assert!(accounts[1].prompts().is_empty());
        let error = draft_error(&panel, cx).expect("error");
        assert!(error.contains("the same choice for \"Mode\""), "{error}");

        send_draft(&panel, cx);
        assert_eq!(accounts[1].prompts(), ["hello"]);
    }

    #[gpui::test]
    async fn test_login_command_stays_on_its_account(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_draft_at_limit(cx).await;
        let cx = &mut cx;
        crate::test_support::type_draft_prompt(&panel, "/login", cx);
        send_draft(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        assert!(accounts[1].prompts().is_empty());
        assert!(!is_read_only(&panel, cx));
    }

    #[gpui::test]
    async fn test_submitted_prompt_follows_the_pool(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        *accounts[0].start.lock() = Start::Waits;
        let content = AgentInitialContent::ContentBlock {
            blocks: vec![acp_v2::ContentBlock::from("submitted".to_string())],
            auto_submit: true,
        };
        panel.update_in(cx, |panel, window, cx| {
            panel.external_thread(
                None,
                None,
                None,
                None,
                Some(content),
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        report_week(&panel, FIRST, 100., cx);
        accounts[0].release(cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        assert_eq!(accounts[0].prompts(), Vec::<String>::new());
        assert_eq!(accounts[1].prompts(), ["submitted"]);
    }

    #[gpui::test]
    async fn test_external_prompt_keeps_its_review(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        *accounts[1].start.lock() = Start::Waits;
        let blocks = vec![acp_v2::ContentBlock::from("from a link".to_string())];
        panel.update_in(cx, |panel, window, cx| {
            let content = AgentInitialContent::FromExternalSource {
                blocks,
                needs_review: true,
            };
            panel.external_thread(
                None,
                None,
                None,
                None,
                Some(content),
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        report_week(&panel, FIRST, 100., cx);

        let draft = active_draft(&panel, cx);
        draft.update_in(cx, |draft, window, cx| {
            draft.external_source_prompt_needs_review = false;
            draft.send(window, cx);
        });
        cx.run_until_parked();
        accounts[1].release(cx);
        assert_eq!(accounts[1].prompts(), ["from a link"]);
        let content = draft.read_with(cx, |draft, _| draft.initial_content(Vec::new()));
        assert!(matches!(
            content,
            AgentInitialContent::FromExternalSource {
                needs_review: false,
                ..
            }
        ));
    }

    #[gpui::test]
    async fn test_limit_error_suggests_the_pool(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        let error = || {
            let data = serde_json::json!({ "poolId": "plan", "meterId": "seven_day" });
            Some(acp_v2::Error::quota_exceeded().data(data))
        };
        start_pool_thread(&panel, cx);
        report_week(&panel, FIRST, 40., cx);
        *accounts[0].next_error.lock() = error();
        send_message(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        let message = draft_error(&panel, cx).expect("error");
        assert!(
            message.contains(&format!("{FIRST} is usable again on "))
                && message.ends_with(
                    "To go on now, start a new thread from Claude Pool and mention this one."
                ),
            "{message}"
        );

        panel.update_in(cx, |panel, window, cx| {
            let agent = AgentId::new(SECOND);
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
        });
        cx.run_until_parked();
        *accounts[1].next_error.lock() = error();
        send_message(&panel, cx);
        let message = draft_error(&panel, cx).expect("error");
        assert!(!message.contains("Claude Pool"), "{message}");
    }

    fn sibling_host(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> AgentPanelSiblingHost {
        cx.update(|window, _| AgentPanelSiblingHost::new(panel.downgrade(), window.window_handle()))
    }

    fn sub_thread_request(agent: Option<&str>) -> agent::SiblingThreadRequest {
        agent::SiblingThreadRequest {
            title: "Child".into(),
            prompt: "Do the work".into(),
            agent_id: agent.map(str::to_string),
            model: None,
            project_folders: Vec::new(),
            use_new_worktree: false,
            worktree_name: None,
            base_ref: None,
        }
    }

    fn places(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) -> [usize; 2] {
        cx.update(|_, cx| {
            [FIRST, SECOND].map(|id| {
                let project = &panel.read(cx).project;
                Place::count(&AccountKey::new(AgentId::new(id), project, cx), cx)
            })
        })
    }

    #[gpui::test]
    async fn test_sub_threads_follow_their_parent(cx: &mut TestAppContext) {
        use agent::SiblingThreadHost as _;

        let (panel, _accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        report_week(&panel, FIRST, 10., cx);
        report_week(&panel, SECOND, 50., cx);
        start_pool_thread(&panel, cx);
        send_message(&panel, cx);
        let from_pool = active_session_id(&panel, cx);
        panel.update_in(cx, |panel, window, cx| {
            let agent = AgentId::new(SECOND);
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
        });
        cx.run_until_parked();
        send_message(&panel, cx);
        let from_agent = active_session_id(&panel, cx);
        // The panel now shows a thread of the second account, and the first one is the best.
        let host = sibling_host(&panel, cx);
        let create = async |caller: Option<&acp_v2::SessionId>,
                            name: Option<&str>,
                            cx: &mut VisualTestContext| {
            let created = host
                .create_sibling_thread(
                    caller.cloned(),
                    sub_thread_request(name),
                    &mut cx.to_async(),
                )
                .await?;
            cx.run_until_parked();
            anyhow::Ok((created.agent_id, created.pool))
        };
        let pool = || Some("Claude Pool".to_string());

        for (caller, name, expected) in [
            (Some(&from_pool), None, (FIRST, pool())),
            (Some(&from_agent), None, (SECOND, None)),
            (Some(&from_pool), Some(SECOND), (SECOND, None)),
            (Some(&from_agent), Some("Claude Pool"), (FIRST, pool())),
            (None, None, (SECOND, None)),
        ] {
            let (agent, pool) = create(caller, name, cx).await.expect("create thread");
            assert_eq!((agent.as_str(), pool), expected, "{caller:?} {name:?}");
        }
        let error = create(Some(&from_pool), Some("Other"), cx).await;
        assert!(
            error
                .expect_err("unknown")
                .to_string()
                .contains("Unknown agent")
        );

        report_week(&panel, FIRST, 100., cx);
        report_week(&panel, SECOND, 100., cx);
        let error = create(Some(&from_pool), None, cx).await.expect_err("limit");
        let error = error.to_string();
        assert!(
            error.starts_with(&format!(
                "Every account in Claude Pool is at its limit. {FIRST} is usable again at 2"
            )) && error.ends_with("Z."),
            "{error}"
        );

        cx.update(|_, cx| set_pool("Claude Pool", None, cx));
        cx.run_until_parked();
        let (agent, pool) = create(Some(&from_pool), None, cx).await.expect("create");
        assert_eq!((agent.as_str(), pool), (FIRST, None));
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.selected_agent, custom(SECOND))
        });
    }

    #[gpui::test]
    async fn test_sub_threads_reserve_their_accounts(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        report_week(&panel, FIRST, 10., cx);
        report_week(&panel, SECOND, 10., cx);
        let host = sibling_host(&panel, cx);
        let pool = Some("Claude Pool");

        let (mut first_cx, mut second_cx) = (cx.to_async(), cx.to_async());
        let (first, second) = futures::join!(
            host.choose_agent(None, pool, &mut first_cx),
            host.choose_agent(None, pool, &mut second_cx),
        );
        let (first, second) = (first.expect("first"), second.expect("second"));
        assert_eq!(first.describe(), format!("{FIRST} (from Claude Pool)"));
        assert_eq!(second.describe(), format!("{SECOND} (from Claude Pool)"));
        assert_eq!(places(&panel, cx), [1, 1]);
        drop(second);
        assert_eq!(places(&panel, cx), [1, 0], "a refused call frees its place");

        // The approved account is used, even if another one is better by then.
        report_week(&panel, FIRST, 90., cx);
        let create = async |chosen, cx: &mut VisualTestContext| {
            let created = host
                .create_thread_on(chosen, None, sub_thread_request(None), &mut cx.to_async())
                .await
                .expect("create thread");
            cx.run_until_parked();
            created.agent_id
        };
        *accounts[0].start.lock() = Start::Waits;
        assert_eq!(create(first, cx).await, FIRST);
        assert_eq!(places(&panel, cx), [1, 0], "the thread is still starting");
        accounts[0].release(cx);
        assert_eq!(accounts[0].prompts(), ["Do the work"]);
        assert_eq!(places(&panel, cx), [0, 0]);

        *accounts[0].start.lock() = Start::Ready;
        for (start, wait) in [
            (Start::Fails, 0),
            (Start::NeedsSignIn, 0),
            (Start::Waits, 61),
        ] {
            read_again(&panel, cx);
            *accounts[1].start.lock() = start;
            let chosen = host.choose_agent(None, pool, &mut cx.to_async()).await;
            assert_eq!(create(chosen.expect("choice"), cx).await, SECOND);
            cx.executor().advance_clock(Duration::from_secs(wait));
            cx.run_until_parked();
            assert_eq!(places(&panel, cx), [0, 0], "{start:?}");
        }
    }

    #[gpui::test]
    async fn test_sub_threads_wait_briefly_for_usage(cx: &mut TestAppContext) {
        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        for account in &accounts {
            *account.reads_usage.lock() = true;
        }
        let host = sibling_host(&panel, cx);
        let mut async_cx = cx.to_async();
        let mut choice = Box::pin(host.choose_agent(None, Some("Claude Pool"), &mut async_cx));
        assert!((&mut choice).now_or_never().is_none());
        cx.executor()
            .advance_clock(MAX_REFRESH_WAIT - Duration::from_secs(1));
        cx.run_until_parked();
        assert!((&mut choice).now_or_never().is_none());
        report_week(&panel, SECOND, 10., cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let chosen = choice.await.expect("choice");
        assert_eq!(chosen.agent, custom(SECOND));
    }

    #[gpui::test]
    async fn test_pool_threads_can_be_started_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action};

        async fn call(action: Action, cx: &mut VisualTestContext) -> Result<serde_json::Value> {
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await
        }

        let (panel, accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        let choices = call(Action::ListNewThreadChoices, cx)
            .await
            .expect("choices");
        let project = &choices["projects"][0];
        assert_eq!(project["selected_agent"], json!("Claude Pool"));
        let agents = project["agents"].as_array().expect("agents");
        let pools = agents
            .iter()
            .filter(|agent| agent["is_pool"] == json!(true));
        assert_eq!(
            pools.collect::<Vec<_>>(),
            [&json!({ "id": "Claude Pool", "name": "Claude Pool", "is_pool": true })]
        );

        let start = || Action::StartThread {
            project: serde_json::from_value(project["target"].clone()).expect("target"),
            agent: "Claude Pool".into(),
        };
        let pick_of = |started: &serde_json::Value, cx: &mut VisualTestContext| {
            let id = started["thread"].as_str().expect("thread").to_string();
            cx.update(|_, cx| {
                let store = ThreadMetadataStore::global(cx).read(cx);
                let thread_id = store
                    .entries()
                    .map(|metadata| metadata.thread_id)
                    .find(|thread_id| thread_id.to_key_string() == id)
                    .expect("saved");
                let pick = store.pool_pick(thread_id).cloned().expect("pick");
                let view = thread_family::open_view(thread_id, cx).expect("open");
                assert_eq!(view.read(cx).agent_key().id(), pick.account);
                (thread_id, pick)
            })
        };
        report_week(&panel, FIRST, 80., cx);
        report_week(&panel, SECOND, 30., cx);
        let first = call(start(), cx).await.expect("start");
        let (thread_id, pick) = pick_of(&first, cx);
        assert_eq!(pick.account.0.as_ref(), SECOND);
        assert_eq!(pick.reason, PickReason::Selected);
        assert_eq!(places(&panel, cx), [0, 0]);
        let again = call(start(), cx).await.expect("start");
        assert_eq!(first, again, "an empty thread is used again");

        panel.update_in(cx, |panel, window, cx| {
            panel.remove_thread(thread_id, window, cx)
        });
        *accounts[1].start.lock() = Start::Fails;
        let moved = call(start(), cx).await.expect("start on the next account");
        assert_eq!(pick_of(&moved, cx).1.account.0.as_ref(), FIRST);

        report_week(&panel, FIRST, 100., cx);
        report_week(&panel, SECOND, 100., cx);
        let error = call(start(), cx).await.expect_err("no account is left");
        assert!(error.to_string().contains("Claude Pool"), "{error}");
    }

    #[gpui::test]
    async fn test_pools_are_listed_for_agents(cx: &mut TestAppContext) {
        let (panel, _accounts, mut cx) = setup_accounts(cx).await;
        let host = sibling_host(&panel, &mut cx);
        cx.update(|_, cx| set_pool("Empty", Some(&["missing"]), cx));
        cx.run_until_parked();
        let agents = cx
            .update(|_, cx| agent::SiblingThreadHost::list_available_agents(&host, cx))
            .expect("agents")
            .agents;
        let listed = serde_json::to_value(agents).expect("json");
        let listed = listed.as_array().expect("list");
        assert_eq!(listed.len(), 4);
        assert!(
            listed[..3]
                .iter()
                .all(|agent| agent.get("pool_agents").is_none())
        );
        assert_eq!(listed[3]["id"], "Claude Pool");
        assert_eq!(listed[3]["pool_agents"], json!([FIRST, SECOND]));
    }

    fn set_default(paths: &[&str], agent: &str, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.project_agents = Some(vec![settings::ProjectAgentContent {
                        paths: Some(paths.iter().map(|path| path.to_string()).collect()),
                        host: None,
                        agent: Some(agent.to_string()),
                    }]);
                });
            });
        });
        cx.run_until_parked();
    }

    fn start_thread(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx)
        });
        cx.run_until_parked();
    }

    fn start_agent_thread(panel: &Entity<AgentPanel>, id: &str, cx: &mut VisualTestContext) {
        panel.update_in(cx, |panel, window, cx| {
            let agent = AgentId::new(id.to_string());
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
        });
        cx.run_until_parked();
    }

    fn question(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> Option<DefaultQuestion> {
        let view = active_draft(panel, cx);
        cx.read(|cx| {
            let view = view.read(cx);
            let is_empty = view.message_editor.read(cx).is_empty(cx);
            panel.read(cx).default_question(
                view.root_thread_id,
                view.agent_id.clone(),
                is_empty,
                cx,
            )
        })
    }

    fn answer(panel: &Entity<AgentPanel>, choice: AgentChoice, cx: &mut VisualTestContext) {
        panel.update_in(cx, |panel, window, cx| {
            panel.save_project_default(choice, window, cx)
        });
        cx.run_until_parked();
    }

    /// Saving an answer rewrites the settings file, so it has to hold what the test set up.
    async fn write_settings_file(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        let (fs, text) = panel.read_with(cx, |panel, cx| {
            let settings = cx.global::<SettingsStore>().raw_user_settings();
            let text = serde_json::to_string_pretty(&settings).expect("json");
            (panel.fs.clone(), text)
        });
        let path = paths::settings_file();
        fs.create_dir(path.parent().expect("folder"))
            .await
            .expect("folder");
        fs.write(path, text.as_bytes()).await.expect("settings");
    }

    fn pool_choice() -> AgentChoice {
        AgentChoice::Pool("Claude Pool".into())
    }

    #[gpui::test]
    async fn test_new_threads_start_from_the_project_default(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        set_default(&["/project"], "Claude Pool", cx);
        report_week(&panel, SECOND, 10., cx);

        start_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        let pick = active_pick(&panel, cx).expect("pick");
        assert_eq!(pick.reason, PickReason::ProjectDefault);
        send_message(&panel, cx);

        start_agent_thread(&panel, FIRST, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        assert!(active_pick(&panel, cx).is_none());
        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        assert!(
            active_pick(&panel, cx).is_none(),
            "the draft keeps the choice from the menu"
        );
        send_message(&panel, cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_new_thread(true, AgentThreadSource::Sidebar, window, cx)
        });
        cx.run_until_parked();
        assert!(active_pick(&panel, cx).is_some());
    }

    #[gpui::test]
    async fn test_viewed_thread_does_not_change_the_project_default(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        set_default(&["/project"], FIRST, cx);
        start_agent_thread(&panel, SECOND, cx);
        send_message(&panel, cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.clear_base_view(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(FIRST));

        start_agent_thread(&panel, SECOND, cx);
        start_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
    }

    #[gpui::test]
    async fn test_answer_becomes_the_project_default(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        write_settings_file(&panel, cx).await;
        start_agent_thread(&panel, FIRST, cx);

        let asked = question(&panel, cx).expect("question");
        assert_eq!(asked.project_name, "project");
        assert_eq!(asked.selected, AgentChoice::Agent(custom(FIRST)));
        assert!(!asked.can_cancel);
        let choices = asked.choices.into_iter().map(|(choice, _)| choice);
        assert_eq!(
            choices.collect::<Vec<_>>(),
            [
                AgentChoice::Agent(Agent::NativeAgent),
                pool_choice(),
                AgentChoice::Agent(custom(SECOND)),
                AgentChoice::Agent(custom(FIRST)),
            ]
        );

        let thread_id = active_thread_id(&panel, cx);
        panel.update(cx, |panel, cx| {
            panel.select_project_default_answer(thread_id, AgentChoice::Agent(custom(SECOND)), cx)
        });
        let asked = question(&panel, cx).expect("question");
        assert_eq!(asked.selected, AgentChoice::Agent(custom(SECOND)));

        report_week(&panel, SECOND, 10., cx);
        answer(&panel, pool_choice(), cx);
        assert!(question(&panel, cx).is_none());
        assert_eq!(active_thread_id(&panel, cx), thread_id);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        let pick = active_pick(&panel, cx).expect("pick");
        assert_eq!(pick.reason, PickReason::ProjectDefault);

        let fs = panel.read_with(cx, |panel, _| panel.fs.clone());
        let saved = fs.load(paths::settings_file()).await.expect("settings");
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("json");
        assert_eq!(
            saved["project_agents"],
            json!([{ "paths": ["/project"], "agent": "Claude Pool" }])
        );
        assert!(saved["agent_pools"]["Claude Pool"].is_object());

        cx.update(|_, cx| set_pool("Claude Pool", None, cx));
        cx.run_until_parked();
        assert!(question(&panel, cx).is_some(), "the pool was deleted");
        cx.update(|_, cx| set_pool("Claude Pool", Some(&["missing"]), cx));
        cx.run_until_parked();
        assert!(question(&panel, cx).is_some(), "the pool has no account");
        answer(&panel, AgentChoice::Agent(custom(FIRST)), cx);
        let saved = fs.load(paths::settings_file()).await.expect("settings");
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("json");
        assert_eq!(
            saved["project_agents"],
            json!([{ "paths": ["/project"], "agent": FIRST }])
        );
    }

    #[gpui::test]
    async fn test_draft_with_text_keeps_its_agent_when_answering(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        write_settings_file(&panel, cx).await;
        start_agent_thread(&panel, FIRST, cx);
        crate::test_support::type_draft_prompt(&panel, "Half a thought", cx);
        assert!(question(&panel, cx).is_none(), "only an empty draft asks");
        answer(&panel, AgentChoice::Agent(custom(SECOND)), cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        start_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
    }

    #[gpui::test]
    async fn test_cancel_keeps_the_project_default(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        set_default(&["/project"], "Claude Pool", cx);
        write_settings_file(&panel, cx).await;
        start_agent_thread(&panel, FIRST, cx);
        assert!(question(&panel, cx).is_none());

        panel.update_in(cx, |panel, window, cx| {
            panel.change_project_default(window, cx)
        });
        cx.run_until_parked();
        assert!(active_pick(&panel, cx).is_some());
        let asked = question(&panel, cx).expect("question");
        assert_eq!(asked.selected, pool_choice());
        assert!(asked.can_cancel);

        let thread_id = active_thread_id(&panel, cx);
        let fs = panel.read_with(cx, |panel, _| panel.fs.clone());
        let before = fs.load(paths::settings_file()).await.expect("settings");
        panel.update(cx, |panel, cx| {
            panel.select_project_default_answer(thread_id, AgentChoice::Agent(custom(SECOND)), cx);
            assert!(panel.open_question.as_ref().is_some_and(|it| it.is_change));
            panel.cancel_project_default_change(cx);
        });
        cx.run_until_parked();
        assert!(question(&panel, cx).is_none());
        let after = fs.load(paths::settings_file()).await.expect("settings");
        assert_eq!(before, after);
        start_thread(&panel, cx);
        assert!(active_pick(&panel, cx).is_some());
    }

    #[gpui::test]
    async fn test_sub_thread_without_known_parent_uses_the_project_default(
        cx: &mut TestAppContext,
    ) {
        let (panel, _accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        set_default(&["/project"], "Claude Pool", cx);
        start_agent_thread(&panel, SECOND, cx);
        let host = sibling_host(&panel, cx);
        let chosen = cx
            .spawn(async move |mut cx| host.choose_agent(None, None, &mut cx).await)
            .await
            .expect("choice");
        let (pick, _place) = chosen.pick.expect("pick");
        assert_eq!(pick.reason, PickReason::ProjectDefault);
        assert_eq!(pick.pool, "Claude Pool");
    }

    #[gpui::test]
    async fn test_no_question_without_external_agents_or_in_shared_projects(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let cx = &mut cx;
        let ask = |cx: &VisualTestContext| {
            panel.read_with(cx, |panel, cx| {
                panel
                    .default_question(ThreadId::new(), agent::ZED_AGENT_ID.clone(), true, cx)
                    .is_some()
            })
        };
        assert!(!ask(cx));
        cx.update(|_, cx| install_custom_agent(FIRST, cx));
        cx.run_until_parked();
        assert!(ask(cx));
        set_default(&["/project"], FIRST, cx);
        assert!(!ask(cx));
        set_default(&["/project"], "missing", cx);
        assert!(ask(cx));
        let project = panel.read_with(cx, |panel, _| panel.project.clone());
        project.update(cx, |project, _| project.mark_as_collab_for_testing());
        assert!(!ask(cx));
        set_default(&["/project"], FIRST, cx);
        cx.read(|cx| assert_eq!(agent_pools::project_default(&project, cx), None));
    }

    #[gpui::test]
    async fn test_draft_moves_to_the_default_when_its_agent_becomes_known(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let cx = &mut cx;
        set_default(&["/project"], FIRST, cx);
        start_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), Agent::NativeAgent);
        let agent_servers = panel.read_with(cx, |panel, cx| {
            panel.project.read(cx).agent_server_store().clone()
        });
        cx.update(|_, cx| install_custom_agent(FIRST, cx));
        // The settings already made the agent known, which a remote list would do instead.
        panel.update(cx, |panel, _| panel.has_project_default = false);
        agent_servers.update(cx, |_, cx| cx.emit(AgentServersUpdated));
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(FIRST));

        start_agent_thread(&panel, "stub", cx);
        agent_servers.update(cx, |_, cx| cx.emit(AgentServersUpdated));
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), Agent::Stub);
    }

    #[gpui::test]
    async fn test_project_default_covers_all_worktrees_of_a_repository(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| install_custom_agent(FIRST, cx));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/repo", json!({ ".git": {}, "a.txt": "" }))
            .await;
        fs.insert_tree("/other", json!({ "b.txt": "" })).await;
        fs.add_linked_worktree_for_repo(
            Path::new("/repo/.git"),
            true,
            git::repository::Worktree {
                path: PathBuf::from("/worktrees/feature/repo"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        let open = async |paths: &[&str], cx: &mut VisualTestContext| {
            let project = Project::test(fs.clone(), paths.iter().map(Path::new), cx).await;
            project
                .update(cx, |project, cx| project.git_scans_complete(cx))
                .await;
            project
        };
        let main = open(&["/repo"], cx).await;
        let linked = open(&["/worktrees/feature/repo"], cx).await;
        let both = open(&["/other", "/repo"], cx).await;
        let default = |project: &Entity<Project>, cx: &VisualTestContext| {
            cx.read(|cx| agent_pools::project_default(project, cx))
        };

        set_default(&["/repo"], FIRST, cx);
        let first = Some(AgentChoice::Agent(custom(FIRST)));
        assert_eq!(default(&main, cx), first);
        assert_eq!(default(&linked, cx), first);
        assert_eq!(default(&both, cx), None);
        set_default(&["/repo", "/other"], FIRST, cx);
        assert_eq!(default(&both, cx), first);
        assert_eq!(default(&main, cx), None);
        drop(panel);
    }

    #[gpui::test]
    async fn test_only_worktrees_of_the_same_project_take_over_a_choice(cx: &mut TestAppContext) {
        let (workspace_a, workspace_b, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            install_custom_agent(FIRST, cx);
            install_custom_agent(SECOND, cx);
        });
        let add_panel = |workspace: &Entity<Workspace>, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            })
        };
        let panel_a = add_panel(&workspace_a, cx);
        let panel_b = add_panel(&workspace_b, cx);
        cx.run_until_parked();
        start_agent_thread(&panel_a, SECOND, cx);
        set_default(&["/project_b"], FIRST, cx);
        panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        start_thread(&panel_b, cx);
        assert_eq!(active_agent(&panel_b, cx), custom(FIRST));

        let project = panel_a.read_with(cx, |panel, _| panel.project.clone());
        panel_b.update_in(cx, |panel, window, cx| {
            panel.base_view = BaseView::Uninitialized;
            panel.draft_thread = None;
            panel.project = project;
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        set_default(&["/project_a"], FIRST, cx);
        panel_b.update_in(cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel_b, cx), custom(SECOND));
        start_thread(&panel_b, cx);
        assert_eq!(active_agent(&panel_b, cx), custom(FIRST));
    }

    #[gpui::test]
    async fn test_side_chat_follows_the_pool_of_its_original(cx: &mut TestAppContext) {
        let (panel, _accounts, mut cx) = setup_accounts(cx).await;
        let cx = &mut cx;
        start_pool_thread(&panel, cx);
        send_message(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
        report_week(&panel, SECOND, 10., cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.start_side_chat(None, None, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        let pick = active_pick(&panel, cx).expect("pick");
        assert_eq!(pick.reason, PickReason::Parent);
    }

    fn report_week(
        panel: &Entity<AgentPanel>,
        id: &str,
        used_percent: f64,
        cx: &mut VisualTestContext,
    ) {
        cx.update(|_, cx| {
            let key = AccountKey::new(AgentId::new(id.to_string()), &panel.read(cx).project, cx);
            let resets_at = Utc::now() + chrono::TimeDelta::days(3);
            let weekly = acp_v2::QuotaMeter::new("seven_day")
                .window("P7D".to_string())
                .used_percent(used_percent)
                .resets_at(resets_at.to_rfc3339());
            let snapshot = acp_v2::QuotaStatusResponse::new(vec![acp_v2::QuotaPool::new(
                "plan",
                vec![weekly],
            )]);
            AccountUsageStore::try_global(cx)
                .expect("store")
                .update(cx, |store, cx| store.report_for_test(key, &snapshot, cx));
        });
    }

    fn start_pool_thread(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        panel.update_in(cx, |panel, window, cx| {
            panel.new_pool_thread("Claude Pool".into(), window, cx)
        });
        cx.run_until_parked();
    }

    fn active_agent(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> Agent {
        panel.read_with(cx, |panel, cx| {
            let view = panel.active_conversation_view().expect("active thread");
            view.read(cx).agent_key().clone()
        })
    }

    fn active_pick(panel: &Entity<AgentPanel>, cx: &VisualTestContext) -> Option<PoolPick> {
        let thread_id = active_thread_id(panel, cx);
        cx.read(|cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .pool_pick(thread_id)
                .cloned()
        })
    }

    #[gpui::test]
    async fn test_pool_thread_uses_the_best_account(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        report_week(&panel, FIRST, 80., cx);
        report_week(&panel, SECOND, 30., cx);
        let last_used = cx.update(|_, cx| read_global_last_used_agent(&KeyValueStore::global(cx)));

        start_pool_thread(&panel, cx);
        let draft = active_thread_id(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        let pick = active_pick(&panel, cx).expect("pick");
        assert_eq!(
            (pick.pool.as_ref(), pick.account.0.as_ref()),
            ("Claude Pool", SECOND)
        );
        assert_eq!(pick.candidates.len(), 2);
        assert_eq!(
            cx.update(|_, cx| read_global_last_used_agent(&KeyValueStore::global(cx))),
            last_used,
            "a pick isn't a choice of the user"
        );

        // The same agent without the pool, and back.
        panel.update_in(cx, |panel, window, cx| {
            let agent = AgentId::new(SECOND);
            panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, cx), draft);
        assert_eq!(active_pick(&panel, cx), None);
        start_pool_thread(&panel, cx);
        assert_eq!(active_thread_id(&panel, cx), draft);
        assert!(active_pick(&panel, cx).is_some());

        // `+` stays with the pool, and picks again for the next draft.
        crate::test_support::type_draft_prompt(&panel, "parked", cx);
        report_week(&panel, SECOND, 90., cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx)
        });
        cx.run_until_parked();
        assert_ne!(active_thread_id(&panel, cx), draft);
        assert_eq!(active_agent(&panel, cx), custom(FIRST));

        // Without the pool, the thread counts as started from its account.
        cx.update(|_, cx| set_pool("Claude Pool", None, cx));
        cx.run_until_parked();
        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.selected_choice(cx), AgentChoice::Agent(custom(FIRST)));
        });
    }

    #[gpui::test]
    async fn test_pool_accounts_come_from_settings(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let project = panel.read_with(&cx, |panel, _| panel.project.clone());
        cx.update(|_, cx| {
            set_pool("Mixed", Some(&["missing", SECOND, FIRST, SECOND]), cx);
            set_pool("Empty", Some(&["missing"]), cx);
            set_pool(FIRST, Some(&[SECOND]), cx);
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let accounts = |pool| agent_pools::accounts(pool, &project, cx);
            assert_eq!(
                accounts("Mixed"),
                [AgentId::new(SECOND), AgentId::new(FIRST)]
            );
            assert_eq!(accounts("Empty"), []);
            assert_eq!(
                accounts(FIRST),
                [],
                "an agent wins over a pool with its name"
            );
            assert_eq!(
                agent_pools::pool_names(&project, cx),
                ["Claude Pool", "Empty", "Mixed"]
            );
        });

        start_pool_thread(&panel, &mut cx);
        let before = active_thread_id(&panel, &cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.new_pool_thread("Empty".into(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, &cx), before);
    }

    #[gpui::test]
    async fn test_running_threads_count_against_an_account(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        report_week(&panel, FIRST, 40., cx);
        report_week(&panel, SECOND, 30., cx);
        start_pool_thread(&panel, cx);
        assert_eq!(active_agent(&panel, cx), custom(SECOND));
        let running = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let project = &panel.read(cx).project;
                let key = AccountKey::new(AgentId::new(SECOND), project, cx);
                ThreadFamilies::running_threads(&key, cx)
            })
        };
        assert_eq!(running(cx), 0, "a draft isn't running");

        send_message(&panel, cx);
        assert_eq!(running(cx), 1);
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, cx), custom(FIRST));
    }

    #[gpui::test]
    async fn test_usage_page_shows_the_order_of_a_pool(cx: &mut TestAppContext) {
        use crate::agent_usage_page::AgentUsagePage;

        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| install_custom_agent("other", cx));
        cx.run_until_parked();
        report_week(&panel, FIRST, 80., cx);
        report_week(&panel, SECOND, 30., cx);
        let workspace = panel.read_with(cx, |panel, _| panel.workspace.upgrade().expect("open"));
        let open = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, AgentUsagePage::open);
            cx.run_until_parked();
            let pages = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .items_of_type::<AgentUsagePage>(cx)
                    .collect::<Vec<_>>()
            });
            assert_eq!(pages.len(), 1);
            pages[0].clone()
        };
        let page = open(cx);
        assert_eq!(open(cx), page, "the open page is shown again");
        let names = |accounts: &[crate::agent_usage_page::AccountRow]| {
            accounts
                .iter()
                .map(|account| account.name.to_string())
                .collect::<Vec<_>>()
        };

        let report = page.read_with(cx, |page, cx| page.report(cx));
        assert_eq!(report.pools.len(), 1);
        assert_eq!(names(&report.pools[0].accounts), [SECOND, FIRST]);
        assert_eq!(report.pools[0].accounts[0].left, "70%");
        assert_eq!(names(&report.other_agents), ["other"]);
        assert_eq!(report.picks, []);

        start_pool_thread(&panel, cx);
        let report = page.read_with(cx, |page, cx| page.report(cx));
        assert_eq!(report.picks, [], "a draft can still move");
        send_message(&panel, cx);
        report_week(&panel, FIRST, 100., cx);
        let report = page.read_with(cx, |page, cx| page.report(cx));
        let pool = &report.pools[0];
        assert_eq!(pool.available, 1);
        assert_eq!(pool.accounts[0].running, 1);
        assert_eq!(pool.accounts[1].left, "Limit reached");
        assert_eq!(report.picks.len(), 1);
        assert_eq!(
            (report.picks[0].account.as_ref(), report.picks[0].reason),
            (SECOND, "You chose the pool")
        );
    }

    #[gpui::test]
    async fn test_new_thread_menu_lists_pools(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        report_week(&panel, FIRST, 100., &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx)
        });
        cx.run_until_parked();
        let entry = cx
            .debug_bounds("MENU_ITEM-Claude Pool")
            .expect("pool entry");
        assert!(
            cx.debug_bounds("CHOICE_DETAILS-1 of 2 · next: Claude Dash")
                .is_some()
        );
        cx.simulate_click(entry.center(), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(active_agent(&panel, &cx), custom(SECOND));
    }

    #[gpui::test]
    async fn test_menus_describe_what_a_choice_can_use(cx: &mut TestAppContext) {
        let (panel, _connections, mut cx) = setup_pool(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| set_pool("Claude Pool", Some(&[FIRST, SECOND, "gone"]), cx));
        let describe = |choice: AgentChoice, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                agent_pools::describe_choice(&choice, &panel.read(cx).project, cx)
                    .into_iter()
                    .map(|line| {
                        let status = line.usage.describe();
                        let status = status.split(", resets").next().unwrap_or_default();
                        (line.name.to_string(), status.to_string(), line.is_next)
                    })
                    .collect::<Vec<_>>()
            })
        };
        let pool = || AgentChoice::Pool("Claude Pool".into());
        let line = |name: &str, status: &str, is_next: bool| {
            (name.to_string(), status.to_string(), is_next)
        };
        let gone = || line("gone", "not found", false);

        report_week(&panel, FIRST, 70., cx);
        assert_eq!(
            describe(pool(), cx),
            [
                line(FIRST, "30% left", true),
                line(SECOND, "usage not known", false),
                gone()
            ]
        );
        report_week(&panel, SECOND, 20., cx);
        assert_eq!(
            describe(pool(), cx),
            [
                line(SECOND, "80% left", true),
                line(FIRST, "30% left", false),
                gone()
            ]
        );
        report_week(&panel, FIRST, 100., cx);
        report_week(&panel, SECOND, 100., cx);
        let blocked = describe(pool(), cx);
        assert_eq!(blocked.len(), 3);
        for (_, status, is_next) in &blocked[..2] {
            assert_eq!((status.as_str(), *is_next), ("limit reached", false));
        }

        assert_eq!(
            describe(AgentChoice::Agent(custom(FIRST)), cx),
            [line("Weekly limit", "limit reached", false)]
        );
        assert_eq!(describe(AgentChoice::Agent(Agent::NativeAgent), cx), []);
    }

    #[test]
    fn test_is_known_terminal_agent_command() {
        assert!(is_known_terminal_agent_command("claude"));
        assert!(is_known_terminal_agent_command("codex"));
        assert!(!is_known_terminal_agent_command("cargo"));
        assert!(!is_known_terminal_agent_command("internal-agent"));
    }

    #[test]
    fn test_terminal_program_reports_known_agent_transitions() {
        let mut last_observed_program = None;

        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            Some("codex".to_string())
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            None
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("zsh".to_string())),
            None
        );
        assert_eq!(
            terminal_program_to_report(
                &mut last_observed_program,
                Some("customer-data-export".to_string())
            ),
            None
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            Some("codex".to_string())
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, None),
            None
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            Some("codex".to_string())
        );
    }

    #[derive(Clone, Default)]
    struct SessionTrackingConnection {
        next_session_number: Arc<Mutex<usize>>,
        sessions: Arc<Mutex<HashSet<acp_v2::SessionId>>>,
    }

    impl SessionTrackingConnection {
        fn new() -> Self {
            Self::default()
        }

        fn create_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Entity<AcpThread> {
            self.sessions.lock().insert(session_id.clone());

            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            cx.new(|cx| {
                AcpThread::new(
                    None,
                    title,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            })
        }
    }

    impl AgentConnection for SessionTrackingConnection {
        fn agent_id(&self) -> AgentId {
            agent::ZED_AGENT_ID.clone()
        }

        fn telemetry_id(&self) -> SharedString {
            "session-tracking-test".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let session_id = {
                let mut next_session_number = self.next_session_number.lock();
                let session_id = acp_v2::SessionId::new(format!(
                    "session-tracking-session-{}",
                    *next_session_number
                ));
                *next_session_number += 1;
                session_id
            };
            let thread = self.create_session(session_id, project, work_dirs, None, cx);
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let thread = self.create_session(session_id, project, work_dirs, title, cx);
            thread.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                            "Restored user message".into(),
                        )),
                        cx,
                    )
                    .expect("restored user message should be applied");
                thread
                    .handle_session_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            "Restored assistant message".into(),
                        )),
                        cx,
                    )
                    .expect("restored assistant message should be applied");
            });
            Task::ready(Ok(thread))
        }

        fn supports_close_session(&self) -> bool {
            true
        }

        fn close_session(
            self: Rc<Self>,
            session_id: &acp_v2::SessionId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            self.sessions.lock().remove(session_id);
            Task::ready(Ok(()))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<Result<acp::PromptResponse>> {
            let session_id = params.session_id;
            if !self.sessions.lock().contains(&session_id) {
                return Task::ready(Err(anyhow!("Session not found")));
            }

            Task::ready(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_clicking_tool_call_output_keeps_agent_panel_focused_and_zoomed(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        cx.simulate_resize(size(px(900.), px(700.)));

        let connection = StubAgentConnection::new();
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        open_thread_with_connection(&panel, connection.clone(), cx);

        let session_id = active_session_id(&panel, cx);
        let tool_call_id = acp_v2::ToolCallId::new("tool-call-output-focus-regression");
        cx.update(|_window, cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new(acp::ToolCallId::new(tool_call_id.0.clone()), "Read file")
                        .kind(acp::ToolKind::Fetch)
                        .status(acp::ToolCallStatus::InProgress),
                ),
                cx,
            );
            connection.send_update(
                session_id,
                acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                    acp::ToolCallId::new(tool_call_id.0.clone()),
                    acp::ToolCallUpdateFields::new()
                        .status(acp::ToolCallStatus::Completed)
                        .content(vec![acp::ToolCallContent::Content(acp::Content::new(
                            acp::ContentBlock::Text(acp::TextContent::new(
                                "tool output text".to_string(),
                            )),
                        ))]),
                )),
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        thread_view.update(cx, |thread_view, cx| {
            thread_view.entry_view_state.update(cx, |state, _cx| {
                state.expand_tool_call(tool_call_id);
            });
            cx.notify();
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_zoom(&ToggleZoom, window, cx);
        });

        // The thread receives only tool-call updates, so entry index 0 should remain stable.
        let output_bounds = cx
            .debug_bounds("tool-call-output-0-0")
            .expect("tool call output should be rendered");
        cx.simulate_click(output_bounds.center(), Modifiers::default());
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            assert!(
                panel.focus_handle(cx).contains_focused(window, cx),
                "clicking tool call output should keep focus within the agent panel"
            );
            assert!(
                panel.is_zoomed(window, cx),
                "clicking tool call output should not close Zen Mode"
            );
        });

        let title_editor_focus_handle = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .expect("active thread view should be present")
                .read(cx)
                .title_editor
                .focus_handle(cx)
        });
        cx.update(|window, cx| {
            title_editor_focus_handle.focus(window, cx);
        });
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            assert!(
                panel.focus_handle(cx).contains_focused(window, cx),
                "focusing the thread title editor should keep focus within the agent panel"
            );
            assert!(
                panel.is_zoomed(window, cx),
                "focusing the thread title editor should not close Zen Mode"
            );
        });
    }

    #[gpui::test]
    async fn test_resubmitting_edited_message_keeps_zoomed_agent_panel_open(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        cx.simulate_resize(size(px(900.), px(700.)));

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        open_thread_with_connection(&panel, connection.clone(), cx);
        send_message(&panel, cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_zoom(&ToggleZoom, window, cx);
        });
        cx.run_until_parked();

        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let user_message_editor = thread_view.read_with(cx, |thread_view, cx| {
            thread_view
                .entry_view_state
                .read(cx)
                .entry(0)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone()
        });
        cx.focus(&user_message_editor);
        cx.run_until_parked();
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited message", window, cx);
        });

        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("New response".into()),
        )]);
        user_message_editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(zed_actions::agent::Chat), cx);
        });
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let position = panel.read(cx).position(window, cx);
            assert!(
                workspace.dock_at_position(position).read(cx).is_open(),
                "resubmitting an edited message should not hide the agent panel"
            );
            assert!(
                panel.read(cx).is_zoomed(window, cx),
                "resubmitting an edited message should not close Zen Mode"
            );
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "focus should stay within the agent panel after resubmitting"
            );
        });
    }

    #[gpui::test]
    async fn test_active_thread_serialize_and_load_round_trip(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        // Create a MultiWorkspace window with two workspaces.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Set up workspace A: with an active thread.
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel_a.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_some(),
                "workspace A should have an active thread after connection"
            );
        });

        send_message(&panel_a, cx);

        let agent_type_a = panel_a.read_with(cx, |panel, _cx| panel.selected_agent.clone());

        // Set up workspace B: ClaudeCode, no active thread.
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        cx.update(|_window, cx| install_custom_agent("claude-acp", cx));
        panel_b.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Custom {
                id: "claude-acp".into(),
            };
        });

        // Serialize both panels.
        panel_a.update(cx, |panel, cx| panel.serialize(cx));
        panel_b.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let workspace_a_id = workspace_a
            .read_with(cx, |workspace, _cx| workspace.database_id())
            .expect("workspace A should have a database id");
        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx));
        let serialized_a: SerializedAgentPanel = cx
            .background_spawn(async move { read_serialized_panel(workspace_a_id, &kvp) })
            .await
            .expect("workspace A should serialize panel state");
        assert!(
            serialized_a.last_active_thread.is_some(),
            "active thread should be the thread restore target"
        );
        assert!(
            serialized_a.last_active_terminal_id.is_none(),
            "active thread serialization should not also include a terminal restore target"
        );

        cx.update(|_window, cx| {
            ThreadMetadataStore::init_global(cx);
        });

        // Load fresh panels for each workspace and verify independent state.
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_a = AgentPanel::load(workspace_a.downgrade(), async_cx)
            .await
            .expect("panel A load should succeed");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_b = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel B load should succeed");
        cx.run_until_parked();

        // Workspace A should restore its thread and agent type
        loaded_a.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_type_a,
                "workspace A agent type should be restored"
            );
            assert!(
                panel.active_conversation_view().is_some(),
                "workspace A should have its active thread restored"
            );
        });

        // Workspace B should restore its own agent type but have no active thread.
        loaded_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Custom {
                    id: "claude-acp".into()
                },
                "workspace B agent type should be restored"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "workspace B should have no active thread when it had no prior conversation"
            );
        });
    }

    #[gpui::test]
    async fn test_active_terminal_serialize_and_load_round_trip(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            TerminalThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
        let terminal_id = panel
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let workspace_id = workspace
            .read_with(cx, |workspace, _cx| workspace.database_id())
            .expect("workspace should have a database id");
        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx));
        let serialized: SerializedAgentPanel = cx
            .background_spawn(async move { read_serialized_panel(workspace_id, &kvp) })
            .await
            .expect("workspace should serialize panel state");
        assert_eq!(
            serialized.last_active_terminal_id,
            Some(terminal_id.to_key_string())
        );
        assert!(
            serialized.last_active_thread.is_none(),
            "active terminal serialization should not also include a thread restore target"
        );

        cx.update(|_window, cx| {
            TerminalThreadMetadataStore::init_global(cx);
        });
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        for _ in 0..8 {
            cx.run_until_parked();
        }

        loaded.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(
                panel.active_conversation_view().is_none(),
                "the restored terminal should remain active instead of falling back to a draft"
            );
            assert!(
                panel
                    .terminals(cx)
                    .into_iter()
                    .any(|terminal| terminal.id == terminal_id),
                "active terminal metadata should be restored into the loaded panel"
            );
        });
    }

    #[gpui::test]
    async fn test_terminal_restore_working_directory_does_not_read_leased_workspace(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);

            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .terminal
                        .get_or_insert_default()
                        .project
                        .working_directory = Some(WorkingDirectory::AlwaysHome);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        project.update(cx, |project, _cx| {
            project.mark_as_collab_for_testing();
        });
        project.read_with(cx, |project, _cx| {
            assert!(project.is_remote());
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .expect("multi workspace should have an active workspace");
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        assert_eq!(
            workspace.read_with(cx, |workspace, cx| {
                terminal_view::default_working_directory(workspace, cx)
            }),
            None
        );

        let metadata = TerminalThreadMetadata {
            terminal_id: TerminalId::new(),
            title: "Dev Server".into(),
            custom_title: None,
            created_at: Utc::now(),
            worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
            remote_connection: None,
            working_directory: None,
        };
        assert_eq!(metadata.working_directory, None);

        let working_directory = workspace.update_in(cx, |workspace, _window, cx| {
            panel
                .read(cx)
                .terminal_restore_working_directory(&metadata, Some(workspace), cx)
        });

        assert_eq!(working_directory, None);
    }

    #[gpui::test]
    async fn test_pending_terminal_restore_prevents_initial_terminal_creation(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.last_created_entry_kind = AgentPanelEntryKind::Terminal;
            panel.pending_terminal_spawn = Some(TerminalId::new());
            panel.set_active(true, window, cx);
        });
        for _ in 0..4 {
            cx.run_until_parked();
        }

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.terminals(cx).is_empty(),
                "activation while a terminal restore is pending should not create a second terminal"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "activation while a terminal restore is pending should not fall back to a draft"
            );
        });
    }

    #[gpui::test]
    async fn test_repeated_activation_only_creates_one_initial_terminal(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.last_created_entry_kind = AgentPanelEntryKind::Terminal;
            panel.set_active(true, window, cx);
            panel.set_active(true, window, cx);
        });
        for _ in 0..8 {
            cx.run_until_parked();
        }

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(
                panel.terminals(cx).len(),
                1,
                "repeated activation should only enqueue one initial terminal"
            );
            assert!(
                panel.active_terminal_id().is_some(),
                "the single initial terminal should become active"
            );
        });
    }

    #[gpui::test]
    async fn test_new_terminal_prevents_initial_terminal_creation(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let (terminal_landed, spawn_gate) = futures::channel::oneshot::channel::<()>();

        // `create_new_terminal` in the sidebar calls `new_terminal` and then
        // focuses the panel, which activates it while the spawn is still in
        // flight. The gate keeps the spawn in flight for as long as the test
        // wants, instead of racing a real shell.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.test_terminal_spawn_gate = Some(spawn_gate);
            panel.new_terminal(None, AgentThreadSource::AgentPanel, window, cx);
            assert!(
                panel.pending_terminal_spawn.is_some(),
                "a new terminal spawn should be marked pending until it lands"
            );
            panel.set_active(true, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.terminals(cx).is_empty(),
                "no terminal should land while the spawn is held"
            );
            assert!(
                panel.pending_terminal_spawn.is_some(),
                "the in-flight spawn should still be pending after activation"
            );
        });

        terminal_landed
            .send(())
            .expect("the panel should still be waiting on the terminal spawn");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(
                terminals.len(),
                1,
                "activation while a new terminal is spawning should not create a second terminal"
            );
            assert_eq!(
                panel.active_terminal_id(),
                terminals.first().map(|terminal| terminal.id),
                "the terminal that was spawned should be the active one"
            );
            assert!(
                panel.pending_terminal_spawn.is_none(),
                "the pending marker should be cleared once the terminal lands"
            );
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_runs_init_command_once(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.terminal_init_command = Some(" claude --resume ".to_string());
            AgentSettings::override_global(settings, cx);
        });

        let metadata = TerminalThreadMetadata {
            terminal_id: TerminalId::new(),
            title: "Restored Terminal".into(),
            custom_title: None,
            created_at: Utc::now(),
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };
        let terminal_id = metadata.terminal_id;
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.restore_test_terminal(
                    metadata.clone(),
                    true,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            })
            .expect("test terminal should be restored");
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should exist")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log, vec![b" claude --resume \r".to_vec()]);
        assert!(
            !terminal.read_with(&cx, |terminal, _| terminal.keyboard_input_sent()),
            "writing the init command must not mark the terminal as having received \
             user keyboard input, otherwise a shell that fails to spawn would be \
             auto-closed before the user can see the error"
        );

        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.restore_test_terminal(
                    metadata,
                    true,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            })
            .expect("restoring an existing test terminal should succeed");
        cx.run_until_parked();

        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert!(
            input_log.is_empty(),
            "activating an already-restored terminal should not re-run the init command, got {input_log:?}"
        );
    }

    /// Exercises the real `spawn_terminal` path with a genuine shell PTY (not the
    /// display-only test terminal, where `write_to_pty` is a no-op) to verify the
    /// init command is actually delivered to the shell and executed.
    #[cfg(unix)]
    #[gpui::test]
    async fn test_spawn_terminal_runs_init_command_in_real_shell(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.executor().allow_parking();
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            // `init_ran_42` is the command's output, not its echoed text, so finding
            // it proves the shell executed the command rather than just echoing it.
            settings.terminal_init_command = Some("printf 'init_ran_%s\\n' 42".to_string());
            AgentSettings::override_global(settings, cx);

            // Force a known POSIX shell so the test doesn't depend on the developer's login shell.
            let mut terminal_settings = TerminalSettings::get_global(cx).clone();
            terminal_settings.shell = task::Shell::Program("/bin/sh".to_string());
            TerminalSettings::override_global(terminal_settings, cx);
        });

        let terminal_id = TerminalId::new();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.spawn_terminal(
                terminal_id,
                // No working directory: the FakeFs project path doesn't exist on
                // the real filesystem the shell process runs against.
                None,
                None,
                None,
                None,
                true,
                true,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });

        // The shell spawns on a background thread and produces output
        // asynchronously, so poll (with a deadline) rather than using a fixed
        // sleep, matching the real-PTY test in `acp_thread`.
        let deadline = Instant::now() + Duration::from_secs(10);
        let terminal = loop {
            cx.run_until_parked();
            let terminal = panel.read_with(&cx, |panel, cx| {
                panel
                    .terminals
                    .get(&terminal_id)
                    .map(|terminal| terminal.view.read(cx).terminal().clone())
            });
            if let Some(terminal) = &terminal
                && terminal
                    .read_with(&cx, |terminal, _| terminal.get_content())
                    .contains("init_ran_42")
            {
                break terminal.clone();
            }
            if Instant::now() >= deadline {
                let terminal_created = terminal.is_some();
                let (content, input_log) = if let Some(terminal) = terminal {
                    let content = terminal.read_with(&cx, |terminal, _| terminal.get_content());
                    let input_log =
                        terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
                    (content, input_log)
                } else {
                    (String::new(), Vec::new())
                };
                panic!(
                    "init command output never appeared in the terminal; terminal_created={terminal_created}, content={content:?}, input_log={input_log:?}"
                );
            }
            cx.executor().timer(Duration::from_millis(50)).await;
        };

        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(
            input_log,
            vec![b"printf 'init_ran_%s\\n' 42\r".to_vec()],
            "init command should be written only after terminal startup has settled"
        );
        assert!(
            !terminal.read_with(&cx, |terminal, _| terminal.keyboard_input_sent()),
            "writing the init command must not mark the terminal as having received \
             user keyboard input"
        );
    }

    #[gpui::test]
    async fn test_restored_terminal_does_not_update_global_entry_kind(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            TerminalThreadMetadataStore::init_global(cx);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                read_global_last_created_entry_kind(&KeyValueStore::global(cx)),
                Some(AgentPanelEntryKind::Thread)
            );
        });

        let metadata = TerminalThreadMetadata {
            terminal_id: TerminalId::new(),
            title: "Restored Terminal".into(),
            custom_title: None,
            created_at: Utc::now(),
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.restore_test_terminal(
                    metadata,
                    true,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            })
            .expect("test terminal should be restored");
        cx.run_until_parked();

        cx.update(|_, cx| {
            assert_eq!(
                read_global_last_created_entry_kind(&KeyValueStore::global(cx)),
                Some(AgentPanelEntryKind::Thread),
                "restoring a terminal should not change the global new-entry default"
            );
        });
    }

    #[gpui::test]
    async fn test_new_workspace_load_uses_global_terminal_entry_kind(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            TerminalThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project-a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project-b", json!({ "file.txt": "" }))
            .await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let project_a = Project::test(fs.clone(), [Path::new("/project-a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project-b")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let multi_workspace_entity = multi_workspace.root(cx).unwrap();
        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel_a
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.update(|_window, cx| {
            assert_eq!(
                read_global_last_created_entry_kind(&KeyValueStore::global(cx)),
                Some(AgentPanelEntryKind::Terminal)
            );
        });

        let workspace_b = multi_workspace_entity.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project_b.clone(), window, cx)
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        workspace_b.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(loaded.clone(), window, cx);
        });
        loaded.update_in(cx, |panel, window, cx| {
            panel.set_active(true, window, cx);
        });
        for _ in 0..8 {
            cx.run_until_parked();
        }

        loaded.read_with(cx, |panel, cx| {
            assert!(
                panel.active_terminal_id().is_some(),
                "new workspace should initialize to a terminal when terminal was the globally last used entry kind"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "new workspace should not initialize to a draft when terminal is the global entry kind"
            );
            assert!(panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn test_non_native_thread_without_metadata_is_not_restored(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_some(),
                "should have an active thread after connection"
            );
        });

        // Serialize without ever sending a message, so no thread metadata exists.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        loaded.read_with(cx, |panel, _cx| {
            assert!(
                panel.active_conversation_view().is_none(),
                "thread without metadata should not be restored; the panel should have no active thread"
            );
        });
    }

    #[gpui::test]
    async fn test_serialize_preserves_session_id_in_load_error(cx: &mut TestAppContext) {
        use crate::conversation_view::tests::FlakyAgentServer;
        use crate::thread_metadata_store::{ThreadId, ThreadMetadata};
        use chrono::Utc;
        use project::{AgentId as ProjectAgentId, WorktreePaths};

        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let workspace_id = workspace
            .read_with(cx, |workspace, _cx| workspace.database_id())
            .expect("workspace should have a database id");

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Simulate a previous run that persisted metadata for this session.
        let resume_session_id = acp_v2::SessionId::new("persistent-session");
        cx.update(|_window, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    ThreadMetadata {
                        thread_id: ThreadId::new(),
                        session_id: Some(resume_session_id.clone()),
                        agent_id: ProjectAgentId::new("Flaky"),
                        title: Some("Persistent chat".into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        // Open a restored thread using a flaky server so the initial connect
        // fails and the view lands in LoadError — mirroring the cold-start
        // race against a custom agent over SSH.
        let (server, _fail) =
            FlakyAgentServer::new(StubAgentConnection::new().with_supports_load_session(true));
        panel.update_in(cx, |panel, window, cx| {
            panel.open_restored_thread_with_server(
                Rc::new(server),
                resume_session_id.clone(),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        // Sanity: the view couldn't connect, so no live AcpThread exists.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_none(),
                "active_agent_thread should be None while the flaky server is failing"
            );
            let conversation_view = panel
                .active_conversation_view()
                .expect("panel should still have an active ConversationView");
            assert_eq!(
                conversation_view.read(cx).root_session_id.as_ref(),
                Some(&resume_session_id),
                "ConversationView should still hold the restored session id"
            );
        });

        // Serialize while in LoadError. Before the fix this wrote
        // `session_id=None` to the KVP and permanently lost the session.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx));
        let serialized: Option<SerializedAgentPanel> = cx
            .background_spawn(async move { read_serialized_panel(workspace_id, &kvp) })
            .await;
        let serialized_session_id = serialized
            .as_ref()
            .and_then(|p| p.last_active_thread.as_ref())
            .and_then(|t| t.session_id.clone());
        assert_eq!(
            serialized_session_id,
            Some(resume_session_id.0.to_string()),
            "serialize() must preserve the restored session id even while the \
             ConversationView is in LoadError; otherwise the bug survives a \
             restart because the KVP has been wiped"
        );
    }

    /// Extracts the text from a Text content block, panicking if it's not Text.
    fn expect_text_block(block: &acp_v2::ContentBlock) -> &str {
        match block {
            acp_v2::ContentBlock::Text(t) => t.text.as_str(),
            other => panic!("expected Text block, got {:?}", other),
        }
    }

    /// Extracts the (text_content, uri) from a Resource content block, panicking
    /// if it's not a TextResourceContents resource.
    fn expect_resource_block(block: &acp_v2::ContentBlock) -> (&str, &str) {
        match block {
            acp_v2::ContentBlock::Resource(r) => match &r.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(t) => {
                    (t.text.as_str(), t.uri.as_str())
                }
                other => panic!("expected TextResourceContents, got {:?}", other),
            },
            other => panic!("expected Resource block, got {:?}", other),
        }
    }

    #[gpui::test]
    async fn test_draft_prompt_blocks_use_current_editor_snapshot(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        let thread_id = active_thread_id(&panel, cx);
        let thread = panel.read_with(cx, |panel, cx| {
            panel
                .active_agent_thread(cx)
                .expect("draft thread should be active")
        });
        let message_editor = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .expect("draft thread view should be active")
                .read(cx)
                .message_editor
                .clone()
        });

        thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(
                Some(vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "stale prompt",
                ))]),
                cx,
            );
        });
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("fresh prompt", window, cx);
        });
        let blocks = panel.read_with(cx, |panel, cx| {
            panel
                .draft_prompt_blocks_if_in_memory(thread_id, cx)
                .expect("draft should be in memory")
        });
        assert_eq!(blocks.len(), 1);
        assert_eq!(expect_text_block(&blocks[0]), "fresh prompt");

        thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(
                Some(vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "stale prompt after clear",
                ))]),
                cx,
            );
        });
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("", window, cx);
        });
        let blocks = panel.read_with(cx, |panel, cx| {
            panel
                .draft_prompt_blocks_if_in_memory(thread_id, cx)
                .expect("draft should be in memory")
        });
        assert!(
            blocks.is_empty(),
            "cleared editor snapshot should override stale saved draft prompt"
        );
    }

    /// Sets up two workspaces in one window with a shared fake filesystem
    /// and returns both workspace entities and the [`VisualTestContext`].
    async fn setup_workspaces(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<Workspace>, VisualTestContext) {
        init_test(cx);

        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;

        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs, [Path::new("/project_b")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b, window, cx)
            })
            .unwrap();

        let cx = VisualTestContext::from_window(multi_workspace.into(), cx);
        (workspace_a, workspace_b, cx)
    }

    #[gpui::test]
    async fn test_draft_has_user_content_checks_all_live_copies(cx: &mut TestAppContext) {
        let (workspace_a, workspace_b, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        panel_a.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let thread_id = active_thread_id(&panel_a, cx);

        panel_b.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                thread_id,
                Some(PathList::new(&[PathBuf::from("/project_b")])),
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        crate::test_support::type_draft_prompt(&panel_b, "content in second panel", cx);
        let panel_a_blocks = panel_a.read_with(cx, |panel, cx| {
            panel
                .draft_prompt_blocks_if_in_memory(thread_id, cx)
                .expect("draft should be live in first panel")
        });
        assert!(
            panel_a_blocks.is_empty(),
            "first live draft copy should be empty"
        );

        let has_user_content = cx.update(|_, cx| {
            crate::draft_prompt_store::draft_has_user_content(
                thread_id,
                [&workspace_a, &workspace_b],
                cx,
            )
        });
        assert!(
            has_user_content,
            "a later live draft copy with content should keep the draft"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_single_conflict() {
        let conflicts = vec![ConflictContent {
            file_path: "src/main.rs".to_string(),
            conflict_text: "<<<<<<< HEAD\nlet x = 1;\n=======\nlet x = 2;\n>>>>>>> feature"
                .to_string(),
            ours_branch_name: "HEAD".to_string(),
            theirs_branch_name: "feature".to_string(),
        }];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 2 Text blocks + 1 ResourceLink + 1 Resource for the conflict
        assert_eq!(
            blocks.len(),
            4,
            "expected 2 text + 1 resource link + 1 resource block"
        );

        let intro_text = expect_text_block(&blocks[0]);
        assert!(
            intro_text.contains("Please resolve the following merge conflict in"),
            "prompt should include single-conflict intro text"
        );

        match &blocks[1] {
            acp_v2::ContentBlock::ResourceLink(link) => {
                assert!(
                    link.uri.contains("file://"),
                    "resource link URI should use file scheme"
                );
                assert!(
                    link.uri.contains("main.rs"),
                    "resource link URI should reference file path"
                );
            }
            other => panic!("expected ResourceLink block, got {:?}", other),
        }

        let body_text = expect_text_block(&blocks[2]);
        assert!(
            body_text.contains("`HEAD` (ours)"),
            "prompt should mention ours branch"
        );
        assert!(
            body_text.contains("`feature` (theirs)"),
            "prompt should mention theirs branch"
        );
        assert!(
            body_text.contains("editing the file directly"),
            "prompt should instruct the agent to edit the file"
        );

        let (resource_text, resource_uri) = expect_resource_block(&blocks[3]);
        assert!(
            resource_text.contains("<<<<<<< HEAD"),
            "resource should contain the conflict text"
        );
        assert!(
            resource_uri.contains("merge-conflict"),
            "resource URI should use the merge-conflict scheme"
        );
        assert!(
            resource_uri.contains("main.rs"),
            "resource URI should reference the file path"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_multiple_conflicts_same_file() {
        let conflicts = vec![
            ConflictContent {
                file_path: "src/lib.rs".to_string(),
                conflict_text: "<<<<<<< main\nfn a() {}\n=======\nfn a_v2() {}\n>>>>>>> dev"
                    .to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
            ConflictContent {
                file_path: "src/lib.rs".to_string(),
                conflict_text: "<<<<<<< main\nfn b() {}\n=======\nfn b_v2() {}\n>>>>>>> dev"
                    .to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
        ];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 1 Text instruction + 2 Resource blocks
        assert_eq!(blocks.len(), 3, "expected 1 text + 2 resource blocks");

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("all 2 merge conflicts"),
            "prompt should mention the total count"
        );
        assert!(
            text.contains("`main` (ours)"),
            "prompt should mention ours branch"
        );
        assert!(
            text.contains("`dev` (theirs)"),
            "prompt should mention theirs branch"
        );
        // Single file, so "file" not "files"
        assert!(
            text.contains("file directly"),
            "single file should use singular 'file'"
        );

        let (resource_a, _) = expect_resource_block(&blocks[1]);
        let (resource_b, _) = expect_resource_block(&blocks[2]);
        assert!(
            resource_a.contains("fn a()"),
            "first resource should contain first conflict"
        );
        assert!(
            resource_b.contains("fn b()"),
            "second resource should contain second conflict"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_multiple_conflicts_different_files() {
        let conflicts = vec![
            ConflictContent {
                file_path: "src/a.rs".to_string(),
                conflict_text: "<<<<<<< main\nA\n=======\nB\n>>>>>>> dev".to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
            ConflictContent {
                file_path: "src/b.rs".to_string(),
                conflict_text: "<<<<<<< main\nC\n=======\nD\n>>>>>>> dev".to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
        ];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 1 Text instruction + 2 Resource blocks
        assert_eq!(blocks.len(), 3, "expected 1 text + 2 resource blocks");

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("files directly"),
            "multiple files should use plural 'files'"
        );

        let (_, uri_a) = expect_resource_block(&blocks[1]);
        let (_, uri_b) = expect_resource_block(&blocks[2]);
        assert!(
            uri_a.contains("a.rs"),
            "first resource URI should reference a.rs"
        );
        assert!(
            uri_b.contains("b.rs"),
            "second resource URI should reference b.rs"
        );
    }

    #[test]
    fn test_build_conflicted_files_resolution_prompt_file_paths_only() {
        let file_paths = vec![
            "src/main.rs".to_string(),
            "src/lib.rs".to_string(),
            "tests/integration.rs".to_string(),
        ];

        let blocks = build_conflicted_files_resolution_prompt(&file_paths);
        // 1 instruction Text block + (ResourceLink + newline Text) per file
        assert_eq!(
            blocks.len(),
            1 + (file_paths.len() * 2),
            "expected instruction text plus resource links and separators"
        );

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("unresolved merge conflicts"),
            "prompt should describe the task"
        );
        assert!(
            text.contains("conflict markers"),
            "prompt should mention conflict markers"
        );

        for (index, path) in file_paths.iter().enumerate() {
            let link_index = 1 + (index * 2);
            let newline_index = link_index + 1;

            match &blocks[link_index] {
                acp_v2::ContentBlock::ResourceLink(link) => {
                    assert!(
                        link.uri.contains("file://"),
                        "resource link URI should use file scheme"
                    );
                    assert!(
                        link.uri.contains(path),
                        "resource link URI should reference file path: {path}"
                    );
                }
                other => panic!(
                    "expected ResourceLink block at index {}, got {:?}",
                    link_index, other
                ),
            }

            let separator = expect_text_block(&blocks[newline_index]);
            assert_eq!(
                separator, "\n",
                "expected newline separator after each file"
            );
        }
    }

    #[test]
    fn test_build_conflict_resolution_prompt_empty_conflicts() {
        let blocks = build_conflict_resolution_prompt(&[]);
        assert!(
            blocks.is_empty(),
            "empty conflicts should produce no blocks, got {} blocks",
            blocks.len()
        );
    }

    #[test]
    fn test_build_conflicted_files_resolution_prompt_empty_paths() {
        let blocks = build_conflicted_files_resolution_prompt(&[]);
        assert!(
            blocks.is_empty(),
            "empty paths should produce no blocks, got {} blocks",
            blocks.len()
        );
    }

    #[test]
    fn test_conflict_resource_block_structure() {
        let conflict = ConflictContent {
            file_path: "src/utils.rs".to_string(),
            conflict_text: "<<<<<<< HEAD\nold code\n=======\nnew code\n>>>>>>> branch".to_string(),
            ours_branch_name: "HEAD".to_string(),
            theirs_branch_name: "branch".to_string(),
        };

        let block = conflict_resource_block(&conflict);
        let (text, uri) = expect_resource_block(&block);

        assert_eq!(
            text, conflict.conflict_text,
            "resource text should be the raw conflict"
        );
        assert!(
            uri.starts_with("zed:///agent/merge-conflict"),
            "URI should use the zed merge-conflict scheme, got: {uri}"
        );
        assert!(uri.contains("utils.rs"), "URI should encode the file path");
    }

    fn open_generating_thread_with_loadable_connection(
        panel: &Entity<AgentPanel>,
        connection: &StubAgentConnection,
        cx: &mut VisualTestContext,
    ) -> (acp_v2::SessionId, ThreadId) {
        open_thread_with_custom_connection(panel, connection.clone(), cx);
        let session_id = active_session_id(panel, cx);
        let thread_id = active_thread_id(panel, cx);
        send_message(panel, cx);
        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("done".into())),
                cx,
            );
        });
        cx.run_until_parked();
        (session_id, thread_id)
    }

    fn open_idle_thread_with_non_loadable_connection(
        panel: &Entity<AgentPanel>,
        connection: &StubAgentConnection,
        cx: &mut VisualTestContext,
    ) -> (acp_v2::SessionId, ThreadId) {
        open_thread_with_custom_connection(panel, connection.clone(), cx);
        let session_id = active_session_id(panel, cx);
        let thread_id = active_thread_id(panel, cx);

        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("done".into()),
        )]);
        send_message(panel, cx);

        (session_id, thread_id)
    }

    #[gpui::test]
    async fn test_fork_thread_without_history_opens_the_active_fork(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new();
        let (source_id, _) =
            open_idle_thread_with_non_loadable_connection(&panel, &connection, &mut cx);

        panel.update_in(&mut cx, |panel, window, cx| panel.fork_thread(window, cx));
        cx.run_until_parked();

        let fork = panel.read_with(&cx, |panel, cx| {
            let view = panel.active_thread_view(cx).expect("opened fork");
            let view = view.read(cx);
            let thread = view.thread.read(cx);
            assert_eq!(thread.session_id(), &format!("{source_id}-fork").into());
            assert!(view.history_unavailable);
            assert!(thread.entries().is_empty());
            view.thread.clone()
        });
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("reply on the fork".into()),
        )]);
        send_message(&panel, &mut cx);
        assert!(
            fork.read_with(&cx, |thread, cx| thread.to_markdown(cx))
                .contains("reply on the fork")
        );
    }

    #[gpui::test]
    async fn test_fork_thread_opens_a_fork_at_the_end_cursor(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new().with_supports_load_session(true);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let source_session_id = active_session_id(&panel, &cx);
        connection.set_next_prompt_updates(vec![
            acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("done".into()).message_id("reply"),
            ),
            acp::SessionUpdate::CursorUpdate(
                acp::CursorUpdate::new("end")
                    .capabilities(
                        acp::CursorCapabilities::new().fork(acp::CursorForkCapabilities::new()),
                    )
                    .anchor(acp::CursorAnchor::AgentMessage(
                        acp::CursorMessageAnchor::new("reply", acp::CursorAnchorPosition::After),
                    )),
            ),
        ]);
        send_message(&panel, &mut cx);

        panel.update_in(&mut cx, |panel, window, cx| panel.fork_thread(window, cx));
        cx.run_until_parked();

        assert_eq!(
            connection.fork_session_calls(),
            vec![(source_session_id.clone(), Some("end".into()))]
        );
        assert_eq!(
            active_session_id(&panel, &cx),
            format!("{source_session_id}-fork").into()
        );
    }

    #[gpui::test]
    async fn test_draft_promotion_creates_metadata_and_new_session_on_reload(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Register a shared stub connection and use Agent::Stub so the draft
        // (and any reloaded draft) uses it.
        let stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        stub_connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        // Verify the thread is considered a draft.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_thread_is_draft(cx),
                "thread should be a draft before any message is sent"
            );
            assert!(
                panel.draft_thread.is_some(),
                "draft_thread field should be set"
            );
        });
        let draft_session_id = active_session_id(&panel, cx);
        let thread_id = active_thread_id(&panel, cx);

        // A draft thread is persisted with session_id: None.
        cx.update(|_window, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let entry = store
                .entry(thread_id)
                .expect("draft thread should have a metadata row");
            assert!(
                entry.is_draft(),
                "draft thread metadata should have session_id=None, got {:?}",
                entry.session_id,
            );
        });

        // Type into the message editor; the editor observer pushes the text
        // into `AcpThread.draft_prompt`, which emits `PromptUpdated` and
        // persists the prompt to the kvp store.
        crate::test_support::type_draft_prompt(&panel, "Hello from draft", cx);
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load with draft should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_thread_is_draft(cx),
                "reloaded panel should still show the draft as active"
            );
            assert!(
                panel.active_view_is_new_draft(cx),
                "reloaded draft should still occupy the new-draft slot: \
                 what's in the new-draft slot stays there across restarts, \
                 regardless of whether it's also the active view"
            );
            let active_entity = panel.active_conversation_view().map(|v| v.entity_id());
            let draft_entity = panel.draft_thread.as_ref().map(|v| v.entity_id());
            assert!(
                active_entity.is_some() && active_entity == draft_entity,
                "active view and draft slot should share a single ConversationView entity \
                 (active={active_entity:?}, draft={draft_entity:?})"
            );
        });

        // Thread identity is stable across reload — the metadata row we wrote
        // pre-reload maps back to the same ConversationView.
        let reloaded_thread_id = active_thread_id(&reloaded_panel, cx);
        assert_eq!(
            reloaded_thread_id, thread_id,
            "reloaded draft should preserve its ThreadId"
        );

        // ACP session_id is NOT preserved: drafts don't persist a session id,
        // so the reloaded ConversationView opens a fresh ACP session.
        let reloaded_session_id = active_session_id(&reloaded_panel, cx);
        assert_ne!(
            reloaded_session_id, draft_session_id,
            "reloaded draft should have a fresh ACP session ID"
        );

        let restored_text =
            reloaded_panel.read_with(cx, |panel, cx| panel.editor_text(reloaded_thread_id, cx));
        assert_eq!(
            restored_text.as_deref(),
            Some("Hello from draft"),
            "draft prompt text should be restored from the draft-prompt kvp store"
        );

        // Send a message on the reloaded panel — this promotes the draft to a
        // real thread. `ThreadId` stays the same; `session_id` is populated.
        let panel = reloaded_panel;
        let promoted_session_id = reloaded_session_id;
        send_message(&panel, cx);

        panel.read_with(cx, |panel, cx| {
            assert!(
                !panel.active_thread_is_draft(cx),
                "thread should no longer be a draft after sending a message"
            );
            assert!(
                panel.draft_thread.is_none(),
                "draft_thread should be None after promotion"
            );
            assert_eq!(
                panel.active_thread_id(cx),
                Some(thread_id),
                "same ThreadId should remain active after promotion"
            );
        });

        cx.update(|_window, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let metadata = store
                .entry(thread_id)
                .expect("promoted thread should have metadata");
            assert!(
                !metadata.is_draft(),
                "promoted thread metadata should no longer be a draft"
            );
            assert_eq!(
                metadata.session_id.as_ref(),
                Some(&promoted_session_id),
                "metadata session_id should match the thread's ACP session"
            );
        });

        // Serialize the panel, then reload it again.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        // The second load should restore the promoted real thread, keyed by
        // its session_id.
        loaded_panel.read_with(cx, |panel, cx| {
            let active_id = panel.active_thread_id(cx);
            assert_eq!(
                active_id,
                Some(thread_id),
                "loaded panel should restore the promoted thread"
            );
            assert!(
                !panel.active_thread_is_draft(cx),
                "restored thread should not be a draft"
            );
        });
    }

    #[gpui::test]
    async fn test_new_draft_survives_reload_when_real_thread_is_active(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Register a shared stub connection under `Agent::Stub` so every
        // ConversationView the panel creates in this test (including any
        // post-reload rehydrations) reaches Connected synchronously.
        let stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        stub_connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("ok".into()),
        )]);

        // 1. Create a real thread by sending a message.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        crate::test_support::send_message(&panel, cx);
        let real_thread_id = crate::test_support::active_thread_id(&panel, cx);
        let real_session_id = crate::test_support::active_session_id(&panel, cx);
        cx.run_until_parked();

        // 2. Open a draft, type into it, then press Cmd-N again to
        //    park it into retained_threads as a *retained* draft.
        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let retained_draft_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "retained draft text", cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        // The pre-existing draft is now in retained_threads (parked),
        // and a fresh empty ephemeral new-draft is active.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.retained_threads.contains_key(&retained_draft_id),
                "first draft with content should be parked into retained_threads"
            );
            assert_ne!(
                panel.active_thread_id(cx),
                Some(retained_draft_id),
                "active view should be a fresh ephemeral draft, not the retained one"
            );
        });

        // 3. Type into the new ephemeral draft.
        let draft_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "in-flight draft text", cx);

        // Sanity-check: both drafts' text has been persisted to the kvp
        // store via the editor observer / PromptUpdated chain.
        let (ephemeral_kvp, retained_kvp) = cx.update(|_, cx| {
            (
                crate::draft_prompt_store::read(draft_thread_id, cx),
                crate::draft_prompt_store::read(retained_draft_id, cx),
            )
        });
        assert!(
            ephemeral_kvp.is_some(),
            "ephemeral draft's prompt should be in the kvp store"
        );
        assert!(
            retained_kvp.is_some(),
            "retained draft's prompt should be in the kvp store"
        );

        assert_ne!(real_thread_id, draft_thread_id);
        assert_ne!(retained_draft_id, draft_thread_id);
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_view_is_new_draft(cx),
                "draft should currently occupy the new-draft slot"
            );
        });

        // 4. Switch the active view back to the real thread. The ephemeral
        //    draft has content, so it gets parked into `retained_threads`
        //    immediately (the `draft_thread` slot is cleared).
        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                real_thread_id,
                None,
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_thread_id(cx), Some(real_thread_id));
            assert!(!panel.active_view_is_new_draft(cx));
        });

        // 5. Serialize + reload.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        // 6. The real thread is the active view on reload. The draft
        //    was parked when the user navigated away, so the draft_thread
        //    slot is empty.
        loaded_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.active_thread_id(cx),
                Some(real_thread_id),
                "real thread should be the active view after reload"
            );
            assert!(
                !panel.active_thread_is_draft(cx),
                "real thread is not a draft"
            );
            assert!(
                panel.draft_thread.is_none(),
                "draft_thread slot should be empty since the draft was parked on navigate-away"
            );
        });

        // 7. All three threads' metadata rows survive the reload.
        cx.update(|_window, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let ephemeral_row = store
                .entry(draft_thread_id)
                .expect("ephemeral draft metadata row should survive reload");
            assert!(
                ephemeral_row.is_draft(),
                "ephemeral draft row should still be a draft"
            );
            let retained_row = store
                .entry(retained_draft_id)
                .expect("retained draft metadata row should survive reload");
            assert!(
                retained_row.is_draft(),
                "retained draft row should still be a draft"
            );
            let real_row = store
                .entry(real_thread_id)
                .expect("real thread metadata row should survive reload");
            assert_eq!(real_row.session_id.as_ref(), Some(&real_session_id));
        });

        // 8. Opening the parked draft via load_agent_thread activates
        //    a fresh ConversationView and exposes its kvp-seeded prompt
        //    text in the editor.
        loaded_panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                draft_thread_id,
                None,
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let restored_ephemeral_text =
            loaded_panel.read_with(cx, |panel, cx| panel.editor_text(draft_thread_id, cx));
        assert_eq!(
            restored_ephemeral_text.as_deref(),
            Some("in-flight draft text"),
            "ephemeral draft prompt text should be restored from the kvp store"
        );

        // 9. Opening the retained draft via load_agent_thread builds a
        //    fresh ConversationView (since retained_threads was not
        //    carried across the reload) and seeds its editor from the
        //    kvp store.
        loaded_panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                retained_draft_id,
                None,
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let restored_retained_text =
            loaded_panel.read_with(cx, |panel, cx| panel.editor_text(retained_draft_id, cx));
        assert_eq!(
            restored_retained_text.as_deref(),
            Some("retained draft text"),
            "retained draft prompt text should be restored from the kvp store"
        );
    }

    #[gpui::test]
    async fn test_reloaded_ephemeral_draft_preserves_original_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        let draft_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "pinned to stub", cx);

        // Diverge `selected_agent` from the draft's bound agent before
        // serialize.
        let other_agent = Agent::Custom {
            id: "other-agent".into(),
        };
        panel.update(cx, |panel, _cx| {
            panel.selected_agent = other_agent.clone();
        });
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        // Sanity-check: the draft's metadata row has agent_id="stub",
        // not "other-agent".
        cx.update(|_, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let row = store
                .entry(draft_thread_id)
                .expect("draft metadata row should exist");
            assert_eq!(
                row.agent_id.as_ref(),
                "stub",
                "draft metadata should retain its original agent binding"
            );
        });

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            let draft_view = panel
                .draft_thread
                .as_ref()
                .expect("draft slot should be repopulated");
            assert_eq!(
                draft_view.read(cx).thread_id,
                draft_thread_id,
                "restored draft should have the same ThreadId"
            );
            assert_eq!(
                draft_view.read(cx).agent_key(),
                &Agent::Stub,
                "restored draft should still be bound to its original Agent::Stub, \
                 not the panel's current `selected_agent`"
            );
        });
    }

    #[gpui::test]
    async fn test_empty_workspace_does_not_create_agent_entries(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel
                    .connection_store()
                    .read(cx)
                    .connection_status(&Agent::NativeAgent, cx),
                crate::agent_connection_store::AgentConnectionStatus::Disconnected,
                "empty workspaces should not start the native agent connection"
            );
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
            panel.new_external_agent_thread(
                &NewExternalAgentThread {
                    agent: AgentId::new("external-agent"),
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_conversation_view().is_none(),
                "empty workspaces should not create agent threads"
            );
            assert!(
                panel.draft_thread.is_none(),
                "empty workspaces should not create draft threads"
            );
            assert!(
                panel.terminals(cx).is_empty(),
                "empty workspaces should not create agent panel terminals"
            );
        });

        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal(None, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.terminals(cx).is_empty(),
                "empty workspaces should not create terminals after the terminal feature is enabled"
            );
            assert_eq!(
                panel
                    .connection_store()
                    .read(cx)
                    .connection_status(&Agent::NativeAgent, cx),
                crate::agent_connection_store::AgentConnectionStatus::Disconnected,
                "empty workspace actions should not start the native agent connection"
            );
        });
    }

    struct DelayedSelectionAgentServer {
        ready: async_channel::Receiver<()>,
    }

    impl AgentServer for DelayedSelectionAgentServer {
        fn logo(&self) -> IconName {
            IconName::ZedAgent
        }

        fn agent_id(&self) -> AgentId {
            AgentId::new("delayed-selection")
        }

        fn connect(
            &self,
            _delegate: agent_servers::AgentServerDelegate,
            _project: Entity<Project>,
            cx: &mut App,
        ) -> Task<Result<Rc<dyn AgentConnection>>> {
            let ready = self.ready.clone();
            cx.spawn(async move |_| {
                ready.recv().await?;
                Ok(Rc::new(StubAgentConnection::new()) as Rc<dyn AgentConnection>)
            })
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_add_selection_to_loading_thread(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let (workspace, project, previous) = panel.read_with(&cx, |panel, _cx| {
            (
                panel.workspace.upgrade().expect("workspace must exist"),
                panel.project.clone(),
                panel
                    .active_conversation_view()
                    .cloned()
                    .expect("previous conversation must exist"),
            )
        });
        let previous_editor = previous.read_with(&cx, |view, cx| {
            view.active_thread()
                .expect("previous thread must be ready")
                .read(cx)
                .message_editor
                .clone()
        });
        previous_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Keep this draft", window, cx);
        });
        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let buffer = project.update(cx, |project, cx| {
                project.create_local_buffer("first selection\nsecond selection\n", None, false, cx)
            });
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(0, 0)..text::Point::new(0, 15)]);
            });
        });

        let (release, ready) = async_channel::bounded(1);
        panel.update(&mut cx, |panel, cx| {
            let server = Rc::new(DelayedSelectionAgentServer { ready });
            let agent = Agent::Custom {
                id: server.agent_id(),
            };
            install_custom_agent(server.agent_id().0.as_ref(), cx);
            panel.connection_store.update(cx, |store, cx| {
                store.request_connection(agent.clone(), server, cx);
            });
            panel.set_selected_agent_and_persist(agent, cx);
            panel.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Thread, cx);
        });
        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-alt-q",
                settings::ActionSequence(vec![
                    ToggleFocus.boxed_clone(),
                    NewThread.boxed_clone(),
                    ToggleFocus.boxed_clone(),
                    AddSelectionToThread.boxed_clone(),
                ]),
                Some("Workspace"),
            )]);
        });
        cx.focus(&editor);
        cx.simulate_keystrokes("ctrl-alt-q");
        cx.run_until_parked();

        let conversation = panel.read_with(&cx, |panel, _| {
            panel
                .active_conversation_view()
                .cloned()
                .expect("new conversation must exist")
        });
        assert_ne!(conversation.entity_id(), previous.entity_id());
        assert!(conversation.read_with(&cx, |view, _| view.active_thread().is_none()));

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(1, 0)..text::Point::new(1, 16)]);
            });
        });
        cx.focus(&editor);
        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(2, 0)..text::Point::new(2, 0)]);
            });
        });
        cx.focus(&editor);
        release.try_send(()).expect("startup gate must remain open");
        cx.run_until_parked();

        let message_editor = conversation.read_with(&cx, |view, cx| {
            let thread = view
                .active_thread()
                .expect("thread must finish loading")
                .read(cx);
            assert!(thread.thread.read(cx).entries().is_empty());
            thread.message_editor.clone()
        });
        let (contents, _) = message_editor
            .update(&mut cx, |editor, cx| editor.contents(true, cx))
            .await
            .expect("selections must resolve");
        let selections = contents
            .iter()
            .filter_map(|block| match block {
                acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                    acp_v2::EmbeddedResourceResource::TextResourceContents(content) => {
                        Some(content.text.as_str())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(selections, ["first selection", "second selection"]);
        assert_eq!(
            previous_editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Keep this draft"
        );
        cx.update(|window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_loading_selection_survives_draft_retention(cx: &mut TestAppContext) {
        assert_loading_selection_removal(cx, false).await;
    }

    #[gpui::test]
    async fn test_loading_selection_is_discarded_with_active_draft(cx: &mut TestAppContext) {
        assert_loading_selection_removal(cx, true).await;
    }

    async fn assert_loading_selection_removal(cx: &mut TestAppContext, remove_active: bool) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let (release, ready) = async_channel::bounded(1);
        let conversation = panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_draft_with_server(
                Rc::new(DelayedSelectionAgentServer { ready }),
                window,
                cx,
            );
            let conversation = panel
                .active_conversation_view()
                .cloned()
                .expect("draft must exist");
            conversation.update(cx, |view, cx| {
                view.insert_selection(
                    AgentContextSelection::Terminal(vec!["pending context".into()]),
                    window,
                    cx,
                );
            });
            panel.selected_agent = Agent::Stub;
            let draft = panel.ensure_draft(AgentThreadSource::AgentPanel, window, cx);
            assert_eq!(draft.entity_id(), conversation.entity_id());
            assert!(panel.draft_has_content(&conversation, cx));
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 0,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            panel.new_thread(&NewThread, window, cx);
            panel.cleanup_retained_threads(cx);
            assert!(
                panel
                    .retained_threads
                    .contains_key(&conversation.read(cx).thread_id)
            );
            conversation
        });
        cx.run_until_parked();
        let current = panel.read_with(&cx, |panel, _| {
            panel
                .active_conversation_view()
                .cloned()
                .expect("replacement draft must exist")
        });
        assert_ne!(conversation.entity_id(), current.entity_id());
        if remove_active {
            panel.update_in(&mut cx, |panel, window, cx| {
                panel.set_base_view(
                    BaseView::AgentThread {
                        conversation_view: conversation.clone(),
                    },
                    false,
                    window,
                    cx,
                );
            });
        }
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace must exist")
        });
        cx.focus(&workspace);
        let focused = cx.update(|window, cx| window.focused(cx));
        let thread_id = conversation.read_with(&cx, |view, _| view.thread_id);
        let removed = conversation.downgrade();
        drop(conversation);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.remove_thread(thread_id, window, cx);
        });
        cx.run_until_parked();
        assert!(removed.upgrade().is_none());
        release
            .try_send(())
            .expect("connection store must retain the startup gate");
        cx.run_until_parked();
        current.read_with(&cx, |view, cx| {
            let thread = view
                .active_thread()
                .expect("replacement must be ready")
                .read(cx);
            assert!(thread.message_editor.read(cx).text(cx).is_empty());
            assert!(thread.thread.read(cx).entries().is_empty());
        });
        assert_eq!(cx.update(|window, cx| window.focused(cx)), focused);
    }

    #[gpui::test]
    async fn test_add_selection_to_terminal_thread_pastes_mention(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({ "file.rs": "line one\nline two\nline three\n" }),
        )
        .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Make a terminal thread the active conversation. A display-only terminal
        // avoids spawning a real shell; its working directory is supplied directly
        // so the mention resolves relative to it. No agent is started inside it.
        let terminal_id = TerminalId::new();
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_display_only_terminal(
                    terminal_id,
                    Some(PathBuf::from("/project")),
                    Some("Terminal".into()),
                    None,
                    None,
                    true,
                    true,
                    false,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
            .expect("display-only terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(panel.active_conversation_view().is_none());
        });

        // Open the file in the center pane so the selection comes from a
        // worktree-backed editor (with a project path).
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![PathBuf::from("/project/file.rs")],
                    workspace::OpenOptions::default(),
                    None,
                    window,
                    cx,
                )
            })
            .await;
        cx.run_until_parked();

        let editor = workspace.update(&mut cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<Editor>(cx))
                .expect("opened file should be an editor")
        });

        cx.focus(&editor);
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should exist")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        // Drop any input the terminal may have received during setup.
        terminal.update(&mut cx, |terminal, _| {
            terminal.take_input_log();
        });

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();
        let pasted_current_line: String = terminal
            .update(&mut cx, |terminal, _| terminal.take_input_log())
            .into_iter()
            .map(|bytes| String::from_utf8(bytes).expect("pasted bytes should be valid UTF-8"))
            .collect();
        assert_eq!(pasted_current_line, "file.rs:1 ");

        // Now highlight a portion of the file: from the start of line 2 into line 3.
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(1, 0)..text::Point::new(2, 4)]);
            });
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let pasted: String = terminal
            .update(&mut cx, |terminal, _| terminal.take_input_log())
            .into_iter()
            .map(|bytes| String::from_utf8(bytes).expect("pasted bytes should be valid UTF-8"))
            .collect();

        // Lines are 1-based and inclusive; the path is presented as
        // `<rel-path>:<start>-<end>`, with a trailing space.
        assert_eq!(pasted, "file.rs:2-3 ");
    }

    async fn setup_panel(cx: &mut TestAppContext) -> (Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        (panel, cx)
    }

    async fn setup_visible_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<AgentPanel>, VisualTestContext) {
        setup_visible_panel_with_sidebar(cx, true).await
    }

    async fn setup_visible_panel_with_sidebar(
        cx: &mut TestAppContext,
        threads_list_active: bool,
    ) -> (Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
        register_test_sidebar(threads_list_active, &mut cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });

        (panel, cx)
    }

    fn expected_terminal_drop_text(paths: &[PathBuf]) -> String {
        let mut text = String::new();
        for path in paths {
            text.push(' ');
            text.push_str(&shlex::try_quote(path.to_str().unwrap()).unwrap());
        }
        text.push(' ');
        text
    }

    #[gpui::test]
    async fn test_terminal_external_image_drop_writes_path(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Image Upload", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());

        let image_path = PathBuf::from("/tmp/dropped-image.png");
        panel.update_in(&mut cx, |panel, window, cx| {
            let external_paths = ExternalPaths(vec![image_path.clone()].into());
            panel.paste_external_paths_into_active_terminal(&external_paths, window, cx);
        });

        let mut input_log = terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected one write to the terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(
            written,
            expected_terminal_drop_text(std::slice::from_ref(&image_path))
        );
    }

    #[gpui::test]
    async fn test_terminal_external_paths_drop_handler_writes_image_path(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Image Upload", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());

        let image_path = PathBuf::from("/tmp/dropped-image.png");
        panel.update_in(&mut cx, |panel, window, cx| {
            let external_paths = ExternalPaths(vec![image_path.clone()].into());
            panel.handle_external_paths_drop(&external_paths, window, cx);
        });

        let mut input_log = terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected one write to the terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(
            written,
            expected_terminal_drop_text(std::slice::from_ref(&image_path))
        );
    }

    #[gpui::test]
    async fn test_dragged_terminal_tab_moves_into_agent_panel(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still be open");
        let (source_pane, terminal_view, dragged_tab) =
            workspace.update_in(&mut cx, |workspace, window, cx| {
                let source_pane = workspace.active_pane().clone();
                let project = workspace.project().clone();
                let settings = TerminalSettings::get_global(cx).clone();
                let path_style = project.read(cx).path_style(cx);
                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        0,
                        cx.background_executor(),
                        path_style,
                    )
                    .subscribe(cx)
                });
                let terminal_view = cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal,
                        workspace.weak_handle(),
                        workspace.database_id(),
                        project.downgrade(),
                        window,
                        cx,
                    );
                    view.set_custom_title(Some("Moved Terminal".to_string()), cx);
                    view
                });
                source_pane.update(cx, |pane, cx| {
                    pane.add_item(
                        Box::new(terminal_view.clone()),
                        true,
                        false,
                        None,
                        window,
                        cx,
                    );
                });

                let dragged_tab = DraggedTab {
                    pane: source_pane.clone(),
                    item: Box::new(terminal_view.clone()),
                    ix: 0,
                    detail: 0,
                    is_active: true,
                };
                (source_pane, terminal_view, dragged_tab)
            });

        let handled = panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_dragged_terminal_tab(&dragged_tab, window, cx)
        });
        assert!(
            handled,
            "terminal tab drop should be handled by the agent panel"
        );

        source_pane.read_with(&cx, |pane, _cx| {
            assert_eq!(
                pane.items_len(),
                0,
                "terminal should move out of source pane"
            );
        });
        panel.read_with(&cx, |panel, cx| {
            let terminal_id = panel
                .active_terminal_id()
                .expect("moved terminal should become active");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("moved terminal should be registered");
            assert_eq!(terminal.view.entity_id(), terminal_view.entity_id());
            assert_eq!(
                terminal.custom_title(cx).as_deref(),
                Some("Moved Terminal"),
                "custom title should be preserved"
            );
        });
    }

    #[gpui::test]
    async fn test_external_file_drop_on_thread_does_not_paste_into_later_terminal(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "content" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let thread_id = active_thread_id(&panel, &cx);

        let file_path = PathBuf::from("/project/file.txt");
        panel.update_in(&mut cx, |panel, window, cx| {
            let external_paths = ExternalPaths(vec![file_path.clone()].into());
            panel.handle_external_paths_drop(&external_paths, window, cx);
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Drop Target", true, window, cx)
            })
            .expect("test terminal should be inserted");
        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());

        cx.run_until_parked();

        let input_log = terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());
        assert!(
            input_log.is_empty(),
            "thread drop completion should not write to the active terminal"
        );

        let expected_uri = MentionUri::File {
            abs_path: file_path,
        }
        .to_uri()
        .to_string();
        let expected_text = format!("[@file.txt]({expected_uri}) ");
        let actual_text = panel.read_with(&cx, |panel, cx| panel.editor_text(thread_id, cx));
        assert_eq!(actual_text.as_deref(), Some(expected_text.as_str()));
    }

    #[gpui::test]
    async fn test_terminal_entry_kind_controls_new_entry(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        panel.read_with(&cx, |panel, cx| {
            assert!(panel.project.read(cx).supports_terminal(cx));
            assert!(!panel.should_create_terminal_for_new_entry(cx));
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(panel.has_terminal(terminal_id));
            assert!(panel.should_create_terminal_for_new_entry(cx));
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Dev Server");
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), None);
            assert!(panel.has_terminal(terminal_id));
            assert!(!panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn test_skills_menu_entry_shows_manage_skills_shortcut(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let default_key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-macos.json",
                cx,
            )
            .unwrap();
            cx.bind_keys(default_key_bindings);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_options_menu(&ToggleOptionsMenu, window, cx);
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("MENU_ITEM-Skills").is_some(),
            "Skills menu item should be visible"
        );
        assert!(
            cx.debug_bounds("KEY_BINDING-l").is_some(),
            "Skills menu item should show the ManageSkills shortcut"
        );
    }

    #[gpui::test]
    async fn test_terminal_title_omits_placeholder_title(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert_eq!(terminal.title(cx).as_ref(), "");
        });

        let terminal_view = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |_terminal, cx| {
            cx.emit(TerminalEvent::TitleChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert_eq!(terminal.title(cx).as_ref(), "");
        });

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Shell Breadcrumb".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Shell Breadcrumb");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert_eq!(terminal.title(cx).as_ref(), "Shell Breadcrumb");
        });
    }

    #[gpui::test]
    async fn test_title_edit_affordance_matches_threads_and_terminals(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(matches!(
                panel.visible_surface(),
                VisibleSurface::AgentThread(_)
            ));
            assert!(panel.should_show_title_edit(window, cx));
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(matches!(
                panel.visible_surface(),
                VisibleSurface::Terminal(_)
            ));
            assert!(panel.should_show_title_edit(window, cx));

            panel.edit_terminal_title(terminal_id, window, cx);
            assert!(!panel.should_show_title_edit(window, cx));
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_opens_and_focuses_terminal_title_editor(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(panel.is_title_editor_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_does_not_edit_terminal_from_agent_thread(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert!(matches!(
                panel.visible_surface(),
                VisibleSurface::AgentThread(_)
            ));
            assert!(
                panel
                    .terminals
                    .get(&terminal_id)
                    .is_some_and(|terminal| terminal.title_editor.is_none())
            );
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_reuses_terminal_title_editor(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();
        let first_editor_id = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .and_then(|terminal| terminal.title_editor.as_ref())
                .expect("terminal title editor should be active")
                .entity_id()
        });

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _cx| {
            let editor = panel
                .terminals
                .get(&terminal_id)
                .and_then(|terminal| terminal.title_editor.as_ref())
                .expect("terminal title editor should remain active");
            assert_eq!(editor.entity_id(), first_editor_id);
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_edits_only_active_terminal(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
            assert!(
                panel
                    .terminals
                    .get(&first_terminal_id)
                    .is_some_and(|terminal| terminal.title_editor.is_none())
            );
            assert!(
                panel
                    .terminals
                    .get(&second_terminal_id)
                    .is_some_and(|terminal| terminal.title_editor.is_some())
            );
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_uses_metadata_title_until_shell_title_arrives(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = TerminalId::new();
        let now = Utc::now();
        let metadata = TerminalThreadMetadata {
            terminal_id,
            title: "Persisted Shell Title".into(),
            custom_title: None,
            created_at: now,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };

        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .restore_test_terminal(metadata, true, AgentThreadSource::Sidebar, None, window, cx)
                .expect("test terminal should be restored");
        });
        cx.run_until_parked();

        let terminal_view = panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Persisted Shell Title");
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should be restored")
                .view
                .clone()
        });

        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Fresh Shell Title".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Fresh Shell Title");
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_selects_without_focusing(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = TerminalId::new();
        let now = Utc::now();
        let metadata = TerminalThreadMetadata {
            terminal_id,
            title: "Persisted Shell Title".into(),
            custom_title: None,
            created_at: now,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };

        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .restore_test_terminal(
                    metadata,
                    false,
                    AgentThreadSource::Sidebar,
                    None,
                    window,
                    cx,
                )
                .expect("test terminal should be restored");
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
        });
    }

    #[gpui::test]
    async fn test_terminal_working_directory_uses_active_workspace_while_workspace_is_updating(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", false, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.last_created_entry_kind, AgentPanelEntryKind::Terminal);
            assert!(panel.should_create_terminal_for_new_entry(cx));
        });

        workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = workspace
                .panel::<AgentPanel>(cx)
                .expect("agent panel should be registered in workspace");
            panel.read_with(cx, |panel, cx| {
                panel.terminal_working_directory(Some(workspace), cx);
            });
            workspace.focus_panel::<AgentPanel>(window, cx);
        });

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.last_created_entry_kind, AgentPanelEntryKind::Terminal);
            assert!(panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn test_terminal_title_editor_is_created_only_while_editing(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.title_editor.is_none());
        });

        panel.update(&mut cx, |panel, cx| {
            panel.refresh_terminal_metadata(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.title_editor.is_none());
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing");
            assert_eq!(title_editor.read(cx).text(cx), "Dev Server");
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.stop_editing_terminal_title(terminal_id, false, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.title_editor.is_none());
        });
    }

    #[gpui::test]
    async fn test_terminal_title_editor_does_not_set_custom_title_when_unchanged(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Initial Custom Title", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal_view = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        terminal_view.update(&mut cx, |terminal_view, cx| {
            terminal_view.set_custom_title(None, cx);
        });
        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Shell Breadcrumb".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Shell Breadcrumb");
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        let title_editor = panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing")
                .clone();
            assert_eq!(title_editor.read(cx).text(cx), "Shell Breadcrumb");
            title_editor
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_terminal_title_editor_event(
                terminal_id,
                &title_editor,
                &editor::EditorEvent::BufferEdited,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        terminal_view.read_with(&cx, |terminal_view, _cx| {
            assert!(terminal_view.custom_title().is_none());
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.stop_editing_terminal_title(terminal_id, false, window, cx);
        });
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Updated Shell Breadcrumb".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Updated Shell Breadcrumb");
        });
    }

    #[gpui::test]
    async fn test_terminal_custom_title_recomposes_with_live_spinner(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Fix bug", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal_entity = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        let terminal_entity =
            terminal_entity.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "⠋ Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "⠋ Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "⠋ Thinking");
            assert_eq!(
                metadata.custom_title.as_ref().map(|title| title.as_ref()),
                Some("Fix bug")
            );
            assert_eq!(metadata.display_title().as_ref(), "⠋ Fix bug");
        });

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "⠙ Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "⠙ Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "⠙ Thinking");
            assert_eq!(metadata.display_title().as_ref(), "⠙ Fix bug");
        });

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "Thinking");
            assert_eq!(metadata.display_title().as_ref(), "Fix bug");
        });
    }

    #[gpui::test]
    async fn test_terminal_title_editor_excludes_spinner_prefix(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Initial Custom Title", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal_view = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        terminal_view.update(&mut cx, |terminal_view, cx| {
            terminal_view.set_custom_title(None, cx);
        });
        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "⠋ Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        let title_editor = panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing")
                .clone();
            assert_eq!(title_editor.read(cx).text(cx), "Thinking");
            title_editor
        });

        title_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Fix bug", window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_terminal_title_editor_event(
                terminal_id,
                &title_editor,
                &editor::EditorEvent::BufferEdited,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        terminal_view.read_with(&cx, |terminal_view, _cx| {
            assert_eq!(terminal_view.custom_title(), Some("Fix bug"));
        });
        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "⠋ Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "⠋ Thinking");
            assert_eq!(
                metadata.custom_title.as_ref().map(|title| title.as_ref()),
                Some("Fix bug")
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.stop_editing_terminal_title(terminal_id, false, window, cx);
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing");
            assert_eq!(title_editor.read(cx).text(cx), "Fix bug");
        });
    }

    #[gpui::test]
    async fn test_terminal_bell_marks_and_activation_clears_notification(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_terminal(first_terminal_id, true, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(!first_terminal.has_notification);
        });
    }

    #[gpui::test]
    async fn test_visible_terminal_bell_is_suppressed(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(window.is_window_active());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_visible_terminal_bell_is_suppressed_without_focus(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let workspace = cx.update(|window, cx| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root")
                .read(cx)
                .workspace()
                .clone()
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_handle(cx).focus(window, cx);
        });
        cx.update(|window, cx| {
            assert!(window.is_window_active());
            assert!(workspace.read(cx).focus_handle(cx).is_focused(window));
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_bell_marks_without_popup_when_sidebar_open(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });
        cx.update(|window, cx| {
            let multi_workspace = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root");
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.open_sidebar(cx);
            });
        });
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_bell_notifies_when_sidebar_history_open(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel_with_sidebar(cx, false).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });
        cx.update(|window, cx| {
            let multi_workspace = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root");
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.open_sidebar(cx);
            });
        });
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("terminal bell should notify when the sidebar thread list is hidden");
    }

    #[gpui::test]
    async fn test_terminal_notification_dismissed_when_sidebar_opens(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });
        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("inactive terminal bell should show a notification");

        cx.update(|window, cx| {
            let multi_workspace = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root");
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.open_sidebar(cx);
            });
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_focused_terminal_bell_notifies_when_window_inactive(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(window.is_window_active());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });
        cx.deactivate_window();
        cx.update(|window, _cx| {
            assert!(!window.is_window_active());
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("background terminal bell should show a notification");
    }

    #[gpui::test]
    async fn test_active_terminal_notification_clears_when_window_reactivates(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.deactivate_window();
        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("background terminal bell should show a notification");

        cx.update(|window, _cx| {
            window.activate_window();
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_notification_dismissed_when_active_terminal_becomes_visible(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("hidden terminal bell should show a notification");

        let workspace = cx.update(|window, cx| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root")
                .read(cx)
                .workspace()
                .clone()
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_notification_closed_when_panel_dropped(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        let weak_panel = panel.downgrade();
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("hidden terminal bell should show a notification");

        drop(panel);
        cx.update(|_window, _cx| {});
        cx.run_until_parked();

        assert!(
            !weak_panel.is_upgradable(),
            "agent panel should be released after dropping the last handle"
        );
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_notification_view_activates_terminal_workspace(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs, [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let first_terminal_id = panel_a
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel_a
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                assert_eq!(multi_workspace.workspace(), &workspace_b);
            })
            .unwrap();
        panel_a.read_with(cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });

        panel_a.update(cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        let notification = cx
            .delivered_system_notifications()
            .into_iter()
            .next()
            .expect("terminal bell should show a notification");
        cx.simulate_system_notification_response(gpui::SystemNotificationResponse {
            tag: notification.tag,
            action_id: None,
        });
        assert!(cx.delivered_system_notifications().is_empty());
        cx.run_until_parked();

        multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                assert_eq!(multi_workspace.workspace(), &workspace_a);
            })
            .unwrap();
        panel_a.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), Some(first_terminal_id));
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(!first_terminal.has_notification);
        });
    }

    #[gpui::test]
    async fn test_running_thread_retained_when_navigating_away(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);

        // Send a chunk to keep thread A generating (don't end the turn).
        cx.update(|_, cx| {
            connection_a.send_update(
                session_id_a.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("chunk".into())),
                cx,
            );
        });
        cx.run_until_parked();

        // Verify thread A is generating.
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            assert_eq!(thread.read(cx).status(), ThreadStatus::Generating);
            assert!(panel.retained_threads.is_empty());
        });

        // Open a new thread B — thread A should be retained in background.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                1,
                "Running thread A should be retained in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_a),
                "Retained thread should be keyed by thread A's thread ID"
            );
        });
    }

    #[gpui::test]
    async fn test_idle_non_loadable_thread_retained_when_navigating_away(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        connection_a.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        open_thread_with_connection(&panel, connection_a, &mut cx);
        send_message(&panel, &mut cx);

        let weak_view_a = panel.read_with(&cx, |panel, _cx| {
            panel.active_conversation_view().unwrap().downgrade()
        });
        let thread_id_a = active_thread_id(&panel, &cx);

        // Thread A should be idle (auto-completed via set_next_prompt_updates).
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            assert_eq!(thread.read(cx).status(), ThreadStatus::Idle);
        });

        // Open a new thread B — thread A should be retained because it is not loadable.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                1,
                "Idle non-loadable thread A should be retained in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_a),
                "Retained thread should be keyed by thread A's thread ID"
            );
        });

        assert!(
            weak_view_a.upgrade().is_some(),
            "Idle non-loadable ConnectionView should still be retained"
        );
    }

    #[gpui::test]
    async fn test_background_thread_promoted_via_load(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);

        // Keep thread A generating.
        cx.update(|_, cx| {
            connection_a.send_update(
                session_id_a.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("chunk".into())),
                cx,
            );
        });
        cx.run_until_parked();

        // Open thread B — thread A goes to background.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);
        send_message(&panel, &mut cx);

        let thread_id_b = active_thread_id(&panel, &cx);

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.retained_threads.len(), 1);
            assert!(panel.retained_threads.contains_key(&thread_id_a));
        });

        // Load thread A back via load_agent_thread — should promote from background.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                panel.selected_agent(cx),
                thread_id_a,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });

        // Thread A should now be the active view, promoted from background.
        let active_session = active_session_id(&panel, &cx);
        assert_eq!(
            active_session, session_id_a,
            "Thread A should be the active thread after promotion"
        );

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                !panel.retained_threads.contains_key(&thread_id_a),
                "Promoted thread A should no longer be in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_b),
                "Thread B (idle, non-loadable) should remain retained in retained_threads"
            );
        });
    }

    #[gpui::test]
    async fn test_reopening_visible_thread_keeps_thread_usable(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::NativeAgent,
                    Rc::new(StubAgentServer::new(SessionTrackingConnection::new())),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::NativeAgent),
                None,
                None,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        let session_id = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_thread(session_id.clone(), None, None, window, cx);
        });
        cx.run_until_parked();

        send_message(&panel, &mut cx);

        panel.read_with(&cx, |panel, cx| {
            let active_view = panel
                .active_conversation_view()
                .expect("visible conversation should remain open after reopening");
            let connected = active_view
                .read(cx)
                .as_connected()
                .expect("visible conversation should still be connected in the UI");
            assert!(
                !connected.has_thread_error(cx),
                "reopening an already-visible session should keep the thread usable"
            );
        });
    }

    #[gpui::test]
    async fn test_load_agent_thread_prefers_sidebar_title_over_caller_title(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(
                        StubAgentConnection::new().with_supports_load_session(true),
                    )),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        let thread_id = ThreadId::new();
        cx.update(|_window, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    crate::thread_metadata_store::ThreadMetadata {
                        thread_id,
                        session_id: Some(acp_v2::SessionId::new("saved-session")),
                        agent_id: Agent::Stub.id(),
                        title: Some("Sidebar title".into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                thread_id,
                None,
                Some(crate::DEFAULT_THREAD_TITLE.into()),
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let thread = panel
                .active_agent_thread(cx)
                .expect("saved thread should load");
            assert_eq!(thread.read(cx).title(), Some("Sidebar title".into()));
        });
        cx.update(|_window, cx| {
            let metadata = ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .cloned()
                .expect("sidebar entry should still exist");
            assert_eq!(metadata.title, Some("Sidebar title".into()));
        });
    }

    #[gpui::test]
    async fn test_initial_content_for_thread_summary_uses_own_session_id(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let source_session_id = acp_v2::SessionId::new("source-thread-session");
        let source_title: SharedString = "Source Thread Title".into();
        let db_thread = agent::DbThread {
            title: source_title.clone(),
            messages: Vec::new(),
            updated_at: Utc::now(),
            detailed_summary: None,
            initial_project_snapshot: None,
            cumulative_token_usage: Default::default(),
            request_token_usage: HashMap::default(),
            model: None,
            profile: None,
            subagent_context: None,
            speed: None,
            thinking_enabled: false,
            thinking_effort: None,
            thread_only: false,
            profile_downgraded_for_restricted_workspace: false,
            draft_prompt: None,
            ui_scroll_position: None,
            sandboxed_terminal_temp_dir: None,
            sandbox_grants: Default::default(),
        };

        let thread_store = cx.update(|cx| ThreadStore::global(cx));
        thread_store
            .update(cx, |store, cx| {
                store.save_thread(
                    source_session_id.clone(),
                    db_thread,
                    PathList::default(),
                    cx,
                )
            })
            .await
            .expect("saving source thread should succeed");
        cx.run_until_parked();

        thread_store.read_with(cx, |store, _cx| {
            let entry = store
                .thread_from_session_id(&source_session_id)
                .expect("saved thread should be listed in the store");
            assert!(
                entry.parent_session_id.is_none(),
                "saved thread is a root thread with no parent session"
            );
        });

        let content = cx
            .update(|cx| {
                AgentPanel::initial_content_for_thread_summary(source_session_id.clone(), cx)
            })
            .expect("initial content should be produced for a root thread");

        match content {
            AgentInitialContent::ThreadSummary { session_id, title } => {
                assert_eq!(
                    session_id, source_session_id,
                    "thread-summary mention should use the source thread's own session id"
                );
                assert_eq!(title, Some(source_title.clone()));
            }
            _ => panic!("expected AgentInitialContent::ThreadSummary"),
        }

        cx.update(|cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    crate::thread_metadata_store::ThreadMetadata {
                        thread_id: ThreadId::new(),
                        session_id: Some(source_session_id.clone()),
                        agent_id: Agent::NativeAgent.id(),
                        title: Some("Sidebar title".into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });
        let content = cx
            .update(|cx| {
                AgentPanel::initial_content_for_thread_summary(source_session_id.clone(), cx)
            })
            .expect("initial content should be produced for a root thread");
        let AgentInitialContent::ThreadSummary { title, .. } = content else {
            panic!("expected AgentInitialContent::ThreadSummary");
        };
        assert_eq!(title, Some("Sidebar title".into()));

        // Unknown session ids should still produce no content.
        let missing = cx.update(|cx| {
            AgentPanel::initial_content_for_thread_summary(
                acp_v2::SessionId::new("does-not-exist"),
                cx,
            )
        });
        assert!(
            missing.is_none(),
            "unknown session ids should not produce initial content"
        );
    }

    #[gpui::test]
    async fn test_cleanup_retained_threads_keeps_five_most_recent_idle_loadable_threads(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let mut session_ids = Vec::new();
        let mut thread_ids = Vec::new();

        for _ in 0..7 {
            let (session_id, thread_id) =
                open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
            session_ids.push(session_id);
            thread_ids.push(thread_id);
        }

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 6,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let base_time = Instant::now();

        for session_id in session_ids.iter().take(6) {
            connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        }
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            for (index, thread_id) in thread_ids.iter().take(6).enumerate() {
                let conversation_view = panel
                    .retained_threads
                    .get(thread_id)
                    .expect("retained thread should exist")
                    .clone();
                conversation_view.update(cx, |view, cx| {
                    view.set_updated_at(base_time + Duration::from_secs(index as u64), cx);
                });
            }
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 5,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            panel.cleanup_retained_threads(cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                5,
                "cleanup should keep at most five idle loadable retained threads"
            );
            assert!(
                !panel.retained_threads.contains_key(&thread_ids[0]),
                "oldest idle loadable retained thread should be removed"
            );
            for thread_id in &thread_ids[1..6] {
                assert!(
                    panel.retained_threads.contains_key(thread_id),
                    "more recent idle loadable retained threads should be retained"
                );
            }
            assert!(
                !panel.retained_threads.contains_key(&thread_ids[6]),
                "the active thread should not also be stored as a retained thread"
            );
        });
    }

    #[gpui::test]
    async fn test_cleanup_retained_threads_runs_when_retained_thread_limit_changes(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let mut session_ids = Vec::new();

        for _ in 0..2 {
            let (session_id, _) =
                open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
            session_ids.push(session_id);
        }

        for session_id in session_ids.iter() {
            connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        }
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.retained_threads.len(), 1);
        });

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, cx)
                    .expect("user settings should load");
            });
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.is_empty(),
                "changing the retained thread limit should unload idle threads immediately"
            );
        });
    }

    #[gpui::test]
    async fn test_disconnected_saved_input_is_not_evicted_as_idle(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_receipt_submissions(true)
            .with_supports_load_session(true);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let saved = panel.read_with(&cx, |panel, _| {
            panel
                .active_conversation_view()
                .expect("conversation")
                .clone()
        });
        let _response = connection.defer_next_receipt_response();
        send_message(&panel, &mut cx);
        let thread = saved.read_with(&cx, |view, cx| view.root_thread(cx).expect("thread"));
        thread.update(&mut cx, |thread, cx| thread.handle_connection_lost(cx));
        cx.run_until_parked();
        assert!(saved.read_with(&cx, |view, _| view.has_saved_input()));

        cx.update(|_, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 0,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        open_thread_with_custom_connection(&panel, connection, &mut cx);
        panel.update(&mut cx, |panel, cx| {
            panel.cleanup_retained_threads(cx);
            assert!(
                panel
                    .retained_threads
                    .contains_key(&saved.read(cx).thread_id)
            );
        });
    }

    #[gpui::test]
    async fn test_completed_retained_thread_is_unloaded_when_retained_thread_limit_is_zero(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let (session_id, thread_id) =
            open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, cx)
                    .expect("user settings should load");
            });
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&thread_id),
                "a retained thread must stay loaded while its turn is running"
            );
        });

        connection.end_turn(session_id, acp::StopReason::EndTurn);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                !panel.retained_threads.contains_key(&thread_id),
                "a retained thread should unload when its turn completes"
            );
        });
    }

    #[gpui::test]
    async fn test_retained_thread_stays_loaded_while_work_runs_in_background(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_receipt_submissions(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let thread_id = active_thread_id(&panel, &cx);
        let thread = panel.read_with(&cx, |panel, cx| {
            panel.active_agent_thread(cx).expect("active thread")
        });
        let report = |state: acp_v2::StateUpdate, cx: &mut VisualTestContext| {
            thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(state, cx)
                    .expect("reported state");
            });
            cx.run_until_parked();
        };
        thread.update(&mut cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("prompt").content(vec!["Start a server".into()]),
                    cx,
                )
                .expect("user message");
        });
        report(
            acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
            &mut cx,
        );
        open_thread_with_custom_connection(&panel, connection, &mut cx);
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, cx)
                    .expect("user settings should load");
            });
        });

        report(
            acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new().background(vec![
                acp_v2::BackgroundWork::Terminal(acp_v2::BackgroundTerminal::new("server")),
            ])),
            &mut cx,
        );
        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&thread_id),
                "unloading the thread would end its background work"
            );
        });

        report(
            acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new().background(Vec::new())),
            &mut cx,
        );
        panel.read_with(&cx, |panel, _cx| {
            assert!(!panel.retained_threads.contains_key(&thread_id));
        });
    }

    #[gpui::test]
    async fn test_cleanup_retained_threads_preserves_idle_non_loadable_threads(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let non_loadable_connection = StubAgentConnection::new();
        let (_non_loadable_session_id, non_loadable_thread_id) =
            open_idle_thread_with_non_loadable_connection(
                &panel,
                &non_loadable_connection,
                &mut cx,
            );

        let loadable_connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let mut loadable_session_ids = Vec::new();
        let mut loadable_thread_ids = Vec::new();

        for _ in 0..7 {
            let (session_id, thread_id) = open_generating_thread_with_loadable_connection(
                &panel,
                &loadable_connection,
                &mut cx,
            );
            loadable_session_ids.push(session_id);
            loadable_thread_ids.push(thread_id);
        }

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 6,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let base_time = Instant::now();

        for session_id in loadable_session_ids.iter().take(6) {
            loadable_connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        }
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            for (index, thread_id) in loadable_thread_ids.iter().take(6).enumerate() {
                let conversation_view = panel
                    .retained_threads
                    .get(thread_id)
                    .expect("retained thread should exist")
                    .clone();
                conversation_view.update(cx, |view, cx| {
                    view.set_updated_at(base_time + Duration::from_secs(index as u64), cx);
                });
            }
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 5,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            panel.cleanup_retained_threads(cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                6,
                "cleanup should keep the non-loadable idle thread in addition to five loadable ones"
            );
            assert!(
                panel.retained_threads.contains_key(&non_loadable_thread_id),
                "idle non-loadable retained threads should not be cleanup candidates"
            );
            assert!(
                !panel.retained_threads.contains_key(&loadable_thread_ids[0]),
                "oldest idle loadable retained thread should still be removed"
            );
            for thread_id in &loadable_thread_ids[1..6] {
                assert!(
                    panel.retained_threads.contains_key(thread_id),
                    "more recent idle loadable retained threads should be retained"
                );
            }
            assert!(
                !panel.retained_threads.contains_key(&loadable_thread_ids[6]),
                "the active loadable thread should not also be stored as a retained thread"
            );
        });
    }

    #[test]
    fn test_deserialize_agent_variants() {
        // PascalCase (legacy AgentType format, persisted in panel state)
        assert_eq!(
            serde_json::from_str::<Agent>(r#""NativeAgent""#).unwrap(),
            Agent::NativeAgent,
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#"{"Custom":{"name":"my-agent"}}"#).unwrap(),
            Agent::Custom {
                id: "my-agent".into(),
            },
        );

        // Legacy TextThread variant deserializes to NativeAgent
        assert_eq!(
            serde_json::from_str::<Agent>(r#""TextThread""#).unwrap(),
            Agent::NativeAgent,
        );

        // snake_case (canonical format)
        assert_eq!(
            serde_json::from_str::<Agent>(r#""native_agent""#).unwrap(),
            Agent::NativeAgent,
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#"{"custom":{"name":"my-agent"}}"#).unwrap(),
            Agent::Custom {
                id: "my-agent".into(),
            },
        );

        // Serialization uses snake_case
        assert_eq!(
            serde_json::to_string(&Agent::NativeAgent).unwrap(),
            r#""native_agent""#,
        );
        assert_eq!(
            serde_json::to_string(&Agent::Custom {
                id: "my-agent".into()
            })
            .unwrap(),
            r#"{"custom":{"name":"my-agent"}}"#,
        );
    }

    #[gpui::test]
    fn test_resolve_worktree_branch_target() {
        let resolved = git_ui_core::worktree_service::resolve_worktree_branch_target(
            &NewWorktreeBranchTarget::ExistingBranch {
                name: "feature".to_string(),
            },
        );
        assert_eq!(resolved, Some("feature".to_string()));

        let resolved = git_ui_core::worktree_service::resolve_worktree_branch_target(
            &NewWorktreeBranchTarget::CurrentBranch,
        );
        assert_eq!(resolved, None);

        let resolved = git_ui_core::worktree_service::resolve_worktree_branch_target(
            &NewWorktreeBranchTarget::RemoteBranch {
                remote_name: "origin".to_string(),
                branch_name: "main".to_string(),
            },
        );
        assert_eq!(resolved, Some("refs/remotes/origin/main".to_string()));
    }

    #[gpui::test]
    async fn test_work_dirs_update_when_worktrees_change(cx: &mut TestAppContext) {
        use crate::thread_metadata_store::ThreadMetadataStore;

        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        // Set up a project with one worktree.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        // Open thread A and send a message. With empty next_prompt_updates it
        // stays generating, so opening B will move A to retained_threads.
        let connection_a = StubAgentConnection::new().with_agent_id("agent-a".into());
        open_thread_with_custom_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);

        // Open thread C — thread A (generating) moves to background.
        // Thread C completes immediately (idle), then opening B moves C to background too.
        let connection_c = StubAgentConnection::new().with_agent_id("agent-c".into());
        connection_c.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("done".into()),
        )]);
        open_thread_with_custom_connection(&panel, connection_c.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let thread_id_c = active_thread_id(&panel, &cx);

        // Open thread B — thread C (idle, non-loadable) is retained in background.
        let connection_b = StubAgentConnection::new().with_agent_id("agent-b".into());
        open_thread_with_custom_connection(&panel, connection_b.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        let _thread_id_b = active_thread_id(&panel, &cx);

        let metadata_store = cx.update(|_, cx| ThreadMetadataStore::global(cx));

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&thread_id_a),
                "Thread A should be in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_c),
                "Thread C should be in retained_threads"
            );
        });

        // Verify initial work_dirs for thread B contain only /project_a.
        let initial_b_paths = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        assert_eq!(
            initial_b_paths.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread B should initially have only /project_a"
        );

        // Now add a second worktree to the project.
        fs.insert_tree("/project_b", json!({ "other.txt": "" }))
            .await;
        let (new_tree, _) = project
            .update(&mut cx, |project, cx| {
                project.find_or_create_worktree("/project_b", true, cx)
            })
            .await
            .unwrap();
        cx.read(|cx| new_tree.read(cx).as_local().unwrap().scan_complete())
            .await;
        cx.run_until_parked();

        // Verify thread B's (active) work_dirs now include both worktrees.
        let updated_b_paths = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        let mut b_paths_sorted = updated_b_paths.ordered_paths().cloned().collect::<Vec<_>>();
        b_paths_sorted.sort();
        assert_eq!(
            b_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread B work_dirs should include both worktrees after adding /project_b"
        );

        // Verify thread A's (background) work_dirs are also updated.
        let updated_a_paths = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.retained_threads.get(&thread_id_a).unwrap();
            let root_thread = bg_view.read(cx).root_thread_view().unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        let mut a_paths_sorted = updated_a_paths.ordered_paths().cloned().collect::<Vec<_>>();
        a_paths_sorted.sort();
        assert_eq!(
            a_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread A work_dirs should include both worktrees after adding /project_b"
        );

        // Verify thread idle C was also updated.
        let updated_c_paths = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.retained_threads.get(&thread_id_c).unwrap();
            let root_thread = bg_view.read(cx).root_thread_view().unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        let mut c_paths_sorted = updated_c_paths.ordered_paths().cloned().collect::<Vec<_>>();
        c_paths_sorted.sort();
        assert_eq!(
            c_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread C (idle background) work_dirs should include both worktrees after adding /project_b"
        );

        // Verify the metadata store reflects the new paths for running threads only.
        cx.run_until_parked();
        for (label, session_id) in [("thread B", &session_id_b), ("thread A", &session_id_a)] {
            let metadata_paths = metadata_store.read_with(&cx, |store, _cx| {
                let metadata = store
                    .entry_by_session(session_id)
                    .unwrap_or_else(|| panic!("{label} thread metadata should exist"));
                metadata.folder_paths().clone()
            });
            let mut sorted = metadata_paths.ordered_paths().cloned().collect::<Vec<_>>();
            sorted.sort();
            assert_eq!(
                sorted,
                vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
                "{label} thread metadata folder_paths should include both worktrees"
            );
        }

        // Now remove a worktree and verify work_dirs shrink.
        let worktree_b_id = new_tree.read_with(&cx, |tree, _| tree.id());
        project.update(&mut cx, |project, cx| {
            project.remove_worktree(worktree_b_id, cx);
        });
        cx.run_until_parked();

        let after_remove_b = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        assert_eq!(
            after_remove_b.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread B work_dirs should revert to only /project_a after removing /project_b"
        );

        let after_remove_a = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.retained_threads.get(&thread_id_a).unwrap();
            let root_thread = bg_view.read(cx).root_thread_view().unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        assert_eq!(
            after_remove_a.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread A work_dirs should revert to only /project_a after removing /project_b"
        );
    }

    #[gpui::test]
    async fn test_new_workspace_inherits_global_last_used_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let custom_agent = Agent::Custom {
            id: "my-preferred-agent".into(),
        };
        cx.update(|cx| install_custom_agent("my-preferred-agent", cx));

        // Write a known agent to the global KVP to simulate a user who has
        // previously used this agent in another workspace.
        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(kvp, custom_agent.clone()).await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Load the panel via `load()`, which reads the global fallback
        // asynchronously when no per-workspace state exists.
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "new workspace should inherit the global last-used agent"
            );
        });
    }

    #[gpui::test]
    async fn test_new_workspace_ignores_uninstalled_global_last_used_agent(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(
            kvp,
            Agent::Custom {
                id: "uninstalled-agent".into(),
            },
        )
        .await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::NativeAgent,
                "a workspace should not inherit a last-used agent that is no longer installed"
            );
        });
    }

    #[gpui::test]
    async fn test_reopened_workspace_uses_installed_global_agent_when_selected_agent_was_uninstalled(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            install_custom_agent("workspace-agent", cx);
            install_custom_agent("global-agent", cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let global_agent = Agent::Custom {
            id: "global-agent".into(),
        };
        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(kvp, global_agent.clone()).await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel.update(cx, |panel, cx| {
            panel.selected_agent = Agent::Custom {
                id: "workspace-agent".into(),
            };
            panel.serialize(cx);
        });
        cx.run_until_parked();

        cx.update(|_window, cx| uninstall_custom_agent("workspace-agent", cx));

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, global_agent,
                "an installed global agent should be used when the workspace agent was uninstalled"
            );
        });
    }

    #[gpui::test]
    async fn test_opened_workspace_does_not_inherit_uninstalled_agent_from_source(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            install_custom_agent("my-custom-agent", cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let workspace_a = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Custom {
                id: "my-custom-agent".into(),
            };
        });

        cx.update(|_window, cx| uninstall_custom_agent("my-custom-agent", cx));

        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx);
        });
        cx.run_until_parked();

        panel_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::NativeAgent,
                "a newly opened project should not inherit an uninstalled agent"
            );
        });
    }

    #[gpui::test]
    async fn test_restored_thread_keeps_uninstalled_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let external_agent_id = StubAgentServer::default_response().agent_id();
        cx.update(|_window, cx| install_custom_agent(external_agent_id.0.as_ref(), cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), cx);
        send_message(&panel, cx);
        let thread_id = active_thread_id(&panel, cx);
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        cx.update(|_window, cx| uninstall_custom_agent(external_agent_id.0.as_ref(), cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            let conversation_view = panel
                .active_conversation_view()
                .expect("the last active thread should be restored");
            assert_eq!(
                conversation_view.read(cx).thread_id,
                thread_id,
                "the same thread should be restored"
            );
            assert_eq!(
                *conversation_view.read(cx).agent_key(),
                Agent::Custom {
                    id: external_agent_id.clone()
                },
                "a restored thread should keep its original agent"
            );
        });
    }

    #[gpui::test]
    async fn test_restored_draft_drops_uninstalled_agent_but_keeps_text(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            // Building the native fallback requires a global `Fs`.
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let external_agent_id = StubAgentServer::default_response().agent_id();
        cx.update(|_window, cx| install_custom_agent(external_agent_id.0.as_ref(), cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        crate::test_support::open_draft_with_connection(&panel, StubAgentConnection::new(), cx);
        crate::test_support::type_draft_prompt(&panel, "Unsent draft", cx);
        let draft_thread_id = active_thread_id(&panel, cx);
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        cx.update(|_window, cx| uninstall_custom_agent(external_agent_id.0.as_ref(), cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            let draft = panel
                .draft_thread
                .as_ref()
                .expect("the draft should be restored");
            assert_eq!(
                draft.read(cx).thread_id,
                draft_thread_id,
                "the same draft should be restored"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::NativeAgent,
                "a restored draft should drop an uninstalled agent"
            );
            assert_eq!(
                panel.selected_agent,
                Agent::NativeAgent,
                "the panel should not stay selected on the uninstalled agent"
            );
        });

        let persisted_prompt =
            cx.update(|_window, cx| crate::draft_prompt_store::read(draft_thread_id, cx));
        assert!(
            persisted_prompt.is_some_and(|blocks| !blocks.is_empty()),
            "a restored draft should keep the text the user had typed"
        );
    }

    #[gpui::test(iterations = 25)]
    async fn test_select_agent_action_updates_visible_draft(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        });

        cx.dispatch_action(SelectAgent {
            agent: "my-configured-agent".to_string(),
        });
        cx.run_until_parked();

        let expected_agent = Agent::Custom {
            id: "my-configured-agent".into(),
        };

        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_eq!(panel.selected_agent, expected_agent);
            assert_eq!(*draft.read(cx).agent_key(), expected_agent);
        });

        let kvp = cx.update(|_, cx| KeyValueStore::global(cx));
        assert_eq!(
            read_global_last_used_agent(&kvp),
            Some(expected_agent),
            "the selection should be persisted as the global last-used agent"
        );
    }

    #[gpui::test]
    async fn test_workspaces_maintain_independent_agent_selection(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project_a = Project::test(fs.clone(), [], cx).await;
        let project_b = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let agent_a = Agent::Custom {
            id: "agent-alpha".into(),
        };
        let agent_b = Agent::Custom {
            id: "agent-beta".into(),
        };
        cx.update(|_window, cx| {
            install_custom_agent("agent-alpha", cx);
            install_custom_agent("agent-beta", cx);
        });

        // Set up workspace A with agent_a
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = agent_a.clone();
        });

        // Set up workspace B with agent_b
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel_b.update(cx, |panel, _cx| {
            panel.selected_agent = agent_b.clone();
        });

        // Serialize both panels
        panel_a.update(cx, |panel, cx| panel.serialize(cx));
        panel_b.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        // Load fresh panels from serialized state and verify independence
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_a = AgentPanel::load(workspace_a.downgrade(), async_cx)
            .await
            .expect("panel A load should succeed");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_b = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel B load should succeed");
        cx.run_until_parked();

        loaded_a.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_a,
                "workspace A should restore agent-alpha, not agent-beta"
            );
        });

        loaded_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_b,
                "workspace B should restore agent-beta, not agent-alpha"
            );
        });
    }

    #[gpui::test]
    async fn test_new_thread_uses_workspace_selected_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Set selected_agent to a custom agent
        panel.update(cx, |panel, _cx| {
            panel.selected_agent = custom_agent.clone();
        });

        // Call new_thread, which internally calls external_thread(None, ...)
        // This resolves the agent from self.selected_agent
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "selected_agent should remain the custom agent after new_thread"
            );
            assert!(
                panel.active_conversation_view().is_some(),
                "a thread should have been created"
            );
        });
    }

    #[gpui::test]
    async fn test_draft_replaced_when_selected_agent_changes(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft with the default NativeAgent.
        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });

        let first_draft_id = panel.read_with(cx, |panel, cx| {
            assert!(panel.draft_thread.is_some());
            assert_eq!(panel.selected_agent, Agent::NativeAgent);
            let draft = panel.draft_thread.as_ref().unwrap();
            assert_eq!(*draft.read(cx).agent_key(), Agent::NativeAgent);
            draft.entity_id()
        });

        // Switch selected_agent to a custom agent, then activate_draft again.
        // The stale NativeAgent draft should be replaced.
        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = custom_agent.clone();
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });

        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_ne!(
                draft.entity_id(),
                first_draft_id,
                "a new draft should have been created"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                custom_agent,
                "the new draft should use the custom agent"
            );
        });

        // Calling activate_draft again with the same agent should return the
        // cached draft (no replacement).
        let second_draft_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().entity_id(),
                second_draft_id,
                "draft should be reused when the agent has not changed"
            );
        });
    }

    #[gpui::test]
    async fn test_activate_draft_preserves_typed_content(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft using the Stub agent, which connects synchronously.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        let initial_draft_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });
        let initial_thread_id =
            panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());

        // Type some text into the draft editor.
        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Don't lose me!", window, cx);
        });

        // Press cmd-n on a typed draft — the draft is parked into
        // `retained_threads` so the user can return to it from the
        // sidebar, and a fresh, *empty* ephemeral draft becomes active.
        // The parked draft retains the prompt; the new one is a blank
        // slate.
        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&initial_thread_id),
                "typed draft should have been parked into retained_threads"
            );
            let active_draft_id = panel.draft_thread.as_ref().unwrap().entity_id();
            assert_ne!(
                active_draft_id, initial_draft_id,
                "cmd-n should produce a fresh ephemeral draft"
            );
        });

        // The parked draft still holds the typed prompt.
        let parked_text = panel.read_with(cx, |panel, cx| panel.editor_text(initial_thread_id, cx));
        assert_eq!(
            parked_text.as_deref(),
            Some("Don't lose me!"),
            "parked draft should retain the typed prompt"
        );

        // The new active draft starts empty — no carry-over.
        let active_thread_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
        let active_text = panel.read_with(cx, |panel, cx| panel.editor_text(active_thread_id, cx));
        assert_eq!(
            active_text, None,
            "fresh ephemeral draft should start empty, not carry the parked draft's prompt"
        );
    }

    /// When the user is viewing a *parked* draft (selected from the
    /// sidebar) and presses `+`, the panel should just focus the
    /// ephemeral new-draft slot — not park it and create yet another
    /// empty draft. `+` is "go to my new-thread slot", not "reset state".
    #[gpui::test]
    async fn test_plus_with_parked_draft_active_focuses_ephemeral(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Open an initial draft, type into it, then press `+` to park it
        // and create a fresh ephemeral. The fresh ephemeral is what we'll
        // expect to refocus later.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let parked_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "parked draft prompt", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        let ephemeral_thread_id = crate::test_support::active_thread_id(&panel, cx);
        let ephemeral_entity_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });
        assert_ne!(
            ephemeral_thread_id, parked_thread_id,
            "sanity: parking should have produced a fresh ephemeral draft"
        );

        // Activate the parked draft (simulates clicking it in the sidebar).
        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                parked_thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            crate::test_support::active_thread_id(&panel, cx),
            parked_thread_id,
            "sanity: parked draft should be the active view after load_agent_thread"
        );
        // The parked draft has content, so it was NOT reclaimed as
        // ephemeral. The previous ephemeral draft should still be in
        // the draft_thread slot.
        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().entity_id(),
                ephemeral_entity_id,
                "ephemeral draft slot should still hold the fresh draft"
            );
        });

        // Now press `+`. The ephemeral draft should become the active
        // view since it matches the selected agent.
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.active_thread_id(cx),
                Some(ephemeral_thread_id),
                "`+` should have switched back to the existing ephemeral draft"
            );
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().entity_id(),
                ephemeral_entity_id,
                "`+` should not have replaced the ephemeral draft"
            );
            assert!(
                panel.retained_threads.contains_key(&parked_thread_id),
                "parked draft should remain in `retained_threads`"
            );
        });
    }

    /// When viewing a parked draft (agent A) and selecting a different
    /// agent (B) from the dropdown menu, the panel should create a fresh
    /// draft for agent B — not reuse the existing ephemeral draft that
    /// was bound to agent A.
    #[gpui::test]
    async fn test_new_external_agent_replaces_mismatched_ephemeral_draft(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft with Stub agent, type into it, then press `+`
        // to park it — this also creates a fresh ephemeral draft (Stub).
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let parked_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "parked prompt", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        let ephemeral_thread_id = crate::test_support::active_thread_id(&panel, cx);
        assert_ne!(ephemeral_thread_id, parked_thread_id);
        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().read(cx).agent_key(),
                &Agent::Stub,
                "ephemeral draft should be Stub agent"
            );
        });

        // Navigate back to the parked draft (simulates sidebar click).
        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                parked_thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            crate::test_support::active_thread_id(&panel, cx),
            parked_thread_id,
        );

        // Now switch to NativeAgent (simulates selecting a different
        // agent from the toolbar dropdown). This should NOT reuse the
        // Stub ephemeral draft — it should replace it with one bound to
        // NativeAgent.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::NativeAgent;
            panel.activate_new_thread(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_eq!(
                draft.read(cx).agent_key(),
                &Agent::NativeAgent,
                "ephemeral draft should be bound to NativeAgent, not Stub"
            );
            let active_id = panel.active_thread_id(cx).unwrap();
            assert_ne!(
                active_id, ephemeral_thread_id,
                "old Stub ephemeral draft should have been replaced"
            );
            assert!(
                panel.retained_threads.contains_key(&parked_thread_id),
                "parked draft should still be in retained_threads"
            );
        });
    }

    #[gpui::test]
    async fn test_typed_draft_is_parked_when_switching_agents(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft with a custom stub server that connects synchronously.
        panel.update_in(cx, |panel, window, cx| {
            panel.open_draft_with_server(
                Rc::new(StubAgentServer::new(StubAgentConnection::new())),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let initial_draft_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });
        let initial_thread_id =
            panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());

        // Type text into the first draft's editor.
        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("saved prompt", window, cx);
        });

        // Switch to a different agent. The typed draft should be parked
        // into `retained_threads` (keeping the user's prompt accessible
        // from the sidebar) and a fresh empty draft on the new agent
        // should become active.
        cx.dispatch_action(NewExternalAgentThread {
            agent: Agent::Stub.id(),
        });
        cx.run_until_parked();

        // A new draft should have been created for the Stub agent.
        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_ne!(
                draft.entity_id(),
                initial_draft_id,
                "a new draft should have been created for the new agent"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::Stub,
                "new draft should use the new agent"
            );
            assert!(
                panel.retained_threads.contains_key(&initial_thread_id),
                "typed draft should have been parked into retained_threads"
            );
        });

        // The parked draft retains the prompt.
        let parked_text = panel.read_with(cx, |panel, cx| panel.editor_text(initial_thread_id, cx));
        assert_eq!(
            parked_text.as_deref(),
            Some("saved prompt"),
            "parked draft should retain the user's prompt"
        );

        // The new draft on the new agent starts empty.
        let active_thread_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
        let active_text = panel.read_with(cx, |panel, cx| panel.editor_text(active_thread_id, cx));
        assert_eq!(
            active_text, None,
            "new draft on the new agent should start empty, not carry the parked draft's prompt"
        );
    }

    #[gpui::test]
    async fn test_rollback_all_succeed_returns_ok(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let path_a = PathBuf::from("/worktrees/branch/project_a");
        let path_b = PathBuf::from("/worktrees/branch/project_b");

        let (sender_a, receiver_a) = futures::channel::oneshot::channel::<Result<()>>();
        let (sender_b, receiver_b) = futures::channel::oneshot::channel::<Result<()>>();
        sender_a.send(Ok(())).unwrap();
        sender_b.send(Ok(())).unwrap();

        let creation_infos = vec![
            (repository.clone(), path_a.clone(), receiver_a),
            (repository.clone(), path_b.clone(), receiver_b),
        ];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        let paths = result.expect("all succeed should return Ok");
        assert_eq!(paths, vec![path_a, path_b]);
    }

    #[gpui::test]
    async fn test_rollback_on_failure_attempts_all_worktrees(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        // Actually create a worktree so it exists in FakeFs for rollback to find.
        let success_path = PathBuf::from("/worktrees/branch/project");
        cx.update(|cx| {
            repository.update(cx, |repo, _| {
                repo.create_worktree(
                    git::repository::CreateWorktreeTarget::NewBranch {
                        branch_name: "branch".to_string(),
                        base_sha: None,
                    },
                    success_path.clone(),
                )
            })
        })
        .await
        .unwrap()
        .unwrap();
        cx.executor().run_until_parked();

        // Verify the worktree directory exists before rollback.
        assert!(
            fs.is_dir(&success_path).await,
            "worktree directory should exist before rollback"
        );

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        // Build creation_infos: one success, one failure.
        let failed_path = PathBuf::from("/worktrees/branch/failed_project");

        let (sender_ok, receiver_ok) = futures::channel::oneshot::channel::<Result<()>>();
        let (sender_err, receiver_err) = futures::channel::oneshot::channel::<Result<()>>();
        sender_ok.send(Ok(())).unwrap();
        sender_err
            .send(Err(anyhow!("branch already exists")))
            .unwrap();

        let creation_infos = vec![
            (repository.clone(), success_path.clone(), receiver_ok),
            (repository.clone(), failed_path.clone(), receiver_err),
        ];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_err(),
            "should return error when any creation fails"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("branch already exists"),
            "error should mention the original failure: {err_msg}"
        );

        // The successful worktree should have been rolled back by git.
        cx.executor().run_until_parked();
        assert!(
            !fs.is_dir(&success_path).await,
            "successful worktree directory should be removed by rollback"
        );
    }

    #[gpui::test]
    async fn test_rollback_on_canceled_receiver(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let path = PathBuf::from("/worktrees/branch/project");

        // Drop the sender to simulate a canceled receiver.
        let (_sender, receiver) = futures::channel::oneshot::channel::<Result<()>>();
        drop(_sender);

        let creation_infos = vec![(repository.clone(), path.clone(), receiver)];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_err(),
            "should return error when receiver is canceled"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("canceled"),
            "error should mention cancellation: {err_msg}"
        );
    }

    #[gpui::test]
    async fn test_rollback_cleans_up_orphan_directories(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        // Simulate the orphan state: create_dir_all was called but git
        // worktree add failed, leaving a directory with leftover files.
        let orphan_path = PathBuf::from("/worktrees/branch/orphan_project");
        fs.insert_tree(
            "/worktrees/branch/orphan_project",
            json!({ "leftover.txt": "junk" }),
        )
        .await;

        assert!(
            fs.is_dir(&orphan_path).await,
            "orphan dir should exist before rollback"
        );

        let (sender, receiver) = futures::channel::oneshot::channel::<Result<()>>();
        sender.send(Err(anyhow!("hook failed"))).unwrap();

        let creation_infos = vec![(repository.clone(), orphan_path.clone(), receiver)];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        cx.executor().run_until_parked();

        assert!(result.is_err());
        assert!(
            !fs.is_dir(&orphan_path).await,
            "orphan worktree directory should be removed by filesystem cleanup"
        );
    }

    #[gpui::test]
    async fn test_selected_agent_syncs_when_navigating_between_threads(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let stub_agent = Agent::Custom { id: "Test".into() };

        // Open thread A and send a message so it is retained.
        let connection_a = StubAgentConnection::new();
        connection_a.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("response a".into()),
        )]);
        open_thread_with_connection(&panel, connection_a, &mut cx);
        let _session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);
        send_message(&panel, &mut cx);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.selected_agent, stub_agent);
        });

        // Open thread B with a different agent — thread A goes to retained.
        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };
        let connection_b = StubAgentConnection::new()
            .with_agent_id("my-custom-agent".into())
            .with_telemetry_id("my-custom-agent".into());
        connection_b.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("response b".into()),
        )]);
        open_thread_with_custom_connection(&panel, connection_b, &mut cx);
        send_message(&panel, &mut cx);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "selected_agent should have changed to the custom agent"
            );
        });

        // Navigate back to thread A via load_agent_thread.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                stub_agent.clone(),
                thread_id_a,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, stub_agent,
                "selected_agent should sync back to thread A's agent"
            );
        });
    }

    #[gpui::test]
    async fn test_classify_worktrees_skips_non_git_root_with_nested_repo(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/repo_a",
            json!({
                ".git": {},
                "src": { "main.rs": "" }
            }),
        )
        .await;
        fs.insert_tree(
            "/repo_b",
            json!({
                ".git": {},
                "src": { "lib.rs": "" }
            }),
        )
        .await;
        // `plain_dir` is NOT a git repo, but contains a nested git repo.
        fs.insert_tree(
            "/plain_dir",
            json!({
                "nested_repo": {
                    ".git": {},
                    "src": { "lib.rs": "" }
                }
            }),
        )
        .await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/repo_a"),
                Path::new("/repo_b"),
                Path::new("/plain_dir"),
            ],
            cx,
        )
        .await;

        // Let the worktree scanner discover all `.git` directories.
        cx.executor().run_until_parked();

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let (git_repos, non_git_paths) =
                git_ui_core::worktree_service::classify_worktrees(panel.project.read(cx), cx);

            let git_work_dirs: Vec<PathBuf> = git_repos
                .iter()
                .map(|repo| repo.read(cx).work_directory_abs_path.to_path_buf())
                .collect();

            assert_eq!(
                git_repos.len(),
                2,
                "only repo_a and repo_b should be classified as git repos, \
                 but got: {git_work_dirs:?}"
            );
            assert!(
                git_work_dirs.contains(&PathBuf::from("/repo_a")),
                "repo_a should be in git_repos: {git_work_dirs:?}"
            );
            assert!(
                git_work_dirs.contains(&PathBuf::from("/repo_b")),
                "repo_b should be in git_repos: {git_work_dirs:?}"
            );

            assert_eq!(
                non_git_paths,
                vec![PathBuf::from("/plain_dir")],
                "plain_dir should be classified as a non-git path \
                 (not matched to nested_repo inside it)"
            );
        });
    }
    #[gpui::test]
    async fn test_vim_search_does_not_steal_focus_from_agent_panel(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            vim::init(cx);
            search::init(cx);

            // Enable vim mode
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |s| s.vim_mode = Some(true));
            });

            // Load vim keybindings
            let mut vim_key_bindings =
                settings::KeymapFile::load_asset_allow_partial_failure("keymaps/vim.json", cx)
                    .unwrap();
            for key_binding in &mut vim_key_bindings {
                key_binding.set_meta(settings::KeybindSource::Vim.meta());
            }
            cx.bind_keys(vim_key_bindings);
        });

        // Create a project with a file so we have a buffer in the center pane.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "hello world" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        // Open a file in the center pane.
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![PathBuf::from("/project/file.txt")],
                    workspace::OpenOptions::default(),
                    None,
                    window,
                    cx,
                )
            })
            .await;
        cx.run_until_parked();

        // Add a BufferSearchBar to the center pane's toolbar, as a real
        // workspace would have.
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    let search_bar = cx.new(|cx| search::BufferSearchBar::new(None, window, cx));
                    toolbar.add_item(search_bar, window, cx);
                });
            });
        });

        // Create the agent panel and add it to the workspace.
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Open a thread so the panel has an active editor.
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

        // Focus the agent panel.
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        // Verify the agent panel has focus.
        workspace.update_in(&mut cx, |_, window, cx| {
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Agent panel should be focused before pressing '/'"
            );
        });

        // Press '/' — the vim search keybinding.
        cx.simulate_keystrokes("/");

        // Focus should remain on the agent panel.
        workspace.update_in(&mut cx, |_, window, cx| {
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Focus should remain on the agent panel after pressing '/'"
            );
        });
    }

    /// Connection that tracks closed sessions and detects prompts against
    /// sessions that no longer exist, used to reproduce session disassociation.
    #[derive(Clone, Default)]
    struct DisassociationTrackingConnection {
        next_session_number: Arc<Mutex<usize>>,
        sessions: Arc<Mutex<HashSet<acp_v2::SessionId>>>,
        closed_sessions: Arc<Mutex<Vec<acp_v2::SessionId>>>,
        missing_prompt_sessions: Arc<Mutex<Vec<acp_v2::SessionId>>>,
    }

    impl DisassociationTrackingConnection {
        fn new() -> Self {
            Self::default()
        }

        fn create_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Entity<AcpThread> {
            self.sessions.lock().insert(session_id.clone());

            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            cx.new(|cx| {
                AcpThread::new(
                    None,
                    title,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            })
        }
    }

    impl AgentConnection for DisassociationTrackingConnection {
        fn agent_id(&self) -> AgentId {
            agent::ZED_AGENT_ID.clone()
        }

        fn telemetry_id(&self) -> SharedString {
            "disassociation-tracking-test".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let session_id = {
                let mut next_session_number = self.next_session_number.lock();
                let session_id = acp_v2::SessionId::new(format!(
                    "disassociation-tracking-session-{}",
                    *next_session_number
                ));
                *next_session_number += 1;
                session_id
            };
            let thread = self.create_session(session_id, project, work_dirs, None, cx);
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let thread = self.create_session(session_id, project, work_dirs, title, cx);
            thread.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                            "Restored user message".into(),
                        )),
                        cx,
                    )
                    .expect("restored user message should be applied");
                thread
                    .handle_session_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            "Restored assistant message".into(),
                        )),
                        cx,
                    )
                    .expect("restored assistant message should be applied");
            });
            Task::ready(Ok(thread))
        }

        fn supports_close_session(&self) -> bool {
            true
        }

        fn close_session(
            self: Rc<Self>,
            session_id: &acp_v2::SessionId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            self.sessions.lock().remove(session_id);
            self.closed_sessions.lock().push(session_id.clone());
            Task::ready(Ok(()))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<Result<acp::PromptResponse>> {
            let session_id = params.session_id;
            if !self.sessions.lock().contains(&session_id) {
                self.missing_prompt_sessions.lock().push(session_id);
                return Task::ready(Err(anyhow!("Session not found")));
            }

            Task::ready(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    async fn setup_workspace_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        (workspace, panel, cx)
    }

    /// Reproduces the retained-thread reset race:
    ///
    /// 1. Thread A is active and Connected.
    /// 2. User switches to thread B → A goes to retained_threads.
    /// 3. A thread_error is set on retained A's thread view.
    /// 4. AgentServersUpdated fires → retained A's handle_agent_servers_updated
    ///    sees has_thread_error=true → calls reset() → close_all_sessions →
    ///    session X removed, state = Loading.
    /// 5. User reopens thread X via open_thread → load_agent_thread checks
    ///    retained A's has_session → returns false (state is Loading) →
    ///    creates new ConversationView C.
    /// 6. Both A's reload task and C's load task complete → both call
    ///    load_session(X) → both get Connected with session X.
    /// 7. A is eventually cleaned up → on_release → close_all_sessions →
    ///    removes session X.
    /// 8. C sends → "Session not found".
    #[gpui::test]
    async fn test_retained_thread_reset_race_disassociates_session(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.run_until_parked();

        let connection = DisassociationTrackingConnection::new();
        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(connection.clone())),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        // Step 1: Open thread A and send a message.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let _thread_id_a = active_thread_id(&panel, &cx);

        // Step 2: Open thread B → A goes to retained_threads.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        // Confirm A is retained.
        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&_thread_id_a),
                "thread A should be in retained_threads after switching to B"
            );
        });

        // Step 3: Set a thread_error on retained A's active thread view.
        // This simulates an API error that occurred before the user switched
        // away, or a transient failure.
        let retained_conversation_a = panel.read_with(&cx, |panel, _cx| {
            panel
                .retained_threads
                .get(&_thread_id_a)
                .expect("thread A should be retained")
                .clone()
        });
        retained_conversation_a.update(&mut cx, |conversation, cx| {
            if let Some(thread_view) = conversation.active_thread() {
                thread_view.update(cx, |view, cx| {
                    view.handle_thread_error(
                        crate::conversation_view::ThreadError::Other {
                            message: "simulated error".into(),
                            acp_error_code: None,
                        },
                        cx,
                    );
                });
            }
        });

        // Confirm the thread error is set.
        retained_conversation_a.read_with(&cx, |conversation, cx| {
            let connected = conversation.as_connected().expect("should be connected");
            assert!(
                connected.has_thread_error(cx),
                "retained A should have a thread error"
            );
        });

        // Step 4: Emit AgentServersUpdated → retained A's
        // handle_agent_servers_updated sees has_thread_error=true,
        // calls reset(), which closes session X and sets state=Loading.
        //
        // Critically, we do NOT call run_until_parked between the emit
        // and open_thread. The emit's synchronous effects (event delivery
        // → reset() → close_all_sessions → state=Loading) happen during
        // the update's flush_effects. But the async reload task spawned
        // by initial_state has NOT been polled yet.
        panel.update(&mut cx, |panel, cx| {
            panel.project.update(cx, |project, cx| {
                project
                    .agent_server_store()
                    .update(cx, |_store, cx| cx.emit(project::AgentServersUpdated));
            });
        });
        // After this update returns, the retained ConversationView is in
        // Loading state (reset ran synchronously), but its async reload
        // task hasn't executed yet.

        // Step 5: Immediately open thread X via open_thread, BEFORE
        // the retained view's async reload completes. load_agent_thread
        // checks retained A's has_session → returns false (state is
        // Loading) → creates a NEW ConversationView C for session X.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_thread(session_id_a.clone(), None, None, window, cx);
        });

        // NOW settle everything: both async tasks (A's reload and C's load)
        // complete, both register session X.
        cx.run_until_parked();

        // Verify session A is the active session via C.
        panel.read_with(&cx, |panel, cx| {
            let active_session = panel
                .active_agent_thread(cx)
                .map(|t| t.read(cx).session_id().clone());
            assert_eq!(
                active_session,
                Some(session_id_a.clone()),
                "session A should be the active session after open_thread"
            );
        });

        // Step 6: Force the retained ConversationView A to be dropped
        // while the active view (C) still has the same session.
        // We can't use remove_thread because C shares the same ThreadId
        // and remove_thread would kill the active view too. Instead,
        // directly remove from retained_threads and drop the handle
        // so on_release → close_all_sessions fires only on A.
        drop(retained_conversation_a);
        panel.update(&mut cx, |panel, _cx| {
            panel.remove_retained_thread(&_thread_id_a);
        });
        cx.run_until_parked();

        // The key assertion: sending messages on the ACTIVE view (C)
        // must succeed. If the session was disassociated by A's cleanup,
        // this will fail with "Session not found".
        send_message(&panel, &mut cx);
        send_message(&panel, &mut cx);

        let missing = connection.missing_prompt_sessions.lock().clone();
        assert!(
            missing.is_empty(),
            "session should not be disassociated after retained thread reset race, \
             got missing prompt sessions: {:?}",
            missing
        );

        panel.read_with(&cx, |panel, cx| {
            let active_view = panel
                .active_conversation_view()
                .expect("conversation should remain open");
            let connected = active_view
                .read(cx)
                .as_connected()
                .expect("conversation should be connected");
            assert!(
                !connected.has_thread_error(cx),
                "conversation should not have a thread error"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_preserves_external_source_prompt_review(
        cx: &mut TestAppContext,
    ) {
        let (source, destination, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;
        let _connection = set_stub_agent_connection(StubAgentConnection::new());

        let source_panel = source.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let text = "Review this line.\n".repeat(500);
        let prompt = ExternalSourcePrompt::new(&text).expect("non-empty prompt");

        source_panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.new_agent_thread_with_external_source_prompt(Some(prompt), window, cx);
        });
        cx.run_until_parked();

        let edited_text = format!("{text}My additional instructions.");
        let source_view =
            source_panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());

        source_view.update_in(cx, |view, window, cx| {
            assert!(view.external_source_prompt_needs_review);
            view.show_external_source_prompt_warning = false;
            view.message_editor.update(cx, |editor, cx| {
                editor.set_text(&edited_text, window, cx);
            });
        });

        let destination_panel = destination.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        destination_panel.update_in(cx, |panel, window, cx| {
            assert!(panel.initialize_from_source_workspace_if_needed(
                source.downgrade(),
                window,
                cx
            ));
        });
        cx.run_until_parked();

        let transferred =
            destination_panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());

        transferred.update_in(cx, |view, window, cx| {
            assert_eq!(view.message_editor.read(cx).text(cx), edited_text);
            assert!(view.show_external_source_prompt_warning);
            assert!(view.external_source_prompt_needs_review);
            view.send(window, cx);
        });
        cx.run_until_parked();

        transferred.read_with(cx, |view, cx| {
            assert!(view.thread.read(cx).entries().is_empty());
            assert_eq!(view.message_editor.read(cx).text(cx), edited_text);
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_transfers_draft_to_fresh_panel(cx: &mut TestAppContext) {
        let (workspace_a, workspace_b, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;
        cx.update(|_window, cx| {
            install_custom_agent(
                StubAgentServer::default_response().agent_id().0.as_ref(),
                cx,
            )
        });

        // Set up panel_a with an active thread and type draft text.
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view_a =
            panel_a.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let editor_a = thread_view_a.read_with(cx, |view, _cx| view.message_editor.clone());
        editor_a.update_in(cx, |editor, window, cx| {
            editor.set_text("Draft from workspace A", window, cx);
        });

        // Set up panel_b on workspace_b — starts as a fresh, empty panel.
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        // Initializing panel_b from workspace_a should transfer the draft,
        // even if panel_b already has an auto-created empty draft thread
        // (which set_active creates during add_panel).
        let transferred = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            transferred,
            "fresh destination panel should accept source content"
        );

        // Verify the panel was initialized: the base_view should now be an
        // AgentThread (not Uninitialized) and a draft_thread should be set.
        // We can't check the message editor text directly because the thread
        // needs a connected server session (not available in unit tests without
        // a stub server). The `transferred == true` return already proves that
        // source_panel_initialization read the content successfully.
        panel_b.read_with(cx, |panel, _cx| {
            assert!(
                panel.active_conversation_view().is_some(),
                "panel_b should have a conversation view after initialization"
            );
            assert!(
                panel.draft_thread.is_some(),
                "panel_b should have a draft_thread set after initialization"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_inherits_agent_without_draft_content(
        cx: &mut TestAppContext,
    ) {
        let (workspace_a, workspace_b, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;

        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Stub;
        });

        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let initialized = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            initialized,
            "fresh destination panel should inherit the source agent"
        );

        panel_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Stub,
                "destination panel should inherit the source panel's selected agent"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "agent-only initialization should not create a draft thread"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_retargets_empty_destination_draft_agent(
        cx: &mut TestAppContext,
    ) {
        let (workspace_a, workspace_b, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;

        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Stub;
        });

        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel_b.update_in(cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });

        let original_draft = panel_b.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::NativeAgent,
                "destination draft should start on the default agent"
            );
            draft.entity_id()
        });

        let initialized = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            initialized,
            "fresh destination draft should inherit the source agent"
        );

        panel_b.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_ne!(
                draft.entity_id(),
                original_draft,
                "empty destination draft should be replaced when the inherited agent differs"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::Stub,
                "empty destination draft should be rebound to the inherited agent"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_does_not_overwrite_existing_content(
        cx: &mut TestAppContext,
    ) {
        let (workspace_a, workspace_b, mut cx) = setup_workspaces(cx).await;
        let cx = &mut cx;

        // Set up panel_a with draft text.
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view_a =
            panel_a.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let editor_a = thread_view_a.read_with(cx, |view, _cx| view.message_editor.clone());
        editor_a.update_in(cx, |editor, window, cx| {
            editor.set_text("Draft from workspace A", window, cx);
        });

        // Set up panel_b with its OWN content — this is a non-fresh panel.
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        panel_b.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view_b =
            panel_b.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let editor_b = thread_view_b.read_with(cx, |view, _cx| view.message_editor.clone());
        editor_b.update_in(cx, |editor, window, cx| {
            editor.set_text("Existing work in workspace B", window, cx);
        });

        // Attempting to initialize panel_b from workspace_a should be rejected
        // because panel_b already has meaningful content.
        let transferred = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            !transferred,
            "destination panel with existing content should not be overwritten"
        );

        // Verify panel_b still has its original content.
        panel_b.read_with(cx, |panel, cx| {
            let thread_view = panel
                .active_thread_view(cx)
                .expect("panel_b should still have its thread view");
            let text = thread_view.read(cx).message_editor.read(cx).text(cx);
            assert_eq!(
                text, "Existing work in workspace B",
                "destination panel's content should be preserved"
            );
        });
    }

    #[gpui::test]
    async fn test_create_thread_with_options_retains_thread_and_restores_agent(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());

        // Baseline: panel's selected_agent is the stub.
        panel.update(&mut cx, |panel, _cx| {
            panel.selected_agent = Agent::Stub;
        });

        // Case 1: no agent override. The new thread should land in
        // `retained_threads` and `selected_agent` should be unchanged.
        let no_override_id = panel.update_in(&mut cx, |panel, window, cx| {
            panel.create_thread_with_options(
                CreateThreadOptions::default(),
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&no_override_id),
                "thread created via create_thread_with_options should be retained"
            );
            assert_eq!(
                panel.selected_agent,
                Agent::Stub,
                "selected_agent should be unchanged when no agent override is requested"
            );
        });

        // Case 2: an explicit agent override that differs from the panel's
        // selection. `create_agent_thread_inner` updates `selected_agent` as a
        // side effect; `create_thread_with_options` must restore it so the
        // user's last-used agent isn't silently flipped by an agent-initiated
        // call.
        let override_agent = Agent::Custom {
            id: "override-agent".into(),
        };
        let override_id = panel.update_in(&mut cx, |panel, window, cx| {
            panel.create_thread_with_options(
                CreateThreadOptions {
                    agent: Some(override_agent.clone()),
                    ..CreateThreadOptions::default()
                },
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&override_id),
                "thread created with an agent override should also be retained"
            );
            assert_ne!(
                no_override_id, override_id,
                "each call should produce a distinct ThreadId"
            );
            assert_eq!(
                panel.selected_agent,
                Agent::Stub,
                "selected_agent should be restored to the original after an agent override"
            );
        });
    }

    #[gpui::test]
    async fn test_threads_manage_the_threads_they_created(cx: &mut TestAppContext) {
        use agent::{ManagedThreadStatus, SiblingThreadHost as _};

        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new();

        let open_thread = |cx: &mut VisualTestContext| {
            let thread_id = panel.update_in(cx, |panel, window, cx| {
                // Later threads for the same agent reuse this connection.
                let thread = panel.create_agent_thread_with_server(
                    Agent::Stub,
                    Some(Rc::new(crate::test_support::StubAgentServer::new(
                        connection.clone(),
                    ))),
                    None,
                    None,
                    None,
                    None,
                    None,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                let thread_id = thread.conversation_view.read(cx).thread_id;
                panel.insert_retained_thread(thread_id, thread.conversation_view, cx);
                thread_id
            });
            cx.run_until_parked();
            thread_id
        };
        let session = |thread_id: ThreadId, cx: &VisualTestContext| {
            panel.read_with(cx, |panel, cx| {
                let view = panel.retained_threads[&thread_id].read(cx);
                let thread = view.root_thread(cx).expect("connected thread");
                thread.read(cx).session_id().clone()
            })
        };

        let creator_id = open_thread(&mut cx);
        let unrelated_id = open_thread(&mut cx);
        let creator = session(creator_id, &cx);
        let host = panel.update_in(&mut cx, |_, window, cx| {
            Rc::new(AgentPanelSiblingHost::new(
                cx.weak_entity(),
                window.window_handle(),
            ))
        });

        panel.update(&mut cx, |panel, _| panel.selected_agent = Agent::Stub);
        let created = host
            .create_sibling_thread(
                Some(creator.clone()),
                agent::SiblingThreadRequest {
                    title: "Child".into(),
                    prompt: "Do the work".into(),
                    agent_id: None,
                    model: None,
                    project_folders: Vec::new(),
                    use_new_worktree: false,
                    worktree_name: None,
                    base_ref: None,
                },
                &mut cx.to_async(),
            )
            .await
            .expect("create thread");
        cx.run_until_parked();
        let child_key = created.thread_id;
        let child_id = panel.read_with(&cx, |panel, _| {
            *panel
                .retained_threads
                .keys()
                .find(|id| id.to_key_string() == child_key)
                .expect("the child is retained")
        });
        let child = session(child_id, &cx);

        let threads = TestAppContext::update(&mut cx, |cx| host.list_threads(&creator, cx))
            .expect("list threads");
        assert_eq!(
            threads
                .iter()
                .map(|thread| (thread.thread_id.clone(), thread.is_current))
                .collect::<Vec<_>>(),
            [
                (creator_id.to_key_string(), true),
                (child_key.clone(), false)
            ],
            "unrelated threads must stay hidden"
        );
        assert_eq!(
            threads[1].creator_thread_id,
            Some(creator_id.to_key_string())
        );

        let read_child = |cx: &mut VisualTestContext| {
            TestAppContext::update(cx, |cx| host.read_thread(&creator, &child_key, false, cx))
                .expect("read thread")
        };
        let report = read_child(&mut cx);
        assert_eq!(
            report.thread.status,
            ManagedThreadStatus::Running,
            "{report:?}"
        );

        TestAppContext::update(&mut cx, |cx| {
            host.send_message_to_thread(&creator, &child_key, "One more thing".into(), cx)
        })
        .await
        .expect("queue a message");
        cx.run_until_parked();
        TestAppContext::update(&mut cx, |cx| {
            connection.send_update(
                child.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("First".into())),
                cx,
            )
        });
        assert_eq!(
            read_child(&mut cx).last_response.as_deref(),
            Some("First"),
            "a queued message must not interrupt the running turn"
        );

        connection.end_turn(child.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();
        let child_markdown = panel.read_with(&cx, |panel, cx| {
            let view = panel.retained_threads[&child_id].read(cx);
            let thread = view.root_thread(cx).expect("connected thread");
            thread.read(cx).to_markdown(cx)
        });
        assert!(
            child_markdown.contains("One more thing")
                && child_markdown.contains(&creator_id.to_key_string()),
            "the queued message should be sent with its sender: {child_markdown}"
        );
        TestAppContext::update(&mut cx, |cx| {
            connection.send_update(
                child.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("Second".into())),
                cx,
            )
        });
        connection.end_turn(child.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();
        let report = read_child(&mut cx);
        assert_eq!(report.thread.status, ManagedThreadStatus::Idle);
        assert_eq!(report.last_response.as_deref(), Some("Second"));

        // The child can report back, but can't stop its creator.
        TestAppContext::update(&mut cx, |cx| {
            host.send_message_to_thread(&child, &creator_id.to_key_string(), "Done".into(), cx)
        })
        .await
        .expect("message the creator");
        cx.run_until_parked();
        assert!(
            TestAppContext::update(&mut cx, |cx| host.cancel_thread(
                &child,
                &creator_id.to_key_string(),
                cx
            ))
            .is_err()
        );
        connection.end_turn(creator.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();

        let unrelated = session(unrelated_id, &cx);
        for (caller, target) in [
            (&unrelated, child_key.clone()),
            (&creator, unrelated_id.to_key_string()),
        ] {
            let sent = TestAppContext::update(&mut cx, |cx| {
                assert!(host.find_thread(caller, &target, cx).is_err());
                assert!(host.read_thread(caller, &target, false, cx).is_err());
                assert!(host.cancel_thread(caller, &target, cx).is_err());
                host.send_message_to_thread(caller, &target, "hi".into(), cx)
            });
            assert!(sent.await.is_err());
        }
    }

    #[gpui::test]
    async fn test_agents_create_threads_in_other_projects(cx: &mut TestAppContext) {
        use agent::SiblingThreadHost as _;

        init_test(cx);
        let app_state = cx.update(|cx| {
            let app_state = workspace::AppState::test(cx);
            workspace::AppState::set_global(app_state.clone(), cx);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            app_state
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                "/code",
                json!({ "one": { "a.txt": "" }, "two": { "b.txt": "" } }),
            )
            .await;
        let project = Project::test(app_state.fs.clone(), [Path::new("/code/one")], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let shown = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("window");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let panel = shown.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        crate::test_support::open_thread_with_connection(
            &panel,
            StubAgentConnection::new(),
            &mut cx,
        );
        let unregistered = active_session_id(&panel, &cx);
        let creator_id = panel.update_in(&mut cx, |panel, window, cx| {
            let options = CreateThreadOptions {
                agent: Some(Agent::Stub),
                ..Default::default()
            };
            panel.create_thread_with_options(options, AgentThreadSource::AgentPanel, window, cx)
        });
        cx.run_until_parked();
        let creator = cx.update(|_, cx| {
            let view = thread_family::open_view(creator_id, cx).expect("creator");
            let thread = view.read(cx).root_thread(cx).expect("connected");
            thread.read(cx).session_id().clone()
        });
        let host = cx.update(|window, _| {
            AgentPanelSiblingHost::new(panel.downgrade(), window.window_handle())
        });
        let create =
            async |caller: &acp_v2::SessionId, folder: &str, cx: &mut VisualTestContext| {
                let request = agent::SiblingThreadRequest {
                    title: "Child".into(),
                    prompt: "Do the work".into(),
                    agent_id: None,
                    model: None,
                    project_folders: vec![folder.into()],
                    use_new_worktree: false,
                    worktree_name: None,
                    base_ref: None,
                };
                let created = host
                    .create_sibling_thread(Some(caller.clone()), request, &mut cx.to_async())
                    .await;
                cx.run_until_parked();
                created
            };

        for folder in ["two", "/code/missing", "/code/two/b.txt"] {
            create(&creator, folder, &mut cx)
                .await
                .expect_err("not a folder");
        }
        let workspaces = |cx: &VisualTestContext| {
            window
                .read_with(cx, |window, _| {
                    assert_eq!(window.workspace(), &shown, "the shown project stays");
                    window.workspaces().cloned().collect::<Vec<_>>()
                })
                .expect("window")
        };
        assert_eq!(workspaces(&cx).len(), 1);

        for _ in 0..2 {
            create(&creator, "/code/two", &mut cx)
                .await
                .expect("create");
        }
        assert_eq!(workspaces(&cx).len(), 2, "the project is only opened once");
        let children = cx.update(|_, cx| ThreadFamilies::created_by(creator_id, cx));
        assert_eq!(children.len(), 2);
        for (child_id, _) in children {
            let folders = cx.update(|_, cx| {
                let panel = ThreadFamilies::panel_of(child_id, cx).expect("panel");
                let project = panel.read(cx).project().read(cx);
                project
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                    .collect::<Vec<_>>()
            });
            assert_eq!(folders, [PathBuf::from("/code/two")]);
        }

        let error = create(&unregistered, "/code/two", &mut cx)
            .await
            .expect_err("the other project doesn't have this thread's agent");
        assert!(error.to_string().contains("isn't available"), "{error}");
    }

    #[gpui::test]
    async fn test_threads_can_be_controlled_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action};

        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("Test".into());
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id = active_session_id(&panel, &cx);
        TestAppContext::update(&mut cx, |cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("Answer".into())),
                cx,
            )
        });
        connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();
        let id = active_thread_id(&panel, &cx).to_key_string();
        async fn call(action: Action, cx: &mut VisualTestContext) -> Result<serde_json::Value> {
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await
        }

        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        let threads = list["threads"].as_array().expect("threads");
        assert_eq!(threads.len(), 1, "{list}");
        assert_eq!(threads[0]["id"], json!(id));
        assert_eq!(threads[0]["project"], json!("project"));
        assert_eq!(threads[0]["status"], json!("idle"));
        assert_eq!(threads[0]["preview"], json!("Answer"));

        let send = |message_id: &str| Action::SendMessage {
            thread_id: id.clone(),
            message_id: message_id.into(),
            text: "From afar".into(),
            attachments: Vec::new(),
        };
        let read = |known: HashMap<usize, String>| Action::ReadThread {
            thread_id: id.clone(),
            known,
        };
        for _ in 0..2 {
            call(send("first"), &mut cx).await.expect("send");
            cx.run_until_parked();
        }
        let thread = call(read(HashMap::default()), &mut cx).await.expect("read");
        assert_eq!(thread["status"], json!("running"));
        assert_eq!(thread["order"], json!([0, 1, 2]));
        assert_eq!(thread["queued"], json!([]), "sent again, but received once");
        let changed = thread["changed"].as_array().expect("changed");
        assert_eq!(
            changed[1]["entry"],
            json!({ "kind": "agent", "parts": [{ "kind": "text", "text": "Answer" }] })
        );
        assert_eq!(
            changed[2]["entry"],
            json!({ "kind": "user", "text": "From afar", "images": [], "files": [] })
        );

        TestAppContext::update(&mut cx, remote_access::forget_received_messages);
        call(send("first"), &mut cx).await.expect("send");
        cx.run_until_parked();
        let restarted = call(read(HashMap::default()), &mut cx).await.expect("read");
        assert_eq!(restarted["queued"], json!([]), "sent again after a restart");

        let hash = |index: usize| changed[index]["hash"].as_str().expect("hash").to_string();
        let known = HashMap::from_iter([(0, hash(0)), (1, "old".into()), (2, hash(2))]);
        call(send("second"), &mut cx).await.expect("send");
        cx.run_until_parked();
        let thread = call(read(known), &mut cx).await.expect("read");
        assert_eq!(thread["order"], json!([0, 1, 2]));
        assert_eq!(thread["changed"], json!([changed[1]]));
        let queued = thread["queued"].as_array().expect("queued").clone();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["text"], json!("From afar"));
        assert_eq!(queued[0]["is_only_text"], json!(true));

        call(send("third"), &mut cx).await.expect("send");
        cx.run_until_parked();
        let withdraw = || Action::WithdrawQueuedMessage {
            thread_id: id.clone(),
            message_id: queued[0]["id"].as_str().expect("id").to_string(),
        };
        call(withdraw(), &mut cx).await.expect("withdraw");
        let thread = call(read(HashMap::default()), &mut cx).await.expect("read");
        assert_eq!(thread["queued"].as_array().map(Vec::len), Some(1));
        assert_ne!(thread["queued"][0]["id"], queued[0]["id"]);
        assert!(
            call(withdraw(), &mut cx).await.is_err(),
            "already withdrawn"
        );

        call(Action::StopThread(id.clone()), &mut cx)
            .await
            .expect("stop");
        cx.run_until_parked();
        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        assert_eq!(list["threads"][0]["status"], json!("idle"));

        let unknown = Action::ReadThread {
            thread_id: "unknown".into(),
            known: HashMap::default(),
        };
        assert!(call(unknown, &mut cx).await.is_err());

        let archive = |thread_id: &str| Action::ArchiveThread {
            thread_id: thread_id.into(),
            with_sub_threads: false,
        };
        assert!(call(archive("unknown"), &mut cx).await.is_err());
        TestAppContext::update(&mut cx, |cx| {
            cx.set_global(remote_access::ThreadArchiver(|_, _, _| {
                anyhow::bail!("It is still running.")
            }))
        });
        let error = call(archive(&id), &mut cx).await.expect_err("refused");
        assert_eq!(error.to_string(), "It is still running.");

        TestAppContext::update(&mut cx, |cx| {
            cx.set_global(remote_access::ThreadArchiver(|thread_id, _, _| {
                Ok(vec![thread_id])
            }))
        });
        let error = call(archive(&id), &mut cx).await.expect_err("never done");
        assert!(error.to_string().contains("isn't archived yet"), "{error}");

        TestAppContext::update(&mut cx, |cx| {
            cx.set_global(remote_access::ThreadArchiver(|thread_id, _, cx| {
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(Duration::from_secs(5)).await;
                    cx.update(|cx| {
                        ThreadMetadataStore::global(cx)
                            .update(cx, |store, cx| store.archive(thread_id, None, cx))
                    });
                })
                .detach();
                Ok(vec![thread_id])
            }))
        });
        for _ in 0..2 {
            let reply = call(archive(&id), &mut cx)
                .await
                .expect("archive, or notice that it already is");
            assert_eq!(reply, json!({ "archived": [id] }));
        }
        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        assert_eq!(list["threads"], json!([]));
        assert!(call(read(HashMap::default()), &mut cx).await.is_err());
    }

    #[gpui::test]
    async fn test_thread_content_can_be_read_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action, Picture};

        cx.executor().allow_parking();
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new().with_agent_id("Test".into());
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let id = active_thread_id(&panel, &cx).to_key_string();
        let session_id = active_session_id(&panel, &cx);
        let image = acp::ContentBlock::Image(acp::ImageContent::new("YWJj", "image/png"));
        for update in [
            acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new("Hmm".into())),
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("Done".into())),
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(image)),
            acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new("Wait".into())),
            acp::SessionUpdate::ToolCall(acp::ToolCall::new("edit", "Edit a file").content(vec![
                acp::ToolCallContent::Diff(
                    acp::Diff::new("/project/file.txt", "one\nthree\n").old_text("one\ntwo\n"),
                ),
            ])),
            acp::SessionUpdate::ToolCall(
                acp::ToolCall::new("look", "Look something up")
                    .raw_input(json!({ "query": "x" }))
                    .content(vec!["Found it".into()]),
            ),
        ] {
            TestAppContext::update(&mut cx, |cx| {
                connection.send_update(session_id.clone(), update, cx)
            });
        }
        cx.run_until_parked();
        async fn call(action: Action, cx: &mut VisualTestContext) -> serde_json::Value {
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await
                .expect("call")
        }
        async fn draw(picture: Picture, cx: &mut VisualTestContext) -> Result<(String, Vec<u8>)> {
            cx.spawn(async move |mut cx| remote_access::draw(picture, &mut cx).await)
                .await
                .map(|image| (image.mime_type, image.bytes))
        }

        let read = Action::ReadThread {
            thread_id: id.clone(),
            known: HashMap::default(),
        };
        let thread = call(read, &mut cx).await;
        let parts = &thread["changed"][1]["entry"]["parts"];
        let image_id = parts[2]["id"].as_str().expect("image").to_string();
        assert_eq!(
            *parts,
            json!([
                { "kind": "thought", "size": 3 },
                { "kind": "text", "text": "Done" },
                { "kind": "image", "id": image_id },
                { "kind": "thought", "size": 4 },
            ])
        );
        let details = |index: usize| Action::ReadDetails {
            thread_id: id.clone(),
            index,
        };
        assert_eq!(
            call(details(1), &mut cx).await,
            json!({ "thoughts": ["Hmm", "Wait"] })
        );
        let edit = call(details(2), &mut cx).await;
        assert_eq!(edit["details"].as_array().map(Vec::len), Some(1), "{edit}");
        assert_eq!(edit["details"][0]["kind"], json!("diff"));
        let diff = edit["details"][0]["diff"].as_str().expect("diff");
        assert!(diff.contains("\n-two\n+three"), "{diff}");
        assert_eq!(
            call(details(3), &mut cx).await["details"],
            json!([
                { "kind": "input", "text": "{\n  \"query\": \"x\"\n}", "is_cut": false },
                { "kind": "text", "text": "Found it", "is_cut": false },
            ])
        );

        let in_thread = |image_id: &str| Picture::InThread {
            thread_id: id.clone(),
            index: 1,
            image_id: image_id.into(),
        };
        assert_eq!(
            draw(in_thread(&image_id), &mut cx).await.expect("image"),
            ("image/png".into(), b"abc".to_vec())
        );
        assert!(draw(in_thread("other"), &mut cx).await.is_err());
        let diagram = |source: &str| Picture::Diagram {
            source: source.into(),
            is_dark: true,
        };
        let (mime_type, svg) = draw(diagram("graph TD; A-->B"), &mut cx)
            .await
            .expect("diagram");
        assert_eq!(mime_type, "image/svg+xml");
        assert!(String::from_utf8_lossy(&svg).contains("<svg"));
        assert!(draw(diagram("not a diagram"), &mut cx).await.is_err());
    }

    #[gpui::test]
    async fn test_threads_can_be_started_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action};

        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new();
        let _connection = crate::test_support::set_stub_agent_connection(connection.clone());
        panel.update(&mut cx, |panel, _| panel.selected_agent = Agent::Stub);
        async fn call(action: Action, cx: &mut VisualTestContext) -> Result<serde_json::Value> {
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await
        }

        let choices = call(Action::ListNewThreadChoices, &mut cx)
            .await
            .expect("choices");
        let project = &choices["projects"][0];
        assert_eq!(project["selected_agent"], json!("stub"));
        assert!(!project["name"].as_str().expect("name").is_empty());
        let start = |agent: &str| Action::StartThread {
            project: serde_json::from_value(project["target"].clone()).expect("target"),
            agent: agent.into(),
        };
        let first = call(start("stub"), &mut cx).await.expect("start");
        let again = call(start("stub"), &mut cx).await.expect("start");
        assert_eq!(first, again, "an empty thread is used again");
        assert!(call(start("unknown"), &mut cx).await.is_err());

        let thread_id = first["thread"].as_str().expect("thread").to_string();
        let read = || Action::ReadThread {
            thread_id: thread_id.clone(),
            known: HashMap::default(),
        };
        let thread = call(read(), &mut cx).await.expect("read");
        assert_eq!(thread["order"], json!([]));
        call(
            Action::SendMessage {
                thread_id: thread_id.clone(),
                message_id: "started".into(),
                text: "Hello".into(),
                attachments: Vec::new(),
            },
            &mut cx,
        )
        .await
        .expect("send");
        cx.run_until_parked();
        let thread = call(read(), &mut cx).await.expect("read");
        assert_eq!(
            thread["changed"][0]["entry"]["text"],
            json!("Hello"),
            "{thread}"
        );
        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        assert_eq!(list["threads"][0]["id"], json!(thread_id));

        let next = call(start("stub"), &mut cx).await.expect("start");
        assert_ne!(next, first, "a thread with messages is left alone");

        let child_id = next["thread"].as_str().expect("thread").to_string();
        call(
            Action::SendMessage {
                thread_id: child_id.clone(),
                message_id: "child".into(),
                text: "Work".into(),
                attachments: Vec::new(),
            },
            &mut cx,
        )
        .await
        .expect("send");
        cx.run_until_parked();
        let find = |key: &str, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entries()
                    .map(|metadata| metadata.thread_id)
                    .find(|id| id.to_key_string() == key)
                    .expect("saved")
            })
        };
        let (parent, child) = (find(&thread_id, &mut cx), find(&child_id, &mut cx));
        cx.update(|_, cx| ThreadFamilies::set_creator(child, parent, Some("Child".into()), cx));

        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        let creator_in_list = |id: &str| {
            let threads = list["threads"].as_array().expect("threads");
            let thread = threads.iter().find(|thread| thread["id"] == json!(id));
            thread.expect("listed")["creator"].clone()
        };
        assert_eq!(creator_in_list(&child_id), json!(thread_id));
        assert_eq!(creator_in_list(&thread_id), json!(null));

        let shown = call(read(), &mut cx).await.expect("read");
        assert_eq!(shown["created_from"], json!(null));
        assert_eq!(shown["sub_threads"][0]["id"], json!(child_id));
        assert_eq!(shown["sub_threads"][0]["can_open"], json!(true));
        let read_child = || Action::ReadThread {
            thread_id: child_id.clone(),
            known: HashMap::default(),
        };
        let shown = call(read_child(), &mut cx).await.expect("read");
        assert_eq!(shown["created_from"]["id"], json!(thread_id));
        assert_eq!(shown["created_from"]["can_open"], json!(true));
        assert_eq!(shown["sub_threads"], json!([]));

        cx.update(|_, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| store.archive(parent, None, cx))
        });
        let shown = call(read_child(), &mut cx).await.expect("read");
        assert_eq!(
            shown["created_from"]["can_open"],
            json!(false),
            "an archived thread can't be read"
        );
    }

    #[gpui::test]
    async fn test_settings_can_be_changed_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::controls::{self, NewValue};
        use language_model::LanguageModelEffortLevel;

        let (panel, provider, mut cx) = open_draft(cx).await;
        let level = |name: &str| LanguageModelEffortLevel {
            name: name.to_string().into(),
            value: name.to_lowercase().into(),
            is_default: name == "High",
            supports_disabling_thinking: None,
        };
        let model = provider.update_model("fake", |model| {
            model.supports_tools = true;
            model.supports_thinking = true;
            model.supports_disabling_thinking = true;
            model.supported_effort_levels = vec![level("Low"), level("High")].into();
        });
        let view = panel.read_with(&cx, |panel, _| {
            panel.active_conversation_view().expect("view").clone()
        });
        let thread = view.read_with(&cx, |view, cx| {
            let view = view.root_thread_view().expect("thread view");
            view.read(cx).as_native_thread(cx).expect("native thread")
        });
        thread.update(&mut cx, |thread, cx| thread.set_model(model, cx));
        let thread_id = active_thread_id(&panel, &cx);
        let read = async |cx: &mut VisualTestContext| {
            let view = view.clone();
            let controls = cx
                .spawn(async move |mut cx| controls::read(thread_id, view, &mut cx).await)
                .await
                .expect("read");
            controls["settings"].as_array().expect("settings").clone()
        };
        let change = async |id: &'static str, value: NewValue, cx: &mut VisualTestContext| {
            let view = view.clone();
            cx.spawn(async move |mut cx| controls::change(view, id, value, &mut cx).await)
                .await
        };

        change("thinking", NewValue::Toggle(true), &mut cx)
            .await
            .expect("thinking");
        let settings = read(&mut cx).await;
        let ids = settings
            .iter()
            .map(|setting| setting["id"].as_str().expect("id"))
            .collect::<Vec<_>>();
        assert_eq!(ids, ["model", "thinking", "effort", "profile"]);
        assert_eq!(settings[0]["value"], json!("fake/fake"));

        change("effort", NewValue::Choice("low".into()), &mut cx)
            .await
            .expect("effort");
        change("profile", NewValue::Choice("ask".into()), &mut cx)
            .await
            .expect("profile");
        for (id, value) in [
            ("effort", NewValue::Choice("extreme".into())),
            ("profile", NewValue::Choice("unknown".into())),
            ("model", NewValue::Choice("unknown".into())),
            ("effort", NewValue::Toggle(true)),
            ("unknown", NewValue::Toggle(true)),
        ] {
            assert!(change(id, value, &mut cx).await.is_err(), "{id}");
        }
        thread.read_with(&cx, |thread, _| {
            assert_eq!(thread.thinking_effort().map(String::as_str), Some("low"));
            assert_eq!(thread.profile().0.as_ref(), "ask");
        });
        change("thinking", NewValue::Toggle(false), &mut cx)
            .await
            .expect("thinking");
        let settings = read(&mut cx).await;
        assert!(settings.iter().all(|setting| setting["id"] != "effort"));
        assert!(!thread.read_with(&cx, |thread, _| thread.thinking_enabled()));
    }

    #[gpui::test]
    async fn test_photos_and_files_can_be_sent_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action, Attachment};

        let (panel, mut cx) = setup_panel(cx).await;
        let (_sender, capabilities) = watch::channel(
            acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
        );
        let connection = StubAgentConnection::new()
            .with_agent_id("Test".into())
            .with_prompt_capabilities(capabilities);
        crate::test_support::open_thread_with_connection(&panel, connection, &mut cx);
        send_message(&panel, &mut cx);
        let id = active_thread_id(&panel, &cx).to_key_string();
        async fn call(action: Action, cx: &mut VisualTestContext) -> Result<serde_json::Value> {
            let result = cx
                .spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await;
            cx.run_until_parked();
            result
        }
        let attachment = |id: &str, name: &str, mime_type: &str| Attachment {
            id: id.into(),
            name: name.into(),
            mime_type: mime_type.into(),
            size: 3,
        };
        let send = || Action::SendMessage {
            thread_id: id.clone(),
            message_id: "with files".into(),
            text: String::new(),
            attachments: vec![
                attachment("photo", "photo.png", "image/png"),
                attachment("notes", "../../notes.txt", "text/plain"),
            ],
        };
        let upload = |id: &str| Action::UploadPiece {
            upload_id: id.into(),
            offset: 0,
            piece: b"abc".to_vec(),
        };

        call(upload("photo"), &mut cx).await.expect("upload");
        let reply = call(send(), &mut cx).await.expect("send");
        assert_eq!(
            reply,
            json!({ "missing": [{ "id": "notes", "received": 0 }] })
        );
        call(upload("notes"), &mut cx).await.expect("upload");
        for _ in 0..2 {
            let reply = call(send(), &mut cx).await.expect("send");
            assert_eq!(
                reply,
                json!({}),
                "the uploads are gone after the first time"
            );
        }

        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread")
        });
        let queued = view.read_with(&cx, |view, _| {
            let queue = view.message_queue.iter();
            queue.map(|entry| entry.content.clone()).collect::<Vec<_>>()
        });
        let [content] = queued.as_slice() else {
            panic!("sent twice, but received once: {queued:?}");
        };
        let [
            acp_v2::ContentBlock::Image(image),
            acp_v2::ContentBlock::ResourceLink(link),
        ] = content.as_slice()
        else {
            panic!("{content:?}");
        };
        assert_eq!(image.data, "YWJj");
        assert_eq!(link.name, "-..-notes.txt");
        let path = url::Url::parse(&link.uri)
            .expect("url")
            .to_file_path()
            .expect("path");
        assert_eq!(std::fs::read(&path).expect("saved"), b"abc");
        assert!(path.starts_with(std::env::temp_dir().join("zed-remote-files")));
    }

    #[cfg(feature = "audio")]
    #[gpui::test]
    async fn test_closed_projects_can_be_opened_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action, ProjectTarget};

        init_test(cx);
        let app_state = cx.update(|cx| {
            let app_state = workspace::AppState::test(cx);
            workspace::AppState::set_global(app_state.clone(), cx);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            app_state
        });
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            "/code",
            json!({ "one": { "a.txt": "" }, "two": { "b.txt": "" }, ".hidden": {}, "c.txt": "" }),
        )
        .await;
        let project = Project::test(app_state.fs.clone(), [Path::new("/code/one")], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let shown = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("window");
        cx.run_until_parked();
        async fn call(action: Action, cx: &mut TestAppContext) -> Result<serde_json::Value> {
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await
        }
        let start = |folder: &str| Action::StartThread {
            project: ProjectTarget::Folders(vec![folder.into()]),
            agent: "stub".into(),
        };
        let workspaces = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |window, _| {
                    assert_eq!(window.workspace(), &shown, "the shown project stays");
                    window.workspaces().cloned().collect::<Vec<_>>()
                })
                .expect("window")
        };

        let folders = call(Action::ListFolders(Some("/code".into())), cx)
            .await
            .expect("folders");
        assert_eq!(
            folders,
            json!({
                "path": "/code",
                "parent": "/",
                "folders": [
                    { "name": "one", "path": "/code/one" },
                    { "name": "two", "path": "/code/two" },
                ],
            })
        );
        assert!(call(start("/code/missing"), cx).await.is_err());
        assert!(call(start("/code/c.txt"), cx).await.is_err());

        let (first, again) = futures::join!(
            cx.spawn({
                let action = start("/code/two");
                async move |mut cx| remote_access::handle(action, &mut cx).await
            }),
            cx.spawn({
                let action = start("/code/two");
                async move |mut cx| remote_access::handle(action, &mut cx).await
            }),
        );
        let first = first.expect("start");
        assert_eq!(first, again.expect("start"), "it is only opened once");
        assert_eq!(workspaces(cx).len(), 2);
        let thread_id = first["thread"].as_str().expect("thread").to_string();
        let send = |id: &str| Action::SendMessage {
            thread_id: thread_id.clone(),
            message_id: id.into(),
            text: id.into(),
            attachments: Vec::new(),
        };
        call(send("First"), cx).await.expect("send");
        cx.run_until_parked();

        let close = |cx: &mut TestAppContext| {
            let opened = workspaces(cx)
                .into_iter()
                .find(|workspace| workspace != &shown)
                .expect("opened");
            window
                .update(cx, |window, view, cx| {
                    window.remove([opened], workspace::RemovalIntent::KeepProject, view, cx)
                })
                .expect("window")
                .detach();
            cx.run_until_parked();
            cx.update(crate::thread_family::ThreadFamilies::forget_open_threads);
            assert_eq!(workspaces(cx).len(), 1);
        };
        let read = || Action::ReadThread {
            thread_id: thread_id.clone(),
            known: HashMap::default(),
        };
        close(cx);
        let list = call(Action::ListThreads, cx).await.expect("list");
        assert_eq!(list["threads"][0]["status"], json!("closed"));
        assert_eq!(list["threads"][0]["can_open"], json!(true));
        let opening = call(read(), cx).await.expect("read");
        assert_eq!(opening, json!({ "is_opening": true }));
        assert_eq!(call(read(), cx).await.expect("read"), opening);
        let mut thread = opening;
        for _ in 0..200 {
            if thread["is_opening"].is_null() {
                break;
            }
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            thread = call(read(), cx).await.expect("read");
        }
        assert_eq!(thread["id"], json!(thread_id), "{thread}");
        assert_eq!(workspaces(cx).len(), 2);

        close(cx);
        let error = call(send("Second"), cx).await.expect_err("send");
        assert!(
            error.to_string().contains("Resuming sessions"),
            "the message has to get as far as the stub agent, which can't resume: {error}"
        );
        assert_eq!(workspaces(cx).len(), 2);

        close(cx);
        fs.remove_dir(
            Path::new("/code/two"),
            fs::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .expect("remove");
        let error = call(send("Third"), cx).await.expect_err("missing");
        assert!(error.to_string().contains("/code/two"), "{error}");
    }

    #[gpui::test]
    async fn test_remote_recordings_are_transcribed(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action};

        init_test(cx);
        let provider = cx.update(|cx| {
            let speech_to_text = settings::SpeechToTextSettingsContent {
                provider: settings::LanguageModelProviderSetting("fake".into()),
                model: Some("ear".into()),
            };
            AgentSettings::override_global(
                AgentSettings {
                    speech_to_text: Some(speech_to_text),
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            language_model::LanguageModelRegistry::test(cx)
        });
        async fn call(action: Action, cx: &mut TestAppContext) -> Result<serde_json::Value> {
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await
        }
        let piece = |offset: usize, piece: &[u8]| Action::UploadPiece {
            upload_id: "note".into(),
            offset,
            piece: piece.to_vec(),
        };
        let transcribe = || Action::Transcribe {
            upload_id: "note".into(),
            size: 6,
            sample_rate: 16000,
        };

        let reply = call(transcribe(), cx).await.expect("transcribe");
        assert_eq!(reply, json!({ "received": 0 }));
        for (offset, bytes, received) in [
            (0, &[1, 0, 2, 0], 4),
            (0, &[1, 0, 2, 0], 4),
            (8, &[9, 9, 9, 9], 4),
        ] as [(usize, &[u8; 4], usize); 3]
        {
            let reply = call(piece(offset, bytes), cx).await.expect("upload");
            assert_eq!(reply, json!({ "received": received }));
        }
        let reply = call(transcribe(), cx).await.expect("transcribe");
        assert_eq!(reply, json!({ "received": 4 }));
        call(piece(4, &[3, 0]), cx).await.expect("upload");

        provider.forbid_requests();
        assert!(call(transcribe(), cx).await.is_err());
        provider.allow_requests();
        for _ in 0..2 {
            let reply = call(transcribe(), cx).await.expect("transcribe");
            assert_eq!(reply, json!({ "text": "Transcript 2 by ear" }));
        }

        let silent = Action::UploadPiece {
            upload_id: "silent".into(),
            offset: 0,
            piece: vec![0; 4],
        };
        call(silent, cx).await.expect("upload");
        let transcribe_silent = Action::Transcribe {
            upload_id: "silent".into(),
            size: 4,
            sample_rate: 16000,
        };
        let error = call(transcribe_silent, cx).await.expect_err("silent");
        assert!(error.to_string().contains("No sound"), "{error}");
    }

    #[gpui::test]
    async fn test_devices_are_notified_when_a_thread_needs_the_user(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action, TestDevice};
        use futures::AsyncReadExt as _;

        const PHONE: &str = "https://push.example/phone";
        const LAPTOP: &str = "https://push.example/laptop";

        let (panel, mut cx) = setup_panel(cx).await;
        let sent = Arc::new(parking_lot::Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let statuses = Arc::new(parking_lot::Mutex::new(Vec::<u16>::new()));
        let http_client = http_client::FakeHttpClient::create({
            let sent = sent.clone();
            let statuses = statuses.clone();
            move |request| {
                let sent = sent.clone();
                let status = statuses.lock().pop().unwrap_or(201);
                async move {
                    let endpoint = request.uri().to_string();
                    let mut body = Vec::new();
                    request.into_body().read_to_end(&mut body).await?;
                    sent.lock().push((endpoint, body));
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(Default::default())?)
                }
            }
        });
        cx.update(|_, cx| {
            cx.set_http_client(http_client);
            AgentSettings::override_global(
                AgentSettings {
                    remote_access: true,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let take_sent = || std::mem::take(&mut *sent.lock());
        let settle = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        };
        async fn subscribe(
            id: &str,
            endpoint: &str,
            is_new: bool,
            cx: &mut VisualTestContext,
        ) -> Result<TestDevice> {
            let device = TestDevice::new();
            let action = Action::Subscribe {
                device: id.into(),
                subscription: device.subscription(endpoint),
                is_new,
            };
            cx.spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await?;
            Ok(device)
        }

        let connection = StubAgentConnection::new().with_agent_id("Test".into());
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        let thread_id = active_thread_id(&panel, &cx).to_key_string();
        let thread = panel.read_with(&cx, |panel, cx| {
            let view = panel.active_conversation_view().expect("view").read(cx);
            view.root_thread(cx).expect("thread")
        });
        let session_id = thread.read_with(&cx, |thread, _| thread.session_id().clone());

        let phone = subscribe("phone", PHONE, true, &mut cx)
            .await
            .expect("subscribe");
        let [(endpoint, first)] = take_sent().try_into().expect("a first notification");
        assert_eq!(endpoint, PHONE);
        assert_eq!(phone.open(&first)["title"], json!("Notifications are on"));
        statuses.lock().push(403);
        assert!(subscribe("other", LAPTOP, true, &mut cx).await.is_err());
        assert!(
            subscribe("other", "http://push.example/x", false, &mut cx)
                .await
                .is_err()
        );
        take_sent();

        let phone = subscribe("phone", PHONE, false, &mut cx)
            .await
            .expect("subscribe");
        send_message(&panel, &mut cx);
        settle(&mut cx);
        assert!(take_sent().is_empty(), "nothing happened yet");
        let ask = |cx: &mut VisualTestContext| {
            thread.update(cx, |thread, cx| {
                thread
                    .request_tool_call_authorization(
                        acp::ToolCall::new("call", "Delete the folder").into(),
                        acp_thread::PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                            "yes",
                            "Allow",
                            acp_v2::PermissionOptionKind::AllowOnce,
                        )]),
                        acp_thread::AuthorizationKind::PermissionGrant,
                        cx,
                    )
                    .expect("request")
            })
        };
        let _outcome = ask(&mut cx);
        settle(&mut cx);
        let [(_, alert)] = take_sent().try_into().expect("one notification");
        let alert = phone.open(&alert);
        assert_eq!(alert["body"], json!("Needs your approval"));
        assert_eq!(alert["thread"], json!(thread_id));
        assert!(!alert.to_string().contains("Delete"), "{alert}");

        subscribe("laptop", LAPTOP, false, &mut cx)
            .await
            .expect("subscribe");
        let read = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| remote_access::note_reading("laptop".into(), thread_id.clone(), cx))
        };
        read(&mut cx);
        thread
            .update(&mut cx, |thread, cx| thread.cancel(cx))
            .await
            .expect("cancel");
        settle(&mut cx);
        assert!(take_sent().is_empty(), "the user stopped it");

        // A device that keeps showing the thread needs no notification.
        send_message(&panel, &mut cx);
        read(&mut cx);
        connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        settle(&mut cx);
        read(&mut cx);
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        let [(endpoint, _)] = take_sent().try_into().expect("one notification");
        assert_eq!(endpoint, PHONE);

        // It was put away right before the agent finished. The first try of the phone fails.
        send_message(&panel, &mut cx);
        read(&mut cx);
        statuses.lock().push(503);
        connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        for _ in 0..10 {
            settle(&mut cx);
        }
        let mut endpoints = take_sent()
            .into_iter()
            .map(|(endpoint, _)| endpoint)
            .collect::<Vec<_>>();
        endpoints.sort();
        assert_eq!(endpoints, [LAPTOP, PHONE, PHONE]);

        // Devices that are gone aren't tried again.
        for expected in [2, 0] {
            statuses.lock().extend([410, 410]);
            send_message(&panel, &mut cx);
            connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
            settle(&mut cx);
            assert_eq!(take_sent().len(), expected);
        }
    }

    #[gpui::test]
    async fn test_requests_can_be_answered_remotely(cx: &mut TestAppContext) {
        use crate::remote_access::{self, Action, Answer};

        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new().with_agent_id("Test".into());
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let id = active_thread_id(&panel, &cx).to_key_string();
        let thread = panel.read_with(&cx, |panel, cx| {
            let view = panel.active_conversation_view().expect("view").read(cx);
            view.root_thread(cx).expect("thread")
        });
        async fn call(action: Action, cx: &mut VisualTestContext) -> Result<serde_json::Value> {
            let result = cx
                .spawn(async move |mut cx| remote_access::handle(action, &mut cx).await)
                .await;
            cx.run_until_parked();
            result
        }
        async fn requests(id: &str, cx: &mut VisualTestContext) -> Vec<serde_json::Value> {
            let read = Action::ReadThread {
                thread_id: id.into(),
                known: HashMap::default(),
            };
            let mut thread = call(read, cx).await.expect("read");
            match thread["requests"].take() {
                serde_json::Value::Array(requests) => requests,
                requests => panic!("{requests}"),
            }
        }
        let answer = |request: &serde_json::Value, answer: Answer| Action::AnswerRequest {
            thread_id: id.clone(),
            request_id: request["id"].as_str().expect("id").into(),
            answer,
        };
        let choose = |option: &str| Answer::Choose {
            option: option.into(),
        };

        let outcome = thread.update(&mut cx, |thread, cx| {
            thread
                .request_tool_call_authorization(
                    acp::ToolCall::new("call", "Delete the folder")
                        .raw_input(json!({ "path": "/tmp/folder" }))
                        .into(),
                    acp_thread::PermissionOptions::Flat(vec![
                        acp_v2::PermissionOption::new(
                            "yes",
                            "Allow",
                            acp_v2::PermissionOptionKind::AllowOnce,
                        ),
                        acp_v2::PermissionOption::new(
                            "always",
                            "Always allow",
                            acp_v2::PermissionOptionKind::AllowAlways,
                        ),
                        acp_v2::PermissionOption::new(
                            "no",
                            "Reject",
                            acp_v2::PermissionOptionKind::RejectOnce,
                        ),
                    ]),
                    acp_thread::AuthorizationKind::PermissionGrant,
                    cx,
                )
                .expect("request")
        });
        cx.run_until_parked();
        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        assert_eq!(list["threads"][0]["status"], json!("waiting_for_input"));
        let pending = requests(&id, &mut cx).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["title"], json!("Delete the folder"));
        assert!(
            pending[0]["input"]
                .as_str()
                .is_some_and(|input| input.contains("/tmp/folder")),
            "{pending:?}"
        );
        assert_eq!(
            pending[0]["options"],
            json!([
                { "id": "0", "label": "Allow", "effect": "allow", "is_lasting": false },
                { "id": "1", "label": "Always allow", "effect": "allow", "is_lasting": true },
                { "id": "2", "label": "Reject", "effect": "deny", "is_lasting": false },
            ])
        );
        for invalid in [choose("3"), Answer::Decline] {
            assert!(call(answer(&pending[0], invalid), &mut cx).await.is_err());
        }
        call(answer(&pending[0], choose("2")), &mut cx)
            .await
            .expect("answer");
        let acp_thread::RequestPermissionOutcome::Selected(selected) = outcome.await else {
            panic!("the choice should reach the agent");
        };
        assert_eq!(selected.option_id.0.as_ref(), "no");
        assert!(requests(&id, &mut cx).await.is_empty());
        assert!(
            call(answer(&pending[0], choose("0")), &mut cx)
                .await
                .is_err(),
            "a late answer must not count for anything else"
        );

        let (_, outcome) = thread.update(&mut cx, |thread, cx| {
            let request = serde_json::from_value(json!({
                "sessionId": thread.session_id().0.to_string(),
                "title": "Run tests?",
                "subject": { "type": "command", "command": "cargo test", "cwd": "/project" },
                "options": [{ "optionId": "once", "name": "This time", "kind": "allow_once" }],
            }))
            .expect("valid request");
            thread.request_permission(request, cx).expect("request")
        });
        cx.run_until_parked();
        let list = call(Action::ListThreads, &mut cx).await.expect("list");
        assert_eq!(list["threads"][0]["status"], json!("waiting_for_input"));
        let pending = requests(&id, &mut cx).await;
        assert_eq!(
            pending[0]["access"],
            json!(["Run: cargo test", "In: /project"])
        );
        assert_eq!(pending[0]["options"][1]["label"], json!("Cancel"));
        call(answer(&pending[0], choose("0")), &mut cx)
            .await
            .expect("answer");
        let acp_v2::RequestPermissionOutcome::Selected(selected) = outcome.await else {
            panic!("the choice should reach the agent");
        };
        assert_eq!(selected.option_id.0.as_ref(), "once");

        let response = thread.update(&mut cx, |thread, cx| {
            let request: acp_v2::CreateElicitationRequest = serde_json::from_value(json!({
                "sessionId": thread.session_id().0.to_string(),
                "message": "Which color?",
                "mode": "form",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "color": { "type": "string", "enum": ["red", "blue"] },
                        "count": { "type": "integer", "minimum": 1 },
                    },
                    "required": ["color"],
                },
            }))
            .expect("valid question");
            thread.request_elicitation(request, cx).expect("question")
        });
        cx.run_until_parked();
        let pending = requests(&id, &mut cx).await;
        assert_eq!(pending[0]["kind"], json!("question"));
        assert_eq!(pending[0]["fields"][0]["input"], json!("select"));
        assert_eq!(pending[0]["fields"][0]["is_required"], json!(true));
        let submit = |values: serde_json::Value| Answer::Submit {
            values: values.as_object().expect("values").clone(),
        };
        for invalid in [
            json!({}),
            json!({ "color": "green" }),
            json!({ "color": "red", "count": "0" }),
        ] {
            assert!(
                call(answer(&pending[0], submit(invalid)), &mut cx)
                    .await
                    .is_err()
            );
        }
        let valid = json!({ "color": "blue", "count": "2" });
        call(answer(&pending[0], submit(valid)), &mut cx)
            .await
            .expect("answer");
        let acp_v2::ElicitationAction::Accept(accepted) = response.await.action else {
            panic!("the answer should reach the agent");
        };
        assert_eq!(
            json!(accepted.content),
            json!({ "color": "blue", "count": 2 })
        );
        assert!(requests(&id, &mut cx).await.is_empty());
    }

    #[gpui::test]
    async fn test_threads_access_the_threads_the_user_linked_to(cx: &mut TestAppContext) {
        use agent::{ManagedThreadStatus, SiblingThreadHost as _};

        let (panel, mut cx) = setup_panel(cx).await;
        // The ID matches the server's, so that reopened threads reuse the connection.
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("Test".into());
        let open_thread = |answer: &str, cx: &mut VisualTestContext| {
            crate::test_support::open_thread_with_connection(&panel, connection.clone(), cx);
            send_message(&panel, cx);
            let session_id = active_session_id(&panel, cx);
            TestAppContext::update(cx, |cx| {
                connection.send_update(
                    session_id.clone(),
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(answer.into())),
                    cx,
                )
            });
            connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
            cx.run_until_parked();
            (active_thread_id(&panel, cx), session_id)
        };
        let (_, private) = open_thread("Private", &mut cx);
        let (linked_id, linked) = open_thread("Linked", &mut cx);
        let (reader_id, reader) = open_thread("Reader", &mut cx);
        let host = panel.update_in(&mut cx, |_, window, cx| {
            Rc::new(AgentPanelSiblingHost::new(
                cx.weak_entity(),
                window.window_handle(),
            ))
        });
        let link_to = |session_id: &acp_v2::SessionId| {
            format!("zed:///agent/thread/{session_id}?name=Thread")
        };
        let linked_key = linked_id.to_key_string();
        let find = |caller: &acp_v2::SessionId, thread_id: &str, cx: &mut VisualTestContext| {
            TestAppContext::update(cx, |cx| host.find_thread(caller, thread_id, cx))
        };
        assert!(find(&reader, &linked_key, &mut cx).is_err());

        // The user copies a reference in the sidebar, and pastes it into a message.
        cx.update(|_, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    external_agent_thread_tools: true,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            thread_family::copy_thread_reference(linked_id, cx);
        });
        let thread_view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread")
        });
        let message_editor = thread_view.read_with(&cx, |view, _| view.message_editor.clone());
        message_editor.update_in(&mut cx, |editor, window, cx| {
            editor.paste(&editor::actions::Paste, window, cx)
        });
        cx.run_until_parked();
        assert!(
            find(&reader, &linked_key, &mut cx).is_err(),
            "a link only counts once it is sent"
        );
        thread_view.update_in(&mut cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        connection.end_turn(reader.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();

        for thread_id in [linked_key.clone(), link_to(&linked)] {
            let thread = find(&reader, &thread_id, &mut cx).expect("find the linked thread");
            assert!(thread.is_reference);
            assert_eq!(thread.thread_id, linked_key);
        }
        let threads = TestAppContext::update(&mut cx, |cx| host.list_threads(&reader, cx))
            .expect("list threads");
        assert_eq!(
            threads
                .iter()
                .map(|thread| (thread.thread_id.clone(), thread.is_reference))
                .collect::<Vec<_>>(),
            [
                (reader_id.to_key_string(), false),
                (linked_key.clone(), true)
            ]
        );
        let read = |include_conversation: bool, cx: &mut VisualTestContext| {
            TestAppContext::update(cx, |cx| {
                host.read_thread(&reader, &linked_key, include_conversation, cx)
            })
            .expect("read the linked thread")
        };
        let report = read(false, &mut cx);
        assert_eq!(report.last_response.as_deref(), Some("Linked"));
        assert_eq!(report.conversation, None);
        let conversation = read(true, &mut cx).conversation.expect("conversation");
        assert!(
            conversation.contains("Hello") && conversation.contains("Linked"),
            "{conversation}"
        );

        // Access goes one way, and only the user can give it.
        assert!(find(&linked, &reader_id.to_key_string(), &mut cx).is_err());
        assert!(
            TestAppContext::update(&mut cx, |cx| host.cancel_thread(&reader, &linked_key, cx))
                .is_err()
        );
        let message = format!("[@Private]({})", link_to(&private));
        TestAppContext::update(&mut cx, |cx| {
            host.send_message_to_thread(&reader, &linked_key, message, cx)
        })
        .await
        .expect("message the linked thread");
        connection.end_turn(linked.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();
        assert!(find(&linked, &link_to(&private), &mut cx).is_err());

        // A closed thread is reopened without showing it.
        panel.update(&mut cx, |panel, _| panel.remove_retained_thread(&linked_id));
        cx.run_until_parked();
        assert_eq!(
            find(&reader, &linked_key, &mut cx).expect("find").status,
            ManagedThreadStatus::Closed
        );
        assert_eq!(
            read(false, &mut cx).thread.status,
            ManagedThreadStatus::Starting
        );
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, &cx), reader_id);
        TestAppContext::update(&mut cx, |cx| {
            host.send_message_to_thread(&reader, &linked_key, "Are you back?".into(), cx)
        })
        .await
        .expect("message the reopened thread");
        cx.run_until_parked();
        let conversation = read(true, &mut cx).conversation.expect("conversation");
        assert!(conversation.contains("Are you back?"), "{conversation}");
        connection.end_turn(linked.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();

        // Reading an archived thread leaves it archived, but giving it work brings it back.
        let is_archived = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let store = ThreadMetadataStore::global(cx).read(cx);
                store.entry(linked_id).expect("saved thread").archived
            })
        };
        let archive = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx)
                    .update(cx, |store, cx| store.archive(linked_id, None, cx))
            });
            cx.run_until_parked();
        };
        archive(&mut cx);
        read(false, &mut cx);
        cx.run_until_parked();
        assert!(is_archived(&mut cx));
        TestAppContext::update(&mut cx, |cx| {
            host.send_message_to_thread(&reader, &linked_key, "One more".into(), cx)
        })
        .await
        .expect("message the archived thread");
        cx.run_until_parked();
        assert!(!is_archived(&mut cx));
        assert_eq!(active_thread_id(&panel, &cx), reader_id);
        connection.end_turn(linked.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();

        // Only the thread history can restore a worktree, and only for an archived thread.
        archive(&mut cx);
        cx.update(|_, cx| {
            let store = ThreadMetadataStore::global(cx);
            let worktree = store.read(cx).create_archived_worktree(
                "/worktree".into(),
                "/project".into(),
                None,
                "staged".into(),
                "unstaged".into(),
                "original".into(),
                cx,
            );
            cx.spawn(async move |cx| {
                let worktree = worktree.await?;
                store
                    .read_with(cx, |store, cx| {
                        store.link_thread_to_archived_worktree(linked_id, worktree, cx)
                    })
                    .await
            })
        })
        .await
        .expect("record the removed worktree");
        let error = TestAppContext::update(&mut cx, |cx| {
            host.send_message_to_thread(&reader, &linked_key, "Again".into(), cx)
        })
        .await
        .expect_err("the worktree is gone");
        assert!(error.to_string().contains("thread history"), "{error}");
        assert!(is_archived(&mut cx));
    }

    #[gpui::test]
    async fn test_side_chat_discusses_a_thread_and_brings_the_answer_back(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        // The ID matches the server's, so that the side chat reuses the connection.
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("Test".into());
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        let answer = |answer: &str, cx: &mut VisualTestContext| {
            let session_id = active_session_id(&panel, cx);
            TestAppContext::update(cx, |cx| {
                connection.send_update(
                    session_id.clone(),
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(answer.into())),
                    cx,
                )
            });
            connection.end_turn(session_id, acp::StopReason::EndTurn);
            cx.run_until_parked();
        };
        let message_editor = |cx: &mut VisualTestContext| {
            let thread_view = panel.read_with(cx, |panel, cx| {
                panel.active_thread_view(cx).expect("active thread")
            });
            thread_view.read_with(cx, |view, _| view.message_editor.clone())
        };
        send_message(&panel, &mut cx);
        answer("Use a queue", &mut cx);
        let original_id = active_thread_id(&panel, &cx);
        let entry_count = |cx: &mut VisualTestContext| {
            let view = panel.read_with(cx, |panel, cx| {
                panel.active_thread_view(cx).expect("active thread")
            });
            view.read_with(cx, |view, cx| view.thread.read(cx).entries().len())
        };
        let original_entries = entry_count(&mut cx);
        message_editor(&mut cx).update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Unsent draft", window, cx)
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_side_chat(Some("Use a queue\nor a stack"), None, window, cx)
        });
        cx.run_until_parked();
        let side_chat_id = active_thread_id(&panel, &cx);
        assert_ne!(side_chat_id, original_id);
        cx.update(|_, cx| {
            assert!(ThreadFamilies::is_side_chat(side_chat_id, cx));
            assert!(!ThreadFamilies::is_side_chat(original_id, cx));
            let creator = ThreadFamilies::creator_of(side_chat_id, cx).map(|(id, _)| id);
            assert_eq!(creator, Some(original_id));
        });

        // The question goes after the quote, and nothing is sent before the user writes it.
        assert_eq!(entry_count(&mut cx), 0);
        let editor = message_editor(&mut cx);
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.insert_text("Why?", window, cx)
        });
        let text = editor.read_with(&cx, |editor, cx| editor.text(cx));
        assert!(text.starts_with("Side chat about [@"), "{text}");
        assert!(
            text.ends_with("> Use a queue\n> or a stack\n\nWhy?"),
            "{text}"
        );

        // This agent has no tools to read the original with, so it gets a copy.
        let draft = editor.update(&mut cx, |editor, cx| {
            editor.draft_content_blocks_snapshot(cx)
        });
        assert!(
            draft.iter().any(|block| matches!(
                block,
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                    ..
                }) if resource.text.contains("Hello") && resource.text.contains("Use a queue")
            )),
            "{draft:?}"
        );

        assert!(
            cx.update(|_, cx| thread_family::bring_back(side_chat_id, cx))
                .await
                .is_err(),
            "there is no answer yet"
        );
        let thread_view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread")
        });
        thread_view.update_in(&mut cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        answer("Because order matters", &mut cx);

        cx.update(|_, cx| thread_family::bring_back(side_chat_id, cx))
            .await
            .expect("bring the answer back");
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, &cx), original_id);
        assert_eq!(entry_count(&mut cx), original_entries, "nothing is sent");
        let text = message_editor(&mut cx).read_with(&cx, |editor, cx| editor.text(cx));
        assert!(
            text.starts_with("Unsent draft\n\nFrom the side chat"),
            "{text}"
        );
        assert!(text.contains("> Because order matters"), "{text}");
    }

    #[gpui::test]
    async fn test_side_chat_starts_with_the_selected_code(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("Test".into());
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        connection.end_turn(active_session_id(&panel, &cx), acp::StopReason::EndTurn);
        cx.run_until_parked();
        let original_id = active_thread_id(&panel, &cx);

        let (workspace, project) = panel.read_with(&cx, |panel, _| {
            (
                panel.workspace.upgrade().expect("workspace"),
                panel.project.clone(),
            )
        });
        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let buffer = project.update(cx, |project, cx| {
                project.create_local_buffer("selected code\nother\n", None, false, cx)
            });
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(0, 0)..text::Point::new(0, 13)]);
            });
        });
        cx.focus(&editor);
        cx.dispatch_action(StartSideChat);
        cx.run_until_parked();

        let side_chat_id = active_thread_id(&panel, &cx);
        assert_ne!(side_chat_id, original_id);
        let (text, focused) = panel.update_in(&mut cx, |panel, window, cx| {
            let view = panel.active_thread_view(cx).expect("active thread");
            let editor = view.read(cx).message_editor.clone();
            (
                editor.read(cx).text(cx),
                editor.focus_handle(cx).contains_focused(window, cx),
            )
        });
        assert!(text.starts_with("Side chat about "), "{text}");
        let instruction_end = text.find("unless I ask you to.").expect("instruction");
        let selection = text.find("selection").expect("selected code is attached");
        assert!(selection > instruction_end, "{text}");
        assert!(focused, "the user can type the question right away");
    }

    #[gpui::test]
    async fn test_external_agents_manage_threads_over_mcp(cx: &mut TestAppContext) {
        use futures::{AsyncBufReadExt as _, AsyncWriteExt as _, io::BufReader};
        use serde_json::Value;

        // The server is reached over a real socket.
        cx.executor().allow_parking();
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new();
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        let creator = active_session_id(&panel, &cx);
        let creator_view = panel.read_with(&cx, |panel, _| {
            panel.active_conversation_view().expect("active").clone()
        });
        let (creator_id, creator_thread) = creator_view.read_with(&cx, |view, cx| {
            (view.thread_id, view.root_thread(cx).expect("thread"))
        });
        let set_enabled = |enabled: bool, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                AgentSettings::override_global(
                    AgentSettings {
                        external_agent_thread_tools: enabled,
                        ..AgentSettings::get_global(cx).clone()
                    },
                    cx,
                )
            })
        };
        let provide_server = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                crate::thread_tools_server::init(cx);
                let provider = cx
                    .global::<agent_servers::SessionMcpServerProvider>()
                    .0
                    .clone();
                provider(cx)
            })
        };
        assert!(provide_server(&mut cx).is_none(), "off by default");
        set_enabled(true, &mut cx);
        let server = provide_server(&mut cx).expect("server");
        assert_eq!(server.args[0], "--mcp-relay");
        let stream = net::async_net::UnixStream::connect(&server.args[1])
            .await
            .expect("connect");
        cx.update(|_, cx| (server.attach)(&creator_thread, cx));

        let (read, mut write) = futures::AsyncReadExt::split(stream);
        let mut read = BufReader::new(read);
        let mut request = async |method: &str, params: Value| {
            let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .expect("send");
        };
        let mut response = async || {
            let mut line = String::new();
            read.read_line(&mut line).await.expect("receive");
            serde_json::from_str::<Value>(&line).expect("parse")["result"].take()
        };
        let call = |name: &str, arguments: Value| json!({ "name": name, "arguments": arguments });
        let text = |response: &Value| {
            response["content"][0]["text"]
                .as_str()
                .expect("text")
                .to_string()
        };
        let answer = async |option: &str, cx: &mut VisualTestContext| {
            let tool_call_id = loop {
                cx.run_until_parked();
                let pending = creator_view.read_with(cx, |view, cx| {
                    view.pending_tool_call(cx).map(|(_, id, _)| id)
                });
                if let Some(id) = pending {
                    break id;
                }
                smol::future::yield_now().await;
            };
            let kind = match option {
                "allow" => acp_v2::PermissionOptionKind::AllowOnce,
                "allow_always" => acp_v2::PermissionOptionKind::AllowAlways,
                _ => acp_v2::PermissionOptionKind::RejectOnce,
            };
            creator_thread.update(cx, |thread, cx| {
                thread.authorize_tool_call(
                    tool_call_id,
                    acp_thread::SelectedPermissionOutcome::new(option.to_string().into(), kind),
                    cx,
                )
            });
        };

        request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            }),
        )
        .await;
        assert_eq!(response().await["protocolVersion"], "2025-06-18");
        request("ping", json!({})).await;
        assert_eq!(response().await, json!({}));
        request("tools/list", json!({})).await;
        assert_eq!(
            response().await["tools"]
                .as_array()
                .map(|tools| tools.len()),
            Some(6)
        );

        panel.update(&mut cx, |panel, _| panel.selected_agent = Agent::Stub);
        let create = call(
            "create_thread",
            json!({ "title": "Child", "prompt": "Work" }),
        );
        request("tools/call", create.clone()).await;
        answer("deny", &mut cx).await;
        let asked = creator_thread.read_with(&cx, |thread, cx| thread.to_markdown(cx));
        assert!(asked.contains("Create thread with Test: Child"), "{asked}");
        let denied = response().await;
        assert_eq!(denied["isError"], true, "{denied}");
        let created_by_creator = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| ThreadFamilies::created_by(creator_id, cx))
        };
        assert!(created_by_creator(&mut cx).is_empty());

        request("tools/call", create.clone()).await;
        answer("allow_always", &mut cx).await;
        let created = response().await;
        assert_eq!(created["isError"], false, "{created}");
        let created: Value = serde_json::from_str(&text(&created)).expect("parse");
        let children = created_by_creator(&mut cx);
        assert_eq!(children.len(), 1);
        assert_eq!(created["thread_id"], children[0].1.thread_id);
        assert_eq!(children[0].1.title, "Child");

        request("tools/call", create.clone()).await;
        let second = response().await;
        assert_eq!(second["isError"], false, "allowed for the thread: {second}");
        assert_eq!(created_by_creator(&mut cx).len(), 2);

        request(
            "tools/call",
            call(
                "create_thread",
                json!({ "title": "Child", "prompt": "Work", "project_folders": ["/missing"] }),
            ),
        )
        .await;
        assert_eq!(
            response().await["isError"],
            true,
            "the user isn't asked about a folder that doesn't exist"
        );
        let folder = panel.read_with(&cx, |panel, cx| {
            let project = panel.project.read(cx);
            let worktree = project.visible_worktrees(cx).next().expect("worktree");
            worktree.read(cx).abs_path().to_path_buf()
        });
        request(
            "tools/call",
            call(
                "create_thread",
                json!({ "title": "Child", "prompt": "Work", "project_folders": [folder] }),
            ),
        )
        .await;
        answer("deny", &mut cx).await;
        assert_eq!(
            response().await["isError"],
            true,
            "always allowing the tool in this thread doesn't cover other projects"
        );

        let creator_key = creator_id.to_key_string();
        request(
            "tools/call",
            call(
                "send_message_to_thread",
                json!({ "thread_id": "unknown", "message": "hi" }),
            ),
        )
        .await;
        assert_eq!(
            response().await["isError"],
            true,
            "unrelated threads are rejected without asking the user"
        );
        request("tools/call", call("list_threads", json!({}))).await;
        assert!(text(&response().await).contains(&creator_key));

        // Always allowing messages covers related threads, but not ones the user linked to.
        let linked_id = panel.update_in(&mut cx, |panel, window, cx| {
            let options = CreateThreadOptions::default();
            panel.create_thread_with_options(options, AgentThreadSource::AgentPanel, window, cx)
        });
        cx.update(|_, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.add_reference(creator_id, linked_id, cx)
            })
        });
        cx.run_until_parked();
        let message = |thread_id: Value| {
            call(
                "send_message_to_thread",
                json!({ "thread_id": thread_id, "message": "hi" }),
            )
        };
        request("tools/call", message(created["thread_id"].clone())).await;
        answer("allow_always", &mut cx).await;
        assert_eq!(response().await["isError"], false);
        for option in ["allow", "deny"] {
            request("tools/call", message(json!(linked_id.to_key_string()))).await;
            answer(option, &mut cx).await;
            assert_eq!(response().await["isError"], option == "deny");
        }

        set_enabled(false, &mut cx);
        request("tools/call", call("list_threads", json!({}))).await;
        assert_eq!(
            response().await["isError"],
            true,
            "turning the setting off applies to open threads"
        );
        assert_eq!(creator, active_session_id(&panel, &cx));
    }

    #[gpui::test]
    async fn test_thread_creation_limits_and_opening_sub_threads(cx: &mut TestAppContext) {
        use agent::SiblingThreadHost as _;

        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new();
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), &mut cx);
        panel.update(&mut cx, |panel, _| panel.selected_agent = Agent::Stub);
        let root = active_session_id(&panel, &cx);
        let root_id = active_thread_id(&panel, &cx);
        let host = panel.update_in(&mut cx, |_, window, cx| {
            Rc::new(AgentPanelSiblingHost::new(
                cx.weak_entity(),
                window.window_handle(),
            ))
        });
        let create = async |caller: &acp_v2::SessionId, cx: &mut VisualTestContext| {
            let created = host
                .create_sibling_thread(
                    Some(caller.clone()),
                    agent::SiblingThreadRequest {
                        title: "Child".into(),
                        prompt: "Do the work".into(),
                        agent_id: None,
                        model: None,
                        project_folders: Vec::new(),
                        use_new_worktree: false,
                        worktree_name: None,
                        base_ref: None,
                    },
                    &mut cx.to_async(),
                )
                .await?;
            cx.run_until_parked();
            panel.read_with(cx, |panel, cx| {
                let (id, view) = panel
                    .retained_threads
                    .iter()
                    .find(|(id, _)| id.to_key_string() == created.thread_id)
                    .expect("the child is retained");
                let thread = view.read(cx).root_thread(cx).expect("connected");
                anyhow::Ok((*id, thread.read(cx).session_id().clone()))
            })
        };

        let (child_id, child) = create(&root, &mut cx).await.expect("first level");
        let (_, grandchild) = create(&child, &mut cx).await.expect("second level");
        let (_, last) = create(&grandchild, &mut cx).await.expect("third level");
        let error = create(&last, &mut cx).await.expect_err("too deep");
        assert!(error.to_string().contains("nested"), "{error}");

        for _ in 3..16 {
            create(&root, &mut cx).await.expect("below the limit");
        }
        let error = create(&child, &mut cx).await.expect_err("too many");
        assert!(error.to_string().contains("limit"), "{error}");

        let children = cx.update(|_, cx| ThreadFamilies::created_by(root_id, cx));
        assert_eq!(children.len(), 14, "only direct children are listed");
        assert_eq!(children[0].0, child_id, "oldest first");
        let creator = cx.update(|_, cx| ThreadFamilies::creator_of(child_id, cx));
        assert_eq!(creator.map(|(id, _)| id), Some(root_id));

        cx.update(|_, cx| ThreadFamilies::open(child_id, cx));
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, &cx), child_id);

        // After a restart, only the saved links are left.
        cx.update(|_, cx| ThreadFamilies::forget_open_threads(cx));
        let children = cx.update(|_, cx| ThreadFamilies::created_by(root_id, cx));
        assert_eq!(children.len(), 14);
        assert_eq!(children[0].0, child_id);
        assert_eq!(children[0].1.title, "Child");
        assert_eq!(children[0].1.status, agent::ManagedThreadStatus::Closed);
        assert!(
            cx.update(|_, cx| ThreadFamilies::can_open(root_id, cx)),
            "the panel must be found while its window is in use, as it is during rendering"
        );
        cx.update(|_, cx| ThreadFamilies::open(root_id, cx));
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, &cx), root_id);
    }

    #[cfg(feature = "audio")]
    #[gpui::test]
    async fn test_dictated_text_is_inserted_at_the_cursor(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        crate::test_support::open_thread_with_connection(
            &panel,
            StubAgentConnection::new(),
            &mut cx,
        );
        let thread_view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread")
        });
        thread_view.update_in(&mut cx, |view, window, cx| {
            view.insert_transcript(" Fix the bug.\n", window, cx);
            view.insert_transcript("   ", window, cx);
            view.insert_transcript("Then add a test.", window, cx);
            assert_eq!(
                view.message_editor.read(cx).text(cx),
                "Fix the bug. Then add a test. "
            );
        });
    }

    #[cfg(feature = "audio")]
    #[gpui::test]
    async fn test_dictated_comments_go_below_their_quotes(cx: &mut TestAppContext) {
        use crate::dictation::Dictation;

        let (panel, mut cx) = setup_panel(cx).await;
        crate::test_support::open_thread_with_connection(
            &panel,
            StubAgentConnection::new(),
            &mut cx,
        );
        let thread_view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread")
        });
        thread_view.update_in(&mut cx, |view, window, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text("Two things:", window, cx));
            view.quote_in_message("Use a queue\n\nor a stack\n", window, cx);
            assert_eq!(
                view.message_editor.read(cx).text(cx),
                "Two things:\n\n> Use a queue\n>\n> or a stack\n\n"
            );

            // The transcript of the first comment arrives after the next quotes were added.
            view.dictation = Dictation::Transcribing {
                _task: Task::ready(()),
            };
            view.quote_in_message("Second", window, cx);
            view.quote_in_message("Third", window, cx);
            view.dictation = Dictation::Idle;
            view.insert_transcript("A queue.", window, cx);
            view.insert_transcript("Why?", window, cx);
            assert_eq!(
                view.message_editor.read(cx).text(cx),
                "Two things:\n\n> Use a queue\n>\n> or a stack\n\nA queue.\n\n\
                 > Second\n\n> Third\n\nWhy? "
            );
        });
    }

    async fn open_draft(
        cx: &mut TestAppContext,
    ) -> (
        Entity<AgentPanel>,
        Arc<language_model::fake_provider::FakeLanguageModelProvider>,
        VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let fake_provider = cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            language_model::LanguageModelRegistry::test(cx)
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_agent = Agent::NativeAgent;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        (panel, fake_provider, cx)
    }

    #[gpui::test]
    async fn test_local_title_edit_cancels_native_regeneration(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let (thread_id, thread) = view.read_with(&cx, |view, cx| {
            (view.root_thread_id, view.as_native_thread(cx).unwrap())
        });
        let model = provider.model("summary");
        thread.update(&mut cx, |thread, cx| {
            thread.set_summarization_model(Some(model.clone()), cx);
        });
        panel.update(&mut cx, |panel, cx| {
            assert!(matches!(
                panel.regenerate_thread_title(thread_id, cx),
                ThreadTitleRegenerationResult::Started
            ));
        });
        cx.run_until_parked();
        let request = provider
            .pending_completions_for(&model)
            .pop()
            .expect("title generation is in flight");

        let store = cx.read(ThreadMetadataStore::global);
        store.update(&mut cx, |store, cx| {
            store.set_title_override(thread_id, "Manual title".into(), cx);
        });
        cx.run_until_parked();
        assert!(provider.is_stream_closed(&model, &request));
        view.update_in(&mut cx, |view, window, cx| {
            view.sync_renamed_title("Manual title".into(), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            thread.read_with(&cx, |thread, _| thread.title()).as_deref(),
            Some("Manual title")
        );
        store.read_with(&cx, |store, _| {
            assert_eq!(
                store.entry(thread_id).unwrap().display_title(),
                "Manual title"
            );
        });
    }

    fn active_thread_options(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> (
        agent_settings::AgentProfileId,
        Option<String>,
        Option<String>,
        Option<acp_thread::AgentModelId>,
    ) {
        panel.read_with(cx, |panel, cx| {
            let thread_view = panel.active_thread_view(cx).unwrap().read(cx);
            let thread = thread_view.as_native_thread(cx).unwrap().read(cx);
            (
                thread.profile().clone(),
                thread.model().map(|model| model.id().0.to_string()),
                thread.thinking_effort().cloned(),
                thread_view
                    .model_selector
                    .as_ref()
                    .and_then(|selector| selector.read(cx).active_model(cx))
                    .map(|model| model.id.clone()),
            )
        })
    }

    fn change_active_thread_options(
        panel: &Entity<AgentPanel>,
        fake_provider: &language_model::fake_provider::FakeLanguageModelProvider,
        cx: &mut VisualTestContext,
    ) {
        let thread = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .unwrap()
                .read(cx)
                .as_native_thread(cx)
                .unwrap()
        });
        thread.update(cx, |thread, cx| {
            thread.set_profile(agent_settings::AgentProfileId("ask".into()), cx);
            thread.set_model(fake_provider.model("other"), cx);
            thread.set_thinking_effort(Some("high".to_string()), cx);
        });
        cx.run_until_parked();
    }

    fn mark_active_thread_thread_only(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        let thread = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .unwrap()
                .read(cx)
                .as_native_thread(cx)
                .unwrap()
        });
        thread.update(cx, |thread, cx| thread.mark_thread_only(cx));
        cx.run_until_parked();
    }

    fn active_draft_state(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> (ThreadId, acp_v2::SessionId, bool) {
        panel.read_with(cx, |panel, cx| {
            let conversation_view = panel.active_conversation_view().unwrap().read(cx);
            let thread_view = conversation_view.root_thread_view().unwrap().read(cx);
            (
                conversation_view.thread_id,
                thread_view.thread.read(cx).session_id().clone(),
                thread_view
                    .as_native_thread(cx)
                    .unwrap()
                    .read(cx)
                    .is_thread_only(),
            )
        })
    }

    #[gpui::test]
    async fn test_new_thread_resets_empty_thread_only_draft_in_place(cx: &mut TestAppContext) {
        let (panel, fake_provider, mut cx) = open_draft(cx).await;
        let cx = &mut cx;

        let (thread_id, session_id, _) = active_draft_state(&panel, cx);
        let defaults = active_thread_options(&panel, cx);
        change_active_thread_options(&panel, &fake_provider, cx);
        assert_ne!(active_thread_options(&panel, cx), defaults);
        mark_active_thread_thread_only(&panel, cx);

        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        let (new_thread_id, new_session_id, thread_only) = active_draft_state(&panel, cx);
        assert_eq!(new_thread_id, thread_id);
        assert_eq!(new_session_id, session_id);
        assert!(!thread_only);
        assert_eq!(active_thread_options(&panel, cx), defaults);
    }

    #[gpui::test]
    async fn test_new_thread_from_parked_draft_resets_empty_thread_only_draft(
        cx: &mut TestAppContext,
    ) {
        let (panel, fake_provider, mut cx) = open_draft(cx).await;
        let cx = &mut cx;

        let parked_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "parked draft prompt", cx);
        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        let (empty_thread_id, _, _) = active_draft_state(&panel, cx);
        assert_ne!(empty_thread_id, parked_thread_id);
        let defaults = active_thread_options(&panel, cx);
        change_active_thread_options(&panel, &fake_provider, cx);
        mark_active_thread_thread_only(&panel, cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::NativeAgent,
                parked_thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            crate::test_support::active_thread_id(&panel, cx),
            parked_thread_id
        );

        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        let (thread_id, _, thread_only) = active_draft_state(&panel, cx);
        assert_eq!(thread_id, empty_thread_id);
        assert!(!thread_only);
        assert_eq!(active_thread_options(&panel, cx), defaults);
    }

    #[gpui::test]
    async fn test_new_thread_keeps_typed_thread_only_draft(cx: &mut TestAppContext) {
        let (panel, _fake_provider, mut cx) = open_draft(cx).await;
        let cx = &mut cx;

        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Still thread-only", window, cx);
        });
        cx.run_until_parked();
        let (thread_id, session_id, _) = active_draft_state(&panel, cx);
        mark_active_thread_thread_only(&panel, cx);

        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let parked = panel.retained_threads.get(&thread_id).unwrap().read(cx);
            assert!(
                parked
                    .as_native_thread(cx)
                    .unwrap()
                    .read(cx)
                    .is_thread_only()
            );
            assert_eq!(
                parked.root_thread(cx).unwrap().read(cx).session_id(),
                &session_id
            );
        });
    }
}
