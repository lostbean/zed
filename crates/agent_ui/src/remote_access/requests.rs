//! What a thread asks of the user, and how a remote page answers it.

use crate::conversation_view::{
    ConversationView, PendingRequest,
    elicitation::{ElicitationFormSubmission, FormField, form_fields},
    thread_view::subagent_label,
};
use acp_thread::{
    PermissionOptions, SandboxAuthorizationDetails, SelectedPermissionOutcome, ToolCall,
};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, bail};
use gpui::{App, Entity};
use itertools::Itertools as _;
use serde::{Deserialize, Serialize};

const MAX_DETAIL_CHARS: usize = 20_000;

#[derive(Debug, Serialize)]
pub(super) struct Request {
    id: String,
    /// The subagent that asks, unless it is the thread itself.
    source: Option<String>,
    title: String,
    description: Option<String>,
    /// What the user allows, which must not be cut without telling them.
    access: Vec<String>,
    detail: Option<String>,
    input: Option<String>,
    warning: Option<&'static str>,
    #[serde(flatten)]
    kind: RequestKind,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RequestKind {
    Permission { options: Vec<Choice> },
    Question { fields: Vec<FormField> },
    Link { url: String },
}

#[derive(Debug, Serialize)]
struct Choice {
    id: String,
    label: String,
    effect: Effect,
    /// Whether it also decides later requests.
    is_lasting: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Effect {
    Allow,
    Deny,
    Other,
}

enum Outcome {
    Tool(SelectedPermissionOutcome),
    Generic(acp::PermissionOptionId),
    Cancel,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Answer {
    Choose {
        option: String,
    },
    Submit {
        #[serde(default)]
        values: serde_json::Map<String, serde_json::Value>,
    },
    Decline,
}

pub(super) fn pending(view: &ConversationView, cx: &App) -> Vec<Request> {
    view.pending_requests(cx)
        .into_iter()
        .filter_map(|request| describe(view, &request, cx))
        .collect()
}

fn describe(view: &ConversationView, request: &PendingRequest, cx: &App) -> Option<Request> {
    let thread = request.thread().read(cx);
    let source = thread
        .parent_session_id()
        .is_some()
        .then(|| subagent_label(thread).to_string());
    match request {
        PendingRequest::Permission { id, .. } => {
            let permission = thread.permission_request(*id)?;
            let call = request.tool_call(cx);
            let (title, description) = match permission.generic_request() {
                Some(request) => (request.title.clone(), request.description.clone()),
                None => (call?.label.read(cx).source().to_string(), None),
            };
            let mut access = Vec::new();
            if let Some(acp::RequestPermissionSubject::Command(command)) = permission
                .generic_request()
                .and_then(|request| request.subject.as_ref())
            {
                access.push(format!("Run: {}", command.command));
                access.push(format!("In: {}", command.cwd.0.display()));
            }
            let mut detail = None;
            let mut input = None;
            let mut is_cut = false;
            if let Some(call) = call {
                if permission.generic_request().is_some() {
                    access.push(format!("Tool: {}", call.label.read(cx).source()));
                }
                access.extend(sandbox_access(call));
                let content = call
                    .content()
                    .iter()
                    .map(|content| content.to_markdown(cx))
                    .filter(|content| !content.trim().is_empty())
                    .join("\n\n");
                if content.is_empty() {
                    input = call
                        .raw_input
                        .as_ref()
                        .and_then(|input| serde_json::to_string_pretty(input).ok())
                        .map(|input| cut(input, &mut is_cut));
                } else {
                    detail = Some(cut(content, &mut is_cut));
                }
            }
            let is_allow_blocked = is_allow_blocked(view, request, cx);
            let options = choices(request, cx)
                .into_iter()
                .map(|(choice, _)| choice)
                .filter(|choice| !is_allow_blocked || choice.effect != Effect::Allow)
                .collect();
            Some(Request {
                id: request.id(),
                source,
                title,
                description,
                access,
                detail,
                input,
                warning: if is_allow_blocked {
                    Some(
                        "A name here contains look-alike characters. Check it in Zed on your \
                         computer to allow this.",
                    )
                } else if is_cut {
                    Some("This is too long to show here completely. Zed shows all of it.")
                } else {
                    None
                },
                kind: RequestKind::Permission { options },
            })
        }
        PendingRequest::Question { id, .. } => {
            let (_, question) = thread.elicitation(id)?;
            let kind = match &question.request.mode {
                acp::ElicitationMode::Form(mode) => RequestKind::Question {
                    fields: form_fields(&mode.requested_schema),
                },
                acp::ElicitationMode::Url(mode) => RequestKind::Link {
                    url: mode.url.clone(),
                },
                _ => return None,
            };
            Some(Request {
                id: request.id(),
                source,
                title: question.request.message.clone(),
                description: None,
                access: Vec::new(),
                detail: None,
                input: None,
                warning: None,
                kind,
            })
        }
    }
}

fn cut(text: String, is_cut: &mut bool) -> String {
    match text.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((end, _)) => {
            *is_cut = true;
            text.get(..end).unwrap_or_default().to_string()
        }
        None => text,
    }
}

fn sandbox_access(call: &ToolCall) -> Vec<String> {
    let mut access = Vec::new();
    if let Some(SandboxAuthorizationDetails {
        command,
        network_hosts,
        network_all_hosts,
        allow_fs_write_all,
        unsandboxed,
        write_paths,
        reason,
    }) = &call.sandbox_authorization_details
    {
        access.extend(command.iter().map(|command| format!("Run: {command}")));
        if *unsandboxed {
            access.push("Run without a sandbox".into());
        }
        if *network_all_hosts {
            access.push("Network: any host".into());
        }
        access.extend(network_hosts.iter().map(|host| format!("Network: {host}")));
        if *allow_fs_write_all {
            access.push("Write to any file".into());
        }
        access.extend(write_paths.iter().map(|path| {
            let granted = path.canonical_or_requested();
            if granted == path.requested.as_path() {
                format!("Write to: {}", granted.display())
            } else {
                format!(
                    "Write to: {} (requested as {})",
                    granted.display(),
                    path.requested.display()
                )
            }
        }));
        if !reason.is_empty() {
            access.push(format!("The agent's reason: {reason}"));
        }
    }
    if let Some(details) = &call.sandbox_fallback_authorization_details {
        access.extend(
            details
                .command
                .iter()
                .map(|command| format!("Run without a sandbox: {command}")),
        );
        access.push(format!("Couldn't create a sandbox: {}", details.reason));
    }
    access
}

/// Zed only lets the user allow such a request after they acknowledged the warning in it.
fn is_allow_blocked(view: &ConversationView, request: &PendingRequest, cx: &App) -> bool {
    let thread_view = view
        .thread_view(request.thread().read(cx).session_id())
        .or_else(|| view.root_thread_view());
    request.tool_call(cx).is_some_and(|call| {
        thread_view.is_none_or(|view| view.read(cx).sandbox_confusables_block_allow(call, cx))
    })
}

/// The choices in a fixed order, so that their position identifies them.
fn choices(request: &PendingRequest, cx: &App) -> Vec<(Choice, Outcome)> {
    let PendingRequest::Permission { thread, id } = request else {
        return Vec::new();
    };
    let Some(permission) = thread.read(cx).permission_request(*id) else {
        return Vec::new();
    };
    let mut choices = Vec::new();
    let mut add = |label: String, kind: &acp::PermissionOptionKind, outcome: Outcome| {
        let (effect, is_lasting) = match kind {
            acp::PermissionOptionKind::AllowOnce => (Effect::Allow, false),
            acp::PermissionOptionKind::AllowAlways => (Effect::Allow, true),
            acp::PermissionOptionKind::RejectOnce => (Effect::Deny, false),
            acp::PermissionOptionKind::RejectAlways => (Effect::Deny, true),
            _ => (Effect::Other, false),
        };
        let choice = Choice {
            id: choices.len().to_string(),
            label,
            effect,
            is_lasting,
        };
        choices.push((choice, outcome));
    };
    if let Some(request) = permission.generic_request() {
        for option in &request.options {
            add(
                option.name.clone(),
                &option.kind,
                Outcome::Generic(option.option_id.clone()),
            );
        }
        add(
            "Cancel".into(),
            &acp::PermissionOptionKind::RejectOnce,
            Outcome::Cancel,
        );
    }
    match permission.legacy_options() {
        Some(PermissionOptions::Flat(options)) => {
            for option in options {
                add(
                    option.name.clone(),
                    &option.kind,
                    Outcome::Tool(SelectedPermissionOutcome::new(
                        option.option_id.clone(),
                        option.kind.clone(),
                    )),
                );
            }
        }
        Some(
            PermissionOptions::Dropdown(options)
            | PermissionOptions::DropdownWithPatterns {
                choices: options, ..
            },
        ) => {
            for option in options {
                for (verb, is_allow, kind) in [
                    ("Allow", true, &option.allow.kind),
                    ("Deny", false, &option.deny.kind),
                ] {
                    add(
                        format!("{verb}: {}", option.label()),
                        kind,
                        Outcome::Tool(option.build_outcome(is_allow)),
                    );
                }
            }
        }
        None => {}
    }
    choices
}

pub(super) fn answer(
    view: &Entity<ConversationView>,
    request_id: &str,
    answer: Answer,
    cx: &mut App,
) -> Result<()> {
    let conversation_view = view.read(cx);
    let request = conversation_view
        .pending_requests(cx)
        .into_iter()
        .find(|request| request.id() == request_id)
        .context("This was already answered or is no longer needed.")?;
    let conversation = conversation_view
        .conversation()
        .context("The agent isn't connected.")?
        .clone();
    let session_id = request.thread().read(cx).session_id().clone();
    match (&request, answer) {
        (PendingRequest::Permission { id, .. }, Answer::Choose { option }) => {
            let is_allow_blocked = is_allow_blocked(conversation_view, &request, cx);
            let (choice, outcome) = choices(&request, cx)
                .into_iter()
                .find(|(choice, _)| choice.id == option)
                .context("This choice isn't available.")?;
            if is_allow_blocked && choice.effect == Effect::Allow {
                bail!("Check the warning in Zed on your computer to allow this.");
            }
            conversation.update(cx, |conversation, cx| match outcome {
                Outcome::Tool(outcome) => {
                    conversation.authorize_permission_request(session_id, *id, outcome, cx)
                }
                Outcome::Generic(option) => {
                    conversation.select_permission_option(&session_id, *id, option, cx)
                }
                Outcome::Cancel => conversation.cancel_permission_request(&session_id, *id, cx),
            });
        }
        (PendingRequest::Question { id, thread }, answer) => {
            let action = match answer {
                Answer::Decline => acp::ElicitationAction::Decline,
                Answer::Submit { values } => {
                    let (_, question) = thread
                        .read(cx)
                        .elicitation(id)
                        .context("This was already answered.")?;
                    let accept = acp::ElicitationAcceptAction::new();
                    acp::ElicitationAction::Accept(match &question.request.mode {
                        acp::ElicitationMode::Form(mode) => {
                            let content = ElicitationFormSubmission::from_values(
                                &mode.requested_schema,
                                &values,
                                question.v1_string_patterns.clone(),
                            )
                            .validate(&mode.requested_schema)
                            .map_err(|errors| {
                                anyhow::anyhow!("{}", errors.values().sorted().join("\n"))
                            })?;
                            accept.content(content)
                        }
                        _ => accept,
                    })
                }
                Answer::Choose { .. } => bail!("This question needs an answer, not a choice."),
            };
            let id = id.clone();
            conversation
                .update(cx, |conversation, cx| {
                    conversation.respond_to_elicitation(
                        session_id,
                        id,
                        acp::CreateElicitationResponse::new(action),
                        cx,
                    )
                })
                .context("The agent isn't connected.")?;
        }
        (PendingRequest::Permission { .. }, _) => bail!("Choose one of the options."),
    }
    Ok(())
}
