"use strict";

// Notifications of this device, which arrive while the page is closed.

const DEVICE_KEY = "zed-device";
// Whether the user wants them. The browser alone doesn't know, because it keeps the permission.
const ALERTS_KEY = "zed-alerts";
// Zed sends a first notification before it answers.
const SUBSCRIBE_TIMEOUT = 45000;

let isChangingAlerts = false;

function deviceId() {
  let id = read(DEVICE_KEY, null);
  if (!id) {
    id = crypto.randomUUID();
    save(DEVICE_KEY, id);
  }
  return id;
}

const hasAlerts = () => read(ALERTS_KEY, false) && globalThis.Notification?.permission === "granted";

// Safari on an iPhone or iPad only offers notifications to pages on the Home Screen.
const needsHomeScreen = () => navigator.standalone === false && !("PushManager" in window);

function describeAlerts() {
  if (needsHomeScreen()) {
    return {
      text: "On an iPhone or iPad, notifications only work from the Home Screen. Open the Share menu, choose “Add to Home Screen”, and open Threads from there. It asks for the access code again.",
    };
  }
  if (!("PushManager" in window) || !("Notification" in window) || !navigator.serviceWorker) {
    return { text: isSecureContext ? "This browser doesn’t support notifications." : "Notifications need a page that was opened with https://." };
  }
  if (Notification.permission === "denied") {
    return { text: "Notifications are blocked for this page. Allow them in the settings of this device or browser, then come back." };
  }
  if (hasAlerts()) {
    return { text: "This device hears when a thread finishes, needs you, or stops because of a problem.", action: "Turn off" };
  }
  return {
    text: "Hear when a thread finishes, needs you, or stops because of a problem, even while this page is closed. Notifications show the thread’s title, but none of its messages.",
    action: "Turn on notifications",
  };
}

function renderAlerts(problem = "") {
  const { text, action } = describeAlerts();
  byId("alerts-text").textContent = text;
  byId("alerts-problem").textContent = problem;
  byId("alerts-problem").hidden = !problem;
  byId("change-alerts").hidden = !action;
  byId("change-alerts").disabled = isChangingAlerts;
  byId("change-alerts").textContent = isChangingAlerts ? "One moment…" : (action ?? "");
  byId("change-alerts").className = hasAlerts() ? "secondary" : "primary";
}

const decodeKey = (key) => Uint8Array.from(atob(key.replace(/-/g, "+").replace(/_/g, "/")), (character) => character.charCodeAt(0));

async function subscribe(isNew) {
  const { key } = await request("/notifications");
  const applicationServerKey = decodeKey(key);
  const { pushManager } = await navigator.serviceWorker.ready;
  let subscription = await pushManager.getSubscription();
  const current = subscription?.options.applicationServerKey;
  // It may belong to another Zed that was behind this address.
  if (subscription && (isNew || (current && String(new Uint8Array(current)) !== String(applicationServerKey)))) {
    await subscription.unsubscribe();
    subscription = null;
  }
  subscription ??= await pushManager.subscribe({ userVisibleOnly: true, applicationServerKey });
  await request(`/notifications/${deviceId()}`, { subscription, is_new: isNew }, SUBSCRIBE_TIMEOUT);
}

async function unsubscribe() {
  const registration = await navigator.serviceWorker?.getRegistration();
  const subscription = await registration?.pushManager?.getSubscription();
  await subscription?.unsubscribe();
}

async function changeAlerts() {
  if (isChangingAlerts) return;
  const isTurningOn = !hasAlerts();
  isChangingAlerts = true;
  // Has to be asked for before anything else, or the browser no longer sees it as the user's wish.
  const permission = isTurningOn ? Notification.requestPermission() : null;
  renderAlerts();
  let problem = "";
  try {
    if (!isTurningOn) {
      save(ALERTS_KEY, false);
      await unsubscribe();
      // Without an answer, Zed finds out from the push service.
      await request(`/notifications/${deviceId()}/stop`, {}).catch(console.warn);
    } else if ((await permission) === "granted") {
      await subscribe(true);
      save(ALERTS_KEY, true);
    }
  } catch (error) {
    console.warn(error);
    problem = error instanceof RequestError ? error.message : "This browser couldn’t change its notifications. Try again.";
    if (isTurningOn) await unsubscribe().catch(console.warn);
  }
  isChangingAlerts = false;
  renderAlerts(problem);
}

// Browsers replace subscriptions now and then.
async function renewAlerts() {
  if (!hasAlerts() || !localStorage.getItem(CODE_KEY)) return;
  try {
    await subscribe(false);
  } catch (error) {
    console.warn("Couldn’t renew the notifications.", error);
  }
}

async function clearAlerts(thread) {
  const registration = await navigator.serviceWorker?.getRegistration();
  const shown = (await registration?.getNotifications?.({ tag: thread })) ?? [];
  for (const notification of shown) notification.close();
}

function openAlerts() {
  renderAlerts();
  byId("alerts").showModal();
}
