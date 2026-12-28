import { $, button, element, errorMessage, icon, renderValue, show, syncPick } from "./dom.js";
import { modelOptions, plainModel, providerId, providerName, providers, rememberLaunch, savedLaunch, state } from "./session.js";
import { handleError, rpc } from "./connection.js";
import { focusPromptEnd, photosChanged, promptParts, promptText, setPromptText, updateComposer } from "./composer.js";
import { followTranscript } from "./conversation.js";
import { threadHash } from "./list.js";
import { openThread } from "./route.js";

export const turnOptions = new Map();
const searchFrom = 12;
let picker = null;

const sameModel = (row, id) => Boolean(id) && (row.id === id || plainModel(row.id) === plainModel(id));
const currentModel = () => picker.models.find(row => row.id === picker.model) ||
  (!picker.project && picker.models.find(row => sameModel(row, state.detail?.model))) ||
  picker.models.find(row => row.isDefault);
const effortName = (model, effort) => model?.effortLabels?.[effort] || effort;

const optionNames = { context: "コンテキスト", thinking: "思考" };
const choiceNames = { true: "オン", false: "オフ" };
const optionValue = option => option.choices.some(choice => choice.value === picker.options[option.id])
  ? picker.options[option.id] : option.default;

// Every setting goes into the id, so the agent runs what the sheet shows.
function chosenModel() {
  const row = picker.model && currentModel();
  if (!row?.options?.length) return picker.model;
  const pairs = row.options.filter(option => optionValue(option) !== undefined)
    .map(option => `${option.id}=${optionValue(option)}`);
  return `${plainModel(row.id)}[${pairs.join(",")}]`;
}

function choose({ model = picker.model, effort = "", options = model === picker.model ? picker.options : {} }) {
  picker.model = model;
  picker.options = options;
  picker.effort = currentModel()?.efforts?.includes(effort) ? effort : "";
  picker.edited = true;
  drawModels();
  if (picker.project) return;
  const row = picker.models.find(row => row.id === model);
  turnOptions.set(picker.route, {
    model: chosenModel() || undefined, effort: picker.effort || undefined,
    label: row ? [row.name || row.id, effortName(row, picker.effort)].filter(Boolean).join(" · ") : "",
  });
  updateComposer();
}

function radio(label, checked, action, className) {
  const option = button(null, action, className);
  option.setAttribute("role", "radio");
  option.setAttribute("aria-checked", String(checked));
  option.append(element("span", label));
  return option;
}

// Choosing closes the sheet once nothing is left to pick for the model.
function modelChoice(row) {
  const checked = row.id === picker.model;
  const choice = element("div", null, "model-choice");
  const option = radio(row.name || row.id, checked, () => {
    choose({ model: row.id });
    if (currentModel()?.efforts?.length || currentModel()?.options?.length) $("model-list").querySelector(".efforts")?.scrollIntoView({ block: "nearest" });
    else $("launch-model").close();
  }, "row");
  option.dataset.model = row.id;
  option.append(icon("check"));
  choice.append(option);
  const model = checked && currentModel();
  if (model?.efforts?.length) {
    const efforts = element("div", null, "efforts");
    efforts.setAttribute("role", "radiogroup");
    efforts.setAttribute("aria-label", "思考量");
    efforts.append(...["", ...model.efforts].map(effort => {
      const option = radio(effort ? effortName(model, effort) : "既定", effort === picker.effort, () => {
        choose({ effort });
        if (!model.options?.length) $("launch-model").close();
      }, "pill");
      option.dataset.effort = effort;
      return option;
    }));
    choice.append(efforts);
  }
  for (const option of model?.options || []) {
    const name = optionNames[option.id] || option.name;
    const group = element("div", null, "efforts");
    group.setAttribute("role", "radiogroup");
    group.setAttribute("aria-label", name);
    group.append(element("span", name, "muted option-name"), ...option.choices.map(({ value, name }) => {
      const pill = radio(choiceNames[value] || name, value === optionValue(option), () =>
        choose({ model: model.id, effort: picker.effort, options: { ...picker.options, [option.id]: value } }), "pill");
      pill.dataset.option = `${option.id}=${value}`;
      return pill;
    }));
    choice.append(group);
  }
  return choice;
}

