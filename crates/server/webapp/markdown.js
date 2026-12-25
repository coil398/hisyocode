function node(tag, text) {
  const result = document.createElement(tag);
  if (text != null) result.textContent = text;
  return result;
}

import { scrollX } from "./scroll.js";

const filePath = /^[\w@.\-/\\]*[\w@.\-]\.[A-Za-z0-9]{1,8}(?::\d+(?::\d+)?|#L\d+)?$/;

const codePath = text => filePath.test(text) && /[/\\]|:\d+$|#L\d+$/.test(text);

function fileLink(label, target, openFile) {
  const link = node("button", label);
  link.type = "button";
  link.className = "file-link";
  link.addEventListener("click", () => openFile(target));
  return link;
}

function inline(parent, text, openFile) {
  const pattern = /!\[\]\(\/phone\/image\/([0-9a-f]{64})\)|\x60([^\x60\n]+)\x60|\*\*([^*\n]+)\*\*|\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\)|\[([^\]\n]+)\]\(((?![a-z][a-z0-9+.-]*:)[^\s)]+)\)/g;
  let offset = 0;
  for (const match of text.matchAll(pattern)) {
    parent.append(text.slice(offset, match.index));
    if (match[1]) {
      const image = node("span");
      image.dataset.imageId = match[1];
      parent.append(image);
    } else if (match[2]) {
      if (openFile && codePath(match[2])) parent.append(fileLink(match[2], match[2], openFile));
      else parent.append(node("code", match[2]));
    } else if (match[3]) {
      const strong = node("strong");
      inline(strong, match[3], openFile);
      parent.append(strong);
    } else if (match[6]) {
      if (openFile && filePath.test(match[7])) parent.append(fileLink(match[6], match[7], openFile));
      else parent.append(match[0]);
    } else {
      const url = parseUrl(match[5]);
      if (url && ["http:", "https:"].includes(url.protocol)) {
        const link = node("a", match[4]);
        link.href = url.href;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        parent.append(link);
      } else parent.append(match[0]);
    }
    offset = match.index + match[0].length;
  }
  parent.append(text.slice(offset));
}

function parseUrl(text) {
  try { return new URL(text); } catch { return null; }
}

function copyFallback(text) {
  const field = node("textarea");
  field.className = "clipboard-buffer";
  field.readOnly = true;
  field.value = text;
  document.body.append(field);
  field.select();
  try { return document.execCommand("copy"); }
  finally { field.remove(); }
}

export async function copyText(text) {
  if (navigator.clipboard) {
    await navigator.clipboard.writeText(text);
    return true;
  }
  return copyFallback(text);
}

function codeBlock(text, language, icon) {
  const block = node("div");
  block.className = "code-block";
  const bar = node("div");
  bar.className = "code-bar";
  const copy = node("button");
  const copyLabel = node("span", "コピー");
  copy.append(icon("copy"), copyLabel);
  copy.type = "button";
  const status = node("span");
  status.className = "sr-only";
  status.setAttribute("role", "status");
  copy.addEventListener("click", async () => {
    const report = success => {
      copyLabel.textContent = status.textContent = success ? "コピーしました" : "コピーできませんでした";
      copy.firstElementChild.replaceWith(icon(success ? "check" : "circle-alert"));
      setTimeout(() => {
        copyLabel.textContent = "コピー";
        copy.firstElementChild.replaceWith(icon("copy"));
      }, 1500);
    };
    try {
      report(await copyText(text));
    } catch {
      report(false);
    }
  });
  bar.append(node("span", language), copy, status);
  const pre = node("pre");
  pre.append(node("code", text));
  block.append(bar, scrollX(pre, language ? `${language} のコード` : "コード"));
  return block;
}

const fence = /^ {0,3}(\x60{3,}|~{3,})(.*)$/;
const heading = /^ {0,3}(#{1,6})\s+(.+)/;
const listItem = /^( *)([-+*]|\d+[.)])\s+(.*)$/;
const ordered = marker => /^\d/.test(marker);
const cells = line => line.trim().replace(/^\||\|$/g, "").split(/(?<!\\)\|/)
  .map(cell => cell.trim().replaceAll("\\|", "|"));
