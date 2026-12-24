//! Lets the user control their threads from another device, such as a phone.
//!
//! Zed only listens on this machine. Something like Tailscale Serve makes it reachable.

mod requests;

pub(crate) use requests::Answer;

use crate::{
    CopyRemoteAccessCode,
    thread_family::{self, ThreadFamilies},
    thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore},
};
use acp_thread::{AcpThread, AgentThreadEntry, AssistantMessageChunk, ToolCallStatus};
use agent::ManagedThreadStatus;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use collections::{HashMap, IndexMap};
use db::kvp::KeyValueStore;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, AsyncApp, ClipboardItem, Global, Task, TaskExt as _};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use settings::{Settings as _, SettingsStore};
use std::{
    hash::{DefaultHasher, Hash as _, Hasher as _},
    io::Read as _,
    sync::Arc,
};
use tiny_http::{Header, Method, Request, Response, Server};
use util::truncate_and_trailoff;
use workspace::notifications::{
    NotificationId, show_app_notification, simple_message_notification::MessageNotification,
};

const PORT: u16 = 7842;
/// Named before this also worked from other devices. Renaming it would disconnect them.
const ACCESS_CODE_KEY: &str = "agent-phone-access-code";
const MAX_REQUEST_BYTES: u64 = 256 * 1024;
const MAX_ENTRIES: usize = 80;
const MAX_PREVIEW_CHARS: usize = 200;
const MAX_REMEMBERED_MESSAGES: usize = 500;

const PAGE: &str = include_str!("remote_access/index.html");
const SCRIPT: &str = include_str!("remote_access/app.js");
const SERVICE_WORKER: &str = include_str!("remote_access/service-worker.js");
const MANIFEST: &str = include_str!("remote_access/manifest.json");
/// Agents can write anything into a thread, so the page may only run its own script and
/// only talk to Zed.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
    style-src 'unsafe-inline'; connect-src 'self'; worker-src 'self'; \
    manifest-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

#[derive(Default)]
struct RemoteAccess(State);

impl Global for RemoteAccess {}

#[derive(Default)]
enum State {
    #[default]
    Off,
    On {
        _listener: Listener,
        _handle_calls: Task<()>,
    },
    Failed(String),
}

pub(crate) fn init(cx: &mut App) {
    cx.set_global(RemoteAccess::default());
    cx.on_action(|_: &CopyRemoteAccessCode, cx| copy_access_code(cx));
    update(cx);
    cx.observe_global::<SettingsStore>(update).detach();
}

fn update(cx: &mut App) {
    let enabled = AgentSettings::get_global(cx).remote_access;
    let is_off = matches!(cx.global::<RemoteAccess>().0, State::Off);
    if enabled != is_off {
        return;
    }
    let state = if enabled {
        start(cx).unwrap_or_else(|error| {
            log::error!("Failed to start remote access: {error:#}");
            State::Failed(format!("{error:#}"))
        })
    } else {
        State::Off
    };
    cx.set_global(RemoteAccess(state));
}

fn start(cx: &mut App) -> Result<State> {
    let access_code = access_code(cx)?;
    let (listener, calls) = Listener::start(PORT, access_code)?;
    let handle_calls = cx.spawn(async move |cx| {
        while let Ok(call) = calls.recv().await {
            // Each call runs on its own, because sending a message can wait for an agent to
            // start.
            cx.spawn(async move |cx| {
                let reply = handle(call.action, cx).await;
                cx.background_spawn(async move { respond_json(call.request, reply) })
                    .await
            })
            .detach();
        }
    });
    Ok(State::On {
        _listener: listener,
        _handle_calls: handle_calls,
    })
}

fn access_code(cx: &mut App) -> Result<String> {
    let store = KeyValueStore::global(cx);
    if let Some(code) = store.read_kvp(ACCESS_CODE_KEY)? {
        return Ok(code);
    }
    let code = uuid::Uuid::new_v4().simple().to_string();
    cx.background_spawn({
        let code = code.clone();
        async move { store.write_kvp(ACCESS_CODE_KEY.into(), code).await }
    })
    .detach_and_log_err(cx);
    Ok(code)
}

