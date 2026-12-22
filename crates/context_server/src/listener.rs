use ::serde::{Deserialize, Serialize};
use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::AsyncReadExt;
use futures::stream::StreamExt;
use futures::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, FutureExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    io::BufReader,
    select_biased,
};
use gpui::{App, AppContext as _, AsyncApp, Task};
use net::async_net::{UnixListener, UnixStream};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{json, value::RawValue};
use std::{
    any::TypeId,
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};
use util::ResultExt;

use crate::{
    client::{CspResult, RequestId, Response},
    types::{
        CallToolParams, CallToolResponse, CancelledParams, ListToolsResponse, Notification,
        Request, Tool, ToolAnnotations, ToolResponseContent,
        notifications::Cancelled,
        requests::{CallTool, ListTools},
    },
};

pub struct McpServer {
    socket_path: PathBuf,
    tools: Rc<RefCell<HashMap<&'static str, RegisteredTool>>>,
    handlers: Rc<RefCell<HashMap<&'static str, RequestHandler>>>,
    _server_task: Task<()>,
}

struct RegisteredTool {
    tool: Tool,
    handler: ToolHandler,
}

type ToolHandler = Box<
    dyn Fn(
        Option<serde_json::Value>,
        &mut AsyncApp,
    ) -> Task<Result<ToolResponse<serde_json::Value>>>,
>;
type RequestHandler = Box<dyn Fn(RequestId, Option<Box<RawValue>>, &App) -> Task<String>>;

