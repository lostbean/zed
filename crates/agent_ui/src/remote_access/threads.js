"use strict";

// Starting threads, and taking back messages that the agent hasn't received yet.

// The agent has to start before the thread can be used.
const START_TIMEOUT = 45000;
const LAST_AGENT_KEY = "zed-last-agent";

let newThreadChoices = [];
let isStarting = false;
// The message that the user wants to change, until it is known whether Zed gave it back.
let takenBack = null;

function starterProblem(text) {
  byId("starter-problem").textContent = text;
  byId("starter-problem").hidden = !text;
}

function fillChoices(select, choices, chosen) {
  select.replaceChildren(
    ...choices.map(({ id, name }) => {
      const option = element("option", "", name);
      option.value = id;
      return option;
    }),
  );
  if (choices.some(({ id }) => id === chosen)) select.value = chosen;
}

function fillAgents() {
  const choice = newThreadChoices.find(({ id }) => id === byId("starter-project").value);
  const last = read(LAST_AGENT_KEY, null);
  const isKnown = choice?.agents.some(({ id }) => id === last);
  fillChoices(byId("starter-agent"), choice?.agents ?? [], isKnown ? last : choice?.selected_agent);
}

async function openStarter() {
  if (byId("starter").open || !isConnected) return;
  starterProblem("");
  newThreadChoices = [];
  fillChoices(byId("starter-project"), [], null);
  fillAgents();
  byId("start").disabled = true;
  byId("start").textContent = "Loading…";
  byId("starter").showModal();
  try {
    const { projects } = await request("/new-thread");
    if (!byId("starter").open) return;
    newThreadChoices = projects;
    // Several windows can have projects of the same name, so this only suggests one.
    const current = threads.find((thread) => thread.id === threadId())?.project ?? project;
    fillChoices(byId("starter-project"), projects, projects.find(({ name }) => name === current)?.id);
    fillAgents();
    byId("start").disabled = !projects.length;
    if (!projects.length) starterProblem("Open a project in Zed on your computer first.");
  } catch (error) {
    starterProblem(error.message);
  }
  byId("start").textContent = "Start";
}

async function startThread(event) {
  event.preventDefault();
  if (isStarting) return;
  const agent = byId("starter-agent").value;
  isStarting = true;
  starterProblem("");
  byId("start").disabled = true;
  byId("start").textContent = "Starting…";
  try {
    const { thread } = await request("/threads", { project: byId("starter-project").value, agent }, START_TIMEOUT);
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
  byId("start").disabled = false;
  byId("start").textContent = "Start";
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
