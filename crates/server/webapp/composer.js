import { $, element, errorMessage, icon, show } from "./dom.js";
import { providerName, providers, state } from "./session.js";
import { handleError, rpc } from "./connection.js";
import { drawActivity, followTranscript, showActivity } from "./conversation.js";
import { turnOptions, updateLaunchDraft } from "./launch.js";
import { act, restartRefresh } from "./route.js";

const touchPrimary = matchMedia("(hover: none) and (pointer: coarse)").matches;

export function updateComposer() {
  const detail = state.detail;
  if (!detail) return;
  const hasDraft = Boolean(promptText($("prompt")).trim() || $("photos").files.length);
  $("compose").classList.toggle("has-draft", hasDraft);
  show("send", detail.canSend && (hasDraft || !detail.canInterrupt));
  show("interrupt", !hasDraft && detail.canInterrupt);
  const provider = detail.thread.provider;
  const model = turnOptions.get(state.route)?.label || detail.model;
  const label = [providerName(provider), model].filter(Boolean).join(" · ");
  const control = $("choose-model");
  if (control.title !== label) {
    control.replaceChildren(...(Object.hasOwn(providers, provider) ? [icon("provider-" + provider)] : []),
      element("span", model || providerName(provider)), icon("chevron-down"));
    control.title = label;
    control.setAttribute("aria-label", `モデル · ${label}`);
  }
}

export function promptText(prompt) {
  // Native editing uses block elements for lines and an extra break for the caret.
  // Read the DOM so saving a draft still works when the composer is hidden.
  let text = "";
  let previousBlock = false;
  for (const node of prompt.childNodes) {
    const block = node.nodeName === "DIV" || node.nodeName === "P";
    const previous = node.previousSibling;
    if (previousBlock || (block && previous && previous.nodeName !== "BR")) text += "\n";
    if (node.nodeName === "BR") {
      if (node.nextSibling) text += "\n";
    } else if (node.nodeType === Node.ELEMENT_NODE) {
      text += promptText(node);
    } else if (node.nodeType === Node.TEXT_NODE) {
      if (node.data !== "\n" || node.nextSibling || !previous) text += node.data;
    }
    previousBlock = block;
  }
  return text;
}

export function setPromptText(prompt, text) {
  prompt.textContent = text;
  prompt.toggleAttribute("data-empty", !text);
}

export function focusPromptEnd(prompt) {
  prompt.focus();
  getSelection().collapse(prompt, prompt.childNodes.length);
}

export function insertPrompt(text) {
  const prompt = $("prompt");
  const draft = promptText(prompt);
  setPromptText(prompt, draft ? `${draft}\n\n${text}` : text);
  prompt.dispatchEvent(new Event("input", { bubbles: true }));
}

export async function imagePart(file) {
  let image;
  let url;
  try {
    try { image = await createImageBitmap(file); } catch {
      url = URL.createObjectURL(file);
      image = new Image();
      image.src = url;
      await image.decode();
    }
    const scale = Math.min(1, 1800 / Math.max(image.width, image.height));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(image.width * scale));
    canvas.height = Math.max(1, Math.round(image.height * scale));
    canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
    const dataBase64 = canvas.toDataURL("image/jpeg", .8).split(",")[1];
    if (!dataBase64) throw new Error("写真を読めません");
    return { type: "image", name: file.name.replace(/\.[^.]+$/, "") + ".jpg", dataBase64 };
  } finally {
    image?.close?.();
    if (url) URL.revokeObjectURL(url);
  }
}

export function photosChanged(input = "photos", control = "photo-button") {
  const count = $(input).files.length;
  const label = count ? "写真 " + count + " 枚" : "写真";
  $(control).querySelector(".photo-count").textContent = count || "";
  $(control).setAttribute("aria-label", label);
  $(control).title = label;
  updateComposer();
}

export async function promptParts(text, files) {
  if (files.length > 4) throw new Error("写真は 4 枚まで");
  let images;
  try { images = await Promise.all(files.map(imagePart)); } catch { throw new Error("写真を読めません"); }
  return text.trim() ? [{ type: "text", text }, ...images] : images;
}

