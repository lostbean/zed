"use strict";

// Recordings are saved on the device every second while the user speaks, and sent to Zed in
// pieces, so neither a lost connection nor a closed page loses what was said.

const MAX_RECORDING_SECONDS = 5 * 60;
const SHOWN_LEVELS = 40;
// Microphones that work always pick up some noise, even while nobody speaks.
const SILENCE = 0.0005;
const QUIETEST_DECIBELS = -50;
const MIN_PIECE = 16 * 1024;
const MAX_PIECE = 256 * 1024;
// Transcribing a few minutes of speech takes a while.
const TRANSCRIBE_TIMEOUT = 120000;

const canRecord = Boolean(navigator.mediaDevices?.getUserMedia && window.AudioWorkletNode && navigator.locks);
let database;
let notes = [];
let recorder = null;
let isSendingNotes = false;
let failedPieces = 0;
let nextPieceAt = 0;
let pieceSize = MIN_PIECE * 4;

const settled = (operation) =>
  new Promise((resolve, reject) => {
    operation.onsuccess = () => resolve(operation.result);
    operation.onerror = () => reject(operation.error);
  });

function openDatabase() {
  database ??= new Promise((resolve, reject) => {
    const opening = indexedDB.open("zed-voice", 2);
    opening.onupgradeneeded = () => {
      const existing = opening.result.objectStoreNames;
      if (!existing.contains("notes")) opening.result.createObjectStore("notes", { keyPath: "id" });
      if (!existing.contains("sound")) opening.result.createObjectStore("sound");
      if (!existing.contains("files")) opening.result.createObjectStore("files");
    };
    opening.onsuccess = () => {
      // Lets a newer version of the page in another tab update the database.
      opening.result.onversionchange = () => {
        opening.result.close();
        database = undefined;
      };
      resolve(opening.result);
    };
    opening.onerror = () => reject(opening.error);
  });
  database.catch(() => (database = undefined));
  return database;
}

async function changeStores(names, work) {
  const transaction = (await openDatabase()).transaction(names, "readwrite");
  work(...names.map((name) => transaction.objectStore(name)));
  await new Promise((resolve, reject) => {
    transaction.oncomplete = resolve;
    transaction.onerror = transaction.onabort = () => reject(transaction.error);
  });
}

const change = (work) => changeStores(["notes", "sound"], work);

const soundOf = (note) => IDBKeyRange.bound([note.id, 0], [note.id, Infinity]);
// `sent` and what is only shown are left out: Zed knows how much has arrived.
const stored = ({ id, thread, quotes, sampleRate, size, error }) => ({ id, thread, quotes, sampleRate, size, error });
const saveNote = (note) => change((saved) => saved.put(stored(note)));

function deleteNote(note) {
  notes = notes.filter((other) => other !== note);
  note.release?.();
  renderNotes();
  return change((saved, sound) => {
    saved.delete(note.id);
    sound.delete(soundOf(note));
  });
}

// Sound is saved in blocks of one second, keyed by where they start.
async function readSound(note, offset, length) {
  const block = note.sampleRate * 2;
  const first = Math.floor(offset / block) * block;
  const range = IDBKeyRange.bound([note.id, first], [note.id, offset + length], false, true);
  const sound = (await openDatabase()).transaction("sound").objectStore("sound");
  const blocks = await settled(sound.getAll(range));
  return new Blob(blocks).slice(offset - first, offset - first + length).arrayBuffer();
}

// Keeps other tabs from also sending the note, for as long as this page is open.
function claim(note) {
  return new Promise((resolve, reject) => {
    navigator.locks
      .request(`zed-voice-${note.id}`, { ifAvailable: true }, (lock) => {
        resolve(Boolean(lock));
        return lock && new Promise((release) => (note.release = release));
      })
      .catch(reject);
  });
}

// Takes over notes from when the page was closed, even in the middle of a recording.
async function adoptNotes() {
  if (!canRecord) return;
  try {
    const saved = await settled((await openDatabase()).transaction("notes").objectStore("notes").getAll());
    for (const note of saved) {
      if (notes.some((other) => other.id === note.id) || !(await claim(note))) continue;
      if (note.size) notes.push({ ...note, sent: 0 });
      else await deleteNote(note);
    }
  } catch (error) {
    console.warn("Couldn’t read saved recordings.", error);
  }
  renderNotes();
  sendNotes();
}