impl McpServer {
    /// Binds the socket before returning, so its path can be handed to a client right away.
    pub fn new(cx: &App) -> Result<Self> {
        let temp_dir = tempfile::Builder::new().prefix("zed-mcp").tempdir()?;
        let socket_path = temp_dir.path().join("mcp.sock");
        let listener = UnixListener::bind(&socket_path).context("creating mcp socket")?;
        let tools = Rc::new(RefCell::new(HashMap::default()));
        let handlers = Rc::new(RefCell::new(HashMap::default()));
        let server_task = cx.spawn({
            let tools = tools.clone();
            let handlers = handlers.clone();
            async move |cx| {
                let _temp_dir = temp_dir;
                // Owned here so that dropping the server also disconnects its clients.
                let mut connections = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    connections.retain(|connection: &Task<()>| !connection.is_ready());
                    connections.push(Self::serve_connection(
                        stream,
                        tools.clone(),
                        handlers.clone(),
                        cx,
                    ));
                }
            }
        });
        Ok(Self {
            socket_path,
            _server_task: server_task,
            tools,
            handlers,
        })
    }

    pub fn add_tool<T: McpServerTool + Clone + 'static>(&mut self, tool: T) {
        let mut settings = schemars::generate::SchemaSettings::draft07();
        settings.inline_subschemas = true;
        let mut generator = settings.into_generator();

        let input_schema = generator.root_schema_for::<T::Input>();

        let description = input_schema
            .get("description")
            .and_then(|desc| desc.as_str())
            .map(|desc| desc.to_string());
        debug_assert!(
            description.is_some(),
            "Input schema struct must include a doc comment for the tool description"
        );

        let registered_tool = RegisteredTool {
            tool: Tool {
                name: T::NAME.into(),
                title: None,
                description,
                input_schema: input_schema.into(),
                output_schema: if TypeId::of::<T::Output>() == TypeId::of::<()>() {
                    None
                } else {
                    Some(generator.root_schema_for::<T::Output>().into())
                },
                annotations: Some(tool.annotations()),
            },
            handler: Box::new({
                move |input_value, cx| {
                    let input = match input_value {
                        Some(input) => serde_json::from_value(input),
                        None => serde_json::from_value(serde_json::Value::Null),
                    };

                    let tool = tool.clone();
                    match input {
                        Ok(input) => cx.spawn(async move |cx| {
                            let output = tool.run(input, cx).await?;

                            Ok(ToolResponse {
                                content: output.content,
                                structured_content: serde_json::to_value(output.structured_content)
                                    .unwrap_or_default(),
                            })
                        }),
                        Err(err) => Task::ready(Err(err.into())),
                    }
                }
            }),
        };

        self.tools.borrow_mut().insert(T::NAME, registered_tool);
    }

    pub fn handle_request<R: Request>(
        &mut self,
        f: impl Fn(R::Params, &App) -> Task<Result<R::Response>> + 'static,
    ) {
        let f = Box::new(f);
        self.handlers.borrow_mut().insert(
            R::METHOD,
            Box::new(move |req_id, opt_params, cx| {
                let result = match opt_params {
                    Some(params) => serde_json::from_str(params.get()),
                    None => serde_json::from_value(serde_json::Value::Null),
                };

                let params: R::Params = match result {
                    Ok(params) => params,
                    Err(e) => {
                        return Task::ready(
                            serde_json::to_string(&Response::<R::Response> {
                                jsonrpc: "2.0",
                                id: req_id,
                                value: CspResult::Error(Some(crate::client::Error {
                                    message: format!("{e}"),
                                    code: -32700,
                                })),
                            })
                            .unwrap(),
                        );
                    }
                };
                let task = f(params, cx);
                cx.background_spawn(async move {
                    match task.await {
                        Ok(result) => serde_json::to_string(&Response {
                            jsonrpc: "2.0",
                            id: req_id,
                            value: CspResult::Ok(Some(result)),
                        })
                        .unwrap(),
                        Err(e) => serde_json::to_string(&Response {
                            jsonrpc: "2.0",
                            id: req_id,
                            value: CspResult::Error::<R::Response>(Some(crate::client::Error {
                                message: format!("{e}"),
                                code: -32603,
                            })),
                        })
                        .unwrap(),
                    }
                })
            }),
        );
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn serve_connection(
        stream: UnixStream,
        tools: Rc<RefCell<HashMap<&'static str, RegisteredTool>>>,
        handlers: Rc<RefCell<HashMap<&'static str, RequestHandler>>>,
        cx: &mut AsyncApp,
    ) -> Task<()> {
        let (read, write) = stream.split();
        let (incoming_tx, mut incoming_rx) = unbounded();
        let (outgoing_tx, outgoing_rx) = unbounded();

        let io_task = cx.background_spawn(Self::handle_io(
            outgoing_rx,
            outgoing_tx.clone(),
            incoming_tx,
            write,
            read,
        ));

        cx.spawn(async move |cx| {
            let _io_task = io_task;
            // Owned here so that a tool stops when its client cancels it or disconnects.
            let mut running_tools: HashMap<RequestId, Task<()>> = HashMap::default();
            while let Some(request) = incoming_rx.next().await {
                running_tools.retain(|_, task| !task.is_ready());

                let Some(request_id) = request.id.clone() else {
                    if request.method == Cancelled::METHOD
                        && let Some(params) = request.params
                        && let Some(params) =
                            serde_json::from_str::<CancelledParams>(params.get()).log_err()
                    {
                        running_tools.remove(&params.request_id);
                    }
                    continue;
                };

                if request.method == CallTool::METHOD {
                    if let Some(task) = Self::handle_call_tool(
                        request_id.clone(),
                        request.params,
                        &tools,
                        &outgoing_tx,
                        cx,
                    ) {
                        running_tools.insert(request_id, task);
                    }
                } else if request.method == ListTools::METHOD {
                    Self::handle_list_tools(request_id, &tools, &outgoing_tx);
                } else if let Some(handler) = handlers.borrow().get(&request.method.as_ref()) {
                    let outgoing_tx = outgoing_tx.clone();

                    let task = cx.update(|cx| handler(request_id, request.params, cx));
                    cx.spawn(async move |_| {
                        let response = task.await;
                        outgoing_tx.unbounded_send(response).ok();
                    })
                    .detach();
                } else {
                    Self::send_err(
                        request_id,
                        format!("unhandled method {}", request.method),
                        &outgoing_tx,
                    );
                }
            }
        })
    }

    fn handle_list_tools(
        request_id: RequestId,
        tools: &Rc<RefCell<HashMap<&'static str, RegisteredTool>>>,
        outgoing_tx: &UnboundedSender<String>,
    ) {
        let response = ListToolsResponse {
            tools: tools.borrow().values().map(|t| t.tool.clone()).collect(),
            next_cursor: None,
            meta: None,
        };

        outgoing_tx
            .unbounded_send(
                serde_json::to_string(&Response {
                    jsonrpc: "2.0",
                    id: request_id,
                    value: CspResult::Ok(Some(response)),
                })
                .unwrap_or_default(),
            )
            .ok();
    }

    fn handle_call_tool(
        request_id: RequestId,
        params: Option<Box<RawValue>>,
        tools: &Rc<RefCell<HashMap<&'static str, RegisteredTool>>>,
        outgoing_tx: &UnboundedSender<String>,
        cx: &mut AsyncApp,
    ) -> Option<Task<()>> {
        let result: Result<CallToolParams, serde_json::Error> = match params.as_ref() {
            Some(params) => serde_json::from_str(params.get()),
            None => serde_json::from_value(serde_json::Value::Null),
        };

        match result {
            Ok(params) => {
                if let Some(tool) = tools.borrow().get(&params.name.as_ref()) {
                    let outgoing_tx = outgoing_tx.clone();

                    let task = (tool.handler)(params.arguments, cx);
                    Some(cx.spawn(async move |_| {
                        let response = match task.await {
                            Ok(result) => CallToolResponse {
                                content: result.content,
                                is_error: Some(false),
                                meta: None,
                                structured_content: if result.structured_content.is_null() {
                                    None
                                } else {
                                    Some(result.structured_content)
                                },
                            },
                            Err(err) => CallToolResponse {
                                content: vec![ToolResponseContent::Text {
                                    text: err.to_string(),
                                }],
                                is_error: Some(true),
                                meta: None,
                                structured_content: None,
                            },
                        };

                        outgoing_tx
                            .unbounded_send(
                                serde_json::to_string(&Response {
                                    jsonrpc: "2.0",
                                    id: request_id,
                                    value: CspResult::Ok(Some(response)),
                                })
                                .unwrap_or_default(),
                            )
                            .ok();
                    }))
                } else {
                    Self::send_err(
                        request_id,
                        format!("Tool not found: {}", params.name),
                        outgoing_tx,
                    );
                    None
                }
            }
            Err(err) => {
                Self::send_err(request_id, err.to_string(), outgoing_tx);
                None
            }
        }
    }

    fn send_err(
        request_id: RequestId,
        message: impl Into<String>,
        outgoing_tx: &UnboundedSender<String>,
    ) {
        outgoing_tx
            .unbounded_send(
                serde_json::to_string(&Response::<()> {
                    jsonrpc: "2.0",
                    id: request_id,
                    value: CspResult::Error(Some(crate::client::Error {
                        message: message.into(),
                        code: -32601,
                    })),
                })
                .unwrap(),
            )
            .ok();
    }

    async fn handle_io(
        mut outgoing_rx: UnboundedReceiver<String>,
        outgoing_tx: UnboundedSender<String>,
        incoming_tx: UnboundedSender<RawRequest>,
        mut outgoing_bytes: impl Unpin + AsyncWrite,
        incoming_bytes: impl Unpin + AsyncRead,
    ) -> Result<()> {
        // Reading and writing are separate futures because `read_line` loses a partly read
        // line when it is dropped, which would happen whenever a response was ready first.
        let write = async move {
            while let Some(message) = outgoing_rx.next().await {
                log::trace!("send: {message}");
                outgoing_bytes.write_all(message.as_bytes()).await?;
                outgoing_bytes.write_all(b"\n").await?;
                outgoing_bytes.flush().await?;
            }
            anyhow::Ok(())
        };
        let read = async move {
            let mut reader = BufReader::new(incoming_bytes);
            let mut line = String::new();
            while reader.read_line(&mut line).await? > 0 {
                log::trace!("recv: {line}");
                match serde_json::from_str(&line) {
                    Ok(message) => incoming_tx.unbounded_send(message)?,
                    Err(error) => {
                        log::error!("failed to parse incoming message: {error}. Raw: {line}");
                        outgoing_tx.unbounded_send(serde_json::to_string(&json!({
                            "jsonrpc": "2.0",
                            "error": {
                                "code": -32603,
                                "message": format!("Failed to parse: {error}"),
                            },
                        }))?)?;
                    }
                }
                line.clear();
            }
            anyhow::Ok(())
        };
        futures::pin_mut!(read, write);
        select_biased! {
            result = read.fuse() => result,
            result = write.fuse() => result,
        }
    }
}

