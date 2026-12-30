"use strict";

const CODE_KEY = "zed-access-code";
const STATUS_LABELS = {
  starting: "Starting",
  running: "Working",
  waiting_for_input: "Needs you",
  failed: "Failed",
};
const OUTBOX_KEY = "zed-outbox";
const DRAFTS_KEY = "zed-drafts";
const THREADS_KEY = "zed-threads";
// Changes with the form of the conversation.
const CONVERSATION_KEY = "zed-conversation3-";
const ALL_CONVERSATIONS_KEY = "zed-conversation";
const MAX_SAVED_CONVERSATIONS = 20;
const CONVERSATION_DELAY = 1500;
const FEED_DELAY = 4000;
const TIMEOUT = 15000;
// Zed answers only once the message reached the agent, which may have to start first.
const SEND_TIMEOUT = 45000;
const MAX_RETRY_DELAY = 30000;
const TOOL_LABELS = { running: "Running", waiting: "Needs you", failed: "Failed", stopped: "Stopped" };

function statusLabel({ status, background_tasks: tasks }) {
  if (status !== "running_in_background") return STATUS_LABELS[status];
  return tasks === 1 ? "1 task in background" : `${tasks} tasks in background`;
}

const byId = (id) => document.getElementById(id);

function read(key, fallback) {
  try {
    return JSON.parse(localStorage.getItem(key)) ?? fallback;
  } catch {
    return fallback;
  }
}

function savedConversations() {
  return Object.keys(localStorage)
    .filter((key) => key.startsWith(CONVERSATION_KEY))
    .map((key) => ({ key, savedAt: read(key, {}).savedAt ?? 0 }))
    .sort((first, second) => second.savedAt - first.savedAt)
    .map(({ key }) => key);
}

// Makes room by dropping the oldest saved conversations, which Zed still has.
function save(key, value) {
  for (;;) {
    try {
      localStorage.setItem(key, JSON.stringify(value));
      return true;
    } catch {
      const oldest = savedConversations().at(-1);
      if (!oldest) return false;
      localStorage.removeItem(oldest);
    }
  }
}

const drafts = read(DRAFTS_KEY, {});
const attached = read(ATTACHMENTS_KEY, {});
let project = null;
let { threads = [], savedAt: threadsSavedAt = 0 } = read(THREADS_KEY, {});
let conversation = null;
let isConnected = false;
// Whether Zed is still opening the project of the thread.
let isOpening = false;
let failures = 0;
let isFlushing = false;
let failedSends = 0;
let nextSendAt = 0;
let progress = null;
let feedScroll = 0;
let lastRendered = "";
let lastRenderedFeed = "";
let lastRenderedFamily = "";
const SHOWN_SUB_THREADS = 3;
// The threads whose sub-threads are all shown.
const shownFamilies = new Set();
let refreshTimer;
let threadsLoadedAt = 0;
// Answers that arrive after the user has moved on are dropped by comparing this.
let visit = 0;
let refreshCount = 0;

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

class RequestError extends Error {
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

async function request(path, body, timeout = TIMEOUT, form = "json") {
  let response;
  let reply;
  try {
    response = await fetch(`/api${path}`, {
      method: body ? "POST" : "GET",
      headers: { Authorization: `Bearer ${localStorage.getItem(CODE_KEY)}`, "Zed-Device": deviceId() },
      body: body instanceof ArrayBuffer ? body : body && JSON.stringify(body),
      signal: AbortSignal.timeout(timeout),
    });
    reply = response.ok ? await response[form]() : await response.json().catch(() => ({}));
  } catch {
    throw new RequestError("Can’t reach Zed.", 0);
  }
  if (!response.ok) {
    // Tailscale answers in Zed's place when Zed isn't running.
    const isUnreachable = response.status >= 500;
    throw new RequestError(reply.error ?? "Can’t reach Zed.", isUnreachable ? 0 : response.status);
  }
  return reply;
}

const threadId = () => location.hash.slice(1);

function notice(text, kind = "") {
  byId("notice").hidden = !text;
  byId("notice").className = `notice ${kind}`;
  if (byId("notice").textContent !== text) byId("notice").textContent = text;
}

function setConnected(connected) {
  if (connected) failures = 0;
  else failures++;
  if (connected === isConnected) return;
  isConnected = connected;
  for (const control of document.querySelectorAll("[data-live]")) control.disabled = !connected;
}

function showOffline(savedAt) {
  const saved = savedAt ? ` This was loaded ${age(savedAt) === "now" ? "just now" : `${age(savedAt)} ago`}.` : "";
  notice(`Can’t reach Zed. Trying again.${saved}`, "offline");
}

function age(date) {
  const minutes = Math.max(0, Math.floor((Date.now() - new Date(date)) / 60000));
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)}h`;
  return `${Math.floor(minutes / 1440)}d`;
}

const unsentNotes = () => notes.map((note) => [note.thread, Boolean(note.error)]);

// Each thread followed by those created below it. A family is where its first thread would be,
// so that one that needs the user isn't hidden behind an older parent.
function families(listed) {
  const ids = new Set(listed.map((thread) => thread.id));
  const rank = new Map(listed.map((thread, index) => [thread.id, index]));
  const children = Map.groupBy(listed, (thread) => (ids.has(thread.creator) ? thread.creator : null));
  const collect = (thread, depth) => {
    const branches = (children.get(thread.id) ?? []).map((child) => collect(child, depth + 1));
    return [{ thread, depth }, ...inOrder(branches)];
  };
  const best = (family) => Math.min(...family.map(({ thread }) => rank.get(thread.id)));
  const sorted = (branches) => branches.sort((first, second) => best(first) - best(second));
  const inOrder = (branches) => sorted(branches).flat();
  return sorted((children.get(null) ?? []).map((thread) => collect(thread, 0)));
}

function renderPost(thread, depth = 0, familyProject = null) {
  const post = element("button", depth ? "post nested" : "post");
  post.dataset.id = thread.id;
  if (thread.id === threadId()) post.setAttribute("aria-current", "true");
  const meta = element("div", "meta");
  if (thread.project && thread.project !== familyProject) meta.append(element("b", "", thread.project));
  if (thread.is_side_chat) meta.append(element("span", "", "Side chat"));
  meta.append(element("span", "", thread.agent), element("span", "", age(thread.updated_at)));
  const title = element("h2", "", thread.title);
  if (depth) {
    post.style.setProperty("--depth", depth);
    post.append(element("span", "visually-hidden", "Sub-thread: "), title, meta);
  } else {
    post.append(meta, title);
    if (thread.preview) post.append(element("p", "preview", thread.preview.replace(/[`*#]/g, "")));
  }
  const states = depth ? meta : post;
  const status = thread.can_open ? statusLabel(thread) : "Open its project in Zed on your computer to read this";
  if (status) states.append(element("p", `status ${thread.can_open ? thread.status : ""}`, status));
  const unsent = outbox().filter((message) => message.thread === thread.id);
  if (unsent.length) {
    const failed = unsent.some((message) => message.error);
    states.append(element("p", `status ${failed ? "failed" : ""}`, failed ? "Message not sent" : "Message waiting to send"));
  }
  const recording = unsentNotes().find(([id]) => id === thread.id);
  if (recording) states.append(element("p", `status ${recording[1] ? "failed" : ""}`, recording[1] ? "Recording not turned into text" : "Recording waiting to send"));
  post.disabled = !thread.can_open;
  post.onclick = () => {
    if (!threadId()) feedScroll = scrollY;
    location.hash = thread.id;
  };
  const row = element("div", "row");
  row.append(post, ...(canArchive(thread) ? [archiveButton(thread)] : []));
  return row;
}

