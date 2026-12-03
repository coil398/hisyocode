function node(tag, className, text) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  if (text) element.textContent = text;
  return element;
}

function control(label, action, title) {
  const button = node("button", "", label);
  button.type = "button";
  if (title) button.setAttribute("aria-label", title);
  button.addEventListener("click", action);
  return button;
}

const idPattern = /^[0-9a-f]{64}$/;
const originals = id => "/phone/image/" + id;
const thumbnails = id => "/phone/thumbnail/" + id;
const previews = new IntersectionObserver(entries => {
  for (const { target, isIntersecting } of entries) {
    const image = target.querySelector("img");
    if (isIntersecting) image.src = thumbnails(target.dataset.thumbnail);
    else image.removeAttribute("src");
  }
});

export function observeGalleries(container) {
  const selector = "[data-thumbnail]";
  const visit = (root, action) => {
    if (root.matches?.(selector)) action(root);
    for (const thumbnail of root.querySelectorAll?.(selector) || []) action(thumbnail);
  };
  new MutationObserver(records => {
    for (const record of records) {
      for (const root of record.removedNodes) visit(root, thumbnail => {
        if (thumbnail.isConnected) return;
        previews.unobserve(thumbnail);
        thumbnail.querySelector("img").removeAttribute("src");
      });
      for (const root of record.addedNodes) visit(root, thumbnail => {
        if (thumbnail.isConnected) previews.observe(thumbnail);
      });
    }
  }).observe(container, { childList: true, subtree: true });
}

export function gallery(items) {
  const images = items.filter(item => typeof item.id === "string" && idPattern.test(item.id));
  if (!images.length) return null;
  const grid = node("span", "image-gallery");
  grid.dataset.columns = images.length === 1 ? "1" : images.length === 2 || images.length === 4 ? "2" : "3";
  for (const [index, item] of images.entries()) {
    const button = control("", () => openImage(images, index), item.label);
    button.className = "image-thumbnail";
    button.dataset.thumbnail = item.id;
    const image = node("img");
    image.alt = item.label;
    image.decoding = "async";
    const fallback = node("span", "image-label", item.name || item.label);
    fallback.hidden = true;
    image.addEventListener("load", () => {
      if (image.hasAttribute("src")) {
        image.width = image.naturalWidth;
        image.height = image.naturalHeight;
        button.dataset.state = "ready";
        fallback.hidden = true;
      }
    });
    image.addEventListener("error", () => {
      if (!image.hasAttribute("src")) return;
      button.dataset.state = "failed";
      fallback.hidden = false;
    });
    button.append(image, fallback);
    grid.append(button);
  }
  return grid;
}

export function installMarkdownImages(root, items) {
  if (!items?.length) return;
  const allowed = new Map(items.map(item => [item.id, item]));
  for (const marker of root.querySelectorAll("[data-image-id]")) {
    if (!marker.isConnected && !root.contains(marker)) continue;
    const paragraph = marker.parentNode;
    const alone = paragraph.tagName === "P" &&
      Array.from(paragraph.childNodes).every(child => child.dataset?.imageId || !child.textContent.trim());
    const images = [];
    const visit = markers => {
      for (const child of markers) {
        const image = allowed.get(child.dataset.imageId);
        if (image) images.push(image);
      }
    };
    if (alone) {
      visit(paragraph.querySelectorAll("[data-image-id]"));
      let next = paragraph.nextElementSibling;
      while (next?.tagName === "P" && next.querySelector("[data-image-id]") &&
          Array.from(next.childNodes).every(child => child.dataset?.imageId || !child.textContent.trim())) {
        visit(next.querySelectorAll("[data-image-id]"));
        const current = next;
        next = next.nextElementSibling;
        current.remove();
      }
      const image = gallery(images);
      if (image) paragraph.replaceWith(image);
      else paragraph.remove();
    } else {
      const markers = [marker];
      let next = marker.nextSibling;
      while (next) {
        if (next.nodeType === Node.TEXT_NODE && !next.textContent.trim()) next = next.nextSibling;
        else if (next.dataset?.imageId) {
          markers.push(next);
          next = next.nextSibling;
        } else break;
      }
      visit(markers);
      const image = gallery(images);
      if (image) marker.replaceWith(image);
      else marker.remove();
      for (const child of markers.slice(1)) child.remove();
    }
  }
}

let activeDialog = null;

export function closeImage() { activeDialog?.close(); }

