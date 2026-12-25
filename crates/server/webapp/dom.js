const $ = id => document.getElementById(id);

const show = (id, visible) => {
  const node = $(id);
  if (node.hidden === Boolean(visible)) node.hidden = !visible;
};

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text != null) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function button(text, action, className) {
  const node = element("button", text, className);
  node.type = "button";
  node.addEventListener("click", action);
  return node;
}

function icon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("viewBox", "0 0 24 24");
  const use = document.createElementNS(ns, "use");
  use.setAttribute("href", "#icon-" + name);
  svg.append(use);
  return svg;
}

function iconButton(name, label, action, className = "") {
  const node = button(null, action, `icon-button ${className}`.trim());
  node.title = label;
  node.setAttribute("aria-label", label);
  node.append(icon(name));
  return node;
}

function chevron() {
  const mark = icon("chevron-right");
  mark.classList.add("chevron");
  return mark;
}

function errorMessage(error, id = "error") {
  if (error) {
    $(id).replaceChildren(icon("circle-alert"), element("span", error.message),
      iconButton("x", "閉じる", () => errorMessage(null, id)));
  }
  show(id, Boolean(error));
}

function setText(node, text) {
  if (node.textContent !== text) node.textContent = text;
}

function statusLabel(node, text, active) {
  setText(node, text);
  node.classList.toggle("shimmer", active);
}

function setThreadStatus(node, status, text) {
  let label = node.querySelector(".state-text");
  if (!label) {
    const dot = element("span", null, "state-dot");
    dot.setAttribute("aria-hidden", "true");
    label = element("span", null, "state-text");
    node.append(dot, label);
  }
  setText(label, text);
  if (node.dataset.status !== status) node.dataset.status = status;
}

function renderValue(id, value, render) {
  const serialized = JSON.stringify(value);
  const content = $(id);
  if (content.dataset.content === serialized) return;
  content.dataset.content = serialized;
  render(content);
}

// Keep nodes that stay in place connected, so focus, selection and running animations survive.
function arrange(parent, nodes) {
  const wanted = new Set(nodes);
  for (const node of [...parent.children]) if (!wanted.has(node)) node.remove();
  let cursor = parent.firstElementChild;
  for (const node of nodes) {
    if (node === cursor) cursor = cursor.nextElementSibling;
    else if (node.parentNode === parent && typeof parent.moveBefore === "function") parent.moveBefore(node, cursor);
    else parent.insertBefore(node, cursor);
  }
}

// A compact choice draws its own label, because a native select is as wide as its longest option.
function syncPick(select) {
  setText(select.closest(".pick").querySelector(".pick-value"), select.selectedOptions[0]?.text || "");
}
document.addEventListener("change", event => {
  if (event.target.matches(".pick select")) syncPick(event.target);
});

export {
  $, arrange, button, chevron, element, errorMessage, icon, iconButton, renderValue, setText, setThreadStatus, show, statusLabel, syncPick,
};
