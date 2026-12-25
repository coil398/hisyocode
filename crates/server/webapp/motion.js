import { $, setText } from "./dom.js";

const visibleTimes = new Set();
let elapsedTimer;
let viewing = !document.hidden;

const visibleMotion = new IntersectionObserver(entries => {
  for (const { target, isIntersecting } of entries) {
    target.toggleAttribute("data-in-view", isIntersecting);
    if (target.matches("[data-started]")) {
      if (isIntersecting) visibleTimes.add(target);
      else visibleTimes.delete(target);
    }
  }
  updateElapsed();
});
const motionTargets = ".spinner, .shimmer, .state, .elapsed, .activity, [data-started]";

function observeMotion(node, observe) {
  if (node.nodeType !== Node.ELEMENT_NODE) return;
  const candidates = [...node.querySelectorAll(motionTargets)];
  if (node.matches(motionTargets)) candidates.unshift(node);
  for (const candidate of candidates) {
    if (observe) visibleMotion.observe(candidate);
    else if (!candidate.isConnected) {
      visibleMotion.unobserve(candidate);
      visibleTimes.delete(candidate);
    }
  }
}

export function watchMotion() {
  observeMotion(document.body, true);
  new MutationObserver(records => {
    for (const record of records) {
      for (const node of record.removedNodes) observeMotion(node, false);
      for (const node of record.addedNodes) observeMotion(node, true);
    }
    if (!visibleTimes.size) clearTimeout(elapsedTimer);
  }).observe(document.body, { childList: true, subtree: true });
}

export function clock(start) {
  const seconds = Math.max(0, Math.floor((Date.now() - start) / 1000));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  const remainder = String(seconds % 60).padStart(2, "0");
  return hours ? `${hours}:${String(minutes).padStart(2, "0")}:${remainder}` : `${minutes}:${remainder}`;
}

export function updateElapsed() {
  clearTimeout(elapsedTimer);
  if (!viewing || !visibleTimes.size || document.querySelector("dialog[open]")) return;
  for (const time of visibleTimes) setText(time, clock(Number(time.dataset.started)));
  elapsedTimer = setTimeout(updateElapsed, 1000);
}

const root = document.documentElement;
document.addEventListener("pointerdown", () => delete root.dataset.keyboardNav, true);
document.addEventListener("keydown", () => { root.dataset.keyboardNav = ""; }, true);
// iOS applies :active to touches only when the page listens for them.
document.addEventListener("touchstart", () => {}, { passive: true });
document.addEventListener("visibilitychange", () => {
  viewing = !document.hidden;
  root.toggleAttribute("data-background", !viewing);
  updateElapsed();
});
document.addEventListener("toggle", event => {
  if (event.target instanceof HTMLDialogElement) updateElapsed();
}, true);
root.toggleAttribute("data-background", !viewing);
