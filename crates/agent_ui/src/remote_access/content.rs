//! Turns what a thread contains into something a page on another device can show.

use crate::conversation_view::{ConversationView, thread_view::subagent_label};
use acp_thread::{
    AcpThread, AgentThreadEntry, AssistantMessageChunk, ContentBlockView, ContextCompactionStatus,
    MessageContent, ToolCall, ToolCallContent, ToolCallStatus, diff_change_label,
};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Hsla, Image, Task, rgb};
use itertools::Itertools as _;
use language::unified_diff;
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_ENTRIES: usize = 80;
const MAX_DETAIL_CHARS: usize = 50_000;
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
    User {
        text: String,
        images: Vec<String>,
        files: Vec<String>,
    },
    Agent {
        parts: Vec<Part>,
    },
    Tool {
        text: String,
        status: &'static str,
    },
    /// Something that isn't part of the conversation between the user and the agent.
    Note {
        title: String,
        text: String,
    },
}

#[derive(Debug, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Part {
    Text {
        text: String,
    },
    /// Only its size, because it is long and rarely read. The page asks for it when needed.
    Thought {
        size: usize,
    },
    Image {
        id: String,
    },
}

/// What the page only asks for once the user opens an entry.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Detail {
    Text {
        text: String,
        is_cut: bool,
    },
    Input {
        text: String,
        is_cut: bool,
    },
    Image {
        id: String,
    },
    Diff {
        title: String,
        diff: String,
        is_cut: bool,
    },
    Output {
        text: String,
        is_cut: bool,
        exit_code: Option<i64>,
    },
}

pub(super) fn recent_entries(thread: &AcpThread, cx: &App) -> (Vec<(usize, Entry)>, bool) {
    let entries = thread.entries();
    let skipped = entries.len().saturating_sub(MAX_ENTRIES);
    let recent = entries
        .iter()
        .enumerate()
        .skip(skipped)
        .filter_map(|(index, entry)| Some((index, describe(entry, cx)?)))
        .collect();
    (recent, skipped > 0)
}

fn describe(entry: &AgentThreadEntry, cx: &App) -> Option<Entry> {
    match entry {
        AgentThreadEntry::UserMessage(message) => {
            let mut text = Vec::new();
            let mut images = Vec::new();
            let mut files = Vec::new();
            for block in message.content.blocks() {
                if let Some((image, _)) = block.image() {
                    images.push(image_id(image));
                } else if let Some(link) = block.resource_link() {
                    files.push(link.name.clone());
                } else {
                    text.push(block.to_markdown(cx));
                }
            }
            let text = text
                .into_iter()
                .filter(|text| !text.is_empty())
                .join("\n\n");
            let is_empty = text.trim().is_empty() && images.is_empty() && files.is_empty();
            (!is_empty).then_some(Entry::User {
                text,
                images,
                files,
            })
        }
        AgentThreadEntry::AssistantMessage(message) => {
            let mut parts = Vec::new();
            for chunk in &message.chunks {
                match chunk {
                    AssistantMessageChunk::Message { block, .. } => {
                        parts.extend(block.blocks().filter_map(|block| message_part(block, cx)))
                    }
                    AssistantMessageChunk::Thought { block, .. } => {
                        let size = thought_text(block, cx).len();
                        match parts.last_mut() {
                            _ if size == 0 => {}
                            Some(Part::Thought { size: total }) => *total += size,
                            _ => parts.push(Part::Thought { size }),
                        }
                    }
                }
            }
            (!parts.is_empty()).then_some(Entry::Agent { parts })
        }
        AgentThreadEntry::ToolCall(call) => {
            let text = call.label.read(cx).source().to_string();
            (!text.trim().is_empty()).then(|| Entry::Tool {
                text,
                status: match call.status() {
                    ToolCallStatus::WaitingForConfirmation => "waiting",
                    ToolCallStatus::Pending
                    | ToolCallStatus::InProgress
                    | ToolCallStatus::Paused => "running",
                    ToolCallStatus::Completed => "done",
                    ToolCallStatus::Failed => "failed",
                    ToolCallStatus::Rejected | ToolCallStatus::Canceled => "stopped",
                },
            })
        }
        AgentThreadEntry::SessionMessage(message) => {
            let text = message.content.to_markdown(cx);
            (!text.trim().is_empty()).then(|| Entry::Note {
                title: "Message between agents".into(),
                text,
            })
        }
        AgentThreadEntry::ContextCompaction(compaction) => Some(Entry::Note {
            title: match compaction.status {
                ContextCompactionStatus::InProgress => "Summarizing the conversation so far",
                ContextCompactionStatus::Failed => "Summarizing the conversation failed",
                ContextCompactionStatus::Canceled => "Summarizing the conversation was canceled",
                _ => "Summarized the conversation so far",
            }
            .into(),
            text: match &compaction.error {
                Some(error) => error.read(cx).source().to_string(),
                None => compaction.summary.to_markdown(cx),
            },
        }),
        // Shown as a request while it needs an answer.
        AgentThreadEntry::Elicitation(_) => None,
    }
}