function drawModels() {
  const query = $("model-search").value.trim().toLowerCase();
  const rows = [{ id: "", name: "既定" }, ...picker.models]
    .filter(row => !query || [row.name, row.id].some(text => text?.toLowerCase().includes(query)));
  const loading = !picker.catalog && picker.provider !== "sakana";
  show("model-search-bar", picker.models.length >= searchFrom);
  renderValue("model-list", [rows, picker.model, picker.effort, picker.options, loading, currentModel()], list => {
    const focused = list.contains(document.activeElement) && document.activeElement.dataset;
    list.replaceChildren(...rows.map(modelChoice),
      ...(loading ? [element("p", "読み込み中", "loading muted shimmer")] : []));
    if (focused) [...list.querySelectorAll("button")].find(node =>
      node.dataset.model === focused.model && node.dataset.effort === focused.effort &&
      node.dataset.option === focused.option)?.focus({ preventScroll: true });
  });
  renderValue("provider-options", [picker.agents.map(row => row.id), picker.provider], options => {
    options.replaceChildren(...picker.agents.map(({ id }) => {
      const option = radio(providerName(id), id === picker.provider, () => selectProvider(id), "pill");
      option.dataset.provider = id;
      if (Object.hasOwn(providers, id)) option.prepend(icon("provider-" + id));
      return option;
    }));
    options.querySelector("[aria-checked=true]")?.scrollIntoView({ block: "nearest", inline: "nearest" });
  });
  show("provider-options", picker.agents.length > 0);
  drawLaunchModel();
}

function drawLaunchModel() {
  if (!picker.project) return;
  const { provider } = picker;
  const model = currentModel();
  const effort = picker.effort || model?.defaultEffort;
  const label = model?.name || model?.id || providers[provider] || "";
  const control = $("launch-model-button");
  const value = element("span", null, "row-value");
  value.append(element("span", label));
  const level = model?.efforts?.indexOf(effort) ?? -1;
  if (level >= 0) {
    const bars = element("span", null, "effort-bars");
    bars.setAttribute("aria-hidden", "true");
    for (const [index] of model.efforts.entries()) {
      const bar = element("i");
      bar.toggleAttribute("data-filled", index <= level);
      bar.style.setProperty("--bar-step", String(index + 1));
      bars.append(bar);
    }
    value.append(bars);
  }
  control.replaceChildren(icon(Object.hasOwn(providers, provider) ? "provider-" + provider : "message-square"),
    element("span", "モデル"), value, icon("chevron-right"));
  control.title = ["モデル", label, effort && effortName(model, effort)].filter(Boolean).join(" · ");
  control.setAttribute("aria-label", control.title);
}

function selectProvider(id) {
  picker.provider = id;
  picker.edited = false;
  $("model-search").value = "";
  fillModels();
  fillLaunchOptions();
}

function fillLaunchOptions() {
  const agent = picker.agents.find(row => row.id === picker.provider);
  const saved = picker.source ? null : savedLaunch().agents?.[agent?.id];
  const accounts = agent?.accounts || [];
  $("account").replaceChildren(new Option("既定", ""), ...accounts.map(name => new Option(name, name)));
  if (agent?.id === "claude") {
    $("account").prepend(new Option("前回の選択（" + (agent.lastAccount || "既定") + "）", "@last"));
    $("account").value = "@last";
  } else if (accounts.includes(agent?.defaults?.account)) $("account").value = agent.defaults.account;
  syncPick($("account"));
  show("account-label", accounts.length > 0);
  const modes = agent?.permissions || [];
  $("permission").replaceChildren(...modes.map(mode =>
    new Option(agent?.permissionLabels?.[mode] || mode, mode)));
  const permissionMode = [picker.source?.permissionMode, picker.source ? undefined : agent?.lastPermission,
    saved?.permissionMode, agent?.defaultPermission].find(mode => modes.includes(mode));
  if (permissionMode !== undefined) $("permission").value = permissionMode;
  syncPick($("permission"));
  show("permission-label", modes.length > 0);
  show("initial-photo-button", Boolean(agent?.images));
  if (!agent?.images) {
    $("initial-photos").value = "";
    photosChanged("initial-photos", "initial-photo-button");
  }
}