function upArrow() {
  return byId("folder-up").querySelector("svg").cloneNode(true);
}

function relatedButton(thread, text, label, icon) {
  const node = element("button", "related");
  if (icon) node.append(icon);
  node.append(element("span", "name", text));
  if (label) node.append(element("span", `status ${thread.status}`, label));
  node.disabled = !thread.can_open;
  node.onclick = () => {
    location.hash = thread.id;
  };
  return node;
}

function renderFamily() {
  const { created_from: creator, sub_threads: created = [], is_side_chat: isSideChat } = conversation?.thread ?? {};
  const state = JSON.stringify([threadId(), creator, created, isSideChat]);
  if (state === lastRenderedFamily) return;
  lastRenderedFamily = state;
  byId("family").hidden = !creator && !created.length;
  byId("created-from").replaceChildren(
    ...(creator ? [relatedButton(creator, `${isSideChat ? "Side chat about" : "Created by"} ${creator.title}`, statusLabel(creator), upArrow())] : []),
  );
  byId("sub-threads-list").hidden = !created.length;
  const count = (...statuses) => created.filter(({ status }) => statuses.includes(status)).length;
  const summary = [element("span", "", created.length === 1 ? "1 sub-thread" : `${created.length} sub-threads`)];
  const running = count("running", "starting");
  const waiting = count("waiting_for_input");
  const failed = count("failed");
  if (waiting) summary.push(element("span", "status waiting_for_input", `${waiting} waiting for you`));
  if (running) summary.push(element("span", "status running", `${running} working`));
  if (failed) summary.push(element("span", "status failed", `${failed} failed`));
  byId("sub-threads-list").querySelector("summary").replaceChildren(...summary);
  const focused = [...byId("sub-threads").children].indexOf(document.activeElement);
  byId("sub-threads").replaceChildren(
    ...created.map((thread) => {
      const label = statusLabel(thread) ?? (thread.status === "idle" ? "Done" : "");
      return relatedButton(thread, thread.is_side_chat ? `Side chat: ${thread.title}` : thread.title, label);
    }),
  );
  byId("sub-threads").children[focused]?.focus({ preventScroll: true });
}