async function openMicrophone(context) {
  const stream = await navigator.mediaDevices.getUserMedia({
    audio: { channelCount: 1, echoCancellation: false, noiseSuppression: true, autoGainControl: true },
  });
  try {
    try {
      return { stream, context, source: context.createMediaStreamSource(stream) };
    } catch {
      // Firefox can't convert to another sample rate, so record at the microphone's own.
      await context.close();
      const plain = new AudioContext();
      return { stream, context: plain, source: plain.createMediaStreamSource(stream) };
    }
  } catch (error) {
    for (const track of stream.getTracks()) track.stop();
    throw error;
  }
}

async function startRecording() {
  if (recorder) return;
  if (!canRecord) {
    alert("This browser can only record when the page is opened over https.");
    return;
  }
  const problem = conversation?.thread?.dictation_error;
  if (problem) {
    alert(problem);
    return;
  }
  const quotes = quotesIn(byId("message").value).length;
  const session = { thread: threadId(), quotes, levels: [], pending: [], pendingBytes: 0, writing: Promise.resolve(), isOver: false };
  recorder = session;
  renderRecorder();
  // Safari only starts audio that is created while it handles the tap. Speech models use
  // 16 kHz, so more would only take longer to send.
  const context = new AudioContext({ sampleRate: 16000 });
  try {
    context.resume();
    Object.assign(session, await openMicrophone(context));
    await session.context.audioWorklet.addModule("/recorder.js");
    if (session.context.state !== "running") await session.context.resume();
    if (recorder !== session) throw new DOMException("", "AbortError");
    const note = { id: crypto.randomUUID(), thread: session.thread, quotes: session.quotes, sampleRate: session.context.sampleRate, size: 0, error: null, sent: 0, isRecording: true };
    await claim(note);
    await saveNote(note);
    if (recorder !== session) {
      await deleteNote(note);
      throw new DOMException("", "AbortError");
    }
    session.note = note;
    notes.push(note);
    session.node = new AudioWorkletNode(session.context, "recorder", {
      numberOfOutputs: 0,
      channelCount: 1,
      channelCountMode: "explicit",
    });
    session.node.port.onmessage = ({ data }) => addSound(session, data);
    session.source.connect(session.node);
    // Calls, Siri and locking the phone take the microphone away. What was said is kept.
    for (const track of session.stream.getTracks()) track.onended = track.onmute = () => finishRecording();
    session.context.onstatechange = () => {
      if (session.context.state !== "running") finishRecording();
    };
    session.wakeLock = await navigator.wakeLock?.request("screen").catch(() => null);
    if (session.isOver) session.wakeLock?.release();
    renderRecorder();
  } catch (error) {
    closeMicrophone(session, context);
    if (recorder === session) recorder = null;
    renderRecorder();
    if (error.name === "AbortError") return;
    alert(
      error.name === "NotAllowedError"
        ? "This page may not use the microphone. Allow it in the browser’s settings for this page."
        : error.name === "NotFoundError"
          ? "No microphone was found."
          : `Recording couldn’t start: ${error.message}`,
    );
  }
}

function closeMicrophone(session, context = session.context) {
  session.isOver = true;
  for (const track of session.stream?.getTracks() ?? []) {
    track.onended = track.onmute = null;
    track.stop();
  }
  for (const used of new Set([context, session.context])) {
    if (!used) continue;
    used.onstatechange = null;
    if (used.state !== "closed") used.close();
  }
  session.wakeLock?.release();
}

function addSound(session, { samples, level, isLast }) {
  const { note } = session;
  session.pending.push(samples);
  session.pendingBytes += samples.byteLength;
  const block = note.sampleRate * 2;
  if (session.pendingBytes >= block || isLast) saveSound(session);
  if (isLast) {
    session.onLast?.();
    return;
  }
  session.levels.push(level);
  if (session.levels.length > SHOWN_LEVELS) session.levels.shift();
  renderLevels();
  if (note.size + session.pendingBytes >= MAX_RECORDING_SECONDS * block) finishRecording();
}