function fillModels(model, effort) {
  const { provider } = picker;
  const { location } = picker.project || picker.thread;
  picker.models = provider === "sakana" ? [] : picker.catalog?.entries.find(row =>
    providerId(row.provider) === providerId(provider) && row.location.type === location.type &&
    row.location.distro === location.distro)?.models || [];
  if (provider === "sakana") model = effort = "";
  if (model && !picker.models.some(row => sameModel(row, model))) {
    picker.models = [...picker.models, { id: model, name: model, efforts: effort ? [effort] : [] }];
  }
  if (picker.project) {
    const agent = picker.agents.find(row => row.id === provider);
    const saved = picker.source ? null : savedLaunch().agents?.[provider];
    const recent = picker.source ? null : agent?.recent;
    model ??= saved?.model ?? recent?.model ?? agent?.defaults?.model;
    effort ??= saved?.effort ?? recent?.effort ?? agent?.defaults?.effort;
  }
  picker.model = picker.models.find(row => sameModel(row, model))?.id || "";
  picker.options = picker.model ? modelOptions(model) : {};
  picker.effort = currentModel()?.efforts?.includes(effort) ? effort : "";
  drawModels();
}

function startPicker(fields) {
  picker = {
    provider: "", model: "", effort: "", options: {}, edited: false, catalog: null, models: [], agents: [],
    route: state.route, thread: state.detail?.thread, ...fields,
  };
  $("model-search").value = "";
  errorMessage(null, "launch-model-error");
  return picker;
}

// Discovery may answer while provider model lists are still loading.
async function loadModels(current, isOpen, initial) {
  for (let attempt = 0; attempt < 12 && isOpen(); attempt++) {
    const catalog = await rpc("agent.models", current.catalog ? { after: current.catalog.revision } : {});
    if (!isOpen()) return;
    if (!current.starting && (catalog || !current.catalog)) {
      const { model, effort } = current.edited ? { model: chosenModel(), effort: current.effort } : initial;
      current.catalog = catalog || { entries: [], refreshing: true };
      fillModels(model, effort);
    }
    if (current.catalog?.refreshing === false) return;
    await new Promise(resolve => setTimeout(resolve, 1000));
  }
}

async function openTurnModel() {
  if (!state.online || $("launch-model").open || !state.detail) return;
  const current = startPicker({ project: null, provider: state.detail.thread.provider });
  const chosen = turnOptions.get(current.route) || {};
  show("account-label", false);
  fillModels(chosen.model || "", chosen.effort || "");
  $("launch-model").showModal();
  const isOpen = () => picker === current && $("launch-model").open;
  try {
    await loadModels(current, isOpen, { model: chosen.model || "", effort: chosen.effort || "" });
  } catch (error) {
    if (isOpen()) handleError(error, "launch-model-error");
  }
}

// A project starts with its coordinator until someone picks a regular thread.
function startsCoordinator({ projectLaunch }) {
  return Boolean(projectLaunch?.needsCoordinator) && $("role").value === "coordinator";
}

function drawLaunchRole() {
  const launch = picker.projectLaunch;
  $("model-title").textContent = !launch ? "新規スレッド" :
    startsCoordinator(picker) ? `${launch.name}・調整役` : `${launch.name} · 新規スレッド`;
}

export async function openLaunch({ source = null, spawnQuote = null, preferred = null, projectLaunch = null } = {}) {
  if (!state.online || $("model").open) return;
  const projects = preferred && (preferred.repository || projectLaunch) ? [preferred] : state.sidebar.projects;
  const project = source && projects.find(row => row.cwd === source.thread.cwd &&
    JSON.stringify(row.location) === JSON.stringify(source.thread.location)) || preferred || projects[0];
  if (!project) return;
  const current = startPicker({ project, projects, source, spawnQuote, projectLaunch, starting: false });
  $("role").value = "coordinator";
  syncPick($("role"));
  show("role-label", Boolean(projectLaunch?.needsCoordinator));
  drawLaunchRole();
  const action = source ? "開く" : "送信";
  $("model-submit").setAttribute("aria-label", action);
  $("model-submit").title = action;
  $("model-submit").disabled = true;
  setPromptText($("initial-prompt"), spawnQuote || "");
  $("initial-photos").value = "";
  photosChanged("initial-photos", "initial-photo-button");
  updateLaunchDraft();
  $("project").replaceChildren(...projects.map(row =>
    new Option(row.repository ? `${row.name} · ${row.repository}` : row.name, row.id)));
  $("project").value = project.id;
  syncPick($("project"));
  for (const id of ["account-label", "permission-label", "initial-photo-button"]) show(id, false);
  errorMessage(null, "model-error");
  drawModels();
  $("model").showModal();
  const isOpen = () => picker === current && $("model").open;
  try {
    $("project").disabled = true;
    try {
      current.agents = await rpc("phone.options", { cwd: project.cwd, location: project.location });
    } finally {
      if (isOpen()) $("project").disabled = false;
    }
    if (!isOpen()) return;
    if (!current.agents.length) throw new Error("使えるエージェントがありません");
    const installed = id => current.agents.some(row => row.id === id);
    current.provider = [source?.thread.provider, !source && savedLaunch().provider,
      current.agents.find(row => row.recent)?.id, current.agents[0].id].find(installed);
    fillLaunchOptions();
    drawModels();
    $("model-submit").disabled = false;
    await loadModels(current, isOpen, source || {});
  } catch (error) {
    if (isOpen()) handleError(error, "model-error");
  }
}