function renderFeed() {
  const projects = [...new Set(threads.map((thread) => thread.project).filter(Boolean))].sort();
  if (!projects.includes(project)) project = null;
  const state = JSON.stringify([threads.map((thread) => [thread, age(thread.updated_at)]), project, outbox(), unsentNotes(), threadId(), [...archiving]]);
  if (state === lastRenderedFeed) return;
  lastRenderedFeed = state;
  const focused = byId("feed").contains(document.activeElement) && document.activeElement.dataset.id;

  byId("projects").hidden = projects.length < 2;
  byId("projects").replaceChildren(
    ...[null, ...projects].map((name) => {
      const button = element("button", "", name ?? "All");
      button.setAttribute("aria-pressed", String(name === project));
      button.onclick = () => {
        project = name;
        scrollTo(0, 0);
        byId("threads").scrollTop = 0;
        renderFeed();
      };
      return button;
    }),
  );

  const posts = families(threads.filter((thread) => !project || thread.project === project)).map((family) => {
    const [{ thread }, ...nested] = family;
    if (!nested.length) return renderPost(thread);
    const node = element("div", "family");
    const isShown = ({ thread: { id, status } }, index) =>
      shownFamilies.has(thread.id) || index < SHOWN_SUB_THREADS || status === "waiting_for_input" || id === threadId();
    const shown = nested.filter(isShown);
    node.append(renderPost(thread), ...shown.map(({ thread: child, depth }) => renderPost(child, depth, thread.project)));
    if (shown.length < nested.length) {
      const more = node.appendChild(element("button", "more-threads", `Show ${nested.length - shown.length} more`));
      more.onclick = () => {
        shownFamilies.add(thread.id);
        lastRenderedFeed = "";
        renderFeed();
        byId("feed").querySelector(`[data-id="${shown.at(-1).thread.id}"]`)?.focus({ preventScroll: true });
      };
    }
    return node;
  });
  if (!posts.length) posts.push(element("p", "empty", "No threads yet. Start one with the plus button."));
  byId("feed").replaceChildren(...posts);
  if (focused) byId("feed").querySelector(`[data-id="${focused}"]`)?.focus({ preventScroll: true });
}

// Its content is only loaded once it is opened, to keep the updates small.
function expandable(className, label, index, show) {
  const node = element("details", className);
  const summary = node.appendChild(element("summary"));
  summary.append(...label);
  const body = node.appendChild(element("div", "body"));
  const id = threadId();
  let shown = "";
  let isLoading = false;
  node.load = async () => {
    if (isLoading) return;
    isLoading = true;
    if (!body.childNodes.length) body.append(element("p", "hint", "Loading…"));
    try {
      const reply = await request(`/threads/${id}/entries/${index}`);
      const state = JSON.stringify(reply);
      if (state !== shown) {
        const isFirst = !shown;
        shown = state;
        const isAtEnd = [...body.querySelectorAll(".output")].map((output) => output.scrollHeight - output.scrollTop - output.clientHeight < 40);
        body.replaceChildren();
        show(body, reply);
        if (!body.childNodes.length) body.append(element("p", "hint", "Nothing more to show."));
        [...body.querySelectorAll(".output")].forEach((output, position) => {
          if (isFirst || (isAtEnd[position] ?? true)) output.scrollTop = output.scrollHeight;
        });
      }
    } catch (error) {
      if (!shown) {
        const retry = element("button", "", "Try again");
        retry.type = "button";
        retry.onclick = node.load;
        const problem = element("div", "delivery");
        problem.append(element("span", "failed", error.message), retry);
        body.replaceChildren(problem);
      }
    }
    isLoading = false;
  };
  node.ontoggle = () => {
    if (node.open) node.load();
  };
  return node;
}

const cutNote = (is_cut, text) => (is_cut ? [element("p", "hint", text)] : []);

function showDetail(index, detail) {
  switch (detail.kind) {
    case "text": {
      const node = element("div", "entry");
      appendMarkdown(node, detail.text);
      return [node, ...cutNote(detail.is_cut, "The rest is in Zed.")];
    }
    case "input":
      return [codeBlock(detail.text, "input"), ...cutNote(detail.is_cut, "The rest is in Zed.")];
    case "image":
      return [picture(`/threads/${threadId()}/entries/${index}/images/${detail.id}`, "Image")];
    case "diff": {
      const lines = detail.diff.split("\n");
      const count = (sign) => lines.filter((line) => line[0] === sign && !/^(---|\+\+\+) /.test(line)).length;
      const title = element("p", "file-title");
      title.append(element("span", "", detail.title), element("span", "added", `+${count("+")}`), element("span", "removed", `−${count("-")}`));
      return [title, ...(detail.diff.trim() ? [diffLines(detail.diff)] : []), ...cutNote(detail.is_cut, "The rest is in Zed.")];
    }
    case "output": {
      const output = codeText(detail.text || "No output yet.");
      output.classList.add("output");
      const result = detail.exit_code ? [element("p", "hint failed", `Exit code ${detail.exit_code}`)] : [];
      return [...cutNote(detail.is_cut, "Only the end is shown."), output, ...result];
    }
  }
  return [];
}

function renderEntry(index, entry) {
  const node = element("div", `entry ${entry.kind}`);
  const image = (id) => picture(`/threads/${threadId()}/entries/${index}/images/${id}`, "Image");
  if (entry.kind === "tool") {
    const label = element("span", "label");
    appendInline(label, entry.text.replace(/^```\w*\n?|\n?```$/g, "").split("\n")[0]);
    const status = TOOL_LABELS[entry.status] ? [element("span", entry.status, TOOL_LABELS[entry.status])] : [];
    const isLong = entry.text.trim().includes("\n");
    node.append(
      expandable("", [label, ...status], index, (body, { details = [] }) => {
        if (isLong) body.append(codeText(entry.text.replace(/^```\w*\n?|\n?```$/g, "")));
        body.append(...details.flatMap((detail) => showDetail(index, detail)));
      }),
    );
  } else if (entry.kind === "agent") {
    let thought = 0;
    for (const part of entry.parts) {
      if (part.kind === "text") {
        appendMarkdown(node, part.text);
      } else if (part.kind === "image") {
        node.append(image(part.id));
      } else {
        const position = thought++;
        node.append(
          expandable("thought", [element("span", "label", "Thinking")], index, (body, { thoughts = [] }) => {
            appendMarkdown(body, thoughts[position] ?? "");
          }),
        );
      }
    }
  } else if (entry.kind === "note") {
    if (entry.text.trim()) {
      const note = node.appendChild(element("details"));
      note.append(element("summary", "", entry.title));
      appendMarkdown(note.appendChild(element("div", "body")), entry.text);
    } else {
      node.append(element("p", "hint", entry.title));
    }
  } else {
    appendMarkdown(node, entry.text);
    if (entry.images.length || entry.files.length) {
      const files = node.appendChild(element("div", "files"));
      files.append(...entry.images.map(image));
      for (const name of entry.files) files.appendChild(element("span", "file")).append(element("span", "name", name));
    }
  }
  return node;
}