fn copy_access_code(cx: &mut App) {
    let message = match &cx.global::<RemoteAccess>().0 {
        State::Off => "Remote access is off. Turn on `agent.remote_access` in settings.".into(),
        State::Failed(error) => format!("Remote access couldn't start: {error}"),
        State::On { .. } => match access_code(cx) {
            Ok(code) => {
                cx.write_to_clipboard(ClipboardItem::new_string(code));
                "Access code copied. Paste it into the page on your other device.".into()
            }
            Err(error) => format!("Couldn't read the access code: {error}"),
        },
    };
    struct RemoteAccessNotification;
    show_app_notification(
        NotificationId::unique::<RemoteAccessNotification>(),
        cx,
        move |cx| cx.new(|cx| MessageNotification::new(message.clone(), cx)),
    );
}

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    ListThreads,
    ReadThread {
        thread_id: String,
        /// The hashes of the entries that the page already has.
        known: HashMap<usize, String>,
    },
    SendMessage {
        thread_id: String,
        /// Identifies the message when the page sends it again after getting no answer.
        message_id: String,
        text: String,
    },
    AnswerRequest {
        thread_id: String,
        request_id: String,
        answer: Answer,
    },
    StopThread(String),
}

struct Call {
    action: Action,
    request: Request,
}

/// Accepts requests on its own thread until it is dropped.
struct Listener {
    server: Arc<Server>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

impl Listener {
    fn start(port: u16, access_code: String) -> Result<(Self, async_channel::Receiver<Call>)> {
        let server = Server::http(("127.0.0.1", port))
            .map_err(|error| anyhow!("couldn't listen on port {port}: {error}"))?;
        let server = Arc::new(server);
        let (sender, receiver) = async_channel::unbounded();
        std::thread::Builder::new()
            .name("RemoteAccess".into())
            .spawn({
                let server = server.clone();
                move || {
                    while let Ok(mut request) = server.recv() {
                        match route(&mut request, &access_code) {
                            Route::Page(content, content_type) => {
                                respond(request, 200, content.into(), content_type)
                            }
                            Route::Call(action) => {
                                if sender.send_blocking(Call { action, request }).is_err() {
                                    return;
                                }
                            }
                            Route::Error(status, message) => {
                                respond_error(request, status, message)
                            }
                        }
                    }
                }
            })?;
        Ok((Self { server }, receiver))
    }
}

enum Route {
    Page(&'static str, &'static str),
    Call(Action),
    Error(u16, &'static str),
}

fn route(request: &mut Request, access_code: &str) -> Route {
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let method = request.method().clone();
    match (&method, path) {
        (Method::Get, "/") => return Route::Page(PAGE, "text/html; charset=utf-8"),
        (Method::Get, "/app.js") => return Route::Page(SCRIPT, "text/javascript; charset=utf-8"),
        (Method::Get, "/service-worker.js") => {
            return Route::Page(SERVICE_WORKER, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/manifest.json") => {
            return Route::Page(MANIFEST, "application/manifest+json");
        }
        _ => {}
    }
    // Being a header also keeps other websites from making requests: browsers don't let them
    // set it.
    let expected = format!("Bearer {access_code}");
    let is_authorized = request.headers().iter().any(|header| {
        header.field.equiv("Authorization") && header.value.as_str() == expected.as_str()
    });
    if !is_authorized {
        return Route::Error(401, "That access code isn't right.");
    }

    let segments = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
    match (&method, segments.as_slice()) {
        (Method::Get, ["api", "threads"]) => Route::Call(Action::ListThreads),
        (Method::Get, ["api", "threads", id]) => Route::Call(Action::ReadThread {
            thread_id: id.to_string(),
            known: parse_known(query),
        }),
        (Method::Post, ["api", "threads", id, "stop"]) => {
            Route::Call(Action::StopThread(id.to_string()))
        }
        (Method::Post, ["api", "threads", id, "messages"]) => {
            #[derive(Deserialize)]
            struct Body {
                id: String,
                text: String,
            }
            match read_body::<Body>(request) {
                Ok(body) if body.id.is_empty() || body.text.trim().is_empty() => {
                    Route::Error(400, "The message is empty.")
                }
                Ok(body) => Route::Call(Action::SendMessage {
                    thread_id: id.to_string(),
                    message_id: body.id,
                    text: body.text,
                }),
                Err(error) => error,
            }
        }
        (Method::Post, ["api", "threads", id, "requests", request_id]) => {
            match read_body::<Answer>(request) {
                Ok(answer) => Route::Call(Action::AnswerRequest {
                    thread_id: id.to_string(),
                    request_id: request_id.to_string(),
                    answer,
                }),
                Err(error) => error,
            }
        }
        _ => Route::Error(404, "Not found."),
    }
}

fn read_body<T: DeserializeOwned>(request: &mut Request) -> Result<T, Route> {
    let mut body = Vec::new();
    if let Err(error) = request
        .as_reader()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut body)
    {
        log::debug!("Failed to read a remote request: {error}");
        // The page takes this as a lost connection, and tries again.
        return Err(Route::Error(503, "The request didn't arrive completely."));
    }
    if body.len() as u64 > MAX_REQUEST_BYTES {
        return Err(Route::Error(413, "This is too long to send."));
    }
    serde_json::from_slice(&body).map_err(|error| {
        log::debug!("Invalid remote request: {error}");
        Route::Error(400, "Zed doesn't understand this. Reload the page.")
    })
}

/// Reads `known=<index>-<hash>,<index>-<hash>`.
fn parse_known(query: &str) -> HashMap<usize, String> {
    query
        .strip_prefix("known=")
        .unwrap_or_default()
        .split(',')
        .filter_map(|known| {
            let (index, hash) = known.split_once('-')?;
            Some((index.parse().ok()?, hash.to_string()))
        })
        .collect()
}

fn respond_json(request: Request, reply: Result<serde_json::Value>) {
    match reply {
        Ok(reply) => respond(request, 200, reply.to_string(), "application/json"),
        Err(error) => respond_error(request, 422, &error.to_string()),
    }
}

fn respond_error(request: Request, status: u16, message: &str) {
    let body = serde_json::json!({ "error": message }).to_string();
    respond(request, status, body, "application/json");
}

fn respond(request: Request, status: u16, body: String, content_type: &str) {
    let mut response = Response::from_string(body).with_status_code(status);
    // `from_string` already sets a content type, which adding this header replaces.
    for (name, value) in [
        ("Content-Type", content_type),
        ("Content-Security-Policy", CONTENT_SECURITY_POLICY),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
    ] {
        match Header::from_bytes(name, value) {
            Ok(header) => response.add_header(header),
            Err(()) => log::error!("Invalid remote access header: {name}"),
        }
    }
    // Devices often go away before they get their answer, such as when a phone locks.
    if let Err(error) = request.respond(response) {
        log::debug!("Failed to answer a remote request: {error}");
    }
}

pub(crate) async fn handle(action: Action, cx: &mut AsyncApp) -> Result<serde_json::Value> {
    match action {
        Action::ListThreads => {
            let threads = cx.update(|cx| list_threads(cx));
            Ok(serde_json::json!({ "threads": threads }))
        }
        Action::ReadThread { thread_id, known } => {
            let conversation =
                cx.update(|cx| read_thread(find_thread(&thread_id, cx)?, &known, cx))?;
            Ok(serde_json::to_value(conversation)?)
        }
        Action::SendMessage {
            thread_id,
            message_id,
            text,
        } => {
            cx.update(|cx| send_message_once(thread_id, message_id, text, cx))
                .await
                .map_err(|error| anyhow!("{error}"))?;
            Ok(serde_json::json!({}))
        }
        Action::AnswerRequest {
            thread_id,
            request_id,
            answer,
        } => {
            cx.update(|cx| {
                let view = thread_family::open_view(find_thread(&thread_id, cx)?, cx)
                    .context("This was already answered or is no longer needed.")?;
                requests::answer(&view, &request_id, answer, cx)
            })?;
            Ok(serde_json::json!({}))
        }
        Action::StopThread(thread_id) => {
            cx.update(|cx| {
                thread_family::open_view(find_thread(&thread_id, cx)?, cx)
                    .and_then(|view| view.read(cx).root_thread_view())
                    .context("This thread isn't running.")?
                    .update(cx, |view, cx| view.cancel_generation(cx));
                anyhow::Ok(())
            })?;
            Ok(serde_json::json!({}))
        }
    }
}

type Sending = Shared<Task<Result<(), Arc<str>>>>;

/// The messages that already arrived, by the ID that the page gave them.
#[derive(Default)]
struct ReceivedMessages(IndexMap<String, Sending>);

impl Global for ReceivedMessages {}

/// The page can't know whether a message arrived when the connection drops before the answer,
/// so it sends the message again, which must not reach the agent twice.
fn send_message_once(thread_id: String, message_id: String, text: String, cx: &mut App) -> Sending {
    if let Some(sending) = cx.default_global::<ReceivedMessages>().0.get(&message_id) {
        return sending.clone();
    }
    let send = find_openable_thread(&thread_id, cx)
        .map(|thread_id| thread_family::send_user_message(thread_id, text, cx));
    let sending = cx
        .spawn({
            let message_id = message_id.clone();
            async move |cx| {
                let result = match send {
                    Ok(send) => send.await,
                    Err(error) => Err(error),
                };
                result.map_err(|error| {
                    // The user may want to try the same message again.
                    cx.update(|cx| {
                        cx.default_global::<ReceivedMessages>()
                            .0
                            .shift_remove(&message_id)
                    });
                    error.to_string().into()
                })
            }
        })
        .shared();
    let received = &mut cx.default_global::<ReceivedMessages>().0;
    if received.len() >= MAX_REMEMBERED_MESSAGES {
        received.shift_remove_index(0);
    }
    received.insert(message_id, sending.clone());
    sending
}

#[derive(Debug, Serialize)]
struct ThreadSummary {
    id: String,
    title: String,
    agent: String,
    project: String,
    status: ManagedThreadStatus,
    updated_at: DateTime<Utc>,
    preview: Option<String>,
    /// False when no open window has the thread's project.
    can_open: bool,
}

#[derive(Debug, Serialize)]
struct Conversation {
    #[serde(flatten)]
    thread: ThreadSummary,
    /// The entries to show, in order.
    order: Vec<usize>,
    /// Those of the entries that the page doesn't have yet.
    changed: Vec<ChangedEntry>,
    has_earlier_entries: bool,
    /// Messages that wait for the agent to finish.
    queued: Vec<String>,
    requests: Vec<requests::Request>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChangedEntry {
    index: usize,
    hash: String,
    entry: Entry,
}

#[derive(Debug, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Entry {
    User { text: String },
    Agent { text: String },
    Tool { text: String, status: &'static str },
}

fn list_threads(cx: &App) -> Vec<ThreadSummary> {
    let Some(store) = ThreadMetadataStore::try_global(cx) else {
        return Vec::new();
    };
    let mut threads = store
        .read(cx)
        .entries()
        .filter(|metadata| !metadata.archived && !metadata.is_draft())
        .map(|metadata| summarize(metadata, cx))
        .collect::<Vec<_>>();
    threads.sort_by_key(|thread| {
        (
            thread.status != ManagedThreadStatus::WaitingForInput,
            std::cmp::Reverse(thread.updated_at),
        )
    });
    threads
}

fn summarize(metadata: &ThreadMetadata, cx: &App) -> ThreadSummary {
    let view = thread_family::open_view(metadata.thread_id, cx);
    let view = view.as_ref().map(|view| view.read(cx));
    ThreadSummary {
        id: metadata.thread_id.to_key_string(),
        title: ThreadMetadataStore::global(cx)
            .read(cx)
            .display_title(metadata)
            .to_string(),
        agent: metadata.agent_id.to_string(),
        project: metadata
            .main_worktree_paths()
            .paths()
            .iter()
            .filter_map(|path| Some(path.file_name()?.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(", "),
        status: match view {
            Some(view) if !view.pending_requests(cx).is_empty() => {
                ManagedThreadStatus::WaitingForInput
            }
            Some(view) => view.managed_status(cx),
            None => ManagedThreadStatus::Closed,
        },
        updated_at: metadata.interacted_at.unwrap_or(metadata.updated_at),
        preview: view
            .and_then(|view| view.last_agent_response(cx))
            .map(|response| truncate_and_trailoff(response.trim(), MAX_PREVIEW_CHARS)),
        can_open: view.is_some() || ThreadFamilies::can_open(metadata.thread_id, cx),
    }
}

fn find_thread(thread_id: &str, cx: &App) -> Result<ThreadId> {
    ThreadMetadataStore::global(cx)
        .read(cx)
        .entries()
        .find(|metadata| !metadata.archived && metadata.thread_id.to_key_string() == thread_id)
        .map(|metadata| metadata.thread_id)
        .context("This thread was archived or deleted.")
}

fn find_openable_thread(thread_id: &str, cx: &App) -> Result<ThreadId> {
    let thread_id = find_thread(thread_id, cx)?;
    if thread_family::open_view(thread_id, cx).is_none() && !ThreadFamilies::can_open(thread_id, cx)
    {
        bail!("Open this thread's project in Zed on your computer first.");
    }
    Ok(thread_id)
}

fn read_thread(
    thread_id: ThreadId,
    known: &HashMap<usize, String>,
    cx: &mut App,
) -> Result<Conversation> {
    let thread_id = find_openable_thread(&thread_id.to_key_string(), cx)?;
    let view = thread_family::open_or_reopen(thread_id, cx)?;
    let store = ThreadMetadataStore::global(cx).read(cx);
    let metadata = store
        .entry(thread_id)
        .context("This thread was archived or deleted.")?;
    let view = view.read(cx);
    let (entries, has_earlier_entries) = view
        .root_thread(cx)
        .map(|thread| recent_entries(thread.read(cx), cx))
        .unwrap_or_default();
    let order = entries.iter().map(|(index, _)| *index).collect();
    let changed = entries
        .into_iter()
        .filter_map(|(index, entry)| {
            let mut hasher = DefaultHasher::new();
            entry.hash(&mut hasher);
            let hash = format!("{:x}", hasher.finish());
            (known.get(&index) != Some(&hash)).then_some(ChangedEntry { index, hash, entry })
        })
        .collect();
    let queued = view
        .root_thread_view()
        .map(|view| view.read(cx).queued_message_texts())
        .unwrap_or_default();
    Ok(Conversation {
        thread: summarize(metadata, cx),
        order,
        changed,
        has_earlier_entries,
        queued,
        requests: requests::pending(view, cx),
        error: view.managed_error(cx),
    })
}

fn recent_entries(thread: &AcpThread, cx: &App) -> (Vec<(usize, Entry)>, bool) {
    let entries = thread.entries();
    let skipped = entries.len().saturating_sub(MAX_ENTRIES);
    let recent = entries
        .iter()
        .enumerate()
        .skip(skipped)
        .filter_map(|(index, entry)| Some((index, describe_entry(entry, cx)?)))
        .collect();
    (recent, skipped > 0)
}

fn describe_entry(entry: &AgentThreadEntry, cx: &App) -> Option<Entry> {
    let entry = match entry {
        AgentThreadEntry::UserMessage(message) => Entry::User {
            text: message.content.to_markdown(cx),
        },
        AgentThreadEntry::AssistantMessage(message) => Entry::Agent {
            text: message
                .chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. } => Some(block.to_markdown(cx)),
                    AssistantMessageChunk::Thought { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        },
        AgentThreadEntry::ToolCall(call) => Entry::Tool {
            text: call.label.read(cx).source().to_string(),
            status: match call.status() {
                ToolCallStatus::WaitingForConfirmation => "waiting",
                ToolCallStatus::Pending | ToolCallStatus::InProgress | ToolCallStatus::Paused => {
                    "running"
                }
                ToolCallStatus::Completed => "done",
                ToolCallStatus::Failed => "failed",
                ToolCallStatus::Rejected | ToolCallStatus::Canceled => "stopped",
            },
        },
        AgentThreadEntry::SessionMessage(_)
        | AgentThreadEntry::Elicitation(_)
        | AgentThreadEntry::ContextCompaction(_) => return None,
    };
    let (Entry::User { text } | Entry::Agent { text } | Entry::Tool { text, .. }) = &entry;
    (!text.trim().is_empty()).then_some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write as _, net::TcpStream};

    fn send(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.write_all(request.as_bytes()).expect("write");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read");
        response
    }

    #[test]
    fn test_only_requests_with_the_access_code_reach_threads() {
        let (listener, calls) = Listener::start(0, "secret".into()).expect("listen");
        let port = listener.server.server_addr().to_ip().expect("ip").port();
        let get = |path: &str, headers: &str| {
            send(
                port,
                &format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{headers}\r\n"),
            )
        };

        let page = get("/", "");
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("script-src 'self'"), "{page}");
        assert_eq!(page.matches("Content-Type:").count(), 1, "{page}");

        for headers in [
            "",
            "Authorization: Bearer wrong\r\n",
            "Authorization: secret\r\n",
        ] {
            let response = get("/api/threads", headers);
            assert!(response.starts_with("HTTP/1.1 401"), "{response}");
        }
        assert!(calls.is_empty());

        let answer = std::thread::spawn(move || {
            let call = calls.recv_blocking().expect("a call");
            assert_eq!(
                call.action,
                Action::SendMessage {
                    thread_id: "7".into(),
                    message_id: "m1".into(),
                    text: "hi".into()
                }
            );
            respond_json(call.request, Ok(serde_json::json!({ "ok": true })));
        });
        let body = r#"{"id":"m1","text":"hi"}"#;
        let response = send(
            port,
            &format!(
                "POST /api/threads/7/messages HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Authorization: Bearer secret\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        answer.join().expect("answered");
        assert!(response.contains(r#"{"ok":true}"#), "{response}");

        drop(listener);
    }
}