fn message_part(block: ContentBlockView, cx: &App) -> Option<Part> {
    if let Some((image, _)) = block.image() {
        return Some(Part::Image {
            id: image_id(image),
        });
    }
    let text = block.to_markdown(cx);
    (!text.trim().is_empty()).then(|| Part::Text { text: text.into() })
}

fn thought_text(block: &MessageContent, cx: &App) -> String {
    let text = block.to_markdown(cx);
    if text.trim().is_empty() {
        String::new()
    } else {
        text
    }
}

pub(super) fn details(
    view: &ConversationView,
    index: usize,
    cx: &App,
) -> Result<serde_json::Value> {
    let thread = view.root_thread(cx).context("This thread isn't open.")?;
    let entry = thread.read(cx).entries().get(index);
    Ok(match entry.context("This is no longer in the thread.")? {
        AgentThreadEntry::AssistantMessage(message) => {
            // Grouped like the parts of the entry.
            let mut thoughts = Vec::<String>::new();
            let mut is_new = true;
            for chunk in &message.chunks {
                match chunk {
                    AssistantMessageChunk::Thought { block, .. } => {
                        let text = thought_text(block, cx);
                        if text.is_empty() {
                            continue;
                        }
                        match thoughts.last_mut() {
                            Some(last) if !is_new => {
                                last.push_str("\n\n");
                                last.push_str(&text);
                            }
                            _ => thoughts.push(text),
                        }
                        is_new = false;
                    }
                    AssistantMessageChunk::Message { block, .. } => {
                        is_new |= block
                            .blocks()
                            .any(|block| message_part(block, cx).is_some());
                    }
                }
            }
            serde_json::json!({ "thoughts": thoughts })
        }
        AgentThreadEntry::ToolCall(call) => {
            serde_json::json!({ "details": tool_details(view, call, cx) })
        }
        _ => serde_json::json!({}),
    })
}

fn tool_details(view: &ConversationView, call: &ToolCall, cx: &App) -> Vec<Detail> {
    let mut details = Vec::new();
    let shows_input = !call.content().iter().any(|content| {
        matches!(
            content,
            ToolCallContent::Diff(_)
                | ToolCallContent::LegacyDiff { .. }
                | ToolCallContent::DiffPatch { .. }
                | ToolCallContent::Terminal { .. }
        )
    });
    if shows_input
        && let Some(input) = &call.raw_input
        && !matches!(input, serde_json::Value::Null)
        && let Ok(input) = serde_json::to_string_pretty(input)
        && input != "{}"
    {
        let (text, is_cut) = cut_end(input);
        details.push(Detail::Input { text, is_cut });
    }
    for content in call.content() {
        details.push(match content {
            ToolCallContent::Diff(diff) | ToolCallContent::LegacyDiff { diff, .. } => {
                let diff = diff.read(cx);
                let (text, is_cut) = cut_end(unified_diff(diff.base_text(), &diff.new_text(cx)));
                Detail::Diff {
                    title: diff.file_path(cx).unwrap_or_default(),
                    diff: text,
                    is_cut,
                }
            }
            ToolCallContent::DiffPatch { source, .. } => {
                let patch = source.patch.as_ref().map(|patch| patch.text.clone());
                let (diff, is_cut) = cut_end(patch.unwrap_or_default());
                Detail::Diff {
                    title: source.changes.iter().map(diff_change_label).join("\n"),
                    diff,
                    is_cut,
                }
            }
            ToolCallContent::Terminal { terminal, .. } => {
                let terminal = terminal.read(cx);
                let (text, is_cut) = cut_start(terminal.inner().read(cx).get_content());
                Detail::Output {
                    text,
                    is_cut,
                    exit_code: terminal
                        .output()
                        .and_then(|output| output.exit_status.exit_code),
                }
            }
            ToolCallContent::SessionReference(reference) => Detail::Text {
                text: subagent_text(view, &reference.session_id, cx),
                is_cut: false,
            },
            content => {
                if let Some((image, _)) = content.image() {
                    Detail::Image {
                        id: image_id(image),
                    }
                } else {
                    let (text, is_cut) = cut_end(content.to_markdown(cx));
                    if text.trim().is_empty() {
                        continue;
                    }
                    Detail::Text { text, is_cut }
                }
            }
        });
    }
    details
}