// The nodes of entries that haven't changed are kept, with everything that is open in them.
const shownEntries = new Map();

function entryNode(index, { hash, entry }) {
  const shown = shownEntries.get(index);
  if (shown?.hash === hash) return shown.node;
  // Replacing it would take away what the user is selecting.
  if (shown && selectedText() && getSelection().containsNode(shown.node, true)) {
    isEntryHeld = true;
    return shown.node;
  }
  const node = renderEntry(index, entry);
  if (shown) {
    const before = [...shown.node.querySelectorAll("details")];
    [...node.querySelectorAll("details")].forEach((details, position) => {
      if (!before[position]?.open) return;
      // Stays until the new content has loaded.
      if (details.load) details.querySelector(".body").append(...before[position].querySelector(".body").childNodes);
      details.open = true;
    });
  }
  shownEntries.set(index, { hash, node, isRunning: entry.status === "running" });
  return node;
}

// Whether an entry stays as it is until the user has finished with the text they selected.
let isEntryHeld = false;
// What the user is about to quote. Kept because tapping the button can end the selection first.
let quoting = "";

function selectedText() {
  const selection = getSelection();
  const isInside = (node) => node && byId("conversation").contains(node);
  return isInside(selection.anchorNode) && isInside(selection.focusNode) ? selection.toString().trim() : "";
}

function renderQuote() {
  const isSelecting = Boolean(selectedText());
  byId("quote").hidden = !isSelecting && !quoting;
  if (isSelecting || !isEntryHeld) return;
  isEntryHeld = false;
  lastRendered = "";
  if (threadId()) renderConversation();
}

// The comment goes below the quote, written or recorded.
function addQuote(text) {
  const quote = text
    .split("\n")
    .map((line) => `> ${line}`.trimEnd())
    .join("\n");
  const box = byId("message");
  const before = box.value.trimEnd();
  box.value = `${before ? `${before}\n\n` : ""}${quote}\n\n`;
  box.oninput();
  if (!recorder) box.focus();
  box.setSelectionRange(box.value.length, box.value.length);
  box.scrollTop = box.scrollHeight;
}

// Leaves nodes that are already in place alone: moving one would reset how far it is scrolled.
function replaceNodes(parent, nodes) {
  const kept = new Set(nodes);
  for (const node of [...parent.childNodes]) if (!kept.has(node)) node.remove();
  nodes.forEach((node, position) => {
    if (parent.childNodes[position] !== node) parent.insertBefore(node, parent.childNodes[position] ?? null);
  });
}

function renderUnsent(message) {
  const node = element("div", "entry user unsent");
  if (message.text) node.append(element("p", "", message.text));
  if (message.attachments?.length) node.appendChild(element("div", "files")).append(...message.attachments.map(describeFile));
  const state = node.appendChild(element("div", "delivery"));
  if (message.error) {
    state.append(element("span", "failed", message.error));
    const retry = element("button", "", "Try again");
    retry.onclick = () => {
      updateOutbox((messages) => messages.map((other) => (other.id === message.id ? { ...other, error: null } : other)));
      flush();
    };
    state.append(retry);
  } else {
    state.append(element("span", "", failures ? "Waiting for a connection" : progress?.id === message.id ? `Sending, ${progress.percent}%` : "Sending"));
  }
  if (message.error || failures) {
    const remove = element("button", "", "Delete");
    remove.onclick = () => {
      const warning = "Zed may have received this message already. Delete it here anyway?";
      if (message.wasTried && !message.error && !confirm(warning)) return;
      updateOutbox((messages) => messages.filter((other) => other.id !== message.id));
      deleteFiles(message.attachments);
    };
    state.append(remove);
  }
  return node;
}

function renderConversation() {
  if (!conversation?.thread) return;
  const { thread, order, entries: known, queued, requests } = conversation;
  byId("title").textContent = thread.title;
  byId("stop").hidden = thread.status !== "running" && thread.status !== "waiting_for_input";
  renderArchive();
  if (thread.overview) {
    byId("overview").textContent = describeOverview(thread.overview);
    byId("more").classList.toggle("attention", thread.overview.needs_attention);
  }
  if (failures) showOffline(conversation.savedAt);
  else if (thread.error) notice(thread.error, "error");
  else notice("");
  renderRequests(requests);
  renderNotes();
  renderFamily();

  const unsent = outbox().filter((message) => message.thread === thread.id);
  const state = JSON.stringify([order.map((index) => known[index].hash), thread.status, thread.background_tasks, queued, unsent, unsent.length && progress, failures > 0]);
  if (state === lastRendered) return;
  const isFirst = !lastRendered;
  const page = document.documentElement;
  const isAtEnd = page.scrollHeight - innerHeight - scrollY < 80;
  lastRendered = state;

  const nodes = order.map((index) => entryNode(index, known[index]));
  for (const index of shownEntries.keys()) if (!known[index]) shownEntries.delete(index);
  if (thread.has_earlier_entries) nodes.unshift(element("p", "empty", "Earlier messages are in Zed."));
  if (!nodes.length && !unsent.length) nodes.push(element("p", "empty", thread.status === "idle" ? "No messages yet." : "Opening…"));
  else if (thread.status === "running") nodes.push(element("p", "status running", "Working"));
  else if (thread.status === "running_in_background") nodes.push(element("p", "status", statusLabel(thread)));
  nodes.push(...queued.map(renderQueued));
  nodes.push(...unsent.map(renderUnsent));
  replaceNodes(byId("conversation"), nodes);
  if (isFirst || isAtEnd) scrollTo(0, page.scrollHeight);
}

