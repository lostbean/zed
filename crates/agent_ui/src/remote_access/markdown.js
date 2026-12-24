"use strict";

// Builds nodes instead of HTML, so that nothing an agent writes can become markup.

const FENCE = /^\s*(`{3,}|~{3,})\s*([^\s`]*)/;
const HEADING = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;
const RULE = /^\s{0,3}([-*_])(?:\s*\1){2,}\s*$/;
const ITEM = /^(\s*)([-*+]|(\d{1,9})[.)])(\s+)(.*)$/;
const TABLE_RULE = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;
const INLINE = new RegExp(
  [
    /\\([\\`*_{}[\]()#+\-.!|~<>])/, // 1: escaped character
    /(`+)([\s\S]*?[^`])\2(?!`)/, // 2, 3: code
    /(!?)\[((?:[^[\]]|\[[^[\]]*\])*)\]\(\s*<?((?:[^()\s<>]|\([^()\s]*\))*)>?(?:\s+"[^"]*")?\s*\)/, // 4-6: link, image
    /\*\*(?=\S)([\s\S]*?\S)\*\*/, // 7: bold
    /(?<!\w)__(?=\S)([\s\S]*?\S)__(?!\w)/, // 8: bold
    /\*(?=[^\s*])([^*]*[^\s*])\*/, // 9: italic
    /(?<!\w)_(?=[^\s_])([^_]*[^\s_])_(?!\w)/, // 10: italic
    /~~(?=\S)([\s\S]*?\S)~~/, // 11: struck
    /<?(https?:\/\/[^\s<>`]*[^\s<>`.,:;!?'")\]*_])>?/, // 12: address
    /( {2,}|\\)\n/, // 13: line break
  ]
    .map((pattern) => pattern.source)
    .join("|"),
  "g",
);

function appendInline(parent, text) {
  let end = 0;
  for (const match of text.matchAll(INLINE)) {
    parent.append(text.slice(end, match.index));
    end = match.index + match[0].length;
    const [, escaped, , code, bang, label, target, bold, bold2, italic, italic2, struck, address, lineBreak] = match;
    const nested = (tag, content) => appendInline(parent.appendChild(element(tag)), content);
    if (escaped !== undefined) parent.append(escaped);
    else if (code !== undefined) parent.append(element("code", "", code.replace(/\n/g, " ")));
    else if (target !== undefined) appendLink(parent, bang, label, target);
    else if (bold !== undefined || bold2 !== undefined) nested("strong", bold ?? bold2);
    else if (italic !== undefined || italic2 !== undefined) nested("em", italic ?? italic2);
    else if (struck !== undefined) nested("s", struck);
    else if (address !== undefined) parent.append(webLink(address, address));
    else if (lineBreak !== undefined) parent.append(element("br"));
  }
  parent.append(text.slice(end));
}

function webLink(address, label) {
  const link = element("a", "", label);
  link.href = address;
  link.target = "_blank";
  link.rel = "noreferrer";
  return link;
}

function appendLink(parent, isImage, label, target) {
  const isWeb = /^https?:\/\//.test(target);
  if (isImage && !isWeb && threadId()) {
    const path = new URLSearchParams({ path: target });
    parent.append(picture(`/threads/${threadId()}/linked-image?${path}`, label || target));
  } else if (isWeb) {
    // Images from the web are only links: loading one would tell its server about the reader.
    const link = parent.appendChild(webLink(target, ""));
    if (label) appendInline(link, label);
    else link.append(target);
  } else {
    // Files and other places that only exist on the computer.
    parent.append(element("code", "", label || target));
  }
}

function codeBlock(code, language) {
  const block = element("div", "code");
  const bar = block.appendChild(element("div", "code-bar"));
  bar.append(element("span", "", language || "text"));
  const copy = bar.appendChild(element("button", "", "Copy"));
  copy.type = "button";
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText(code);
      copy.textContent = "Copied";
    } catch {
      copy.textContent = "Couldn’t copy";
    }
    setTimeout(() => (copy.textContent = "Copy"), 1500);
  };
  const isDiff = language === "diff" || language === "patch";
  block.append(isDiff ? diffLines(code) : codeText(code));
  return block;
}

function codeText(code) {
  const pre = element("pre");
  pre.append(element("code", "", code));
  return pre;
}

function diffLines(diff) {
  const pre = element("pre", "diff");
  const lines = diff.replace(/\n$/, "").split("\n");
  for (const line of lines) {
    const kind = line.startsWith("@@") ? "hunk" : { "+": "added", "-": "removed" }[line[0]];
    pre.append(element("div", kind, line || " "));
  }
  return pre;
}

function appendMarkdown(parent, markdown) {
  appendBlocks(parent, markdown.replace(/\r\n?/g, "\n").split("\n"), false);
}

const cells = (line) =>
  line
    .trim()
    .replace(/^\||(?<!\\)\|$/g, "")
    .split(/(?<!\\)\|/)
    .map((cell) => cell.trim().replace(/\\\|/g, "|"));

// `isTight` leaves out the paragraphs around the text of list items.
function appendBlocks(parent, lines, isTight) {
  let index = 0;
  const startsBlock = (line, next) =>
    FENCE.test(line) || HEADING.test(line) || RULE.test(line) || ITEM.test(line) || /^\s{0,3}>/.test(line) ||
    (line.includes("|") && next !== undefined && next.includes("-") && TABLE_RULE.test(next));

  while (index < lines.length) {
    const line = lines[index];
    if (!line.trim()) {
      index++;
      continue;
    }
    const fence = line.match(FENCE);
    if (fence) {
      const indent = line.match(/^\s*/)[0].length;
      const code = [];
      const isEnd = (other) => other.trim().startsWith(fence[1]) && !other.trim().slice(fence[1].length).replaceAll(fence[1][0], "").trim();
      while (++index < lines.length && !isEnd(lines[index])) {
        code.push(lines[index].slice(Math.min(indent, lines[index].match(/^\s*/)[0].length)));
      }
      const isComplete = index++ < lines.length;
      const text = code.join("\n");
      parent.append(fence[2] === "mermaid" && isComplete ? diagram(text) : codeBlock(text, fence[2]));
      continue;
    }
    const heading = line.match(HEADING);
    if (heading) {
      appendInline(parent.appendChild(element(heading[1].length < 3 ? "h3" : "h4")), heading[2]);
      index++;
      continue;
    }
    if (RULE.test(line)) {
      parent.append(element("hr"));
      index++;
      continue;
    }
    if (/^\s{0,3}>/.test(line)) {
      const quoted = [];
      while (index < lines.length && lines[index].trim() && (/^\s{0,3}>/.test(lines[index]) || !startsBlock(lines[index]))) {
        quoted.push(lines[index++].replace(/^\s{0,3}> ?/, ""));
      }
      appendBlocks(parent.appendChild(element("blockquote")), quoted, false);
      continue;
    }
    if (ITEM.test(line)) {
      index = appendList(parent, lines, index);
      continue;
    }
    if (startsBlock(line, lines[index + 1])) {
      index = appendTable(parent, lines, index);
      continue;
    }
    const paragraph = [];
    do paragraph.push(lines[index++]);
    while (index < lines.length && lines[index].trim() && !startsBlock(lines[index], lines[index + 1]));
    const text = paragraph.map((part) => part.trimStart()).join("\n");
    appendInline(isTight ? parent : parent.appendChild(element("p")), text);
  }
}

function appendList(parent, lines, index) {
  const [, { length: indent }, , number] = lines[index].match(ITEM);
  const list = parent.appendChild(element(number ? "ol" : "ul"));
  if (number) list.start = Number(number);
  while (index < lines.length) {
    const item = lines[index].match(ITEM);
    if (!item || item[1].length < indent || Boolean(item[3]) !== Boolean(number) || RULE.test(lines[index])) break;
    const width = item[1].length + item[2].length + Math.min(item[4].length, 4);
    const content = [item[5]];
    let isLoose = false;
    while (++index < lines.length) {
      const line = lines[index];
      const lineIndent = line.match(/^\s*/)[0].length;
      if (!line.trim()) {
        const next = lines[index + 1];
        if (next === undefined || !next.trim() || next.match(/^\s*/)[0].length < width) break;
        isLoose = true;
        content.push("");
      } else if (lineIndent >= width || (lineIndent > item[1].length && ITEM.test(line))) {
        content.push(line.slice(Math.min(lineIndent, width)));
      } else if (ITEM.test(line) || FENCE.test(line) || HEADING.test(line) || content.at(-1) === "") {
        break;
      } else {
        content.push(line.trimStart());
      }
    }
    const node = list.appendChild(element("li"));
    const task = content[0].match(/^\[([ xX])\]\s+(.*)/);
    if (task) {
      node.className = "task";
      const box = node.appendChild(element("input"));
      box.type = "checkbox";
      box.disabled = true;
      box.checked = task[1] !== " ";
      content[0] = task[2];
    }
    appendBlocks(task ? node.appendChild(element("div")) : node, content, !isLoose);
    // Items may be separated by an empty line.
    while (index + 1 < lines.length && !lines[index].trim() && ITEM.test(lines[index + 1])) index++;
  }
  return index;
}

function appendTable(parent, lines, index) {
  const alignments = cells(lines[index + 1]).map((rule) => (rule.endsWith(":") ? (rule.startsWith(":") ? "center" : "right") : ""));
  const table = parent.appendChild(element("div", "table")).appendChild(element("table"));
  const addRow = (section, tag, line) => {
    const row = section.appendChild(element("tr"));
    const content = cells(line);
    alignments.forEach((alignment, column) => {
      const cell = row.appendChild(element(tag));
      cell.style.textAlign = alignment;
      appendInline(cell, content[column] ?? "");
    });
  };
  addRow(table.appendChild(element("thead")), "th", lines[index]);
  const body = table.appendChild(element("tbody"));
  for (index += 2; index < lines.length && lines[index].trim() && lines[index].includes("|"); index++) addRow(body, "td", lines[index]);
  return index;
}

// Pictures need the access code, so the page loads them itself instead of the browser.
const MAX_PICTURES = 100;
const pictures = new Map();

function loadPicture(key, load) {
  let loading = pictures.get(key);
  if (!loading) {
    loading = load().then((blob) => URL.createObjectURL(blob));
    loading.catch(() => pictures.delete(key));
    pictures.set(key, loading);
    if (pictures.size > MAX_PICTURES) {
      const [oldest, address] = pictures.entries().next().value;
      pictures.delete(oldest);
      address.then((url) => URL.revokeObjectURL(url)).catch(() => {});
    }
  }
  return loading;
}

function picture(path, name, body) {
  const button = element("button", "picture");
  button.type = "button";
  const load = async () => {
    button.replaceChildren(element("span", "", "Loading picture…"));
    button.disabled = true;
    try {
      const address = await loadPicture(path + JSON.stringify(body ?? ""), () => request(path, body, SEND_TIMEOUT, "blob"));
      const image = element("img");
      image.alt = name;
      image.src = address;
      await image.decode();
      button.replaceChildren(image);
      button.onclick = () => showPicture(address, name);
      button.setAttribute("aria-label", `Open ${name}`);
    } catch (error) {
      const reason = error instanceof RequestError ? error.message : "This picture can’t be shown.";
      button.replaceChildren(element("span", "", `${name}: ${reason} Tap to try again.`));
      button.onclick = load;
    }
    button.disabled = false;
  };
  load();
  return button;
}

function diagram(source) {
  const node = element("div", "diagram");
  const isDark = matchMedia("(prefers-color-scheme: dark)").matches;
  const code = element("details");
  code.append(element("summary", "", "Diagram source"), codeText(source));
  node.append(picture("/diagrams", "Diagram", { source, is_dark: isDark }), code);
  return node;
}

function showPicture(address, name) {
  const viewer = byId("viewer");
  const image = element("img");
  image.src = address;
  image.alt = name;
  image.onclick = (event) => {
    event.stopPropagation();
    image.classList.toggle("full");
  };
  viewer.replaceChildren(image);
  viewer.showModal();
}