const tableRule = line => line?.includes("|") && cells(line).every(cell => /^:?-{3,}:?$/.test(cell));
const cellAlign = rule => rule.endsWith(":") ? (rule.startsWith(":") ? "center" : "end") : "";
const numeric = /^[-+−]?[$¥€]?\d[\d,.]*\s*[%kMGTB]?$/;

function readTable(lines, start, openFile) {
  const headers = cells(lines[start]);
  const aligns = cells(lines[start + 1]).map(cellAlign);
  const data = [];
  let i = start + 2;
  while (lines[i]?.trim() && lines[i].includes("|")) data.push(cells(lines[i++]));
  // Columns of numbers line up on the right unless the author chose otherwise.
  headers.forEach((_, col) => {
    if (!aligns[col] && data.length && data.every(row => numeric.test(row[col] || ""))) aligns[col] = "end";
  });
  const table = node("table");
  const fill = (cell, text, col) => {
    if (aligns[col]) cell.dataset.align = aligns[col];
    inline(cell, text, openFile);
    return cell;
  };
  const head = table.createTHead().insertRow();
  headers.forEach((label, col) => {
    const th = fill(node("th"), label, col);
    th.scope = "col";
    head.append(th);
  });
  const rows = table.createTBody();
  for (const values of data) {
    const row = rows.insertRow();
    headers.forEach((_, col) => fill(row.insertCell(), values[col] || "", col));
  }
  const view = node("div");
  view.className = "table-scroll";
  view.append(table);
  return [scrollX(view, headers.join("、")), i];
}

function readList(lines, start, openFile) {
  const [, indent, marker] = lines[start].match(listItem);
  const numbered = ordered(marker);
  const list = node(numbered ? "ol" : "ul");
  if (numbered) list.start = Number.parseInt(marker, 10);
  let i = start;
  while (i < lines.length) {
    const item = lines[i].match(listItem);
    if (!item || item[1].length !== indent.length || ordered(item[2]) !== numbered) break;
    const row = node("li");
    inline(row, item[3], openFile);
    i += 1;
    while (i < lines.length) {
      const next = lines[i].match(listItem);
      if (next && next[1].length > indent.length) {
        const [nested, end] = readList(lines, i, openFile);
        row.append(nested);
        i = end;
      } else if (lines[i].trim() && lines[i].match(/^ */)[0].length > indent.length) {
        inline(row, "\n" + lines[i].trim(), openFile);
        i += 1;
      } else break;
    }
    list.append(row);
  }
  return [list, i];
}

export function markdownMessage(text, icon, openFile) {
  const body = node("div");
  body.className = "message assistant";
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const isTable = i => lines[i]?.includes("|") && tableRule(lines[i + 1]);
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const opening = line.match(fence);
    const title = line.match(heading);
    if (!line.trim()) i += 1;
    else if (opening) {
      const start = ++i;
      while (i < lines.length) {
        const closing = lines[i].match(fence);
        if (closing?.[1].startsWith(opening[1]) && !closing[2].trim()) break;
        i += 1;
      }
      body.append(codeBlock(lines.slice(start, i).join("\n"), opening[2].trim().split(/\s/)[0], icon));
      i += 1;
    } else if (title) {
      const label = node("h" + Math.min(6, title[1].length + 1));
      inline(label, title[2], openFile);
      body.append(label);
      i += 1;
    } else if (isTable(i)) {
      const [table, end] = readTable(lines, i, openFile);
      body.append(table);
      i = end;
    } else if (listItem.test(line)) {
      const [list, end] = readList(lines, i, openFile);
      body.append(list);
      i = end;
    } else {
      const start = i++;
      while (lines[i]?.trim() && !fence.test(lines[i]) && !heading.test(lines[i]) &&
             !isTable(i) && !listItem.test(lines[i])) i += 1;
      const paragraph = node("p");
      inline(paragraph, lines.slice(start, i).join("\n"), openFile);
      body.append(paragraph);
    }
  }
  return body;
}