fn subagent_text(view: &ConversationView, session_id: &acp::SessionId, cx: &App) -> String {
    let Some(thread) = view.thread_view(session_id) else {
        return "This subagent isn't open.".into();
    };
    let thread = thread.read(cx).thread.read(cx);
    let answer = thread.entries().iter().rev().find_map(|entry| match entry {
        AgentThreadEntry::AssistantMessage(message) => {
            let text = message
                .chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. } => Some(block.to_markdown(cx)),
                    AssistantMessageChunk::Thought { .. } => None,
                })
                .join("\n\n");
            (!text.trim().is_empty()).then_some(text)
        }
        _ => None,
    });
    format!(
        "**{}**\n\n{}",
        subagent_label(thread),
        answer.unwrap_or_else(|| "No answer yet.".into())
    )
}

/// Keeps the end, which is where a command says how it went.
fn cut_start(text: String) -> (String, bool) {
    let text = text.trim_end();
    match text.char_indices().rev().nth(MAX_DETAIL_CHARS) {
        Some((start, _)) => (text.get(start..).unwrap_or_default().into(), true),
        None => (text.into(), false),
    }
}

fn cut_end(text: String) -> (String, bool) {
    match text.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((end, _)) => (text.get(..end).unwrap_or_default().into(), true),
        None => (text, false),
    }
}

fn image_id(image: &Image) -> String {
    format!("{:x}", image.id)
}

pub(crate) struct ImageFile {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

pub(super) fn image(
    view: &ConversationView,
    index: usize,
    id: &str,
    cx: &App,
) -> Result<ImageFile> {
    let thread = view.root_thread(cx).context("This thread isn't open.")?;
    let entry = thread.read(cx).entries().get(index);
    let content_image = |content: &MessageContent| -> Option<Arc<Image>> {
        content
            .blocks()
            .filter_map(|block| Some(block.image()?.0.clone()))
            .find(|image| image_id(image) == id)
    };
    let image = match entry.context("This is no longer in the thread.")? {
        AgentThreadEntry::UserMessage(message) => content_image(&message.content),
        AgentThreadEntry::AssistantMessage(message) => {
            message.chunks.iter().find_map(|chunk| match chunk {
                AssistantMessageChunk::Message { block, .. }
                | AssistantMessageChunk::Thought { block, .. } => content_image(block),
            })
        }
        AgentThreadEntry::ToolCall(call) => call
            .content()
            .iter()
            .filter_map(|content| Some(content.image()?.0.clone()))
            .find(|image| image_id(image) == id),
        _ => None,
    };
    let image = image.context("This image is no longer in the thread.")?;
    Ok(ImageFile {
        mime_type: image.format.mime_type().to_string(),
        bytes: image.bytes.clone(),
    })
}

/// Reads an image that an agent links to in its text. Agents choose these paths, so only
/// images inside the thread's project are read.
pub(super) fn linked_image(
    view: &ConversationView,
    path: &str,
    cx: &App,
) -> Task<Result<ImageFile>> {
    let roots = view.code_span_resolver.worktree_roots(cx);
    let path = PathBuf::from(path.strip_prefix("file://").unwrap_or(path));
    cx.background_spawn(async move { read_image_in(&roots, &path) })
}

fn read_image_in(roots: &[PathBuf], path: &Path) -> Result<ImageFile> {
    let mime_type = match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => anyhow::bail!("This isn't an image."),
    };
    let path = roots
        .iter()
        .filter_map(|root| Some((root.canonicalize().ok()?, root.join(path))))
        // Resolves links and `..`, so that they can't lead out of the project.
        .filter_map(|(root, path)| Some((root, path.canonicalize().ok()?)))
        .find_map(|(root, path)| path.starts_with(root).then_some(path))
        .context("This image isn't in the project.")?;
    let size = std::fs::metadata(&path)?.len();
    ensure!(size <= MAX_IMAGE_BYTES, "This image is too large.");
    Ok(ImageFile {
        mime_type: mime_type.into(),
        bytes: std::fs::read(&path)?,
    })
}

