//! Opening projects for a remote page or an agent, without the user doing that on the computer.

use crate::{
    AgentPanel,
    thread_family::{self, ThreadFamilies},
    thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore},
};
use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use fs::Fs;
use futures::{FutureExt as _, StreamExt as _, future::Shared};
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, Global, Task, WeakEntity};
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use workspace::{AppState, MultiWorkspace, OpenMode, PathList, Workspace};

/// How long the page shows why a thread couldn't be opened, before this tries again.
const RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_PANEL_WAIT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

type Opening<T> = Shared<Task<Result<T, Arc<str>>>>;
type OpenPanel = (WeakEntity<AgentPanel>, AnyWindowHandle);

/// The page asks again while a project opens, which must not open it twice.
#[derive(Default)]
struct OpeningProjects {
    projects: HashMap<PathList, Opening<OpenPanel>>,
    threads: HashMap<ThreadId, Opening<()>>,
}

impl Global for OpeningProjects {}

/// Opens a project beside the others, without changing what the computer shows.
pub(super) fn open(folders: PathList, cx: &mut App) -> Opening<OpenPanel> {
    if let Some(opening) = cx
        .default_global::<OpeningProjects>()
        .projects
        .get(&folders)
    {
        return opening.clone();
    }
    let opening = cx
        .spawn({
            let folders = folders.clone();
            async move |cx| {
                let result = open_panel(&folders, cx).await;
                cx.update(|cx| {
                    cx.default_global::<OpeningProjects>()
                        .projects
                        .remove(&folders)
                });
                match result {
                    Ok((panel, window)) => Ok((panel.downgrade(), window)),
                    Err(error) => Err(error.to_string().into()),
                }
            }
        })
        .shared();
    cx.default_global::<OpeningProjects>()
        .projects
        .insert(folders, opening.clone());
    opening
}

pub(crate) async fn check_folders(folders: &[PathBuf], cx: &mut AsyncApp) -> Result<()> {
    ensure!(!folders.is_empty(), "Choose a folder.");
    let fs = cx.update(|cx| <dyn Fs>::global(cx));
    for folder in folders {
        ensure!(
            folder.is_absolute() && fs.is_dir(folder).await,
            "Zed can't find this folder: {}",
            folder.display()
        );
    }
    Ok(())
}

/// Finds the project with these folders, or opens it like [`open`].
pub(crate) async fn open_folders(
    folders: &[PathBuf],
    cx: &mut AsyncApp,
) -> Result<(Entity<AgentPanel>, AnyWindowHandle)> {
    check_folders(folders, cx).await?;
    let (panel, window) = cx
        .update(|cx| open(PathList::new(folders), cx))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let panel = panel
        .upgrade()
        .context("The project was closed in Zed. Try again.")?;
    Ok((panel, window))
}

async fn open_panel(
    folders: &PathList,
    cx: &mut AsyncApp,
) -> Result<(Entity<AgentPanel>, AnyWindowHandle)> {
    let app_state = cx
        .update(|cx| AppState::try_global(cx))
        .context("Zed is still starting. Try again in a moment.")?;
    let mut paths = Vec::new();
    for path in folders.ordered_paths() {
        paths.push(
            app_state.fs.canonicalize(path).await.with_context(|| {
                format!("Zed can't find this folder anymore: {}", path.display())
            })?,
        );
    }
    let folders = PathList::new(&paths);
    let windows = cx.update(|cx| {
        // The window that the user is in comes first.
        let active = cx.active_window();
        let mut windows = cx.windows();
        windows.sort_by_key(|window| Some(*window) != active);
        windows
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .collect::<Vec<_>>()
    });
    let already_open = cx.update(|cx| {
        windows.iter().find_map(|window| {
            let workspace = window
                .read(cx)
                .ok()?
                .workspace_for_paths(&folders, None, cx)?;
            Some((*window, workspace))
        })
    });
    let (window, workspace) = match already_open {
        Some(open) => open,
        None => {
            let window = windows.first().copied();
            let mode = match window {
                Some(_) => OpenMode::Add,
                None => OpenMode::NewWindow,
            };
            let opened = cx
                .update(|cx| Workspace::new_local(paths, app_state, window, None, None, mode, cx))
                .await?;
            (opened.window, opened.workspace)
        }
    };
    // Zed adds a panel to each new workspace. A second one would restore the same thread again,
    // so this only loads its own when that didn't work.
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + MAX_PANEL_WAIT;
    while executor.now() < deadline {
        let panel = workspace.read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx));
        if let Some(panel) = panel {
            return Ok((panel, window.into()));
        }
        executor.timer(POLL_INTERVAL).await;
    }
    let window_cx = window.update(cx, |_, window, cx| window.to_async(cx))?;
    let loaded = AgentPanel::load(workspace.downgrade(), window_cx).await?;
    let panel = window.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                workspace.add_panel(loaded.clone(), window, cx);
                loaded
            })
        })
    })?;
    Ok((panel, window.into()))
}

