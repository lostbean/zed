"use strict";

// Photos and files that wait to be sent. Their content is saved on the device, because the
// message they belong to may only go out much later.

const ATTACHMENTS_KEY = "zed-attachments";
const MAX_FILE_BYTES = 32 * 1024 * 1024;
const MAX_ATTACHED_BYTES = 64 * 1024 * 1024;
// Models scale larger images down anyway.
const MAX_IMAGE_SIDE = 2048;
const MAX_ORIGINAL_BYTES = 1024 * 1024;

const previews = new Map();
let addingFiles = 0;

async function readFile(id) {
  const files = (await openDatabase()).transaction("files").objectStore("files");
  return settled(files.get(id));
}

async function deleteFiles(files) {
  if (!files?.length) return;
  for (const { id } of files) {
    if (previews.has(id)) URL.revokeObjectURL(previews.get(id));
    previews.delete(id);
  }
  await changeStores(["files"], (saved) => files.forEach(({ id }) => saved.delete(id))).catch(console.warn);
}

// Phone photos are far larger than what models look at, and often in a format they can't read.
async function shrinkImage(file) {
  let image;
  try {
    image = await createImageBitmap(file);
  } catch {
    return file;
  }
  const scale = Math.min(1, MAX_IMAGE_SIDE / Math.max(image.width, image.height));
  const isReadable = ["image/png", "image/jpeg", "image/webp", "image/gif"].includes(file.type);
  if (isReadable && scale === 1 && file.size <= MAX_ORIGINAL_BYTES) return file;
  const canvas = document.createElement("canvas");
  canvas.width = Math.round(image.width * scale);
  canvas.height = Math.round(image.height * scale);
  const context = canvas.getContext("2d");
  // JPEG has no transparency, which would turn black.
  context.fillStyle = "white";
  context.fillRect(0, 0, canvas.width, canvas.height);
  context.drawImage(image, 0, 0, canvas.width, canvas.height);
  image.close();
  const blob = await new Promise((resolve) => canvas.toBlob(resolve, "image/jpeg", 0.85));
  return blob ? new File([blob], `${file.name.replace(/\.[^.]*$/, "")}.jpg`, { type: "image/jpeg" }) : file;
}

async function attach(files) {
  const thread = threadId();
  if (!thread || !files.length) return;
  addingFiles++;
  updateSend();
  const problems = [];
  for (const original of files) {
    try {
      const file = original.type.startsWith("image/") ? await shrinkImage(original) : original;
      const total = (attached[thread] ?? []).reduce((sum, { size }) => sum + size, 0);
      if (file.size > MAX_FILE_BYTES) problems.push(`${file.name} is larger than 32 MB.`);
      else if (total + file.size > MAX_ATTACHED_BYTES) problems.push(`${file.name} doesn’t fit. One message can hold 64 MB.`);
      else if (!file.size) problems.push(`${file.name} is empty.`);
      else {
        const id = crypto.randomUUID();
        const bytes = await file.arrayBuffer();
        await changeStores(["files"], (saved) => saved.put(bytes, id));
        const kept = { id, name: file.name || "file", mime_type: file.type, size: file.size };
        attached[thread] = [...(attached[thread] ?? []), kept];
        save(ATTACHMENTS_KEY, attached);
        renderAttachments();
      }
    } catch (error) {
      console.warn(error);
      problems.push(`${original.name} couldn’t be added. This device may be out of room.`);
    }
  }
  addingFiles--;
  updateSend();
  if (problems.length) alert(problems.join("\n"));
}

function detach(thread, id) {
  attached[thread] = (attached[thread] ?? []).filter((file) => file.id !== id);
  if (!attached[thread].length) delete attached[thread];
  save(ATTACHMENTS_KEY, attached);
  renderAttachments();
}

// Moves the files from the message box to the message.
function takeAttachments(thread) {
  const files = attached[thread] ?? [];
  delete attached[thread];
  save(ATTACHMENTS_KEY, attached);
  renderAttachments();
  return files;
}

function describeFile(file) {
  const node = element("span", "file");
  if (/^image\/(png|jpeg|webp|gif)$/.test(file.mime_type)) {
    const image = node.appendChild(element("img"));
    image.alt = file.name;
    if (previews.has(file.id)) {
      image.src = previews.get(file.id);
    } else {
      readFile(file.id)
        .then((bytes) => {
          if (!bytes) return;
          if (!previews.has(file.id)) previews.set(file.id, URL.createObjectURL(new Blob([bytes], { type: file.mime_type })));
          image.src = previews.get(file.id);
        })
        .catch(console.warn);
    }
  } else {
    node.append(element("span", "name", file.name));
  }
  return node;
}

function renderAttachments() {
  const thread = threadId();
  const files = attached[thread] ?? [];
  const area = byId("attachments");
  area.hidden = !files.length;
  area.replaceChildren(
    ...files.map((file) => {
      const node = describeFile(file);
      const remove = element("button", "", "×");
      remove.type = "button";
      remove.setAttribute("aria-label", `Remove ${file.name}`);
      remove.onclick = () => {
        detach(thread, file.id);
        deleteFiles([file]);
      };
      node.append(remove);
      return node;
    }),
  );
  updateSend();
}

function updateSend() {
  const isEmpty = !byId("message").value.trim() && !attached[threadId()]?.length;
  byId("send").disabled = isEmpty || addingFiles > 0;
}

// Leftovers from when the page was closed before it could delete them.
async function cleanFiles() {
  const used = new Set([...Object.values(attached).flat(), ...outbox().flatMap((message) => message.attachments ?? [])].map(({ id }) => id));
  const files = (await openDatabase()).transaction("files").objectStore("files");
  const ids = await settled(files.getAllKeys());
  await deleteFiles(ids.filter((id) => !used.has(id)).map((id) => ({ id })));
}

function useFiles(event, transfer) {
  const files = [...(transfer?.files ?? [])];
  if (!files.length || !threadId() || byId("reply").hidden) return;
  event.preventDefault();
  attach(files);
}
