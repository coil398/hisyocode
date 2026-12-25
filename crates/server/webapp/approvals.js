import { $, button, element, errorMessage, icon } from "./dom.js";
import { isActive, state } from "./session.js";
import { handleError, rpc } from "./connection.js";
import { sentMessage } from "./outbox.js";
import { act, restartRefresh } from "./route.js";

export function drawApprovals(container, docked = false) {
  const rows = state.detail.approvals;
  const shown = docked ? rows.slice(0, 1) : rows.slice(1);
  if (!shown.length) {
    for (const slot of container.children) {
      if (slot.hidden) continue;
      slot.inert = true;
      slot.hidden = true;
      Promise.allSettled(slot.getAnimations().map(animation => animation.finished)).then(() => slot.remove());
    }
    return;
  }
  container.replaceChildren(...shown.map(approval => approvalSlot(approval, docked ? rows.length - 1 : 0)));
}

function approvalSlot(approval, waiting) {
  const slot = element("div", null, "approval-slot");
  const card = element("div", null, "approval");
  card.dataset.approval = approval.id;
  const label = approval.kind === "input" ? "質問" : "承認";
  const title = element("strong", null, "approval-title");
  title.append(icon("shield-alert"), waiting ? `${label} · あと ${waiting} 件` : label);
  card.append(title);
  if (approval.detail) card.append(element("pre", approval.detail, "approval-detail"));
  const fields = { ...state.target, id: approval.id };
  if (approval.buttons) {
    const actions = element("fieldset", null, "approval-actions");
    for (const [label, allow] of [["拒否", false], ["許可", true]]) {
      actions.append(button(label, () => answerApproval({ ...fields, allow }), allow ? "primary" : "deny"));
    }
    card.append(actions);
  }
  if (approval.questions.length) card.append(questionForm(approval.questions, fields));
  const clip = element("div", null, "disclosure-content");
  clip.append(card);
  slot.append(clip);
  return slot;
}

function questionForm(questions, fields) {
  const form = element("form", null, "form");
  const inputs = questions.map(question => {
    const label = element("label", question.question || question.header);
    const select = question.options.length && !question.is_secret;
    const input = element(select ? "select" : "input");
    let other;
    if (select) {
      input.append(new Option("選ぶ", ""), ...question.options.map(option => new Option(option.label, option.label)));
      if (question.is_other) {
        input.append(new Option("自由に入力", "\u0000other"));
        other = element("input");
        other.setAttribute("aria-label", question.question || question.header);
        other.hidden = true;
        input.addEventListener("change", () => {
          other.hidden = input.value !== "\u0000other";
          other.required = !other.hidden;
        });
      }
      const control = element("span", null, "select-control");
      control.append(input, icon("chevron-down"));
      label.append(control);
    } else {
      input.type = question.is_secret ? "password" : "text";
      label.append(input);
    }
    input.required = true;
    form.append(label);
    if (other) form.append(other);
    return [question.id, input, other];
  });
  form.append(element("button", "回答", "primary"));
  form.addEventListener("submit", event => {
    event.preventDefault();
    const answers = Object.fromEntries(inputs.map(([id, input, other]) =>
      [id, [other && !other.hidden ? other.value : input.value]]));
    answerApproval({ ...fields, answers });
  });
  return form;
}

const answering = new Set();
async function answerApproval(fields) {
  if (answering.has(fields.id)) return;
  answering.add(fields.id);
  const cards = [...document.querySelectorAll(".approval")].filter(card => card.dataset.approval === fields.id);
  cards.forEach(card => { card.inert = true; });
  try {
    await rpc("phone.approve", fields);
    cards.forEach(card => card.remove());
    errorMessage(null);
    restartRefresh();
  } catch (error) {
    handleError(error);
  } finally {
    answering.delete(fields.id);
    cards.forEach(card => { card.inert = false; });
  }
}

export function drawQueue(container, queue) {
  container.replaceChildren(...queue.map(item => {
    if (item.sending) return sentMessage(item.text || `写真 ${item.images} 枚`);
    const card = element("div", null, "queued");
    card.append(element("strong", "キュー"), element("p", item.text || ("写真 " + item.images + " 枚")));
    if (item.error) card.append(element("p", item.error, "status-error"));
    const actions = element("div", null, "queued-actions");
    const send = (label, fields) => button(label, event =>
      act(event.currentTarget, "phone.queueNow", { id: item.id, ...fields }), "quiet");
    if (!isActive(state.detail.thread.status)) actions.append(send("今すぐ送る"));
    else {
      if (state.detail.canSendDuringTurn) actions.append(send("作業中に送る"));
      if (state.detail.canInterrupt) actions.append(send("中断して送る", { interrupt: true }));
    }
    actions.append(button("取り消す", event => act(event.currentTarget, "phone.queueRemove", { id: item.id }), "quiet"));
    card.append(actions);
    return card;
  }));
}