/// Whether the thread's project can be opened without asking the user anything. Connecting to
/// another computer can need a password.
pub(super) fn can_open(metadata: &ThreadMetadata) -> bool {
    metadata.remote_connection.is_none() && !metadata.folder_paths().is_empty()
}

/// Opens a thread whose project is closed. Returns nothing when its project is already open.
pub(super) fn open_thread(thread_id: ThreadId, cx: &mut App) -> Result<Option<Opening<()>>> {
    let earlier = cx
        .default_global::<OpeningProjects>()
        .threads
        .get(&thread_id)
        .cloned();
    // A panel is already known while it loads, but could still be replaced.
    if let Some(opening) = &earlier
        && opening.peek().is_none()
    {
        return Ok(earlier);
    }
    if thread_family::open_view(thread_id, cx).is_some() || ThreadFamilies::can_open(thread_id, cx)
    {
        return Ok(None);
    }
    if earlier.is_some() {
        return Ok(earlier);
    }
    let metadata = ThreadMetadataStore::global(cx)
        .read(cx)
        .entry(thread_id)
        .cloned()
        .context("This thread was archived or deleted.")?;
    ensure!(
        can_open(&metadata),
        "Open this thread's project in Zed on your computer first."
    );
    let opening = cx
        .spawn(async move |cx| {
            let result = reopen(thread_id, metadata, cx).await;
            if result.is_err() {
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(RETRY_DELAY).await;
                    forget_thread(thread_id, cx);
                })
                .detach();
            } else {
                forget_thread(thread_id, cx);
            }
            result.map_err(|error| error.to_string().into())
        })
        .shared();
    cx.default_global::<OpeningProjects>()
        .threads
        .insert(thread_id, opening.clone());
    Ok(Some(opening))
}

fn forget_thread(thread_id: ThreadId, cx: &mut AsyncApp) {
    cx.update(|cx| {
        cx.default_global::<OpeningProjects>()
            .threads
            .remove(&thread_id)
    });
}

async fn reopen(thread_id: ThreadId, metadata: ThreadMetadata, cx: &mut AsyncApp) -> Result<()> {
    let fs = cx.update(|cx| <dyn Fs>::global(cx));
    let mut folders = metadata.main_worktree_paths();
    for path in metadata.folder_paths().paths() {
        // Only when all are gone, such as after removing a Git worktree, does the main
        // project take their place. This is what Zed's own list of threads does.
        if !matches!(fs.metadata(path).await, Ok(None)) {
            folders = metadata.folder_paths();
            break;
        }
    }
    let (panel, window) = cx
        .update(|cx| open(folders.clone(), cx))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let panel = panel
        .upgrade()
        .context("The project was closed in Zed. Try again.")?;
    cx.update(|cx| {
        // The panel may have restored it by itself.
        if thread_family::open_view(thread_id, cx).is_none() {
            thread_family::reopen_in(thread_id, &panel, window, cx)?;
        }
        Ok(())
    })
}

#[derive(Debug, Serialize)]
pub(super) struct Folders {
    path: String,
    parent: Option<String>,
    folders: Vec<Folder>,
}

#[derive(Debug, Serialize)]
struct Folder {
    name: String,
    path: String,
}

/// Lists the folders in a folder, or in the user's home folder.
pub(super) async fn list_folders(path: Option<PathBuf>, cx: &mut AsyncApp) -> Result<Folders> {
    let path = path.unwrap_or_else(|| paths::home_dir().clone());
    ensure!(path.is_absolute(), "This isn't a full path.");
    let fs = cx.update(|cx| <dyn Fs>::global(cx));
    let entries = fs
        .read_dir(&path)
        .await
        .with_context(|| format!("Zed can't open this folder: {}", path.display()))?
        .filter_map(async |entry| entry.ok())
        .collect::<Vec<_>>()
        .await;
    let folders = entries.iter().map(|entry| async {
        let name = entry.file_name()?.to_str()?;
        (!name.starts_with('.') && fs.is_dir(entry).await).then_some(Folder {
            name: name.to_string(),
            path: entry.to_str()?.to_string(),
        })
    });
    let mut folders = futures::future::join_all(folders)
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    folders.sort_by_key(|folder| folder.name.to_lowercase());
    Ok(Folders {
        path: path.to_string_lossy().into_owned(),
        parent: path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned()),
        folders,
    })
}

pub(super) fn name(paths: &[impl AsRef<Path>]) -> String {
    paths
        .iter()
        .filter_map(|path| Some(path.as_ref().file_name()?.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ")
}
