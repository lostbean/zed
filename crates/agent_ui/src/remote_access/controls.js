"use strict";

// The details of the open thread: its settings, context window, plan, and pull requests.

const CONTROL_PARTS = ["settings", "usage", "plan", "pull-requests"];
const CONTROLS_DELAY = 3000;
// The agent may have to answer before a setting changes.
const SETTING_TIMEOUT = 45000;
const CHECK_LABELS = { running: "Checks running", passed: "Checks passed", failed: "Checks failed" };
const PLAN_LABELS = { done: "Done", running: "In progress", pending: "To do", stopped: "Cancelled" };

const DETAILS_KEY = "zed-details";
// Wide enough for the threads beside the conversation, and for the details as well.
const isWide = matchMedia("(min-width: 64rem)");
const isRoomy = matchMedia("(min-width: 80rem)");

let controlsTimer;
let isChangingSetting = false;
let settingProblem = "";
// An answer that was on its way while something changed is outdated.
let controlsCount = 0;

const compactNumber = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

function formatCost({ amount, currency }) {
  try {
    return new Intl.NumberFormat("en", { style: "currency", currency }).format(amount);
  } catch {
    return `${amount.toFixed(2)} ${currency}`;
  }
}

function describeOverview({ model, context_percent: percent, pull_requests: count, needs_attention: needsAttention }) {
  const parts = [];
  if (model) parts.push(model);
  if (percent !== null) parts.push(`${percent}% context`);
  if (needsAttention) parts.push("PR needs attention");
  else if (count) parts.push(count === 1 ? "1 PR" : `${count} PRs`);
  return parts.join(" · ") || "Details";
}

function renderSetting(setting) {
  const row = element("div", "setting");
  row.setting = setting;
  row.dataset.setting = setting.id;
  const label = row.appendChild(element("label"));
  label.append(element("span", "", setting.name));
  const isToggle = setting.kind === "toggle";
  const input = label.appendChild(element(isToggle ? "input" : "select"));
  let hint = setting.description;
  if (isToggle) {
    input.type = "checkbox";
    input.checked = setting.value;
  } else {
    const choices = setting.groups.flatMap((group) => group.choices);
    const current = choices.find((choice) => choice.value === setting.value);
    if (!current) {
      const unknown = input.appendChild(element("option", "", setting.value || "Choose"));
      unknown.value = setting.value;
      unknown.disabled = true;
    }
    for (const group of setting.groups) {
      const parent = group.name ? input.appendChild(element("optgroup")) : input;
      if (group.name) parent.label = group.name;
      for (const choice of group.choices) {
        const option = parent.appendChild(element("option", "", choice.problem ? `${choice.name} (${choice.problem})` : choice.name));
        option.value = choice.value;
        option.disabled = Boolean(choice.problem);
      }
    }
    input.value = setting.value;
    hint = current?.description ?? hint;
  }
  if (hint) row.append(element("p", "hint", hint));
  if (setting.is_read_only) input.disabled = true;
  else {
    input.dataset.live = "";
    input.disabled = !isConnected;
  }
  input.onchange = () => changeSetting(setting.id, isToggle ? input.checked : input.value);
  return row;
}

async function changeSetting(setting, value) {
  if (isChangingSetting) return;
  const id = threadId();
  isChangingSetting = true;
  controlsCount++;
  settingProblem = "";
  controlsProblem("");
  byId("settings").setAttribute("aria-busy", "true");
  for (const input of byId("settings").querySelectorAll("select, input")) input.disabled = true;
  try {
    await request(`/threads/${id}/settings`, { setting, value }, SETTING_TIMEOUT);
  } catch (error) {
    if (id === threadId()) settingProblem = error.status ? error.message : "Zed didn’t answer. Check whether this changed once you’re connected.";
  }
  isChangingSetting = false;
  byId("settings").removeAttribute("aria-busy");
  if (id !== threadId()) return;
  // Shows what Zed really uses now, also after a problem.
  byId("settings").state = "";
  const isLoaded = await loadControls();
  if (id !== threadId()) return;
  if (!isLoaded) for (const row of byId("settings").children) row.replaceWith(renderSetting(row.setting));
  controlsProblem(settingProblem);
  document.querySelector(`[data-setting="${CSS.escape(setting)}"] :is(select, input)`)?.focus({ preventScroll: true });
  refresh();
}

function controlsProblem(text) {
  byId("controls-problem").textContent = text;
  byId("controls-problem").hidden = !text;
}

// Leaves a part alone while nothing in it has changed.
function renderPart(id, value, render) {
  const part = byId(id);
  const state = JSON.stringify(value);
  if (part.state === state) return;
  part.state = state;
  const nodes = value && !(Array.isArray(value) && !value.length) ? render(value) : [];
  part.hidden = !nodes.length;
  part.replaceChildren(...nodes);
}

