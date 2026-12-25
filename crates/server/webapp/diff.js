import { $, chevron, element, icon } from "./dom.js";
import { state } from "./session.js";
import { handleError, revoked, rpc } from "./connection.js";
import { scrollX } from "./scroll.js";

export function drawPatch(patch, text) {
  let old = 0;
  let next = 0;
  let hunk = false;
  const lines = element("div", null, "diff-lines");
  for (const line of text.replace(/\n$/, "").split("\n")) {
    if (!hunk && /^(---|\+\+\+) /.test(line)) continue;
    const range = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
    if (range) {
      old = Number(range[1]);
      next = Number(range[2]);
      hunk = true;
    }
    const mark = hunk && !range && /^[ +\-]/.test(line) ? line[0] : "";
    const row = element("span", null, "diff-line");
    if (range) row.classList.add("hunk");
    if (mark === "+") row.classList.add("added");
    if (mark === "-") row.classList.add("removed");
    row.append(element("span", [" ", "-"].includes(mark) ? old++ : "", "line-no"),
      element("span", [" ", "+"].includes(mark) ? next++ : "", "line-no"),
      element("span", mark, "line-mark"),
      element("span", mark ? line.slice(1) : line, "line-code"));
    lines.append(row);
  }
  const code = element("pre", null, "patch");
  code.append(lines);
  patch.replaceChildren(scrollX(code, "差分"));
}

export function diffPath(path) {
  const label = element("span", null, "diff-path");
  path.split("/").forEach((part, index, parts) => {
    label.append(part + (index < parts.length - 1 ? "/" : ""));
    if (index < parts.length - 1) label.append(document.createElement("wbr"));
  });
  return label;
}

function diffFile(change, load) {
  const file = element("details", null, "diff-file");
  const counts = element("span", null, "diff-counts");
  if (change.added != null) counts.append(element("span", "+" + change.added, "added"), " ");
  if (change.removed != null) counts.append(element("span", "−" + change.removed, "removed"));
  const name = element("summary");
  name.append(icon("file-diff"), diffPath(change.path), counts, chevron());
  const patch = element("div", null, "diff-body");
  file.append(name, patch);
  let loading = false;
  let loaded = false;
  file.addEventListener("toggle", async () => {
    if (!file.open || loaded || loading) return;
    loading = true;
    patch.replaceChildren(element("p", "読み込み中", "loading muted shimmer"));
    try {
      const row = await load(change.path);
      if (row?.patch) drawPatch(patch, row.patch);
      else patch.replaceChildren();
      loaded = true;
    } catch (error) {
      if (error === revoked) handleError(error);
      else patch.replaceChildren(element("p", error.message, "status-error"));
    } finally {
      loading = false;
    }
  });
  return file;
}

export async function showDiff(turn) {
  if (!state.online || !state.target || $("diff").open) return;
  const fields = turn == null ? state.target : { ...state.target, turn };
  const method = turn == null ? "phone.diff" : "phone.turnDiff";
  const dialog = $("diff");
  const files = element("div", null, "diff-list");
  const current = () => dialog.open && files.isConnected;
  $("diff-title").textContent = turn == null ? "作業ツリーの差分" : "このターンの差分";
  $("diff-files").replaceChildren(files);
  files.append(element("p", "読み込み中", "loading muted shimmer"));
  dialog.showModal();
  const read = async path => {
    const result = await rpc(method, path == null ? fields : { ...fields, path });
    return turn == null ? result : result.files;
  };
  try {
    const changes = await read();
    if (!current()) return;
    files.replaceChildren(...changes.map(change => diffFile(change, async path => (await read(path))[0])));
  } catch (error) {
    if (error === revoked) handleError(error);
    else if (current()) files.replaceChildren(element("p", error.message, "status-error"));
  }
}