function liveButton(className, label) {
  const button = element("button", className, label);
  button.type = "button";
  button.dataset.live = "";
  button.disabled = !isConnected;
  return button;
}

function renderField(field) {
  const group = element("fieldset", "field");
  group.append(element("legend", "", field.is_required ? field.title : `${field.title} (optional)`));
  if (field.description) group.append(element("p", "", field.description));
  let value;
  if (field.input === "select" || field.input === "multi_select") {
    const isMultiple = field.input === "multi_select";
    const chosen = isMultiple ? field.default : [field.default];
    const inputs = field.options.map((option) => {
      const label = group.appendChild(element("label", "choice"));
      const input = label.appendChild(element("input"));
      input.type = isMultiple ? "checkbox" : "radio";
      input.name = field.name;
      input.value = option.value;
      input.checked = chosen.includes(option.value);
      const text = label.appendChild(element("span", "", option.label));
      if (option.description) text.append(element("small", "", option.description));
      return input;
    });
    const checked = () => inputs.filter((input) => input.checked).map((input) => input.value);
    value = () => (isMultiple ? checked() : (checked()[0] ?? null));
  } else if (field.input === "boolean") {
    const label = group.appendChild(element("label", "choice"));
    const input = label.appendChild(element("input"));
    input.type = "checkbox";
    input.checked = field.default;
    label.append(element("span", "", "Yes"));
    value = () => input.checked;
  } else {
    const input = group.appendChild(element(field.input === "text" ? "textarea" : "input"));
    if (field.input === "number") input.inputMode = "decimal";
    else input.rows = 1;
    input.setAttribute("aria-label", field.title);
    input.value = field.default ?? "";
    value = () => input.value;
  }
  return { group, value };
}

