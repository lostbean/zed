"use strict";

// Starting and archiving threads, and taking back messages that the agent hasn't received yet.

// The agent has to start before the thread can be used.
const START_TIMEOUT = 45000;
// Zed may have to open and close the project of the thread.
const ARCHIVE_TIMEOUT = 45000;
const LAST_AGENT_KEY = "zed-last-agent";
const OTHER_FOLDER = "other";

let newThreadChoices = [];
// The folder that the user has open in the list of folders.
let chosenFolder = null;
let foldersCount = 0;
let isStarting = false;
const archiving = new Set();
// The message that the user wants to change, until it is known whether Zed gave it back.
let takenBack = null;

function starterProblem(text) {
  byId("starter-problem").textContent = text;
  byId("starter-problem").hidden = !text;
}

function fillChoices(select, choices, chosen) {
  const options = (listed) =>
    listed.map(({ id, name }) => {
      const option = element("option", "", name);
      option.value = id;
      return option;
    });
  const group = (label, listed) => {
    const node = element("optgroup");
    node.label = label;
    node.append(...options(listed));
    return node;
  };
  const pools = choices.filter((choice) => choice.is_pool);
  const others = choices.filter((choice) => !choice.is_pool);
  select.replaceChildren(...(pools.length ? [group("Pools", pools), group("Agents", others)] : options(choices)));
  if (choices.some(({ id }) => id === chosen)) select.value = chosen;
}

const chosenProject = () => newThreadChoices[byId("starter-project").value];

function fillProjects(current) {
  const names = newThreadChoices.map(({ name }) => name);
  const option = (label, value) => {
    const node = element("option", "", label);
    node.value = value;
    return node;
  };
  const group = (label, isOpen) => {
    const node = element("optgroup");
    node.label = label;
    newThreadChoices.forEach(({ name, folders, target }, index) => {
      if (Boolean(target.open) !== isOpen) return;
      // Git worktrees of a project usually have the same name.
      const isUnique = names.indexOf(name) === names.lastIndexOf(name);
      const parent = isUnique ? "" : folders[0]?.split(/[\\/]/).at(-2);
      node.append(option(parent ? `${name} (${parent})` : name, index));
    });
    return node.childNodes.length ? [node] : [];
  };
  byId("starter-project").replaceChildren(
    ...group("Open in Zed", true),
    ...group("Recent", false),
    option("Another folder…", OTHER_FOLDER),
  );
  const index = names.indexOf(current);
  byId("starter-project").value = index < 0 ? (names.length ? 0 : OTHER_FOLDER) : index;
}

function updateStart() {
  const isReady = chosenProject() || (byId("starter-project").value === OTHER_FOLDER && chosenFolder);
  byId("start").disabled = isStarting || !isReady;
  // Tells apart the folder that is open from those in the list.
  const folder = !chosenProject() && chosenFolder?.split(/[\\/]/).filter(Boolean).at(-1);
  byId("start").textContent = isStarting ? "Starting…" : folder ? `Start in ${folder}` : "Start";
}

function chooseProject() {
  const project = chosenProject();
  const source = project ?? newThreadChoices[0];
  const last = read(LAST_AGENT_KEY, null);
  const isKnown = source?.agents.some(({ id }) => id === last);
  fillChoices(byId("starter-agent"), source?.agents ?? [], isKnown ? last : source?.selected_agent);
  byId("starter-path").textContent = project?.folders.join("\n") ?? "";
  byId("starter-path").hidden = !project;
  byId("folders").hidden = byId("starter-project").value !== OTHER_FOLDER;
  starterProblem("");
  if (!byId("folders").hidden && !chosenFolder) {
    // New projects are usually next to the others.
    openFolder(newThreadChoices[0]?.folders[0]?.replace(/[\\/][^\\/]+$/, "") || null);
  }
  updateStart();
}

