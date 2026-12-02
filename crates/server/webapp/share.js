const SHARE = "hisyocode-share";
const textTypes = /^text\/|json$|xml$|yaml$/;
const textNames = /\.(md|markdown|txt|log|json|ya?ml|toml|csv|rs|js|ts|tsx|py|go|swift|kt|java|c|h|cpp|sh|css|html)$/i;
const limit = 200_000;

async function load() {
  const cache = await caches.open(SHARE);
  const meta = await cache.match("/webapp/share/meta");
  if (!meta) return { text: "", files: [] };
  const { items, text } = await meta.json();
  const files = [];
  for (const item of items) {
    const reply = await cache.match(item.path);
    if (reply) files.push(new File([await reply.blob()], item.name, { type: item.type }));
  }
  return { text, files };
}

async function clear() {
  await caches.delete(SHARE);
}

export function installShare({ rpc, element, button, icon, state, handleError, imagePart }) {
  const $ = id => document.getElementById(id);
  const dialog = $("share");
  const body = $("share-body");

  async function parts(shared) {
    const result = [];
    if (shared.text.trim()) result.push({ type: "text", text: shared.text });
    const images = shared.files.filter(file => file.type.startsWith("image/"));
    if (images.length > 4) throw new Error("写真は 4 枚までです");
    for (const file of shared.files.filter(file => !file.type.startsWith("image/"))) {
      if (!(textTypes.test(file.type) || textNames.test(file.name)) || file.size > limit) {
        throw new Error(`${file.name} は添付できませんでした`);
      }
      result.push({ type: "text", text: `${file.name}\n\`\`\`\n${await file.text()}\n\`\`\`` });
    }
    for (const file of images) result.push(await imagePart(file));
    return result;
  }

  async function open() {
    history.replaceState(null, "", "/");
    const shared = await load();
    if (!shared.text && !shared.files.length) return;
    const failure = element("p", null, "error");
    failure.hidden = true;
    failure.setAttribute("role", "status");
    const summary = element("p", [shared.text && "テキスト", ...shared.files.map(file => file.name)]
      .filter(Boolean).join("、"), "muted");
    const list = element("div", null, "workspace-list");
    const threads = state.sidebar.sections.flatMap(section => section.threads.filter(thread => !thread.depth));
    for (const thread of threads) {
      const row = button(null, async event => {
        for (const control of list.children) control.disabled = true;
        try {
          const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, "0")).join("");
          await rpc("phone.send", { key: thread.key, threadId: thread.threadId, parts: await parts(shared), options: {}, now: false, sendId: id });
          await clear();
          dialog.close();
          location.hash = "#" + new URLSearchParams({ thread: thread.key, ...(thread.threadId ? { id: thread.threadId } : {}) });
        } catch (error) {
          failure.textContent = error.message || String(error);
          failure.hidden = false;
          for (const control of list.children) control.disabled = false;
          if (error?.message === "接続が解除されました") handleError(error);
        }
      }, "workspace-row");
      row.append(element("span", thread.title));
      row.append(icon("chevron-right"));
      list.append(row);
    }
    body.replaceChildren(summary, failure, list);
    dialog.showModal();
  }

  dialog.addEventListener("close", clear);
  return { open };
}
