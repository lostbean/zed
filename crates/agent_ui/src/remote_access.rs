//! Lets the user control their threads from another device, such as a phone.
//!
//! Zed only listens on this machine. Something like Tailscale Serve makes it reachable.

mod content;
pub(crate) mod controls;
mod new_thread;
mod notifications;
mod projects;
mod requests;
mod uploads;

pub(crate) use new_thread::{ProjectTarget, find_choice};
#[cfg(test)]
pub(crate) use notifications::test_device::TestDevice;
pub(crate) use notifications::{Subscription, note_reading, thread_needs_attention};
pub(crate) use projects::{check_folders, open_folders};
pub(crate) use requests::Answer;
pub(crate) use uploads::Attachment;
use uploads::File;

use crate::{
    CopyRemoteAccessCode,
    conversation_view::{ConversationView, QueuedMessage},
    thread_family::{self, ThreadFamilies},
    thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore},
};
use agent::{ManagedThread, ManagedThreadStatus};
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use collections::{HashMap, IndexMap};
use db::kvp::KeyValueStore;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, AsyncApp, ClipboardItem, Entity, Global, Task, TaskExt as _};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use settings::{Settings as _, SettingsStore};
use std::{
    hash::{DefaultHasher, Hash as _, Hasher as _},
    io::Read as _,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tiny_http::{Header, Method, Request, Response, Server};
use util::{ResultExt as _, truncate_and_trailoff};
use workspace::notifications::{
    NotificationId, show_app_notification, simple_message_notification::MessageNotification,
};

const PORT: u16 = 7842;
/// Named before this also worked from other devices. Renaming it would disconnect them.
const ACCESS_CODE_KEY: &str = "agent-phone-access-code";
const MAX_REQUEST_BYTES: u64 = 256 * 1024;
const MAX_PREVIEW_CHARS: usize = 200;
const MAX_REMEMBERED_MESSAGES: usize = 500;
const RECEIVED_MESSAGES_KEY: &str = "agent-remote-received-messages";
/// Zed may ask about unsaved files before it closes the project of an archived thread.
const MAX_ARCHIVE_WAIT: Duration = Duration::from_secs(30);
const ARCHIVE_POLL_INTERVAL: Duration = Duration::from_millis(100);

const PAGE: &str = include_str!("remote_access/index.html");
const SCRIPT: &str = include_str!("remote_access/app.js");
const MARKDOWN_SCRIPT: &str = include_str!("remote_access/markdown.js");
const FILES_SCRIPT: &str = include_str!("remote_access/files.js");
const VOICE_SCRIPT: &str = include_str!("remote_access/voice.js");
const CONTROLS_SCRIPT: &str = include_str!("remote_access/controls.js");
const THREADS_SCRIPT: &str = include_str!("remote_access/threads.js");
const NOTIFICATIONS_SCRIPT: &str = include_str!("remote_access/notifications.js");
const RECORDER_SCRIPT: &str = include_str!("remote_access/recorder.js");
const SERVICE_WORKER: &str = include_str!("remote_access/service-worker.js");
const MANIFEST: &str = include_str!("remote_access/manifest.json");
const SMALL_ICON: &[u8] = include_bytes!("remote_access/icon-192.png");
const LARGE_ICON: &[u8] = include_bytes!("remote_access/icon-512.png");
/// Tells which device a request comes from, to not notify it about the thread it shows.
const DEVICE_HEADER: &str = "Zed-Device";
/// Agents can write anything into a thread, so the page may only run its own script and
/// only talk to Zed.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
    style-src 'unsafe-inline'; img-src 'self' blob:; connect-src 'self'; worker-src 'self'; \
    manifest-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

/// Archives a thread, and those below it if asked to, like the user does in the sidebar. The
/// sidebar is in a crate that depends on this one, so it registers this itself. Returns the
/// threads that will be archived, which can take longer than this call.
pub struct ThreadArchiver(
    pub fn(ThreadId, with_sub_threads: bool, &mut App) -> Result<Vec<ThreadId>>,
);

impl Global for ThreadArchiver {}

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
            cx.spawn(async move |cx| match call.operation {
                Operation::Act(action) => {
                    if let (Action::ReadThread { thread_id, .. }, Some(device)) =
                        (&action, call.device)
                    {
                        let thread_id = thread_id.clone();
                        cx.update(|cx| note_reading(device, thread_id, cx));
                    }
                    let reply = handle(action, cx).await;
                    cx.background_spawn(async move { respond_json(call.request, reply) })
                        .await
                }
                Operation::Draw(picture) => {
                    let image = draw(picture, cx).await;
                    cx.background_spawn(async move {
                        match image {
                            Ok(image) => respond(call.request, 200, image.bytes, &image.mime_type),
                            Err(error) => respond_error(call.request, 422, &error.to_string()),
                        }
                    })
                    .await
                }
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
        attachments: Vec<Attachment>,
    },
    AnswerRequest {
        thread_id: String,
        request_id: String,
        answer: Answer,
    },
    StopThread(String),
    ArchiveThread {
        thread_id: String,
        with_sub_threads: bool,
    },
    UploadPiece {
        upload_id: String,
        offset: usize,
        piece: Vec<u8>,
    },
    Transcribe {
        upload_id: String,
        size: usize,
        sample_rate: u32,
    },
    /// The projects and agents that a new thread can use.
    ListNewThreadChoices,
    /// The folders in a folder, or in the user's home folder.
    ListFolders(Option<PathBuf>),
    StartThread {
        project: ProjectTarget,
        agent: String,
    },
    WithdrawQueuedMessage {
        thread_id: String,
        message_id: String,
    },
    ReadControls(String),
    ChangeSetting {
        thread_id: String,
        setting: String,
        value: controls::NewValue,
    },
    /// What is only shown once the user opens an entry.
    ReadDetails {
        thread_id: String,
        index: usize,
    },
    ReadNotificationKey,
    Subscribe {
        device: String,
        subscription: Subscription,
        /// Whether the user just turned notifications on.
        is_new: bool,
    },
    Unsubscribe {
        device: String,
    },
}

#[derive(Debug, PartialEq)]
pub(crate) enum Picture {
    InThread {
        thread_id: String,
        index: usize,
        image_id: String,
    },
    Linked {
        thread_id: String,
        path: String,
    },
    Diagram {
        source: String,
        is_dark: bool,
    },
}

#[derive(Debug, PartialEq)]
enum Operation {
    Act(Action),
    Draw(Picture),
}

struct Call {
    operation: Operation,
    device: Option<String>,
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
        let access_code: Arc<str> = access_code.into();
        let (sender, receiver) = async_channel::unbounded();
        std::thread::Builder::new()
            .name("RemoteAccess".into())
            .spawn({
                let server = server.clone();
                move || {
                    while let Ok(request) = server.recv() {
                        if *request.method() == Method::Get {
                            accept(request, &access_code, &sender);
                            continue;
                        }
                        // The rest of the request can take long to arrive over a bad
                        // connection, which must not hold up the others.
                        let access_code = access_code.clone();
                        let sender = sender.clone();
                        if let Err(error) = std::thread::Builder::new()
                            .name("RemoteAccessRequest".into())
                            .spawn(move || accept(request, &access_code, &sender))
                        {
                            log::error!("Failed to handle a remote request: {error}");
                        }
                    }
                }
            })?;
        Ok((Self { server }, receiver))
    }
}