async function openFolder(path) {
  const count = ++foldersCount;
  const list = byId("folder-list");
  list.setAttribute("aria-busy", "true");
  if (!list.childNodes.length) list.append(element("p", "hint", "Loading…"));
  chosenFolder = null;
  updateStart();
  try {
    const reply = await request(`/folders${path ? `?path=${encodeURIComponent(path)}` : ""}`);
    if (count !== foldersCount) return;
    starterProblem("");
    chosenFolder = reply.path;
    byId("folder-path").textContent = reply.path;
    byId("folder-up").disabled = !reply.parent;
    byId("folder-up").onclick = () => openFolder(reply.parent);
    const folders = reply.folders.map(({ name, path }) => {
      const button = element("button", "", name);
      button.type = "button";
      button.onclick = () => openFolder(path);
      return button;
    });
    if (!folders.length) folders.push(element("p", "hint", "No folders in here."));
    // The list keeps the focus, because the button that had it is gone.
    const hadFocus = list.contains(document.activeElement);
    list.replaceChildren(...folders);
    list.scrollTop = 0;
    if (hadFocus) (list.querySelector("button") ?? byId("folder-up")).focus();
  } catch (error) {
    if (count !== foldersCount) return;
    // The list still shows the folder before.
    chosenFolder = byId("folder-path").textContent || null;
    starterProblem(error.status ? error.message : "Zed didn’t answer. Try again once you’re connected.");
    if (!chosenFolder) {
      const retry = element("button", "", path ? "Go to the home folder" : "Try again");
      retry.type = "button";
      retry.onclick = () => openFolder(null);
      list.replaceChildren(retry);
    }
  }
  list.removeAttribute("aria-busy");
  updateStart();
}

async function openStarter() {
  if (byId("starter").open || !isConnected) return;
  starterProblem("");
  newThreadChoices = [];
  chosenFolder = null;
  foldersCount++;
  byId("folder-path").textContent = "";
  byId("folder-list").replaceChildren();
  byId("folders").hidden = byId("starter-path").hidden = true;
  fillChoices(byId("starter-project"), [], null);
  fillChoices(byId("starter-agent"), [], null);
  byId("start").disabled = true;
  byId("start").textContent = "Loading…";
  byId("starter").showModal();
  try {
    const { projects } = await request("/new-thread");
    if (!byId("starter").open) return;
    newThreadChoices = projects;
    // Several windows can have projects of the same name, so this only suggests one.
    fillProjects(threads.find((thread) => thread.id === threadId())?.project ?? project);
    chooseProject();
  } catch (error) {
    starterProblem(error.message);
    byId("start").textContent = "Start";
  }
}

async function startThread(event) {
  event.preventDefault();
  if (isStarting) return;
  const target = chosenProject()?.target ?? (chosenFolder && { folders: [chosenFolder] });
  if (!target) return;
  const agent = byId("starter-agent").value;
  isStarting = true;
  starterProblem("");
  updateStart();
  try {
    const { thread } = await request("/threads", { project: target, agent }, START_TIMEOUT);
    save(LAST_AGENT_KEY, agent);
    // The user may have given up and gone elsewhere.
    if (byId("starter").open) {
      byId("starter").close();
      location.hash = thread;
      if (isWide.matches) setTimeout(() => byId("message").focus());
    }
  } catch (error) {
    starterProblem(error.status ? error.message : "Zed didn’t answer. Try again once you’re connected.");
  }
  isStarting = false;
  updateStart();
}

function withThreadsBelow(id) {
  const ids = new Set([id]);
  // A set also visits what is added to it meanwhile.
  for (const parent of ids) for (const { id, creator } of threads) if (creator === parent) ids.add(id);
  return ids;
}