async function send() {
  if (!state.online || !state.detail?.canSend || $("send").disabled) return;
  const text = promptText($("prompt"));
  const files = Array.from($("photos").files);
  if (!text.trim() && files.length === 0) return;
  const now = state.detail.preferSteer && state.detail.canInterrupt && state.detail.canSendNow;
  const fields = state.target;
  const route = state.route;
  const { model, effort } = turnOptions.get(route) || {};
  const options = { model, effort };
  $("send").disabled = true;
  showActivity("送信中");
  try {
    const parts = await promptParts(text, files);
    let attempt = state.pendingSends.get(route);
    if (!attempt || attempt.text !== text || attempt.files.length !== files.length ||
        !files.every((file, index) => file === attempt.files[index])) {
      // getRandomValues also works on the LAN HTTP origin used for phone pairing.
      const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, "0")).join("");
      attempt = { id, text, files };
      state.pendingSends.set(route, attempt);
    }
    await rpc("phone.send", { ...fields, parts, options, now, sendId: attempt.id });
    state.pendingSends.delete(route);
    if (state.route === route) {
      if (promptText($("prompt")) === text) setPromptText($("prompt"), "");
      if (files.every((file, index) => $("photos").files[index] === file) &&
          $("photos").files.length === files.length) {
        $("photos").value = "";
        photosChanged();
      }
      updateComposer();
      state.following = true;
      followTranscript();
    } else if (state.drafts.get(route) === text) {
      state.drafts.delete(route);
    }
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    $("send").disabled = false;
    if (state.detail) drawActivity(state.detail);
    else showActivity(null);
  }
}

for (const [input, submit, photos, photoButton, errorId, changed] of [
  ["prompt", "send", "photos", "photo-button", "error", updateComposer],
  ["initial-prompt", "model-submit", "initial-photos", "initial-photo-button", "model-error", () => updateLaunchDraft()],
]) {
  const prompt = $(input);
  prompt.addEventListener("keydown", event => {
    if (touchPrimary) return;
    if (event.key !== "Enter" || event.isComposing || event.keyCode === 229 ||
        event.shiftKey !== appearance.get("shiftEnter") || event.altKey || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    $(submit).click();
  });
  prompt.addEventListener("input", () => {
    prompt.toggleAttribute("data-empty", !promptText(prompt));
    changed();
  });
  prompt.addEventListener("beforeinput", event => {
    if (event.inputType.startsWith("format")) event.preventDefault();
  });
  prompt.addEventListener("drop", event => event.preventDefault());
  prompt.addEventListener("paste", event => {
    event.preventDefault();
    const clipboard = event.clipboardData;
    if (!clipboard) return;
    const text = clipboard.getData("text/plain");
    if (text) {
      if (document.activeElement !== prompt) focusPromptEnd(prompt);
      document.execCommand("insertText", false, text);
    }
    let images = Array.from(clipboard.files || []).filter(file => file.type.startsWith("image/"));
    if (!images.length) {
      images = Array.from(clipboard.items || [])
        .filter(item => item.kind === "file" && item.type.startsWith("image/"))
        .map(item => item.getAsFile()).filter(Boolean);
    }
    if (!images.length) return;
    if ($(photoButton).hidden) {
      errorMessage(new Error("写真は送れません"), errorId);
      return;
    }
    const existing = Array.from($(photos).files);
    if (existing.length + images.length > 4) {
      errorMessage(new Error("写真は 4 枚まで"), errorId);
    }
    const transfer = new DataTransfer();
    for (const file of existing) transfer.items.add(file);
    for (const file of images.slice(0, Math.max(0, 4 - existing.length))) transfer.items.add(file);
    $(photos).files = transfer.files;
    photosChanged(photos, photoButton);
    changed();
  });
  $(photoButton).addEventListener("click", () => $(photos).click());
  $(photos).addEventListener("change", () => {
    photosChanged(photos, photoButton);
    changed();
  });
  // Tapping a control beside the prompt keeps the keyboard open and the composer in place.
  prompt.closest(".composer").addEventListener("mousedown", event => {
    if (!event.target.closest(".prompt-editor, select")) event.preventDefault();
  });
}

// The empty composer is one line. It opens while in use and folds after the tap that leaves it has landed.
let foldTimer;
$("compose").addEventListener("focusin", () => {
  clearTimeout(foldTimer);
  $("compose").toggleAttribute("data-open", true);
});
$("compose").addEventListener("focusout", () => {
  clearTimeout(foldTimer);
  foldTimer = setTimeout(() => {
    if (!$("compose").contains(document.activeElement)) $("compose").removeAttribute("data-open");
  }, 200);
});
$("compose").addEventListener("submit", event => { event.preventDefault(); send(); });
$("interrupt").addEventListener("click", event => act(event.currentTarget, "phone.interrupt", state.target));