fn accept(mut request: Request, access_code: &str, sender: &async_channel::Sender<Call>) {
    let operation = match route(&mut request, access_code) {
        Route::Page(content, content_type) => {
            return respond(request, 200, content.into(), content_type);
        }
        Route::Icon(content) => return respond(request, 200, content.into(), "image/png"),
        Route::Error(status, message) => return respond_error(request, status, message),
        Route::Call(action) => Operation::Act(action),
        Route::Picture(picture) => Operation::Draw(picture),
    };
    let device = request
        .headers()
        .iter()
        .find(|header| header.field.equiv(DEVICE_HEADER))
        .map(|header| header.value.to_string());
    let call = Call {
        operation,
        device,
        request,
    };
    if sender.send_blocking(call).is_err() {
        log::debug!("Remote access was turned off during a request");
    }
}

enum Route {
    Page(&'static str, &'static str),
    Icon(&'static [u8]),
    Call(Action),
    Picture(Picture),
    Error(u16, &'static str),
}

fn route(request: &mut Request, access_code: &str) -> Route {
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let method = request.method().clone();
    match (&method, path) {
        (Method::Get, "/") => return Route::Page(PAGE, "text/html; charset=utf-8"),
        (Method::Get, "/app.js") => return Route::Page(SCRIPT, "text/javascript; charset=utf-8"),
        (Method::Get, "/markdown.js") => {
            return Route::Page(MARKDOWN_SCRIPT, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/files.js") => {
            return Route::Page(FILES_SCRIPT, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/voice.js") => {
            return Route::Page(VOICE_SCRIPT, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/controls.js") => {
            return Route::Page(CONTROLS_SCRIPT, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/threads.js") => {
            return Route::Page(THREADS_SCRIPT, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/notifications.js") => {
            return Route::Page(NOTIFICATIONS_SCRIPT, "text/javascript; charset=utf-8");
        }
        (Method::Get, "/icon-192.png") => return Route::Icon(SMALL_ICON),
        (Method::Get, "/icon-512.png") => return Route::Icon(LARGE_ICON),
        (Method::Get, "/recorder.js") => {
            return Route::Page(RECORDER_SCRIPT, "text/javascript; charset=utf-8");
        }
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
        (Method::Post, ["api", "threads"]) => {
            #[derive(Deserialize)]
            struct Body {
                project: ProjectTarget,
                agent: String,
            }
            match read_body::<Body>(request) {
                Ok(body) => Route::Call(Action::StartThread {
                    project: body.project,
                    agent: body.agent,
                }),
                Err(error) => error,
            }
        }
        (Method::Get, ["api", "new-thread"]) => Route::Call(Action::ListNewThreadChoices),
        (Method::Get, ["api", "folders"]) => Route::Call(Action::ListFolders(
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(name, _)| name == "path")
                .map(|(_, path)| PathBuf::from(path.into_owned())),
        )),
        (Method::Post, ["api", "threads", id, "queued", message_id, "withdraw"]) => {
            Route::Call(Action::WithdrawQueuedMessage {
                thread_id: id.to_string(),
                message_id: message_id.to_string(),
            })
        }
        (Method::Get, ["api", "threads", id]) => Route::Call(Action::ReadThread {
            thread_id: id.to_string(),
            known: parse_known(query),
        }),
        (Method::Get, ["api", "threads", id, "entries", index]) => match index.parse() {
            Ok(index) => Route::Call(Action::ReadDetails {
                thread_id: id.to_string(),
                index,
            }),
            Err(_) => Route::Error(404, "Not found."),
        },
        (Method::Get, ["api", "threads", id, "entries", index, "images", image_id]) => {
            match index.parse() {
                Ok(index) => Route::Picture(Picture::InThread {
                    thread_id: id.to_string(),
                    index,
                    image_id: image_id.to_string(),
                }),
                Err(_) => Route::Error(404, "Not found."),
            }
        }
        (Method::Get, ["api", "threads", id, "controls"]) => {
            Route::Call(Action::ReadControls(id.to_string()))
        }
        (Method::Post, ["api", "threads", id, "settings"]) => {
            #[derive(Deserialize)]
            struct Body {
                setting: String,
                value: controls::NewValue,
            }
            match read_body::<Body>(request) {
                Ok(body) => Route::Call(Action::ChangeSetting {
                    thread_id: id.to_string(),
                    setting: body.setting,
                    value: body.value,
                }),
                Err(error) => error,
            }
        }
        (Method::Get, ["api", "threads", id, "linked-image"]) => {
            match url::form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "path") {
                Some((_, path)) => Route::Picture(Picture::Linked {
                    thread_id: id.to_string(),
                    path: path.into_owned(),
                }),
                None => Route::Error(400, "Zed doesn't understand this. Reload the page."),
            }
        }
        (Method::Post, ["api", "diagrams"]) => {
            #[derive(Deserialize)]
            struct Body {
                source: String,
                is_dark: bool,
            }
            match read_body::<Body>(request) {
                Ok(body) => Route::Picture(Picture::Diagram {
                    source: body.source,
                    is_dark: body.is_dark,
                }),
                Err(error) => error,
            }
        }
        (Method::Post, ["api", "threads", id, "stop"]) => {
            Route::Call(Action::StopThread(id.to_string()))
        }
        (Method::Post, ["api", "threads", id, "archive"]) => {
            #[derive(Deserialize)]
            struct Body {
                with_sub_threads: bool,
            }
            match read_body::<Body>(request) {
                Ok(body) => Route::Call(Action::ArchiveThread {
                    thread_id: id.to_string(),
                    with_sub_threads: body.with_sub_threads,
                }),
                Err(error) => error,
            }
        }
        (Method::Post, ["api", "threads", id, "messages"]) => {
            #[derive(Deserialize)]
            struct Body {
                id: String,
                text: String,
                #[serde(default)]
                attachments: Vec<Attachment>,
            }
            match read_body::<Body>(request) {
                Ok(body)
                    if body.id.is_empty()
                        || body.text.trim().is_empty() && body.attachments.is_empty() =>
                {
                    Route::Error(400, "The message is empty.")
                }
                Ok(body) => Route::Call(Action::SendMessage {
                    thread_id: id.to_string(),
                    message_id: body.id,
                    text: body.text,
                    attachments: body.attachments,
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
        (Method::Get, ["api", "notifications"]) => Route::Call(Action::ReadNotificationKey),
        (Method::Post, ["api", "notifications", device]) => {
            #[derive(Deserialize)]
            struct Body {
                subscription: Subscription,
                is_new: bool,
            }
            match read_body::<Body>(request) {
                Ok(body) => Route::Call(Action::Subscribe {
                    device: device.to_string(),
                    subscription: body.subscription,
                    is_new: body.is_new,
                }),
                Err(error) => error,
            }
        }
        (Method::Post, ["api", "notifications", device, "stop"]) => {
            Route::Call(Action::Unsubscribe {
                device: device.to_string(),
            })
        }
        (Method::Post, ["api", "uploads", id]) => {
            let Some(offset) = query
                .strip_prefix("offset=")
                .and_then(|offset| offset.parse().ok())
            else {
                return Route::Error(400, "Zed doesn't understand this. Reload the page.");
            };
            match read_bytes(request) {
                Ok(piece) => Route::Call(Action::UploadPiece {
                    upload_id: id.to_string(),
                    offset,
                    piece,
                }),
                Err(error) => error,
            }
        }
        (Method::Post, ["api", "uploads", id, "transcribe"]) => {
            #[derive(Deserialize)]
            struct Body {
                size: usize,
                sample_rate: u32,
            }
            match read_body::<Body>(request) {
                Ok(body) => Route::Call(Action::Transcribe {
                    upload_id: id.to_string(),
                    size: body.size,
                    sample_rate: body.sample_rate,
                }),
                Err(error) => error,
            }
        }
        _ => Route::Error(404, "Not found."),
    }
}

fn read_bytes(request: &mut Request) -> Result<Vec<u8>, Route> {
    let expected = request.body_length();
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
    if expected.is_some_and(|expected| body.len() < expected) {
        return Err(Route::Error(503, "The request didn't arrive completely."));
    }
    Ok(body)
}

fn read_body<T: DeserializeOwned>(request: &mut Request) -> Result<T, Route> {
    let body = read_bytes(request)?;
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
        Ok(reply) => respond(request, 200, reply.to_string().into(), "application/json"),
        Err(error) => respond_error(request, 422, &error.to_string()),
    }
}

fn respond_error(request: Request, status: u16, message: &str) {
    let body = serde_json::json!({ "error": message }).to_string();
    respond(request, status, body.into(), "application/json");
}

fn respond(request: Request, status: u16, body: Vec<u8>, content_type: &str) {
    let mut response = Response::from_data(body).with_status_code(status);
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
            cx.update(|cx| {
                let thread_id = find_thread(&thread_id, cx)?;
                if let Some(opening) = projects::open_thread(thread_id, cx)? {
                    if let Some(Err(error)) = opening.peek() {
                        bail!("{error}");
                    }
                    // This can take longer than the page waits for an answer.
                    return Ok(serde_json::json!({ "is_opening": true }));
                }
                Ok(serde_json::to_value(read_thread(thread_id, &known, cx)?)?)
            })
        }
        Action::SendMessage {
            thread_id,
            message_id,
            text,
            attachments,
        } => {
            let sending = cx.update(|cx| {
                if let Some(sending) = received_messages(cx).get(&message_id) {
                    return anyhow::Ok(Ok(sending.clone()));
                }
                Ok(uploads::files(&attachments, cx)?
                    .map(|files| send_message_once(thread_id, message_id, text, files, cx)))
            })?;
            let sending = match sending {
                Ok(sending) => sending,
                Err(missing) => return Ok(serde_json::json!({ "missing": missing })),
            };
            sending.await.map_err(|error| anyhow!("{error}"))?;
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
        Action::ListNewThreadChoices => {
            let projects = new_thread::choices(cx).await?;
            Ok(serde_json::json!({ "projects": projects }))
        }
        Action::ListFolders(path) => Ok(serde_json::to_value(
            projects::list_folders(path, cx).await?,
        )?),
        Action::StartThread { project, agent } => {
            let thread_id = new_thread::start(project, &agent, cx).await?;
            Ok(serde_json::json!({ "thread": thread_id.to_key_string() }))
        }
        Action::WithdrawQueuedMessage {
            thread_id,
            message_id,
        } => {
            cx.update(|cx| {
                let (_, view) = find_open_view(&thread_id, cx)?;
                let was_waiting = view.read(cx).root_thread_view().is_some_and(|view| {
                    view.update(cx, |view, cx| view.withdraw_queued_message(&message_id, cx))
                });
                anyhow::ensure!(was_waiting, "The agent already received this message.");
                Ok(())
            })?;
            Ok(serde_json::json!({}))
        }
        Action::ReadControls(thread_id) => {
            let (thread_id, view) = cx.update(|cx| find_open_view(&thread_id, cx))?;
            controls::read(thread_id, view, cx).await
        }
        Action::ChangeSetting {
            thread_id,
            setting,
            value,
        } => {
            let (_, view) = cx.update(|cx| find_open_view(&thread_id, cx))?;
            controls::change(view, &setting, value, cx).await?;
            Ok(serde_json::json!({}))
        }
        Action::ReadDetails { thread_id, index } => cx.update(|cx| {
            let view = thread_family::open_view(find_thread(&thread_id, cx)?, cx)
                .context("This thread isn't open.")?;
            content::details(view.read(cx), index, cx)
        }),
        Action::ReadNotificationKey => {
            let key = cx.update(|cx| notifications::public_key(cx))?;
            Ok(serde_json::json!({ "key": key }))
        }
        Action::Subscribe {
            device,
            subscription,
            is_new,
        } => {
            notifications::subscribe(device, subscription, is_new, cx).await?;
            Ok(serde_json::json!({}))
        }
        Action::Unsubscribe { device } => {
            cx.update(|cx| notifications::unsubscribe(&device, cx))
                .await?;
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
        Action::ArchiveThread {
            thread_id,
            with_sub_threads,
        } => {
            let archived = archive_thread(&thread_id, with_sub_threads, cx).await?;
            Ok(serde_json::json!({ "archived": archived }))
        }
        Action::UploadPiece {
            upload_id,
            offset,
            piece,
        } => {
            let received = cx.update(|cx| uploads::add_piece(upload_id, offset, &piece, cx))?;
            Ok(serde_json::json!({ "received": received }))
        }
        Action::Transcribe {
            upload_id,
            size,
            sample_rate,
        } => match cx.update(|cx| uploads::transcribe(&upload_id, size, sample_rate, cx))? {
            uploads::Transcript::Incomplete(received) => {
                Ok(serde_json::json!({ "received": received }))
            }
            uploads::Transcript::Text(text) => {
                let text = text.await.map_err(|error| anyhow!("{error}"))?;
                Ok(serde_json::json!({ "text": text }))
            }
        },
    }
}

async fn archive_thread(
    thread_id: &str,
    with_sub_threads: bool,
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    let (store, thread_ids) = cx.update(|cx| {
        let store = ThreadMetadataStore::global(cx);
        let metadata = store
            .read(cx)
            .entries()
            .find(|metadata| metadata.thread_id.to_key_string() == thread_id)
            .context("This thread was deleted.")?;
        let thread_id = metadata.thread_id;
        // The page may not have received the answer when it asked before.
        if metadata.archived {
            return Ok((store, vec![thread_id]));
        }
        anyhow::ensure!(
            !metadata.is_draft(),
            "This thread has no messages yet, so there is nothing to archive."
        );
        let archive = cx
            .try_global::<ThreadArchiver>()
            .context("Threads can't be archived in this version of Zed.")?
            .0;
        Ok((store, archive(thread_id, with_sub_threads, cx)?))
    })?;
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + MAX_ARCHIVE_WAIT;
    while !store.read_with(cx, |store, _| {
        thread_ids.iter().all(|thread_id| {
            store
                .entry(*thread_id)
                .is_none_or(|metadata| metadata.archived)
        })
    }) {
        anyhow::ensure!(
            executor.now() < deadline,
            "This isn't archived yet. Zed may be asking about unsaved files on your computer."
        );
        executor.timer(ARCHIVE_POLL_INTERVAL).await;
    }
    Ok(thread_ids.iter().map(ThreadId::to_key_string).collect())
}

pub(crate) async fn draw(picture: Picture, cx: &mut AsyncApp) -> Result<content::ImageFile> {
    let open = |thread_id: &str, cx: &App| {
        thread_family::open_view(find_thread(thread_id, cx)?, cx).context("This thread isn't open.")
    };
    cx.update(|cx| match picture {
        Picture::InThread {
            thread_id,
            index,
            image_id,
        } => open(&thread_id, cx)
            .and_then(|view| content::image(view.read(cx), index, &image_id, cx))
            .map_or_else(
                |error| Task::ready(Err(error)),
                |image| Task::ready(Ok(image)),
            ),
        Picture::Linked { thread_id, path } => match open(&thread_id, cx) {
            Ok(view) => content::linked_image(view.read(cx), &path, cx),
            Err(error) => Task::ready(Err(error)),
        },
        Picture::Diagram { source, is_dark } => content::diagram(source, is_dark, cx),
    })
    .await
}

type Sending = Shared<Task<Result<(), Arc<str>>>>;

/// The messages that already arrived, by the ID that the page gave them.
struct ReceivedMessages(IndexMap<String, Sending>);

impl Global for ReceivedMessages {}

fn received_messages(cx: &mut App) -> &mut IndexMap<String, Sending> {
    if !cx.has_global::<ReceivedMessages>() {
        // A message may be sent again after Zed restarted.
        let saved = KeyValueStore::global(cx)
            .read_kvp(RECEIVED_MESSAGES_KEY)
            .log_err()
            .flatten()
            .and_then(|saved| serde_json::from_str::<Vec<String>>(&saved).log_err())
            .unwrap_or_default()
            .into_iter()
            .map(|id| (id, Task::ready(Ok(())).shared()))
            .collect();
        cx.set_global(ReceivedMessages(saved));
    }
    &mut cx.global_mut::<ReceivedMessages>().0
}

/// Leaves only what was saved, like restarting Zed does.
#[cfg(test)]
pub(crate) fn forget_received_messages(cx: &mut App) {
    cx.remove_global::<ReceivedMessages>();
}

fn save_received_message(
    message_id: &str,
    cx: &mut App,
) -> impl Future<Output = Result<()>> + use<> {
    let ids = received_messages(cx)
        .iter()
        .filter(|(id, sending)| *id == message_id || matches!(sending.peek(), Some(Ok(()))))
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let store = KeyValueStore::global(cx);
    async move {
        store
            .write_kvp(RECEIVED_MESSAGES_KEY.into(), serde_json::to_string(&ids)?)
            .await
    }
}

/// The page can't know whether a message arrived when the connection drops before the answer,
/// so it sends the message again, which must not reach the agent twice.
fn send_message_once(
    thread_id: String,
    message_id: String,
    text: String,
    files: Vec<File>,
    cx: &mut App,
) -> Sending {
    let send = find_thread(&thread_id, cx).and_then(|thread_id| {
        let opening = projects::open_thread(thread_id, cx)?;
        let files = uploads::save(files, cx);
        Ok(cx.spawn(async move |cx| {
            if let Some(opening) = opening {
                opening.await.map_err(|error| anyhow!("{error}"))?;
            }
            let files = files.await?;
            let ids = files.iter().map(|file| file.id.clone()).collect::<Vec<_>>();
            cx.update(|cx| {
                thread_family::send_user_message(
                    thread_id,
                    move |capabilities| uploads::content(text, files, capabilities),
                    cx,
                )
            })
            .await?;
            cx.update(|cx| uploads::forget(&ids, cx));
            anyhow::Ok(())
        }))
    });
    let sending = cx
        .spawn({
            let message_id = message_id.clone();
            async move |cx| {
                let result = match send {
                    Ok(send) => send.await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => {
                        cx.update(|cx| save_received_message(&message_id, cx))
                            .await
                            .log_err();
                        Ok(())
                    }
                    Err(error) => {
                        // The user may want to try the same message again.
                        cx.update(|cx| received_messages(cx).shift_remove(&message_id));
                        Err(error.to_string().into())
                    }
                }
            }
        })
        .shared();
    let received = received_messages(cx);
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
    background_tasks: usize,
    updated_at: DateTime<Utc>,
    preview: Option<String>,
    /// False when only the user can open the thread's project.
    can_open: bool,
    /// The thread that this one was created from.
    creator: Option<String>,
    is_side_chat: bool,
}

/// A thread that created another one, or was created by it.
#[derive(Debug, Serialize)]
struct RelatedThread {
    id: String,
    title: String,
    agent: String,
    status: ManagedThreadStatus,
    background_tasks: usize,
    can_open: bool,
    is_side_chat: bool,
}

#[derive(Debug, Serialize)]
struct Conversation {
    #[serde(flatten)]
    thread: ThreadSummary,
    created_from: Option<RelatedThread>,
    sub_threads: Vec<RelatedThread>,
    /// The entries to show, in order.
    order: Vec<usize>,
    /// Those of the entries that the page doesn't have yet.
    changed: Vec<ChangedEntry>,
    has_earlier_entries: bool,
    /// Messages that wait for the agent to finish.
    queued: Vec<QueuedMessage>,
    requests: Vec<requests::Request>,
    error: Option<String>,
    dictation_error: Option<String>,
    overview: controls::Overview,
}

#[derive(Debug, Serialize)]
struct ChangedEntry {
    index: usize,
    hash: String,
    entry: content::Entry,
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
    let store = ThreadMetadataStore::global(cx).read(cx);
    let view = thread_family::open_view(metadata.thread_id, cx);
    let view = view.as_ref().map(|view| view.read(cx));
    ThreadSummary {
        id: metadata.thread_id.to_key_string(),
        title: store.display_title(metadata).to_string(),
        agent: metadata.agent_id.to_string(),
        project: projects::name(metadata.main_worktree_paths().paths()),
        status: match view {
            Some(view) if !view.pending_requests(cx).is_empty() => {
                ManagedThreadStatus::WaitingForInput
            }
            Some(view) => view.managed_status(cx),
            None => ManagedThreadStatus::Closed,
        },
        background_tasks: view.map_or(0, |view| view.background_activity(cx).tasks),
        updated_at: metadata.interacted_at.unwrap_or(metadata.updated_at),
        preview: view
            .and_then(|view| view.last_agent_response(cx))
            .map(|response| truncate_and_trailoff(response.trim(), MAX_PREVIEW_CHARS)),
        can_open: view.is_some()
            || ThreadFamilies::can_open(metadata.thread_id, cx)
            || projects::can_open(metadata),
        creator: store
            .creator(metadata.thread_id)
            .map(|creator| creator.thread_id.to_key_string()),
        is_side_chat: ThreadFamilies::is_side_chat(metadata.thread_id, cx),
    }
}

fn relate(thread_id: ThreadId, thread: ManagedThread, cx: &App) -> RelatedThread {
    // A thread that was just created isn't saved yet, and an archived one can't be read.
    let summary = ThreadMetadataStore::global(cx)
        .read(cx)
        .entry(thread_id)
        .filter(|metadata| !metadata.archived)
        .map(|metadata| summarize(metadata, cx));
    RelatedThread {
        id: thread.thread_id,
        title: thread.title.to_string(),
        agent: thread.agent_id,
        status: summary
            .as_ref()
            .map_or(thread.status, |summary| summary.status),
        background_tasks: thread.background.tasks,
        can_open: summary.is_some_and(|summary| summary.can_open),
        is_side_chat: ThreadFamilies::is_side_chat(thread_id, cx),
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

fn find_open_view(thread_id: &str, cx: &App) -> Result<(ThreadId, Entity<ConversationView>)> {
    let thread_id = find_thread(thread_id, cx)?;
    let view = thread_family::open_view(thread_id, cx).context("This thread isn't open.")?;
    Ok((thread_id, view))
}

fn read_thread(
    thread_id: ThreadId,
    known: &HashMap<usize, String>,
    cx: &mut App,
) -> Result<Conversation> {
    let view = thread_family::open_or_reopen(thread_id, cx)?;
    let store = ThreadMetadataStore::global(cx).read(cx);
    let metadata = store
        .entry(thread_id)
        .context("This thread was archived or deleted.")?;
    let view = view.read(cx);
    let (entries, has_earlier_entries) = view
        .root_thread(cx)
        .map(|thread| content::recent_entries(thread.read(cx), cx))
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
        .map(|view| view.read(cx).queued_messages())
        .unwrap_or_default();
    Ok(Conversation {
        thread: summarize(metadata, cx),
        created_from: ThreadFamilies::creator_of(thread_id, cx)
            .map(|(thread_id, thread)| relate(thread_id, thread, cx)),
        sub_threads: ThreadFamilies::created_by(thread_id, cx)
            .into_iter()
            .map(|(thread_id, thread)| relate(thread_id, thread, cx))
            .collect(),
        order,
        changed,
        has_earlier_entries,
        queued,
        requests: requests::pending(view, cx),
        error: view.managed_error(cx),
        dictation_error: uploads::dictation_error(cx),
        overview: controls::overview(view, cx),
    })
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
    fn test_slow_uploads_do_not_block_other_requests() {
        let (listener, calls) = Listener::start(0, "secret".into()).expect("listen");
        let port = listener.server.server_addr().to_ip().expect("ip").port();
        let mut slow = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        slow.write_all(
            b"POST /api/uploads/u?offset=0 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
              Authorization: Bearer secret\r\nContent-Length: 2000\r\n\r\n",
        )
        .expect("write");
        slow.write_all(&[7; 1000]).expect("write");

        let page = send(
            port,
            "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        );
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(calls.is_empty());

        slow.write_all(&[7; 1000]).expect("write");
        let call = calls.recv_blocking().expect("a call");
        assert_eq!(
            call.operation,
            Operation::Act(Action::UploadPiece {
                upload_id: "u".into(),
                offset: 0,
                piece: vec![7; 2000]
            })
        );

        let mut cut_off = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        cut_off
            .write_all(
                b"POST /api/uploads/u?offset=0 HTTP/1.1\r\nHost: x\r\n\
                  Authorization: Bearer secret\r\nContent-Length: 2000\r\n\r\nhalf",
            )
            .expect("write");
        cut_off
            .shutdown(std::net::Shutdown::Write)
            .expect("shut down");
        let mut response = String::new();
        cut_off.read_to_string(&mut response).ok();
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(calls.is_empty());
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
                call.operation,
                Operation::Act(Action::SendMessage {
                    thread_id: "7".into(),
                    message_id: "m1".into(),
                    text: "hi".into(),
                    attachments: Vec::new(),
                })
            );
            respond_json(call.request, Ok(serde_json::json!({ "ok": true })));
            calls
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
        let calls = answer.join().expect("answered");
        assert!(response.contains(r#"{"ok":true}"#), "{response}");

        let archive = std::thread::spawn(move || {
            let call = calls.recv_blocking().expect("a call");
            assert_eq!(
                call.operation,
                Operation::Act(Action::ArchiveThread {
                    thread_id: "7".into(),
                    with_sub_threads: true,
                })
            );
            respond_json(call.request, Ok(serde_json::json!({ "archived": ["7"] })));
        });
        let body = r#"{"with_sub_threads":true}"#;
        let response = send(
            port,
            &format!(
                "POST /api/threads/7/archive HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Authorization: Bearer secret\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        archive.join().expect("answered");
        assert!(response.contains(r#"{"archived":["7"]}"#), "{response}");

        drop(listener);
    }
}