function openImage(images, initial) {
  closeImage();
  const dialog = node("dialog", "image-dialog");
  activeDialog = dialog;
  dialog.setAttribute("aria-label", "画像");
  dialog.setAttribute("closedby", "any");
  const stage = node("div", "image-stage");
  const photo = node("img", "image-full");
  const fallback = node("span", "image-label");
  const toolbar = node("div", "image-toolbar");
  const open = node("a", "", "ファイルを開く");
  open.target = "_blank";
  open.rel = "noopener noreferrer";
  const save = node("a", "", "保存");
  const copy = control("コピー", copyImage);
  copy.disabled = !(navigator.clipboard?.write && window.ClipboardItem);
  const close = control("×", () => dialog.close(), "閉じる");
  close.autofocus = true;
  const prev = control("←", () => move(-1), "前の画像");
  prev.className = "image-previous";
  const next = control("→", () => move(1), "次の画像");
  next.className = "image-next";
  let index = initial;
  let scale = 1;
  let x = 0;
  let y = 0;
  let gesture;
  let dragged = false;
  const touches = new Map();

  function transform() {
    const maximumX = Math.max(0, (photo.offsetWidth * scale - stage.clientWidth) / 2);
    const maximumY = Math.max(0, (photo.offsetHeight * scale - stage.clientHeight) / 2);
    x = Math.min(maximumX, Math.max(-maximumX, x));
    y = Math.min(maximumY, Math.max(-maximumY, y));
    photo.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
  }

  function move(step) {
    const to = index + step;
    if (to < 0 || to >= images.length) return;
    index = to;
    draw();
  }

  function draw() {
    const item = images[index];
    scale = 1;
    x = y = 0;
    transform();
    photo.alt = item.label;
    stage.dataset.state = "loading";
    fallback.hidden = true;
    fallback.textContent = item.name || item.label;
    copy.textContent = "コピー";
    open.href = save.href = originals(item.id);
    save.download = item.name || item.label || "画像";
    photo.src = open.href;
    prev.hidden = index === 0;
    next.hidden = index === images.length - 1;
  }

  function copyImage() {
    const imageUrl = open.href;
    const png = fetch(imageUrl, { cache: "no-store" }).then(async response => {
      if (!response.ok) throw new Error("画像を読み込めません");
      const blob = await response.blob();
      if (blob.type === "image/png") return blob;
      const bitmap = await createImageBitmap(blob);
      const canvas = node("canvas");
      canvas.width = bitmap.width;
      canvas.height = bitmap.height;
      canvas.getContext("2d").drawImage(bitmap, 0, 0);
      bitmap.close();
      return await new Promise((resolve, reject) => canvas.toBlob(value =>
        value ? resolve(value) : reject(new Error("画像をコピーできません"))));
    });
    navigator.clipboard.write([new ClipboardItem({ "image/png": png })]).then(
      () => { copy.textContent = "コピーしました"; },
      () => { copy.textContent = "コピーできませんでした"; },
    );
  }

  const position = event => ({ x: event.clientX, y: event.clientY });
  const distance = ([a, b]) => Math.hypot(a.x - b.x, a.y - b.y);
  stage.addEventListener("pointerdown", event => {
    if (event.pointerType !== "touch") return;
    if (!touches.size) dragged = false;
    touches.set(event.pointerId, position(event));
    if (touches.size === 2) gesture = { scale, distance: distance([...touches.values()]) };
  });
  stage.addEventListener("pointermove", event => {
    const previous = touches.get(event.pointerId);
    if (!previous) return;
    const current = position(event);
    touches.set(event.pointerId, current);
    if (touches.size === 2 && gesture) {
      scale = Math.min(5, Math.max(1, gesture.scale * distance([...touches.values()]) / Math.max(1, gesture.distance)));
      dragged = true;
    } else if (touches.size === 1 && scale > 1) {
      x += current.x - previous.x;
      y += current.y - previous.y;
      dragged = true;
    }
    if (dragged) transform();
  });
  for (const type of ["pointerup", "pointercancel"]) stage.addEventListener(type, event => {
    touches.delete(event.pointerId);
    if (touches.size < 2) gesture = null;
  });
  photo.addEventListener("load", () => { stage.dataset.state = "ready"; });
  photo.addEventListener("error", () => {
    if (!dialog.open) return;
    stage.dataset.state = "failed";
    fallback.hidden = false;
  });
  dialog.addEventListener("click", event => {
    if (event.target === dialog || (event.target === stage && !dragged)) dialog.close();
    dragged = false;
  });
  dialog.addEventListener("keydown", event => {
    if (event.key === "ArrowLeft") move(-1);
    if (event.key === "ArrowRight") move(1);
  });
  dialog.addEventListener("close", () => {
    photo.removeAttribute("src");
    dialog.remove();
    if (activeDialog === dialog) activeDialog = null;
  }, { once: true });
  stage.append(photo, fallback);
  toolbar.append(open, save, copy, close);
  dialog.append(stage, prev, next, toolbar);
  document.body.append(dialog);
  draw();
  dialog.showModal();
}