function saveSound(session) {
  const { note } = session;
  const block = note.sampleRate * 2;
  const sound = new Uint8Array(session.pendingBytes);
  let length = 0;
  for (const samples of session.pending) {
    sound.set(new Uint8Array(samples.buffer), length);
    length += samples.byteLength;
  }
  // Blocks have to be exactly one second long to be found again.
  const ready = length >= block ? block : length;
  const rest = sound.slice(ready);
  session.pending = rest.length ? [new Int16Array(rest.buffer)] : [];
  session.pendingBytes = rest.length;
  if (!ready || session.isDiscarded) return;
  const offset = session.written ?? 0;
  session.written = offset + ready;
  session.writing = session.writing.then(async () => {
    if (session.isDiscarded || session.problem) return;
    try {
      const size = offset + ready;
      await change((saved, stores) => {
        stores.put(sound.slice(0, ready).buffer, [note.id, offset]);
        saved.put({ ...stored(note), size });
      });
      note.size = size;
      sendNotes();
    } catch (error) {
      session.problem = error;
      finishRecording();
    }
  });
}

async function finishRecording() {
  const session = recorder;
  if (!session?.node || session.isFinishing) return;
  session.isFinishing = true;
  renderRecorder();
  // The audio thread doesn't answer once the phone has taken the microphone away.
  await new Promise((resolve) => {
    session.onLast = resolve;
    session.node.port.postMessage("stop");
    setTimeout(resolve, 500);
  });
  if (session.isDiscarded) return;
  closeMicrophone(session);
  while (session.pendingBytes) saveSound(session);
  await session.writing;
  const { note } = session;
  note.isRecording = false;
  recorder = null;
  if (session.problem) alert("This device has no room for more. Only the first part of the recording was kept.");
  if (note.size) renderNotes();
  else await deleteNote(note).catch(console.warn);
  renderRecorder();
  sendNotes();
}

async function discardRecording() {
  const session = recorder;
  if (!session || session.isFinishing) return;
  session.isDiscarded = true;
  recorder = null;
  closeMicrophone(session);
  renderRecorder();
  if (!session.note) return;
  await session.writing;
  await deleteNote(session.note).catch(console.warn);
}

async function sendPiece(upload, readPart) {
  const length = Math.min(pieceSize, upload.size - upload.sent);
  const piece = await readPart(upload.sent, length);
  if (!piece?.byteLength) throw new RequestError("This device no longer has the content.", 410);
  const startedAt = Date.now();
  try {
    const { received } = await request(`/uploads/${upload.id}?offset=${upload.sent}`, piece, SEND_TIMEOUT);
    upload.sent = received;
  } catch (error) {
    if (!error.status) pieceSize = Math.max(pieceSize / 2, MIN_PIECE);
    throw error;
  }
  if (Date.now() - startedAt < 1000) pieceSize = Math.min(pieceSize * 2, MAX_PIECE);
}

async function sendNote(note) {
  while (notes.includes(note)) {
    if (note.sent < note.size) {
      await sendPiece(note, (offset, length) => readSound(note, offset, length));
    } else if (note.isRecording) {
      return;
    } else {
      note.isTranscribing = true;
      renderNotes();
      const body = { size: note.size, sample_rate: note.sampleRate };
      const reply = await request(`/uploads/${note.id}/transcribe`, body, TRANSCRIBE_TIMEOUT);
      note.isTranscribing = false;
      if (reply.text === undefined) {
        note.sent = reply.received;
      } else if (!notes.includes(note)) {
        return;
      } else if (reply.text.trim()) {
        addToDraft(note, reply.text.trim());
        await deleteNote(note);
      } else {
        throw new RequestError("No words were heard.", 422);
      }
    }
    setConnected(true);
    failedPieces = 0;
    renderNotes();
  }
}

async function sendNotes() {
  if (isSendingNotes || Date.now() < nextPieceAt || !localStorage.getItem(CODE_KEY)) return;
  isSendingNotes = true;
  try {
    for (const note of [...notes]) {
      if (note.error) continue;
      try {
        await sendNote(note);
      } catch (error) {
        note.isTranscribing = false;
        if (error.status === 401) break;
        if (error instanceof RequestError && !error.status) {
          setConnected(false);
          nextPieceAt = Date.now() + Math.min(2000 * 2 ** failedPieces++, MAX_RETRY_DELAY);
          break;
        }
        note.error = error.message;
        if (!note.isRecording) await saveNote(note).catch(console.warn);
      }
    }
  } finally {
    isSendingNotes = false;
  }
  renderNotes();
  // One may have been added or have grown after it was looked at.
  if (Date.now() >= nextPieceAt && notes.some((note) => !note.error && (!note.isRecording || note.sent < note.size)) && isConnected) {
    setTimeout(sendNotes);
  }
}