/// Uses the colors of the page instead of those of Zed.
pub(super) fn diagram(source: String, is_dark: bool, cx: &App) -> Task<Result<ImageFile>> {
    let renderer = cx.svg_renderer();
    let color = |light: u32, dark: u32| Hsla::from(rgb(if is_dark { dark } else { light }));
    let accents = [
        color(0x1259c3, 0x7db2ff),
        color(0x1b7a3d, 0x7bd99a),
        color(0xa33c00, 0xffab70),
        color(0x7a3fb5, 0xc9a2ff),
        color(0x00737a, 0x6fd6dc),
        color(0xb3261e, 0xff9d94),
        color(0x7d6300, 0xe3c55b),
        color(0xa32670, 0xff9bd0),
    ];
    let theme = mermaid_render::MermaidTheme {
        dark_mode: is_dark,
        font_family: "system-ui".into(),
        background: color(0xffffff, 0x0e1113),
        surface: color(0xeef1f3, 0x1f2428),
        container: color(0xf6f8f9, 0x161a1d),
        border: color(0x98a4ac, 0x58636b),
        text: color(0x14181b, 0xeceff1),
        warning: color(0xa33c00, 0xffab70),
        error: color(0xb3261e, 0xff9d94),
        accents,
    };
    cx.background_spawn(async move {
        let svg = mermaid_render::render_to_svg(&source, &theme, &renderer)?;
        Ok(ImageFile {
            mime_type: "image/svg+xml".into(),
            bytes: svg.into_bytes(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_images_are_only_read_inside_the_project() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let project = folder.path().join("project");
        std::fs::create_dir_all(project.join("docs"))?;
        for file in [
            "project/docs/chart.png",
            "project/secret.txt",
            "outside.png",
        ] {
            std::fs::write(folder.path().join(file), "abc")?;
        }
        let roots = [project.clone()];
        for path in [Path::new("docs/chart.png"), &project.join("docs/chart.png")] {
            let image = read_image_in(&roots, path)?;
            assert_eq!(image.mime_type, "image/png");
            assert_eq!(image.bytes, b"abc");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.path().join("outside.png"), project.join("link.png"))?;
        for path in [
            Path::new("../outside.png"),
            &folder.path().join("outside.png"),
            Path::new("link.png"),
            Path::new("secret.txt"),
            Path::new("gone.png"),
        ] {
            assert!(read_image_in(&roots, path).is_err(), "{path:?}");
        }
        Ok(())
    }

    #[test]
    fn long_details_keep_the_part_that_matters() {
        let long = format!("start{}end", "é".repeat(MAX_DETAIL_CHARS));
        let (output, is_cut) = cut_start(format!("{long}\n\n"));
        assert!(is_cut && output.ends_with("end") && !output.contains("start"));
        let (diff, is_cut) = cut_end(long);
        assert!(is_cut && diff.starts_with("start") && !diff.contains("end"));
        assert_eq!(cut_start("short\n".into()), ("short".into(), false));
        assert_eq!(cut_end("short".into()), ("short".into(), false));
    }
}
