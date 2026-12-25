// iOS hides its scroll bars at rest, so wide content draws its own to show that it continues.
const minimumThumb = 24;
const overflow = new WeakMap();

// Showing a bar changes the height of everything around it, so it waits for the next frame.
const resized = new ResizeObserver(entries => requestAnimationFrame(() => {
  for (const { target } of entries) syncScroll(target.closest(".scroll-x")?.firstElementChild);
}));

export function syncScroll(view) {
  const frame = view?.parentElement;
  if (!frame) return;
  const hidden = view.scrollWidth - view.clientWidth;
  const overflows = hidden > 1;
  if (overflow.get(frame) !== overflows) {
    overflow.set(frame, overflows);
    frame.toggleAttribute("data-overflow", overflows);
  }
  if (!overflows) return;
  const bar = frame.lastElementChild;
  const { paddingLeft, paddingRight } = getComputedStyle(bar);
  const track = bar.clientWidth - parseFloat(paddingLeft) - parseFloat(paddingRight);
  const thumb = Math.max(minimumThumb, track * view.clientWidth / view.scrollWidth);
  const left = Math.min(1, Math.max(0, view.scrollLeft / hidden)) * (track - thumb);
  frame.style.setProperty("--thumb-width", `${thumb}px`);
  frame.style.setProperty("--thumb-left", `${left}px`);
}

// Frames a wide element with a position bar. The element itself stays the scroller.
export function scrollX(view, label) {
  const frame = document.createElement("div");
  frame.className = "scroll-x";
  view.classList.add("scroll-x-view");
  view.tabIndex = 0;
  if (label) {
    view.setAttribute("role", "region");
    view.setAttribute("aria-label", label);
  }
  const bar = document.createElement("div");
  bar.className = "scroll-x-bar";
  bar.setAttribute("aria-hidden", "true");
  bar.append(document.createElement("i"));
  bar.addEventListener("pointerdown", event => {
    const move = ({ clientX }) => {
      const { left, width } = bar.getBoundingClientRect();
      const thumb = bar.firstElementChild.offsetWidth;
      view.scrollLeft = (clientX - left - thumb / 2) / (width - thumb) * (view.scrollWidth - view.clientWidth);
    };
    event.preventDefault();
    bar.setPointerCapture(event.pointerId);
    bar.addEventListener("pointermove", move);
    bar.addEventListener("lostpointercapture", () => bar.removeEventListener("pointermove", move), { once: true });
    move(event);
  });
  view.addEventListener("scroll", () => syncScroll(view), { passive: true });
  frame.append(view, bar);
  resized.observe(view);
  for (const child of view.children) resized.observe(child);
  return frame;
}