const quotesIn = (draft) => [...draft.matchAll(/^>.*(?:\n>.*)*/gm)];

// The text may arrive long after it was spoken. It still goes below the quote that was the last
// one then, not below those that the user added since.
function addToDraft({ thread, quotes }, text) {
  const isOpen = threadId() === thread;
  const draft = isOpen ? byId("message").value : (drafts[thread] ?? "");
  const next = quotesIn(draft)[quotes];
  const rest = next ? draft.slice(next.index) : "";
  const before = next ? draft.slice(0, next.index).trimEnd() : draft;
  const isBelowQuote = next && quotesIn(before.split("\n").at(-1)).length;
  const separator = isBelowQuote ? "\n\n" : before && !/\s$/.test(before) ? " " : "";
  const after = `${before}${separator}${text}${next ? "\n\n" : " "}${rest}`;
  drafts[thread] = after;
  save(DRAFTS_KEY, drafts);
  if (isOpen) {
    byId("message").value = after;
    byId("message").scrollTop = byId("message").scrollHeight;
    updateSend();
  }
}

function noteStatus(note) {
  if (note.error) return note.error;
  if (failures) return "Recording saved. Waiting for a connection";
  if (note.isTranscribing) return "Turning your recording into text";
  return `Sending your recording, ${Math.floor((100 * note.sent) / note.size)}%`;
}

function renderNotes() {
  const id = threadId();
  if (!id) {
    if (threads.length && !byId("feed").hidden) renderFeed();
    return;
  }
  const shown = notes.filter((note) => note.thread === id && !note.isRecording);
  const state = JSON.stringify(shown.map((note) => [note.id, noteStatus(note)]));
  const area = byId("notes");
  area.hidden = !shown.length;
  if (area.state === state) return;
  area.state = state;
  area.replaceChildren(
    ...shown.map((note) => {
      const row = element("div", "delivery");
      row.append(element("span", note.error ? "failed" : "", noteStatus(note)));
      if (note.error) {
        const retry = element("button", "", "Try again");
        retry.type = "button";
        retry.onclick = () => {
          note.error = null;
          nextPieceAt = 0;
          saveNote(note).catch(console.warn);
          renderNotes();
          sendNotes();
        };
        row.append(retry);
      }
      if (note.error || failures) {
        const remove = element("button", "", "Delete");
        remove.type = "button";
        remove.onclick = () => {
          if (confirm("Delete this recording?")) deleteNote(note).catch(console.warn);
        };
        row.append(remove);
      }
      return row;
    }),
  );
}

function renderRecorder() {
  byId("recorder").hidden = !recorder;
  byId("compose").hidden = Boolean(recorder);
  byId("finish").disabled = !recorder?.note || recorder.isFinishing;
  byId("discard").disabled = Boolean(recorder?.isFinishing);
  renderLevels();
}

// Hearing is logarithmic: quiet speech should still visibly move the bars.
function barHeight(level) {
  const decibels = 20 * Math.log10(Math.max(level, 1e-9));
  return Math.max(0, Math.min(1, 1 - decibels / QUIETEST_DECIBELS));
}

function renderLevels() {
  const levels = recorder?.levels ?? [];
  const meter = byId("levels");
  while (meter.children.length < SHOWN_LEVELS) meter.append(element("i"));
  const skipped = SHOWN_LEVELS - levels.length;
  [...meter.children].forEach((bar, index) => {
    bar.style.transform = `scaleY(${0.08 + 0.92 * barHeight(levels[index - skipped] ?? 0)})`;
  });
  const isSilent = levels.length === SHOWN_LEVELS && levels.every((level) => level < SILENCE);
  meter.hidden = isSilent;
  byId("silent").hidden = !isSilent;
  const { note, pendingBytes = 0 } = recorder ?? {};
  const seconds = note ? Math.floor(((recorder.written ?? 0) + pendingBytes) / (note.sampleRate * 2)) : 0;
  byId("time").textContent = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}