function renderRequest(asked) {
  const card = element("form", "request");
  card.dataset.id = asked.id;
  if (asked.source) card.append(element("p", "source", asked.source));
  appendMarkdown(card.appendChild(element("div", "entry question")), asked.title);
  if (asked.description) appendMarkdown(card.appendChild(element("div", "entry")), asked.description);
  if (asked.access.length) {
    const list = card.appendChild(element("ul", "access"));
    for (const line of asked.access) list.append(element("li", "", line));
  }
  if (asked.detail) appendMarkdown(card.appendChild(element("div", "entry detail")), asked.detail);
  if (asked.input) card.appendChild(element("pre", "detail")).append(element("code", "", asked.input));
  if (asked.warning) card.append(element("p", "warning", asked.warning));
  const problem = card.appendChild(element("p", "problem"));
  problem.setAttribute("role", "alert");
  problem.hidden = true;

  const id = threadId();
  // Never kept for later: by then, the user may no longer mean it.
  const answer = async (body) => {
    problem.hidden = true;
    const buttons = [...card.querySelectorAll("button")];
    for (const button of buttons) button.disabled = true;
    try {
      await request(`/threads/${id}/requests/${asked.id}`, body);
    } catch (error) {
      problem.textContent = error.status
        ? error.message
        : "Zed didn’t answer, so this may not have arrived. If it’s still here once you’re connected, choose again.";
      problem.hidden = false;
      if (!error.status) setConnected(false);
      for (const button of buttons) button.disabled = !isConnected;
    }
    if (threadId() === id) refresh();
  };

  const actions = card.appendChild(element("div", "actions"));
  if (asked.kind === "permission") {
    const button = (option) => {
      const node = liveButton(option.effect === "allow" && !option.is_lasting ? "primary" : "secondary", option.label);
      node.onclick = () => answer({ action: "choose", option: option.id });
      return node;
    };
    actions.append(...asked.options.filter((option) => !option.is_lasting).map(button));
    const lasting = asked.options.filter((option) => option.is_lasting);
    if (lasting.length) {
      const more = card.appendChild(element("details"));
      more.append(element("summary", "", "Remember my answer"));
      more.appendChild(element("div", "actions")).append(...lasting.map(button));
    }
  } else {
    let values = () => ({});
    if (asked.kind === "link") {
      const link = element("a", "", asked.url);
      if (/^https?:\/\//.test(asked.url)) link.href = asked.url;
      link.target = "_blank";
      link.rel = "noreferrer";
      actions.before(link);
    } else {
      const fields = asked.fields.map((field) => ({ name: field.name, ...renderField(field) }));
      actions.before(...fields.map((field) => field.group));
      values = () => Object.fromEntries(fields.map((field) => [field.name, field.value()]));
    }
    const submit = liveButton("primary", asked.kind === "link" ? "Done" : "Answer");
    submit.type = "submit";
    const decline = liveButton("secondary", "Decline");
    decline.onclick = () => answer({ action: "decline" });
    actions.append(submit, decline);
    card.onsubmit = (event) => {
      event.preventDefault();
      answer({ action: "submit", values: values() });
    };
  }
  return card;
}

// Keeps the cards that are still needed, because the user may be filling one in.
function renderRequests(requests) {
  const area = byId("requests");
  area.hidden = !requests.length;
  const cards = new Map([...area.children].map((card) => [card.dataset.id, card]));
  let isNew = false;
  const content = requests.map((asked) => {
    const state = JSON.stringify(asked);
    let card = cards.get(asked.id);
    if (card?.state !== state) {
      isNew ||= !card;
      card = renderRequest(asked);
      card.state = state;
    }
    return card;
  });
  if (content.length === area.children.length && content.every((card, index) => card === area.children[index])) return;
  area.replaceChildren(...content);
  if (isNew) content.at(-1).scrollIntoView({ block: "end" });
}

const outbox = () => read(OUTBOX_KEY, []);

function updateOutbox(change) {
  const isSaved = save(OUTBOX_KEY, change(outbox()));
  if (threadId()) renderConversation();
  if (!byId("threads").hidden) renderFeed();
  return isSaved;
}

async function sendMessage({ id, thread, text, attachments = [] }) {
  const uploads = attachments.map((file) => ({ ...file, sent: 0 }));
  const total = uploads.reduce((sum, { size }) => sum + size, 0);
  for (;;) {
    for (const upload of uploads) {
      const bytes = upload.sent < upload.size && (await readFile(upload.id));
      while (upload.sent < upload.size) {
        await sendPiece(upload, (offset, length) => bytes?.slice(offset, offset + length));
        setConnected(true);
        const sent = uploads.reduce((sum, other) => sum + other.sent, 0);
        progress = { id, percent: Math.floor((100 * sent) / total) };
        if (threadId() === thread) renderConversation();
      }
    }
    const { missing } = await request(`/threads/${thread}/messages`, { id, text, attachments }, SEND_TIMEOUT);
    if (!missing) return;
    // Zed restarted and lost what had arrived.
    for (const { id, received } of missing) uploads.find((upload) => upload.id === id).sent = received;
  }
}

// Sends the waiting messages in order. The ID keeps Zed from taking a message twice when only
// its answer got lost.
async function flush() {
  if (isFlushing || !localStorage.getItem(CODE_KEY)) return;
  isFlushing = true;
  try {
    for (;;) {
      const messages = outbox();
      const blocked = new Set(messages.filter((message) => message.error).map((message) => message.thread));
      const message = messages.find((message) => !blocked.has(message.thread));
      if (!message) break;
      const change = (fields) =>
        updateOutbox((all) => all.map((other) => (other.id === message.id ? { ...other, ...fields } : other)));
      if (!message.wasTried) change({ wasTried: true });
      try {
        await sendMessage(message);
        setConnected(true);
        failedSends = 0;
        updateOutbox((all) => all.filter((other) => other.id !== message.id));
        deleteFiles(message.attachments);
      } catch (error) {
        if (error.status === 401) break;
        if (!error.status) {
          setConnected(false);
          nextSendAt = Date.now() + Math.min(2000 * 2 ** failedSends++, MAX_RETRY_DELAY);
          break;
        }
        change({ error: error.message });
      }
    }
  } finally {
    isFlushing = false;
  }
  if (threadId()) renderConversation();
  refresh();
}

function loadConversation(id) {
  const saved = read(CONVERSATION_KEY + id, null);
  const isComplete = saved?.order?.every((index) => saved.entries[index]);
  return isComplete ? saved : { thread: null, order: [], entries: {}, queued: [], requests: [], savedAt: 0 };
}

function mergeConversation(id, reply) {
  const { changed, queued, requests, ...thread } = reply;
  const known = { ...conversation.entries };
  for (const { index, hash, entry } of changed) known[index] = { hash, entry };
  const order = reply.order.filter((index) => known[index]);
  delete thread.order;
  const isUnchanged =
    !changed.length && JSON.stringify([order, queued, requests, thread]) ===
      JSON.stringify([conversation.order, conversation.queued, conversation.requests, conversation.thread]);
  conversation = {
    thread,
    order,
    entries: Object.fromEntries(order.map((index) => [index, known[index]])),
    queued,
    requests,
    savedAt: Date.now(),
  };
  if (isUnchanged) return;
  save(CONVERSATION_KEY + id, conversation);
  for (const key of savedConversations().slice(MAX_SAVED_CONVERSATIONS)) localStorage.removeItem(key);
}

function mergeThreads(reply) {
  threads = reply.threads;
  threadsSavedAt = threadsLoadedAt = Date.now();
  save(THREADS_KEY, { threads, savedAt: threadsSavedAt });
  renderFeed();
}

async function refresh() {
  clearTimeout(refreshTimer);
  if (document.hidden || !localStorage.getItem(CODE_KEY)) return;
  const currentVisit = visit;
  const currentRefresh = ++refreshCount;
  const isOutdated = () => currentVisit !== visit || currentRefresh !== refreshCount;
  const id = threadId();
  try {
    if (id) {
      const known = conversation.order.map((index) => `${index}-${conversation.entries[index].hash}`);
      const reply = await request(`/threads/${id}${known.length ? `?known=${known.join(",")}` : ""}`);
      if (isOutdated()) return;
      setConnected(true);
      isOpening = Boolean(reply.is_opening);
      if (isOpening) {
        // What this device saved of the thread stays readable meanwhile.
        if (conversation.thread) renderConversation();
        else byId("conversation").replaceChildren(element("p", "empty", "Opening…"));
        notice("Opening its project in Zed…");
        controlsProblem("");
      } else {
        mergeConversation(id, reply);
        restoreTakenBack(id, conversation.queued);
        renderConversation();
      }
      // Output keeps coming without changing the entry.
      for (const { node, isRunning } of shownEntries.values()) {
        const details = isRunning && node.querySelector("details[open]");
        if (details) details.load();
      }
      if (isWide.matches && Date.now() - threadsLoadedAt >= FEED_DELAY) {
        const reply = await request("/threads");
        if (isOutdated()) return;
        mergeThreads(reply);
      }
    } else {
      const reply = await request("/threads");
      if (isOutdated()) return;
      setConnected(true);
      notice("");
      mergeThreads(reply);
    }
    if (Date.now() >= nextSendAt && outbox().some((message) => !message.error)) flush();
    sendNotes();
  } catch (error) {
    if (isOutdated()) return;
    if (error.status === 401) {
      disconnect();
      notice(error.message, "error");
      return;
    }
    if (error.status) {
      setConnected(true);
      notice(error.message, "error");
      if (id && !conversation.thread) byId("conversation").replaceChildren();
    } else {
      setConnected(false);
      if (id && conversation.thread) renderConversation();
      else showOffline(id ? 0 : threadsSavedAt);
    }
  }
  clearTimeout(refreshTimer);
  const delay = id ? CONVERSATION_DELAY : FEED_DELAY;
  refreshTimer = setTimeout(refresh, Math.min(delay * 2 ** Math.min(failures, 5), failures ? MAX_RETRY_DELAY : delay));
}

// Keeps unsent messages, but not what this device may no longer read.
function disconnect() {
  localStorage.removeItem(CODE_KEY);
  localStorage.removeItem(THREADS_KEY);
  for (const key of savedConversations()) localStorage.removeItem(key);
  threads = [];
  unsubscribe().catch(console.warn);
  show();
}

function show() {
  if (recorder && recorder.thread !== threadId()) {
    if (recorder.note) finishRecording();
    else discardRecording();
  }
  visit++;
  isOpening = false;
  lastRendered = lastRenderedFeed = "";
  shownEntries.clear();
  const isPaired = Boolean(localStorage.getItem(CODE_KEY));
  const id = threadId();
  byId("pair").hidden = isPaired;
  document.body.classList.toggle("is-paired", isPaired);
  byId("threads").hidden = !isPaired || (Boolean(id) && !isWide.matches);
  byId("nothing-open").hidden = !isPaired || Boolean(id) || !isWide.matches;
  byId("conversation").hidden = byId("reply").hidden = !isPaired || !id;
  byId("back").hidden = !isPaired || !id || isWide.matches;
  byId("stop").hidden = true;
  byId("new-thread").hidden = !isPaired || Boolean(id) || isWide.matches;
  byId("open-alerts").hidden = byId("new-thread").hidden;
  byId("more").hidden = !isPaired || !id;
  byId("overview").textContent = "Details";
  closeDetails();
  byId("title").className = id ? "title" : "";
  byId("title").textContent = (id && threads.find((thread) => thread.id === id)?.title) || (isPaired && isWide.matches ? "" : "Threads");
  notice("");
  conversation = null;
  renderArchive();
  renderRequests([]);
  byId("sub-threads-list").open = false;
  renderFamily();
  if (!isPaired) return;
  if (threads.length) renderFeed();
  else byId("feed").replaceChildren(element("p", "empty", "Loading…"));
  if (id) {
    // First, because it changes the width of the conversation.
    if (isRoomy.matches && read(DETAILS_KEY, true)) openDetails();
    conversation = loadConversation(id);
    if (conversation.thread) renderConversation();
    else byId("conversation").replaceChildren(element("p", "empty", "Opening…"));
    clearAlerts(id).catch(console.warn);
    byId("message").value = drafts[id] ?? "";
    renderAttachments();
    renderNotes();
  } else {
    scrollTo(0, feedScroll);
  }
  refresh();
}

byId("pair").querySelector("form").onsubmit = (event) => {
  event.preventDefault();
  localStorage.setItem(CODE_KEY, byId("code").value.trim());
  byId("code").value = "";
  show();
  renewAlerts();
};

byId("message").oninput = () => {
  const text = byId("message").value;
  if (text) drafts[threadId()] = text;
  else delete drafts[threadId()];
  save(DRAFTS_KEY, drafts);
  updateSend();
};

byId("reply").querySelector("form").onsubmit = (event) => {
  event.preventDefault();
  const id = threadId();
  const text = byId("message").value;
  updateSend();
  if (byId("send").disabled) return;
  const attachments = attached[id] ?? [];
  const message = { id: crypto.randomUUID(), thread: id, text, attachments, error: null, wasTried: false };
  if (!updateOutbox((messages) => [...messages, message])) {
    alert("This device has no room to keep the message until it is sent. Your text is still in the box.");
    return;
  }
  delete drafts[id];
  save(DRAFTS_KEY, drafts);
  byId("message").value = "";
  takeAttachments(id);
  scrollTo(0, document.documentElement.scrollHeight);
  flush();
};

document.addEventListener("selectionchange", renderQuote);
document.addEventListener("pointerdown", (event) => {
  quoting = event.target === byId("quote") ? selectedText() : "";
  renderQuote();
});
byId("quote").onclick = () => {
  const text = quoting || selectedText();
  quoting = "";
  getSelection().removeAllRanges();
  renderQuote();
  if (text) addQuote(text);
};

byId("stop").onclick = async () => {
  byId("stop").disabled = true;
  try {
    await request(`/threads/${threadId()}/stop`, {});
  } catch (error) {
    alert(error.message);
  }
  byId("stop").disabled = !isConnected;
  refresh();
};

byId("attach").onclick = () => byId("files").click();
byId("files").onchange = () => {
  const files = [...byId("files").files];
  byId("files").value = "";
  attach(files);
};
byId("message").onpaste = (event) => useFiles(event, event.clipboardData);
addEventListener("dragover", (event) => event.preventDefault());
addEventListener("drop", (event) => {
  event.preventDefault();
  useFiles(event, event.dataTransfer);
});

byId("record").onclick = startRecording;
byId("finish").onclick = finishRecording;
byId("discard").onclick = () => {
  const isLong = recorder?.written > 10 * recorder?.note?.sampleRate * 2;
  if (!isLong || confirm("Discard this recording?")) discardRecording();
};

byId("archive-one").onclick = () => archiveThread(threadId(), false);
byId("archive-all").onclick = () => archiveThread(threadId(), true);
byId("more").onclick = toggleDetails;
byId("close-details").onclick = toggleDetails;
byId("details").onclose = () => clearTimeout(controlsTimer);
byId("details").onclick = (event) => {
  // Only the area around the sheet belongs to the dialog itself.
  if (event.target === byId("details") && !isRoomy.matches) closeDetails();
};

byId("message").onkeydown = (event) => {
  if (event.key === "Escape") byId("message").blur();
  // An on-screen keyboard has no other way to start a new line.
  const hasKeyboard = matchMedia("(hover: hover) and (pointer: fine)").matches;
  const isSend = event.metaKey || event.ctrlKey || (hasKeyboard && !event.shiftKey && !event.altKey);
  if (event.key !== "Enter" || event.isComposing || !isSend) return;
  event.preventDefault();
  byId("compose").requestSubmit();
};

function openNeighbor(step) {
  const posts = [...byId("feed").querySelectorAll(".post:enabled")];
  const position = posts.findIndex((post) => post.dataset.id === threadId());
  const post = position < 0 ? posts[0] : posts[position + step];
  if (!post) return;
  location.hash = post.dataset.id;
  post.scrollIntoView({ block: "nearest" });
}

const SHORTCUTS = {
  j: () => openNeighbor(1),
  k: () => openNeighbor(-1),
  n: () => openStarter(),
  "/": () => byId("message").focus(),
  d: () => toggleDetails(),
};
addEventListener("keydown", (event) => {
  if (!isWide.matches || !localStorage.getItem(CODE_KEY) || event.metaKey || event.ctrlKey || event.altKey) return;
  if (event.target.closest?.("input, select, textarea") || document.querySelector("dialog:modal")) return;
  if (!Object.hasOwn(SHORTCUTS, event.key) || (!threadId() && "/d".includes(event.key))) return;
  event.preventDefault();
  SHORTCUTS[event.key]();
});
for (const width of [isWide, isRoomy]) width.addEventListener("change", show);

for (const button of document.querySelectorAll(".new-thread")) button.onclick = openStarter;
byId("starter-project").onchange = chooseProject;
byId("starter").querySelector("form").onsubmit = startThread;
byId("close-starter").onclick = () => byId("starter").close();
byId("starter").onclick = (event) => {
  if (event.target === byId("starter")) byId("starter").close();
};

for (const button of document.querySelectorAll(".open-alerts")) button.onclick = openAlerts;
byId("change-alerts").onclick = changeAlerts;
byId("close-alerts").onclick = () => byId("alerts").close();
byId("alerts").onclick = (event) => {
  if (event.target === byId("alerts")) byId("alerts").close();
};
navigator.serviceWorker?.addEventListener("message", ({ data }) => {
  if (!data?.open) return;
  for (const dialog of document.querySelectorAll("dialog:modal")) dialog.close();
  location.hash = data.open;
});

byId("back").onclick = () => {
  location.hash = "";
};
addEventListener("hashchange", show);
document.addEventListener("visibilitychange", refresh);
document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  adoptNotes();
  if (threadId()) clearAlerts(threadId()).catch(console.warn);
  if (byId("alerts").open && !isChangingAlerts) renderAlerts();
});
addEventListener("online", refresh);
navigator.serviceWorker?.register("/service-worker.js").catch((error) => {
  console.warn("The page won’t open offline.", error);
});
byId("viewer").onclick = () => byId("viewer").close();
matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
  // Diagrams are drawn for one of the two.
  shownEntries.clear();
  lastRendered = "";
  if (threadId()) renderConversation();
});
for (const key of Object.keys(localStorage)) if (key.startsWith(ALL_CONVERSATIONS_KEY) && !key.startsWith(CONVERSATION_KEY)) localStorage.removeItem(key);
show();
adoptNotes();
renewAlerts();
cleanFiles().catch(console.warn);