pub trait McpServerTool {
    type Input: DeserializeOwned + JsonSchema;
    type Output: Serialize + JsonSchema;

    const NAME: &'static str;

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            title: None,
            read_only_hint: None,
            destructive_hint: None,
            idempotent_hint: None,
            open_world_hint: None,
        }
    }

    fn run(
        &self,
        input: Self::Input,
        cx: &mut AsyncApp,
    ) -> impl Future<Output = Result<ToolResponse<Self::Output>>>;
}

#[derive(Debug)]
pub struct ToolResponse<T> {
    pub content: Vec<ToolResponseContent>,
    pub structured_content: T,
}

#[derive(Debug, Serialize, Deserialize)]
struct RawRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<RequestId>,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Box<serde_json::value::RawValue>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[derive(Clone)]
    struct EchoTool;

    /// Returns the text it is given.
    #[derive(Deserialize, JsonSchema)]
    struct EchoInput {
        text: String,
    }

    impl McpServerTool for EchoTool {
        type Input = EchoInput;
        type Output = ();
        const NAME: &'static str = "echo";

        async fn run(&self, input: EchoInput, _: &mut AsyncApp) -> Result<ToolResponse<()>> {
            Ok(ToolResponse {
                content: vec![ToolResponseContent::Text { text: input.text }],
                structured_content: (),
            })
        }
    }

    #[derive(Clone)]
    struct HangingTool(async_channel::Sender<&'static str>);

    /// Never finishes.
    #[derive(Deserialize, JsonSchema)]
    struct HangingInput {}

    impl McpServerTool for HangingTool {
        type Input = HangingInput;
        type Output = ();
        const NAME: &'static str = "hang";

        async fn run(&self, _: HangingInput, _: &mut AsyncApp) -> Result<ToolResponse<()>> {
            let events = self.0.clone();
            events.send("started").await?;
            let _stopped = util::defer(move || {
                events.try_send("stopped").ok();
            });
            futures::future::pending().await
        }
    }

    #[gpui::test]
    async fn test_calls_cancellation_and_shutdown(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (events_tx, events) = async_channel::unbounded();
        let mut server = cx.update(|cx| McpServer::new(cx)).expect("start server");
        server.add_tool(EchoTool);
        server.add_tool(HangingTool(events_tx));

        let stream = UnixStream::connect(server.socket_path())
            .await
            .expect("connect");
        let (read, mut write) = stream.split();
        let mut read = BufReader::new(read);
        let call = |id: i32, name: &str, arguments: serde_json::Value| {
            format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": name, "arguments": arguments },
                })
            )
        };

        // Larger than a socket buffer, so it arrives in pieces.
        let text = "x".repeat(1024 * 1024);
        write
            .write_all(call(1, "echo", json!({ "text": text })).as_bytes())
            .await
            .expect("send");
        let mut line = String::new();
        read.read_line(&mut line).await.expect("receive");
        let response: serde_json::Value = serde_json::from_str(&line).expect("parse");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["content"][0]["text"], text);

        for id in [2, 3] {
            write
                .write_all(call(id, "hang", json!({})).as_bytes())
                .await
                .expect("send");
            assert_eq!(events.recv().await, Ok("started"));
        }
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 2 },
        });
        write
            .write_all(format!("{cancel}\n").as_bytes())
            .await
            .expect("send");
        assert_eq!(events.recv().await, Ok("stopped"));
        assert!(events.is_empty(), "only the cancelled call should stop");

        drop(server);
        assert_eq!(events.recv().await, Ok("stopped"));
        line.clear();
        assert_eq!(read.read_line(&mut line).await.expect("read end"), 0);
    }
}