async function changeProject() {
  const current = picker;
  const project = current.projects.find(row => row.id === $("project").value);
  current.project = project;
  current.edited = false;
  $("model-submit").disabled = true;
  try {
    const agents = await rpc("phone.options", { cwd: project.cwd, location: project.location });
    if (picker !== current || current.project !== project || !$("model").open) return;
    current.agents = agents;
    if (!agents.some(row => row.id === current.provider)) current.provider = agents[0]?.id || "";
    fillModels();
    fillLaunchOptions();
    $("model-submit").disabled = agents.length === 0;
    errorMessage(agents.length ? null : new Error("使えるエージェントがありません"), "model-error");
  } catch (error) {
    if (picker === current && current.project === project) handleError(error, "model-error");
  }
}

async function startThread(event) {
  event.preventDefault();
  if (!state.online || picker.starting) return;
  const current = picker;
  const { project, route } = current;
  const text = promptText($("initial-prompt"));
  const photos = $("initial-photos").files;
  if (!current.spawnQuote && !text.trim() && !photos.length) return;
  const fields = {
    ...(current.model && { model: chosenModel() }), ...(current.effort && { effort: current.effort }),
    provider: current.provider, cwd: project.cwd, location: project.location,
    repository: project.repository,
    ...(current.projectLaunch && { project: current.projectLaunch.id, coordinator: startsCoordinator(current) }),
    permissionMode: $("permission").value || "Supervised", accountProfile: $("account").value || null,
  };
  if (fields.provider === "claude") {
    if (fields.accountProfile === "@last") delete fields.accountProfile;
    else fields.rememberAccount = true;
  }
  current.starting = true;
  $("model-submit").disabled = true;
  try {
    const parts = current.spawnQuote ? [] : await promptParts(text, Array.from(photos));
    const started = await rpc("phone.start", { ...fields, parts });
    rememberLaunch({ ...fields, permissionMode: $("permission").value });
    if (state.route !== route) return;
    openThread(threadHash({ key: "", threadId: started.threadId }));
    if (current.spawnQuote) {
      state.drafts.set(location.hash, text + "\n\n");
      setPromptText($("prompt"), text + "\n\n");
      followTranscript();
      updateComposer();
      focusPromptEnd($("prompt"));
    }
    if (started.sendError) {
      setPromptText($("prompt"), text);
      $("photos").files = photos;
      photosChanged();
      errorMessage(new Error(started.sendError));
    }
  } catch (error) {
    handleError(error, "model-error");
  } finally {
    current.starting = false;
    if (picker === current) $("model-submit").disabled = false;
  }
}

export function updateLaunchDraft() {
  $("model-composer").classList.toggle("has-draft",
    Boolean(promptText($("initial-prompt")).trim() || $("initial-photos").files.length));
}

$("model-form").addEventListener("submit", startThread);
$("choose-model").addEventListener("click", openTurnModel);
$("new-thread").addEventListener("click", () => openLaunch());
$("empty-new-thread").addEventListener("click", () => openLaunch());
$("launch-model-button").addEventListener("click", () => $("launch-model").showModal());
$("model").addEventListener("close", () => { if (!$("model").open) $("launch-model").close(); });
$("project").addEventListener("change", changeProject);
$("role").addEventListener("change", drawLaunchRole);
$("model-search").addEventListener("input", drawModels);
