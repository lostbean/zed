//! The settings of a thread that a remote page can change, and how far the thread is.

use crate::{
    conversation_view::ConversationView,
    profile_selector::ProfileProvider as _,
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
    thread_pull_requests::{
        ChecksState, PullRequestState, PullRequestStatus, PullRequestStatusStore,
    },
};
use acp_thread::{AcpThread, AgentModelId, AgentModelInfo, AgentModelList, PlanContent};
use agent_client_protocol::v2::schema as acp;
use agent_settings::{AgentProfile, AgentProfileId};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use gpui::{App, AsyncApp, Entity};
use serde::{Deserialize, Serialize};

const MODEL: &str = "model";
const THINKING: &str = "thinking";
const EFFORT: &str = "effort";
const MODE: &str = "mode";
const PROFILE: &str = "profile";
const OPTION_PREFIX: &str = "option:";

#[derive(Debug, Serialize)]
struct Setting {
    id: String,
    name: String,
    description: Option<String>,
    is_read_only: bool,
    #[serde(flatten)]
    kind: SettingKind,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SettingKind {
    Choice { value: String, groups: Vec<Group> },
    Toggle { value: bool },
}

#[derive(Debug, Serialize)]
struct Group {
    name: Option<String>,
    choices: Vec<Choice>,
}

#[derive(Debug, Serialize)]
struct Choice {
    value: String,
    name: String,
    description: Option<String>,
    /// Why it can't be chosen.
    problem: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub(crate) enum NewValue {
    Toggle(bool),
    Choice(String),
}

/// What is always visible. The rest is only loaded while the user looks at it.
#[derive(Debug, Serialize)]
pub(super) struct Overview {
    model: Option<String>,
    /// How full the context window is, from 0 to 100.
    context_percent: Option<u64>,
    pull_requests: usize,
    needs_attention: bool,
}

pub(super) fn overview(view: &ConversationView, cx: &App) -> Overview {
    let statuses = PullRequestStatusStore::try_global(cx);
    let pull_requests = ThreadMetadataStore::global(cx)
        .read(cx)
        .pull_requests(view.thread_id);
    let (mut count, mut needs_attention) = (0, false);
    for pull_request in pull_requests {
        count += 1;
        needs_attention |= statuses
            .as_ref()
            .and_then(|statuses| statuses.read(cx).status(pull_request))
            .is_some_and(PullRequestStatus::needs_attention);
    }
    Overview {
        model: model_name(view, cx),
        context_percent: view
            .root_thread(cx)
            .and_then(|thread| context_percent(thread.read(cx))),
        pull_requests: count,
        needs_attention,
    }
}

fn context_percent(thread: &AcpThread) -> Option<u64> {
    let usage = thread.token_usage()?;
    let max = usage.max_tokens.filter(|max| *max > 0)?;
    Some((usage.used_tokens? * 100 / max).min(100))
}

fn model_name(view: &ConversationView, cx: &App) -> Option<String> {
    if let Some(thread) = native_thread(view, cx) {
        return Some(thread.read(cx).model()?.name().0.to_string());
    }
    let thread = view.root_thread(cx)?;
    let thread = thread.read(cx);
    let options = thread
        .connection()
        .session_config_options(thread.session_id(), cx)?
        .config_options();
    options
        .into_iter()
        .filter(|option| option.category == Some(acp::SessionConfigOptionCategory::Model))
        .find_map(|option| {
            let SettingKind::Choice { value, groups } = describe_option(option, false)?.kind else {
                return None;
            };
            groups
                .into_iter()
                .flat_map(|group| group.choices)
                .find_map(|choice| (choice.value == value).then_some(choice.name))
        })
}

fn native_thread(view: &ConversationView, cx: &App) -> Option<Entity<agent::Thread>> {
    view.root_thread_view()?.read(cx).as_native_thread(cx)
}

pub(crate) async fn read(
    thread_id: ThreadId,
    view: Entity<ConversationView>,
    cx: &mut AsyncApp,
) -> Result<serde_json::Value> {
    let settings = settings(&view, cx).await?;
    let (usage, plan, pull_requests) = cx.update(|cx| {
        let thread = view.read(cx).root_thread(cx);
        let thread = thread.as_ref().map(|thread| thread.read(cx));
        (
            thread.and_then(|thread| describe_usage(thread)),
            thread.and_then(|thread| describe_plan(thread, cx)),
            describe_pull_requests(thread_id, cx),
        )
    });
    Ok(serde_json::json!({
        "settings": settings,
        "usage": usage,
        "plan": plan,
        "pull_requests": pull_requests,
    }))
}

async fn settings(view: &Entity<ConversationView>, cx: &mut AsyncApp) -> Result<Vec<Setting>> {
    let (options, selector, modes) = cx.update(|cx| {
        let thread = view
            .read(cx)
            .root_thread(cx)
            .context("This thread isn't connected to its agent yet.")?;
        let thread = thread.read(cx);
        let connection = thread.connection();
        let session_id = thread.session_id();
        anyhow::Ok((
            connection.session_config_options(session_id, cx),
            connection.model_selector(session_id),
            connection.session_modes(session_id, cx),
        ))
    })?;
    // Agents that report options include the model and the mode in them.
    if let Some(options) = options {
        let is_read_only = options.is_read_only();
        return Ok(options
            .config_options()
            .into_iter()
            .filter_map(|option| describe_option(option, is_read_only))
            .collect());
    }

    let mut settings = Vec::new();
    if let Some(selector) = selector {
        let (models, selected) =
            cx.update(|cx| (selector.list_models(cx), selector.selected_model(cx)));
        settings.push(Setting {
            id: MODEL.into(),
            name: "Model".into(),
            description: None,
            is_read_only: false,
            kind: SettingKind::Choice {
                value: selected
                    .await
                    .map(|model| model.id.as_str().to_string())
                    .unwrap_or_default(),
                groups: match models.await? {
                    AgentModelList::Flat(models) => vec![Group {
                        name: None,
                        choices: models.into_iter().map(describe_model).collect(),
                    }],
                    AgentModelList::Grouped(groups) => groups
                        .into_iter()
                        .map(|(name, models)| Group {
                            name: Some(name.0.to_string()),
                            choices: models.into_iter().map(describe_model).collect(),
                        })
                        .collect(),
                },
            },
        });
    }
    if let Some(modes) = modes {
        settings.push(choice(
            MODE,
            "Mode",
            modes.current_mode().0.to_string(),
            modes.all_modes().into_iter().map(describe_value).collect(),
        ));
    }
    cx.update(|cx| {
        if let Some(thread) = native_thread(view.read(cx), cx) {
            settings.extend(native_settings(&thread, cx));
        }
    });
    Ok(settings)
}

fn native_settings(thread: &Entity<agent::Thread>, cx: &App) -> Vec<Setting> {
    let mut settings = Vec::new();
    if let Some(model) = thread.read(cx).model()
        && model.supports_thinking()
    {
        let thread = thread.read(cx);
        let effort = thread.thinking_effort();
        let levels = model.supported_effort_levels();
        let can_disable =
            model.supports_disabling_thinking_at_effort(effort.map(|effort| effort.as_str()));
        let is_thinking = thread.thinking_enabled() || !can_disable;
        if can_disable || levels.is_empty() {
            settings.push(Setting {
                id: THINKING.into(),
                name: "Thinking".into(),
                description: None,
                is_read_only: !can_disable,
                kind: SettingKind::Toggle { value: is_thinking },
            });
        }
        if is_thinking && !levels.is_empty() {
            let effort = effort
                .cloned()
                .or_else(|| Some(model.default_effort_level()?.value.to_string()));
            settings.push(choice(
                EFFORT,
                "Effort",
                effort.unwrap_or_default(),
                levels
                    .into_iter()
                    .map(|level| Choice {
                        value: level.value.to_string(),
                        name: level.name.to_string(),
                        description: None,
                        problem: None,
                    })
                    .collect(),
            ));
        }
    }
    if thread.profiles_supported(cx) {
        settings.push(choice(
            PROFILE,
            "Profile",
            thread.profile_id(cx).0.to_string(),
            AgentProfile::available_profiles(cx)
                .into_iter()
                .map(|(id, name)| Choice {
                    value: id.0.to_string(),
                    name: name.to_string(),
                    description: None,
                    problem: None,
                })
                .collect(),
        ));
    }
    settings
}

fn choice(id: &str, name: &str, value: String, choices: Vec<Choice>) -> Setting {
    Setting {
        id: id.into(),
        name: name.into(),
        description: None,
        is_read_only: false,
        kind: SettingKind::Choice {
            value,
            groups: vec![Group {
                name: None,
                choices,
            }],
        },
    }
}

fn describe_model(model: AgentModelInfo) -> Choice {
    Choice {
        value: model.id.as_str().to_string(),
        name: model.name.to_string(),
        description: model.description.map(|description| description.to_string()),
        problem: model.disabled.map(|reason| reason.0.to_string()),
    }
}

fn describe_value(option: acp::SessionConfigSelectOption) -> Choice {
    Choice {
        value: option.value.0.to_string(),
        name: option.name,
        description: option.description,
        problem: None,
    }
}

fn describe_option(option: acp::SessionConfigOption, is_read_only: bool) -> Option<Setting> {
    let kind = match option.kind {
        acp::SessionConfigKind::Select(select) => SettingKind::Choice {
            value: select.current_value.0.to_string(),
            groups: match select.options {
                acp::SessionConfigSelectOptions::Ungrouped(options) => vec![Group {
                    name: None,
                    choices: options.into_iter().map(describe_value).collect(),
                }],
                acp::SessionConfigSelectOptions::Grouped(groups) => groups
                    .into_iter()
                    .map(|group| Group {
                        name: Some(group.name),
                        choices: group.options.into_iter().map(describe_value).collect(),
                    })
                    .collect(),
                _ => return None,
            },
        },
        acp::SessionConfigKind::Boolean(toggle) => SettingKind::Toggle {
            value: toggle.current_value,
        },
        _ => return None,
    };
    Some(Setting {
        id: format!("{OPTION_PREFIX}{}", option.config_id.0),
        name: option.name,
        description: option.description,
        is_read_only,
        kind,
    })
}

/// Only changes this thread, not the user's defaults: a quick change from another device
/// shouldn't surprise them in their next thread.
pub(crate) async fn change(
    view: Entity<ConversationView>,
    id: &str,
    value: NewValue,
    cx: &mut AsyncApp,
) -> Result<()> {
    let settings = settings(&view, cx).await?;
    let setting = settings
        .iter()
        .find(|setting| setting.id == id)
        .context("This thread no longer has this setting.")?;
    ensure!(!setting.is_read_only, "This setting can't be changed.");
    match (&setting.kind, &value) {
        (SettingKind::Toggle { .. }, NewValue::Toggle(_)) => {}
        (SettingKind::Choice { groups, .. }, NewValue::Choice(value)) => {
            let choice = groups
                .iter()
                .flat_map(|group| &group.choices)
                .find(|choice| choice.value == *value)
                .context("This is no longer available.")?;
            if let Some(problem) = &choice.problem {
                bail!("{problem}");
            }
        }
        _ => bail!("Zed doesn't understand this. Reload the page."),
    }

    let changing = cx.update(|cx| {
        let thread = view
            .read(cx)
            .root_thread(cx)
            .context("This thread isn't connected to its agent.")?;
        let thread = thread.read(cx);
        let connection = thread.connection().clone();
        let session_id = thread.session_id().clone();
        if let Some(id) = id.strip_prefix(OPTION_PREFIX) {
            let options = connection
                .session_config_options(&session_id, cx)
                .context("This thread no longer has this setting.")?;
            let value = match value {
                NewValue::Toggle(value) => acp::SessionConfigOptionValue::Boolean { value },
                NewValue::Choice(value) => acp::SessionConfigOptionValue::Id {
                    value: acp::SessionConfigValueId::new(value),
                },
            };
            let changing = options.set_config_option(acp::SessionConfigId::new(id), value, cx);
            return Ok(cx.spawn(async move |_| changing.await.map(|_| ())));
        }
        match (id, value) {
            (MODEL, NewValue::Choice(value)) => {
                let selector = connection
                    .model_selector(&session_id)
                    .context("This thread no longer has this setting.")?;
                selector.mark_thread_only(cx);
                return Ok(selector.select_model(AgentModelId::new(value), cx));
            }
            (MODE, NewValue::Choice(value)) => {
                let modes = connection
                    .session_modes(&session_id, cx)
                    .context("This thread no longer has this setting.")?;
                return Ok(modes.set_mode(acp::SessionConfigValueId::new(value), cx));
            }
            (id, value) => {
                let thread = native_thread(view.read(cx), cx)
                    .context("This thread no longer has this setting.")?;
                thread.update(cx, |thread, cx| {
                    thread.mark_thread_only(cx);
                    match (id, value) {
                        (THINKING, NewValue::Toggle(value)) => {
                            thread.set_thinking_enabled(value, cx)
                        }
                        (EFFORT, NewValue::Choice(value)) => {
                            thread.set_thinking_effort(Some(value), cx)
                        }
                        (PROFILE, NewValue::Choice(value)) => {
                            thread.set_profile(AgentProfileId(value.into()), cx)
                        }
                        _ => return Err(anyhow!("Zed doesn't understand this. Reload the page.")),
                    }
                    Ok(())
                })?;
            }
        }
        anyhow::Ok(gpui::Task::ready(Ok(())))
    })?;
    changing.await
}

fn describe_usage(thread: &AcpThread) -> Option<serde_json::Value> {
    let usage = thread.token_usage();
    let cost = thread.cost();
    if usage.is_none() && cost.is_none() {
        return None;
    }
    Some(serde_json::json!({
        "used": usage.and_then(|usage| usage.used_tokens),
        "max": usage.and_then(|usage| usage.max_tokens),
        "percent": context_percent(thread),
        "cost": cost.map(|cost| serde_json::json!({
            "amount": cost.amount,
            "currency": cost.currency,
        })),
    }))
}

fn describe_plan(thread: &AcpThread, cx: &App) -> Option<serde_json::Value> {
    let plan = thread.plan().filter(|plan| !plan.is_empty(cx))?;
    Some(match &plan.content {
        PlanContent::Items(entries) => {
            let items = entries
                .iter()
                .map(|entry| {
                    let status = match &entry.source.status {
                        acp::PlanEntryStatus::Completed => "done",
                        acp::PlanEntryStatus::InProgress => "running",
                        acp::PlanEntryStatus::Cancelled => "stopped",
                        _ => "pending",
                    };
                    serde_json::json!({ "text": entry.content.read(cx).source(), "status": status })
                })
                .collect::<Vec<_>>();
            serde_json::json!({ "items": items })
        }
        PlanContent::Markdown { markdown, .. } => {
            serde_json::json!({ "text": markdown.read(cx).source() })
        }
    })
}

fn describe_pull_requests(thread_id: ThreadId, cx: &App) -> Vec<serde_json::Value> {
    let statuses = PullRequestStatusStore::try_global(cx);
    ThreadMetadataStore::global(cx)
        .read(cx)
        .pull_requests(thread_id)
        .map(|pull_request| {
            let status = statuses
                .as_ref()
                .and_then(|statuses| statuses.read(cx).status(pull_request));
            serde_json::json!({
                "url": pull_request.url(),
                "name": format!("{}#{}", pull_request.repo, pull_request.number),
                "status": status.map(describe_status),
            })
        })
        .collect()
}

fn describe_status(status: &PullRequestStatus) -> serde_json::Value {
    let failed_checks = status
        .failed_checks
        .iter()
        .map(|check| serde_json::json!({ "name": check.name, "url": check.url }))
        .collect::<Vec<_>>();
    serde_json::json!({
        "title": status.title,
        "state": match status.state {
            PullRequestState::Open if status.is_draft => "Draft",
            PullRequestState::Open => "Open",
            PullRequestState::Closed => "Closed",
            PullRequestState::Merged => "Merged",
        },
        "is_open": status.state == PullRequestState::Open,
        "added": status.lines_added,
        "removed": status.lines_removed,
        "checks": status.checks.map(|checks| match checks {
            ChecksState::Pending => "running",
            ChecksState::Passed => "passed",
            ChecksState::Failed => "failed",
        }),
        "failed_checks": failed_checks,
        "has_conflicts": status.has_conflicts == Some(true),
        "changes_requested": status.changes_requested,
        "approved": status.approved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn options_of_agents_become_settings() {
        let option = |config: serde_json::Value| {
            let option = serde_json::from_value(config).expect("option");
            serde_json::to_value(describe_option(option, false)).expect("setting")
        };
        let setting = option(json!({
            "configId": "effort",
            "name": "Effort",
            "type": "select",
            "currentValue": "high",
            "options": [
                { "value": "low", "name": "Low" },
                { "value": "high", "name": "High", "description": "Slower" },
            ],
        }));
        assert_eq!(setting["id"], json!("option:effort"));
        assert_eq!(setting["kind"], json!("choice"));
        assert_eq!(setting["value"], json!("high"));
        assert_eq!(
            setting["groups"][0]["choices"][1],
            json!({ "value": "high", "name": "High", "description": "Slower", "problem": null })
        );
        let setting = option(json!({
            "configId": "fast",
            "name": "Fast",
            "type": "boolean",
            "currentValue": true,
        }));
        assert_eq!(setting["kind"], json!("toggle"));
        assert_eq!(setting["value"], json!(true));
    }
}
