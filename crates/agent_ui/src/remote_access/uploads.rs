//! Receives recordings and files in pieces, so that losing the connection only costs the piece that was
//! on its way.

use crate::{message_editor::SessionCapabilities, thread_family::text_block};
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use collections::IndexMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, Global, Task};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;

type Transcription = Shared<Task<Result<String, Arc<str>>>>;

#[derive(Default)]
struct Uploads(IndexMap<String, Upload>);

impl Global for Uploads {}

#[derive(Default)]
struct Upload {
    bytes: Vec<u8>,
    transcription: Option<Transcription>,
}

/// Returns how much of the upload has arrived, which is where the next piece has to start.
/// A piece that starts elsewhere is ignored: either it already arrived, or Zed restarted and
/// lost the ones before it.
pub(super) fn add_piece(id: String, offset: usize, piece: &[u8], cx: &mut App) -> Result<usize> {
    let uploads = &mut cx.default_global::<Uploads>().0;
    let upload = uploads.entry(id.clone()).or_default();
    if offset == upload.bytes.len() {
        if offset + piece.len() > MAX_UPLOAD_BYTES {
            bail!("This is too large to send.");
        }
        upload.bytes.extend_from_slice(piece);
    }
    let received = upload.bytes.len();

    let mut total = uploads
        .values()
        .map(|upload| upload.bytes.len())
        .sum::<usize>();
    while total > MAX_TOTAL_BYTES
        && let Some(oldest) = uploads.keys().position(|other| *other != id)
        && let Some((_, removed)) = uploads.shift_remove_index(oldest)
    {
        total -= removed.bytes.len();
    }
    Ok(received)
}

#[derive(Debug, Deserialize, PartialEq)]
pub(crate) struct Attachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: usize,
}

#[derive(Debug, Serialize)]
pub(super) struct Missing {
    id: String,
    received: usize,
}

pub(super) struct File {
    pub id: String,
    name: String,
    mime_type: String,
    bytes: Vec<u8>,
    path: PathBuf,
}

/// Fails with the uploads that the page has to complete first.
pub(super) fn files(
    attachments: &[Attachment],
    cx: &mut App,
) -> Result<Result<Vec<File>, Vec<Missing>>> {
    let uploads = &cx.default_global::<Uploads>().0;
    let mut files = Vec::new();
    let mut missing = Vec::new();
    for attachment in attachments {
        let upload = uploads.get(&attachment.id);
        let received = upload.map_or(0, |upload| upload.bytes.len());
        if received > attachment.size {
            bail!("{} didn't arrive correctly.", attachment.name);
        }
        match upload.filter(|_| received == attachment.size) {
            Some(upload) => files.push(File {
                id: attachment.id.clone(),
                name: safe_file_name(&attachment.name),
                mime_type: attachment.mime_type.clone(),
                bytes: upload.bytes.clone(),
                path: PathBuf::new(),
            }),
            None => missing.push(Missing {
                id: attachment.id.clone(),
                received,
            }),
        }
    }
    Ok(if missing.is_empty() {
        Ok(files)
    } else {
        Err(missing)
    })
}

/// The name comes from another device and becomes part of a path here.
fn safe_file_name(name: &str) -> String {
    let name = name
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '-',
            character if character.is_control() => '-',
            character => character,
        })
        .take(100)
        .collect::<String>();
    let name = name.trim().trim_start_matches('.');
    if name.is_empty() { "file" } else { name }.to_string()
}

/// Agents can only open files that are on this machine. The system cleans up its temporary
/// folder.
pub(super) fn save(mut files: Vec<File>, cx: &App) -> Task<Result<Vec<File>>> {
    cx.background_spawn(async move {
        for file in &mut files {
            let folder = std::env::temp_dir()
                .join("zed-remote-files")
                .join(uuid::Uuid::new_v4().to_string());
            std::fs::create_dir_all(&folder).context("Couldn't save the file")?;
            file.path = folder.join(&file.name);
            std::fs::write(&file.path, &file.bytes).context("Couldn't save the file")?;
        }
        Ok(files)
    })
}

pub(super) fn content(
    text: String,
    files: Vec<File>,
    capabilities: &SessionCapabilities,
) -> Vec<acp_v2::ContentBlock> {
    let mut content = Vec::new();
    if !text.trim().is_empty() {
        content.push(text_block(text));
    }
    content.extend(files.into_iter().map(|file| {
        let uri = MentionUri::File {
            abs_path: file.path,
        }
        .to_uri()
        .to_string();
        let is_image = matches!(
            file.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        );
        if is_image && capabilities.supports_images() {
            let data = base64::engine::general_purpose::STANDARD.encode(&file.bytes);
            acp_v2::ContentBlock::Image(
                acp_v2::ImageContent::new(data, file.mime_type).uri(Some(uri)),
            )
        } else {
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(file.name, uri))
        }
    }));
    content
}

pub(super) fn forget(ids: &[String], cx: &mut App) {
    cx.default_global::<Uploads>()
        .0
        .retain(|id, _| !ids.contains(id));
}

pub(super) enum Transcript {
    /// The page has to send the rest first, starting here.
    Incomplete(usize),
    Text(Transcription),
}

/// Asking again while a recording is being transcribed, or afterwards, gives the same text.
pub(super) fn transcribe(
    id: &str,
    size: usize,
    sample_rate: u32,
    cx: &mut App,
) -> Result<Transcript> {
    let upload = cx.default_global::<Uploads>().0.get(id);
    let received = upload.map_or(0, |upload| upload.bytes.len());
    if received < size {
        return Ok(Transcript::Incomplete(received));
    }
    let Some(upload) = upload.filter(|_| received == size) else {
        bail!("This recording didn't arrive correctly.");
    };
    if let Some(transcription) = &upload.transcription {
        return Ok(Transcript::Text(transcription.clone()));
    }

    let transcribe = start_transcription(upload.bytes.clone(), sample_rate, cx);
    let transcription = cx
        .spawn({
            let id = id.to_string();
            async move |cx| {
                transcribe.await.map_err(|error| {
                    // Keeps the recording, so that trying again doesn't send it again.
                    cx.update(|cx| {
                        if let Some(upload) = cx.default_global::<Uploads>().0.get_mut(&id) {
                            upload.transcription = None;
                        }
                    });
                    format!("{error:#}").into()
                })
            }
        })
        .shared();
    if let Some(upload) = cx.default_global::<Uploads>().0.get_mut(id) {
        upload.transcription = Some(transcription.clone());
    }
    Ok(Transcript::Text(transcription))
}

#[cfg(feature = "audio")]
fn start_transcription(samples: Vec<u8>, sample_rate: u32, cx: &mut App) -> Task<Result<String>> {
    crate::dictation::transcribe(samples, sample_rate, cx)
}

#[cfg(not(feature = "audio"))]
fn start_transcription(_: Vec<u8>, _: u32, _: &mut App) -> Task<Result<String>> {
    Task::ready(Err(anyhow::anyhow!("This build of Zed has no dictation.")))
}

/// Why dictation wouldn't work, to say so before the user has spoken.
pub(super) fn dictation_error(cx: &App) -> Option<String> {
    #[cfg(feature = "audio")]
    return crate::dictation::unavailable_reason(cx);
    #[cfg(not(feature = "audio"))]
    {
        let _: &App = cx;
        Some("This build of Zed has no dictation.".into())
    }
}
