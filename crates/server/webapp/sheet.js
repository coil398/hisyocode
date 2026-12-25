import { $ } from "./dom.js";

const dismissDistance = 80;
const dismissSpeed = .5;

// A sheet follows a downward drag that starts on its heading and closes when released far or fast enough.
function dragToDismiss(sheet) {
  const handle = sheet.querySelector(".dialog-heading");
  let start = null;
  const release = () => {
    start = null;
    sheet.removeAttribute("data-dragging");
    sheet.style.removeProperty("--drag");
  };
  handle.addEventListener("touchstart", event => {
    if (event.touches.length !== 1 || event.target.closest("button, a, input")) return;
    start = { y: event.touches[0].clientY, time: event.timeStamp };
  }, { passive: true });
  handle.addEventListener("touchmove", event => {
    if (!start) return;
    const distance = Math.max(0, event.touches[0].clientY - start.y);
    if (distance) event.preventDefault();
    sheet.toggleAttribute("data-dragging", true);
    sheet.style.setProperty("--drag", `${distance}px`);
  }, { passive: false });
  handle.addEventListener("touchend", event => {
    if (!start) return;
    const distance = event.changedTouches[0].clientY - start.y;
    const speed = distance / Math.max(1, event.timeStamp - start.time);
    release();
    if (distance > dismissDistance || distance > 24 && speed > dismissSpeed) sheet.close();
  });
  handle.addEventListener("touchcancel", release);
}

for (const sheet of document.querySelectorAll("dialog.sheet")) {
  dragToDismiss(sheet);
  // Only a click on the backdrop targets the dialog outside its own box.
  sheet.addEventListener("click", event => {
    if (event.target !== sheet) return;
    const { top, right, bottom, left } = sheet.getBoundingClientRect();
    if (event.clientY < top || event.clientY > bottom || event.clientX < left || event.clientX > right) sheet.close();
  });
}

for (const close of document.querySelectorAll("[data-close]")) {
  close.addEventListener("click", () => close.closest("dialog").close());
}

const viewport = window.visualViewport;
if (viewport) {
  const fitViewport = () => {
    if (viewport.scale !== 1) return;
    const { style } = document.documentElement;
    document.body.toggleAttribute("data-keyboard", viewport.height > 0 && window.innerHeight - viewport.height > 100);
    if (viewport.height > 0) {
      style.setProperty("--viewport-height", `${viewport.height}px`);
      style.setProperty("--viewport-top", `${viewport.offsetTop}px`);
    } else {
      style.removeProperty("--viewport-height");
      style.removeProperty("--viewport-top");
    }
  };
  viewport.addEventListener("resize", fitViewport);
  viewport.addEventListener("scroll", fitViewport);
  fitViewport();
}
