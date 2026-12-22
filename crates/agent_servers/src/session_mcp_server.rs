use acp_thread::AcpThread;
use gpui::{App, Entity, Global};
use project::Project;
use std::{path::PathBuf, rc::Rc};

/// An MCP server that Zed runs for a single session of an external agent.
pub struct SessionMcpServer {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Called with the session's thread. New sessions have no ID until the agent has
    /// responded, which is after it was given the server.
    pub attach: Box<dyn FnOnce(&Entity<AcpThread>, &mut App)>,
}

/// Installed by the UI, which owns the threads that these servers give access to.
pub struct SessionMcpServerProvider(pub Rc<dyn Fn(&mut App) -> Option<SessionMcpServer>>);

#[cfg(test)]
impl SessionMcpServerProvider {
    /// Offers a server to every session, and records the sessions that it is attached to.
    pub(crate) fn fake(cx: &mut App) -> Rc<std::cell::RefCell<Vec<String>>> {
        let attached = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.set_global(Self(Rc::new({
            let attached = attached.clone();
            move |_| {
                let attached = attached.clone();
                Some(SessionMcpServer {
                    name: "zed".into(),
                    command: "/zed".into(),
                    args: vec!["--relay".into()],
                    attach: Box::new(move |thread, cx| {
                        let session_id = thread.read(cx).session_id().0.to_string();
                        attached.borrow_mut().push(session_id);
                    }),
                })
            }
        })));
        attached
    }
}

impl Global for SessionMcpServerProvider {}

impl SessionMcpServer {
    pub(crate) fn for_project(project: &Entity<Project>, cx: &mut App) -> Option<Self> {
        // Remote agents can't reach a socket on this machine.
        if !project.read(cx).is_local() {
            return None;
        }
        let provider = cx.try_global::<SessionMcpServerProvider>()?.0.clone();
        provider(cx)
    }
}