function renderUsage({ used, max, percent, cost }) {
  const nodes = [element("h2", "", "Context window")];
  if (percent !== null) {
    const bar = element("progress", percent >= 80 ? "attention" : "");
    bar.max = 100;
    bar.value = percent;
    bar.setAttribute("aria-label", "Context window used");
    nodes.push(bar);
  }
  const facts = [];
  if (percent !== null) facts.push(`${percent}% used`);
  if (used !== null) facts.push(`${compactNumber.format(used)}${max ? ` of ${compactNumber.format(max)}` : ""} tokens`);
  if (cost) facts.push(`${formatCost(cost)} so far`);
  return facts.length ? [...nodes, element("p", "facts", facts.join(" · "))] : [];
}

function renderPlan({ items, text }) {
  const title = element("h2", "", "Plan");
  if (!items) {
    const plan = element("div", "entry");
    appendMarkdown(plan, text);
    return [title, plan];
  }
  title.append(element("span", "", `${items.filter((item) => item.status === "done").length} of ${items.length} done`));
  const list = element("ul", "plan");
  for (const item of items) {
    const line = list.appendChild(element("li", item.status));
    const mark = line.appendChild(element("span", "mark"));
    mark.setAttribute("role", "img");
    mark.setAttribute("aria-label", PLAN_LABELS[item.status]);
    appendInline(line.appendChild(element("span")), item.text);
  }
  return [title, list];
}

function externalLink(url, text) {
  const link = element("a", "", text);
  if (/^https?:\/\//.test(url)) link.href = url;
  link.target = "_blank";
  link.rel = "noreferrer";
  return link;
}

function renderPullRequests(pullRequests) {
  const cards = pullRequests.map(({ url, name, status }) => {
    const card = element("div", "pull-request");
    card.append(externalLink(url, status?.title || name));
    const facts = card.appendChild(element("p", "facts"));
    const fact = (text, kind = "") => facts.append(element("span", kind, text));
    if (status?.title) fact(name);
    if (!status) {
      fact("Status not known yet");
      return card;
    }
    fact(status.state);
    fact(`+${status.added}`, "added");
    fact(`−${status.removed}`, "removed");
    if (!status.is_open) return card;
    if (status.checks) fact(CHECK_LABELS[status.checks], status.checks);
    if (status.has_conflicts) fact("Has conflicts", "failed");
    if (status.changes_requested) fact("Changes requested", "failed");
    else if (status.approved) fact("Approved", "passed");
    for (const check of status.failed_checks) {
      const line = card.appendChild(element("p", "failed-check"));
      line.append(check.url ? externalLink(check.url, check.name) : check.name);
    }
    return card;
  });
  return [element("h2", "", cards.length === 1 ? "Pull request" : "Pull requests"), ...cards];
}

function renderControls({ settings, usage, plan, pull_requests: pullRequests }) {
  // Replacing a list of choices would close it under the user's finger.
  const isInUse = byId("settings").contains(document.activeElement) && byId("settings").state;
  if (!isInUse) {
    renderPart("settings", settings, () => settings.map(renderSetting));
  }
  renderPart("usage", usage, renderUsage);
  renderPart("plan", plan, renderPlan);
  renderPart("pull-requests", pullRequests, renderPullRequests);
  const isEmpty = CONTROL_PARTS.every((id) => byId(id).hidden);
  byId("controls-loading").hidden = !isEmpty;
  byId("controls-loading").textContent = "Nothing to show for this thread yet.";
}

async function loadControls() {
  clearTimeout(controlsTimer);
  const id = threadId();
  if (!id || !byId("details").open) return false;
  const count = ++controlsCount;
  const isOutdated = () => count !== controlsCount || id !== threadId() || !byId("details").open;
  let isLoaded = false;
  if (!document.hidden && !isChangingSetting && !isOpening) {
    try {
      const reply = await request(`/threads/${id}/controls`);
      if (isOutdated()) return false;
      setConnected(true);
      renderControls(reply);
      controlsProblem(settingProblem);
      isLoaded = true;
    } catch (error) {
      if (isOutdated()) return false;
      controlsProblem(settingProblem || error.message);
      byId("controls-loading").hidden = true;
    }
  }
  if (isOutdated()) return false;
  clearTimeout(controlsTimer);
  controlsTimer = setTimeout(loadControls, CONTROLS_DELAY);
  return isLoaded;
}

function openDetails() {
  if (byId("details").open) return;
  for (const id of CONTROL_PARTS) {
    byId(id).state = "";
    byId(id).hidden = true;
    byId(id).replaceChildren();
  }
  settingProblem = "";
  controlsProblem("");
  byId("controls-loading").hidden = false;
  byId("controls-loading").textContent = "Loading…";
  if (isRoomy.matches) {
    const focused = document.activeElement;
    document.body.classList.add("has-details");
    byId("details").show();
    // Opening it takes the focus, but nobody asked to go there.
    if (focused && focused !== document.body) focused.focus({ preventScroll: true });
    else document.activeElement?.blur();
  } else byId("details").showModal();
  loadControls();
}

function closeDetails() {
  clearTimeout(controlsTimer);
  document.body.classList.remove("has-details");
  if (byId("details").open) byId("details").close();
}

function toggleDetails() {
  const isOpen = byId("details").open;
  if (isRoomy.matches) save(DETAILS_KEY, !isOpen);
  if (isOpen) closeDetails();
  else openDetails();
}