async function archiveThread(id, withSubThreads) {
  if (archiving.has(id)) return;
  const ids = withSubThreads ? withThreadsBelow(id) : new Set([id]);
  // An archived thread couldn't get them anymore.
  const isUnsent = outbox().some(({ thread }) => ids.has(thread)) || unsentNotes().some(([thread]) => ids.has(thread));
  if (isUnsent) {
    alert("A message or recording here wasn’t sent yet. Send or delete it before you archive this.");
    return;
  }
  archiving.add(id);
  renderArchive();
  renderFeed();
  let problem = "";
  try {
    const reply = await request(`/threads/${id}/archive`, { with_sub_threads: withSubThreads }, ARCHIVE_TIMEOUT);
    const archived = new Set(reply.archived);
    threads = threads.filter((thread) => !archived.has(thread.id));
    save(THREADS_KEY, { threads, savedAt: threadsSavedAt });
    for (const thread of archived) localStorage.removeItem(CONVERSATION_KEY + thread);
    // Replaced, so that going back doesn't lead to a thread that can't be read.
    if (archived.has(threadId())) location.replace("#");
  } catch (error) {
    problem = error.status ? error.message : "Zed didn’t answer. Check whether this was archived once you’re connected.";
    if (!error.status) setConnected(false);
  }
  archiving.delete(id);
  renderArchive();
  renderFeed();
  if (problem) alert(problem);
  refresh();
}

// Like Zed's own list, this doesn't offer to archive a thread that is busy.
const canArchive = ({ status }) => status !== "running" && status !== "waiting_for_input";

function renderArchive() {
  const thread = conversation?.thread;
  byId("archive").hidden = !thread || !canArchive(thread);
  byId("archive-all").hidden = !thread?.sub_threads?.length;
  const isBusy = archiving.has(threadId());
  byId("archive-one").textContent = isBusy ? "Archiving…" : "Archive thread";
  for (const button of byId("archive").querySelectorAll("button")) button.disabled = isBusy || !isConnected;
}

function archiveButton(thread) {
  const button = liveButton("icon archive");
  button.append(byId("archive-icon").content.cloneNode(true));
  button.setAttribute("aria-label", `Archive ${thread.title}`);
  button.title = "Archive thread";
  button.disabled ||= archiving.has(thread.id);
  button.onclick = () => archiveThread(thread.id, false);
  return button;
}

function renderQueued({ id, text, is_only_text: isOnlyText }) {
  const node = element("div", "entry user unsent");
  const state = element("div", "delivery");
  state.append(element("span", "", "Waiting for the agent to finish"));
  const button = (label, onclick) => {
    const node = liveButton("", label);
    node.onclick = () => {
      for (const other of state.querySelectorAll("button")) other.disabled = true;
      onclick();
    };
    state.append(node);
  };
  if (isOnlyText) button("Edit", () => withdraw({ id, text }));
  button("Delete", () => withdraw({ id, text: "" }));
  node.append(element("p", "", text), state);
  return node;
}

async function withdraw(message) {
  const thread = threadId();
  // Without an answer, the next conversation shows whether it worked. Until then the text
  // must not get lost.
  const taken = message.text ? { ...message, thread, isSettled: false } : null;
  if (taken) takenBack = taken;
  try {
    await request(`/threads/${thread}/queued/${message.id}/withdraw`, {});
  } catch (error) {
    if (error.status) {
      if (takenBack === taken) takenBack = null;
      alert(error.message);
    } else {
      setConnected(false);
      alert("Zed didn’t answer. Check whether this worked once you’re connected.");
    }
  }
  if (taken) taken.isSettled = true;
  lastRendered = "";
  if (threadId() === thread) refresh();
}

function restoreTakenBack(thread, queued) {
  if (takenBack?.thread !== thread || !takenBack.isSettled) return;
  const { id, text } = takenBack;
  takenBack = null;
  if (queued.some((message) => message.id === id)) return;
  const draft = byId("message").value;
  byId("message").value = draft.trim() ? `${text}\n\n${draft}` : text;
  byId("message").oninput();
  byId("message").focus();
}
