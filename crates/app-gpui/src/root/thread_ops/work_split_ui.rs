use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{theme, ui};
use gpui::{AnyElement, ElementId, Pixels};

use hisyocode_core::{
    agent::{
        delegate::{self, saved_first_reply, FirstReplyResult, RemoteDelegation},
        AgentEvent, ItemKind, ThreadEvent,
    },
    project::work_split::{self, Assignment, Plan, Proposal, State, Step, UuidString},
};

use super::fanout_ui::Destination;
use super::text_input::{input_field, InputField};
use super::*;

mod view;

const SAVE_FAILED: &str = "作業分割を保存できませんでした";
const LAUNCH_FAILED: &str = "担当を起動できませんでした";
const LAUNCH_LOST: &str = "担当の起動を確認できませんでした";
const RESULT_MISSING: &str = "担当の結果を取得できませんでした";
const PARENT_REQUIRED: &str = "作業を分ける親スレッドを選んでください";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::root) struct Ticket(UuidString, usize, Option<UuidString>);

impl Ticket {
    fn for_step(plan: &Plan, index: usize) -> Self {
        Self(plan.id.clone(), index, plan.steps[index].attempt.clone())
    }

    fn current<'a>(&self, plan: &'a mut Plan) -> Option<&'a mut Step> {
        plan.steps
            .get_mut(self.1)
            .filter(|step| step.attempt == self.2)
    }

    pub(in crate::root) fn attempt(&self) -> Option<&UuidString> {
        self.2.as_ref()
    }
}

#[derive(Default)]
pub(in crate::root) struct WorkSplits {
    plans: BTreeMap<UuidString, Plan>,
    pub(in crate::root) editor: Option<Editor>,
    launching: BTreeMap<Ticket, work_split::LaunchLease>,
    local_children: BTreeMap<Ticket, work_split::LaunchLease>,
    watching: BTreeSet<Ticket>,
    editor_revision: u64,
    last_poll: Option<Instant>,
    scanning: bool,
    revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Field {
    Request,
    Instructions,
    Title(usize),
    Task(usize),
    Order(usize),
    Model(usize),
    Folder(usize),
}

impl Field {
    pub(in crate::root) fn history_kind(self) -> Self {
        match self {
            Self::Title(_) => Self::Title(0),
            Self::Task(_) => Self::Task(0),
            Self::Order(_) => Self::Order(0),
            Self::Model(_) => Self::Model(0),
            Self::Folder(_) => Self::Folder(0),
            field => field,
        }
    }

    pub(in crate::root) fn multiline(self) -> bool {
        matches!(self, Self::Request | Self::Instructions | Self::Task(_))
    }
}

pub(in crate::root) struct Editor {
    plan: Plan,
    saved: Option<Plan>,
    revision: u64,
    orders: Vec<String>,
    pub(in crate::root) field: Field,
    proposal: bool,
    error: Option<String>,
    parent_destination: Destination,
    parent_provider: String,
}

impl Editor {
    fn new(plan: Plan, parent_destination: Destination, parent_provider: String) -> Self {
        let orders = plan
            .steps
            .iter()
            .map(|step| step.assignment.order.to_string())
            .collect();
        Self {
            plan,
            saved: None,
            revision: 0,
            orders,
            field: Field::Request,
            proposal: false,
            error: None,
            parent_destination,
            parent_provider,
        }
    }

    pub(in crate::root) fn text(&self, field: Field) -> &str {
        let item = |i: usize| &self.plan.steps[i].assignment;
        match field {
            Field::Request => &self.plan.request,
            Field::Instructions => &self.plan.instructions,
            Field::Title(i) => &item(i).title,
            Field::Task(i) => &item(i).task,
            Field::Order(i) => &self.orders[i],
            Field::Model(i) => item(i).model.as_deref().unwrap_or(""),
            Field::Folder(i) => item(i).folder.as_deref().unwrap_or(""),
        }
    }

    pub(in crate::root) fn editable(&self) -> bool {
        !self.proposal
    }

    pub(in crate::root) fn history_scope(&self, field: Field) -> String {
        let index = match field {
            Field::Request | Field::Instructions => None,
            Field::Title(i)
            | Field::Task(i)
            | Field::Order(i)
            | Field::Model(i)
            | Field::Folder(i) => Some(i),
        };
        index.map_or_else(
            || self.plan.id.to_string(),
            |i| format!("{}/{}", self.plan.id, self.plan.steps[i].id),
        )
    }

    fn finish_proposal(&mut self, revision: u64, result: Result<Proposal, String>) -> bool {
        if self.revision != revision || !self.proposal {
            return false;
        }
        self.proposal = false;
        match result {
            Ok(proposal) => self.apply_proposal(proposal),
            Err(error) => self.error = Some(error),
        }
        true
    }

    pub(in crate::root) fn set_text(&mut self, field: Field, text: String) {
        if self.proposal {
            return;
        }
        let optional = |text: String| (!text.is_empty()).then_some(text);
        match field {
            Field::Request => self.plan.request = text,
            Field::Instructions => self.plan.instructions = text,
            Field::Title(i) => self.plan.steps[i].assignment.title = text,
            Field::Task(i) => self.plan.steps[i].assignment.task = text,
            Field::Order(i) => self.orders[i] = text,
            Field::Model(i) => self.plan.steps[i].assignment.model = optional(text),
            Field::Folder(i) => self.plan.steps[i].assignment.folder = optional(text),
        }
    }

    fn add_step(&mut self) {
        self.orders.push("1".into());
        self.plan.steps.push(Step::new(Assignment {
            title: String::new(),
            task: String::new(),
            provider: ProviderId(self.parent_provider.clone()),
            model: None,
            remote: self.parent_destination.remote.clone(),
            folder: None,
            order: 1,
        }));
        self.field = Field::Title(self.plan.steps.len() - 1);
    }

    fn apply_proposal(&mut self, proposal: Proposal) {
        self.plan.instructions = proposal.instructions;
        self.orders = proposal
            .steps
            .iter()
            .map(|item| item.order.to_string())
            .collect();
        self.plan.steps = proposal
            .steps
            .into_iter()
            .map(|mut item| {
                item.remote.clone_from(&self.parent_destination.remote);
                Step::new(item)
            })
            .collect();
        self.field = Field::Instructions;
    }
}

fn child_identity(key: &ThreadKey) -> Option<(Option<String>, ThreadId)> {
    let (remote, thread) = if let Some(key) = key.0.strip_prefix('@') {
        let (remote, thread) = key.rsplit_once(':')?;
        (Some(remote.to_owned()), thread)
    } else {
        (None, key.0.split_once('/')?.1)
    };
    Some((remote, ThreadId(thread.to_owned())))
}

fn result_state(reply: FirstReplyResult) -> (State, Option<String>) {
    match reply {
        FirstReplyResult::Completed(text) => (State::Done, Some(text.trim().to_owned())),
        FirstReplyResult::Failed(error) => (State::Failed, Some(error)),
        FirstReplyResult::Interrupted => (State::Stopped, None),
        FirstReplyResult::Exited(code) => (
            State::Failed,
            Some(code.map_or_else(
                || RESULT_MISSING.into(),
                |code| format!("{RESULT_MISSING} ({code})"),
            )),
        ),
    }
}

enum Recovery {
    Deferred,
    Missing,
    Found(RemoteDelegation, BTreeMap<String, String>),
}

fn save_error(id: &UuidString, error: String) -> String {
    hisyocode_core::dlog::kv(
        "work_split.save",
        &[("id", &id.to_string()), ("error", &error)],
    );
    SAVE_FAILED.into()
}

fn launch_marker(attempt: &UuidString) -> String {
    format!("[split:{attempt}]")
}

fn first_prompt_matches(events: &[ThreadEvent], marker: &str) -> bool {
    events
        .iter()
        .find_map(|entry| match &entry.event {
            AgentEvent::Item {
                kind: ItemKind::UserMessage,
                text,
                ..
            } if !text.trim().is_empty() => Some(text),
            _ => None,
        })
        .is_some_and(|text| text.starts_with(marker))
}

impl RootView {
    pub(in crate::root) fn open_work_split(&mut self, id: Option<UuidString>) -> Result<(), String> {
        let parent = self
            .displayed_key()
            .filter(|_| !self.displaying_hermes())
            .ok_or(PARENT_REQUIRED)?;
        let (destination, provider) = self.work_split_destination(&parent)?;
        let saved = match id {
            Some(id) => Some(
                self.work_splits
                    .plans
                    .get(&id)
                    .filter(|plan| !plan.started)
                    .cloned()
                    .ok_or(SAVE_FAILED)?,
            ),
            None => None,
        };
        let plan = saved.clone().unwrap_or_else(|| {
            Plan::new(
                parent,
                self.delegation_composer_draft(),
                Proposal::default(),
            )
        });
        let mut editor = Editor::new(plan, destination, provider);
        editor.saved = saved;
        self.work_splits.editor_revision += 1;
        editor.revision = self.work_splits.editor_revision;
        self.reset_work_split_input();
        if editor.plan.steps.is_empty() {
            editor.add_step();
            editor.field = Field::Request;
        }
        self.work_splits.editor = Some(editor);
        Ok(())
    }

    pub(in crate::root) fn close_work_split(&mut self) {
        self.reset_work_split_input();
        self.work_splits.editor = None;
        self.focus_composer();
    }

    fn propose_work_split(&mut self) -> Result<(), String> {
        let Some(editor) = self.work_splits.editor.as_ref() else {
            return Ok(());
        };
        if !editor.editable() {
            return Ok(());
        }
        let mut providers = self.fanout_providers(&editor.parent_destination);
        if !providers.contains(&editor.parent_provider) {
            providers.insert(0, editor.parent_provider.clone());
        }
        let editor = self.work_splits.editor.as_mut().unwrap();
        if editor.plan.request.trim().is_empty() {
            return Err(work_split::INVALID.into());
        }
        self.work_splits.editor_revision += 1;
        let revision = self.work_splits.editor_revision;
        editor.revision = revision;
        editor.proposal = true;
        editor.error = None;
        let request = editor.plan.request.clone();
        self.reset_work_split_input();
        let lang = self.fill.prefs.language;
        self.background_transfer(
            "work_split.propose",
            move || hisyocode_core::secretary::propose_work_split(&request, &providers, lang),
            move |root, result| {
                if root
                    .work_splits
                    .editor
                    .as_mut()
                    .is_some_and(|editor| editor.finish_proposal(revision, result))
                {
                    root.reset_work_split_input();
                }
                Ok(())
            },
        )
    }

    fn confirm_work_split(&mut self, start: bool) -> Result<(), String> {
        let Some(editor) = self.work_splits.editor.as_ref() else {
            return Ok(());
        };
        let mut plan = editor.plan.clone();
        for (step, order) in plan.steps.iter_mut().zip(&editor.orders) {
            step.assignment.order = order.trim().parse().unwrap_or(0);
            for value in [&mut step.assignment.model, &mut step.assignment.folder] {
                *value = value.take().and_then(|text| {
                    let text = text.trim();
                    (!text.is_empty()).then(|| text.to_owned())
                });
            }
        }
        if start {
            plan.start()?;
        }
        let id = plan.id.clone();
        if let Some(expected) = editor.saved.clone() {
            self.change_work_split(&id, |saved| {
                if *saved != expected {
                    return Err("Work split draft changed on disk".into());
                }
                *saved = plan;
                Ok(())
            })?;
        } else {
            work_split::save(&self.worktree_home(), &plan)
                .map_err(|error| save_error(&id, error))?;
            self.work_splits.plans.insert(id.clone(), plan);
            self.work_splits.revision = self.work_splits.revision.wrapping_add(1);
        }
        self.close_work_split();
        if start {
            self.advance_work_split(&id)?;
        }
        Ok(())
    }

    fn change_work_split<T>(
        &mut self,
        id: &UuidString,
        change: impl FnOnce(&mut Plan) -> Result<T, String>,
    ) -> Result<T, String> {
        let (plan, value) = work_split::update(&self.worktree_home(), id, change)
            .map_err(|error| save_error(id, error))?;
        self.work_splits.plans.insert(id.clone(), plan);
        self.work_splits.revision = self.work_splits.revision.wrapping_add(1);
        Ok(value)
    }

    fn advance_work_split(&mut self, id: &UuidString) -> Result<(), String> {
        let home = self.worktree_home();
        let ready = self.change_work_split(id, |plan| {
            plan.ready()
                .into_iter()
                .map(|index| {
                    let lease = plan.steps[index].claim(&home)?;
                    Ok((Ticket::for_step(plan, index), lease))
                })
                .collect::<Result<Vec<_>, String>>()
        })?;
        let plan = self.work_splits.plans[id].clone();
        let mut error = Ok(());
        for (ticket, lease) in ready {
            let index = ticket.1;
            self.work_splits.launching.insert(ticket.clone(), lease);
            let prompt = format!(
                "{} {}\n\n{}",
                launch_marker(ticket.attempt().expect("claimed launch")),
                plan.steps[index].assignment.title,
                plan.prompt(index, self.fill.prefs.language),
            );
            if let Err(reason) = self.launch_work_split_step(
                &plan.parent,
                ticket.clone(),
                plan.steps[index].assignment.clone(),
                prompt,
            ) {
                error = self
                    .finish_work_split_launch(ticket, Err(reason))
                    .and(error);
            }
        }
        error
    }

    pub(in crate::root) fn work_split_launch_uncertain(&mut self, ticket: &Ticket) {
        self.work_splits.launching.remove(ticket);
    }

    pub(in crate::root) fn finish_work_split_launch(
        &mut self,
        ticket: Ticket,
        result: Result<ThreadKey, String>,
    ) -> Result<(), String> {
        let lease = self.work_splits.launching.remove(&ticket);
        let (attached_local, stop_child) = self.change_work_split(&ticket.0, |plan| {
            let Some(step) = ticket
                .current(plan)
                .filter(|step| step.state.active() && step.child.is_none())
            else {
                return Ok((false, None));
            };
            let mut stop_child = None;
            match result {
                Ok(child) => {
                    if step.state == State::Stopping {
                        stop_child = child_identity(&child);
                    }
                    step.child = Some(child);
                }
                Err(_) if step.state == State::Stopping => step.state = State::Stopped,
                Err(error) => {
                    step.state = State::Failed;
                    step.result = Some(format!("{LAUNCH_FAILED} ({error})"));
                }
            }
            Ok((
                step.child.is_some() && step.assignment.remote.is_none(),
                stop_child,
            ))
        })?;
        if let Some(lease) = lease.filter(|_| attached_local) {
            self.work_splits
                .local_children
                .insert(ticket.clone(), lease);
        }
        if let Some((remote, thread)) = stop_child {
            self.stop_launched_child(
                remote,
                thread,
                self.work_splits.plans[&ticket.0].parent.clone(),
            );
        }
        Ok(())
    }

    fn retry_work_split_step(&mut self, ticket: Ticket) -> Result<(), String> {
        self.change_work_split(&ticket.0, |plan| {
            if ticket.current(plan).is_some() {
                plan.retry(ticket.1);
            }
            Ok(())
        })?;
        self.advance_work_split(&ticket.0)
    }

    fn open_work_split_child(&mut self, key: &ThreadKey) {
        if let Some((remote, thread)) = child_identity(key) {
            if let Some(remote) = remote {
                self.select_remote(remote, thread);
            } else {
                let key = self.local_delegation_key(key, &thread);
                self.select_key(&key);
            }
        }
    }

    fn stop_work_split(&mut self, id: &UuidString) -> Result<(), String> {
        self.change_work_split(id, |plan| {
            if plan.started {
                plan.stop();
            }
            Ok(())
        })?;
        let plan = &self.work_splits.plans[id];
        let parent = plan.parent.clone();
        let children: Vec<_> = plan
            .steps
            .iter()
            .filter(|step| step.state == State::Stopping)
            .filter_map(|step| child_identity(step.child.as_ref()?))
            .collect();
        for (remote, thread) in children {
            // The desktop owning a local child receives the persisted request on its next scan.
            if remote.is_some()
                || self.live.thread_info(&thread.0).is_some()
                || self
                    .live
                    .supervisor_handle()
                    .is_some_and(|supervisor| supervisor.status(&thread).is_some())
            {
                self.stop_launched_child(remote, thread, parent.clone());
            }
        }
        Ok(())
    }

    pub(in crate::root) fn stop_work_splits_for_parent(&mut self, parent: &ThreadKey) -> Result<(), String> {
        let active: Vec<_> = self
            .work_splits
            .plans
            .values()
            .filter(|plan| {
                &plan.parent == parent
                    && plan.started
                    && plan
                        .steps
                        .iter()
                        .any(|step| step.state.active() || step.state == State::Waiting)
            })
            .map(|plan| plan.id.clone())
            .collect();
        let mut result = Ok(());
        for id in active {
            result = self.stop_work_split(&id).and(result);
        }
        result
    }

    pub(in crate::root) fn mark_work_split_child_stopping(
        &mut self,
        remote: Option<&str>,
        thread: &ThreadId,
    ) {
        let tickets: Vec<_> = self
            .work_splits
            .plans
            .values()
            .flat_map(|plan| {
                plan.steps
                    .iter()
                    .enumerate()
                    .filter_map(move |(index, step)| {
                        let (pc, child) = child_identity(step.child.as_ref()?)?;
                        (pc.as_deref() == remote && &child == thread && step.state.active())
                            .then(|| Ticket::for_step(plan, index))
                    })
            })
            .collect();
        for ticket in tickets {
            self.update_work_split_step(&ticket, State::Stopping, None);
        }
    }

    fn settled_work_split_ids(&self) -> BTreeSet<UuidString> {
        self.work_splits
            .plans
            .iter()
            .filter(|(_, plan)| plan.settled())
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn apply_loaded_work_splits(&mut self, plans: Vec<Plan>, revision: u64) -> bool {
        let mut changed = false;
        let same_revision = self.work_splits.revision == revision;
        for plan in plans {
            let exists = self.work_splits.plans.contains_key(&plan.id);
            if !exists || (same_revision && self.work_splits.plans.get(&plan.id) != Some(&plan)) {
                self.work_splits.plans.insert(plan.id.clone(), plan);
                changed = true;
            }
        }
        changed
    }

    fn step_work_splits(&mut self) -> bool {
        let mut changed = false;
        self.work_splits.local_children.retain(|ticket, _| {
            self.work_splits
                .plans
                .get(&ticket.0)
                .and_then(|plan| plan.steps.get(ticket.1))
                .is_some_and(|step| step.attempt == ticket.2 && step.state.active())
        });
        let mut active = Vec::new();
        let mut runnable = Vec::new();
        for plan in self.work_splits.plans.values() {
            if !plan.started {
                continue;
            }
            if !plan.ready().is_empty() {
                runnable.push((plan.id.clone(), plan.parent.clone()));
            }
            for (index, step) in plan
                .steps
                .iter()
                .enumerate()
                .filter(|(_, step)| step.state.active())
            {
                let ticket = Ticket::for_step(plan, index);
                if !self.work_splits.launching.contains_key(&ticket)
                    && !self.work_splits.watching.contains(&ticket)
                {
                    active.push((ticket, step.child.clone()));
                }
            }
        }
        for (ticket, key) in active {
            changed |= self.observe_work_split_step(ticket, key);
        }
        for (id, parent) in runnable {
            // At startup the thread list is populated asynchronously.
            if self.sidebar_session(&parent).is_none() {
                continue;
            }
            if let Err(error) = self.advance_work_split(&id) {
                let _ = self.thread_failed(Some(parent), error);
            }
            changed = true;
        }
        changed
    }

    pub(in crate::root) fn drive_work_splits_background(&mut self, cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        if self
            .work_splits
            .last_poll
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return false;
        }
        self.work_splits.last_poll = Some(now);
        if !self.work_splits.scanning {
            self.work_splits.scanning = true;
            let home = self.worktree_home();
            let known = self.settled_work_split_ids();
            let revision = self.work_splits.revision;
            cx.spawn(async move |this, cx| {
                let scanned = cx
                    .background_executor()
                    .spawn(async move { work_split::load_new(&home, |id| known.contains(id)) })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    root.work_splits.scanning = false;
                    let mut changed = false;
                    match scanned {
                        Ok(plans) => changed |= root.apply_loaded_work_splits(plans, revision),
                        Err(error) => hisyocode_core::dlog::err("work_split.scan", &error),
                    }
                    changed |= root.step_work_splits();
                    if changed {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.step_work_splits()
    }

    #[cfg(test)]
    pub(in crate::root) fn drive_work_splits(&mut self) -> bool {
        let now = Instant::now();
        if self
            .work_splits
            .last_poll
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return false;
        }
        self.work_splits.last_poll = Some(now);
        let home = self.worktree_home();
        let known = self.settled_work_split_ids();
        let revision = self.work_splits.revision;
        let mut changed = false;
        match work_split::load_new(&home, |id| known.contains(id)) {
            Ok(plans) => changed |= self.apply_loaded_work_splits(plans, revision),
            Err(error) => hisyocode_core::dlog::err("work_split.scan", &error),
        }
        changed | self.step_work_splits()
    }

    fn observe_work_split_step(&mut self, ticket: Ticket, key: Option<ThreadKey>) -> bool {
        let Some(key) = key else {
            return self.recover_work_split_child(ticket);
        };
        let Some((remote_id, thread)) = child_identity(&key) else {
            return self.update_work_split_step(
                &ticket,
                State::Failed,
                Some(RESULT_MISSING.into()),
            );
        };
        if remote_id.is_none() && !self.work_splits.local_children.contains_key(&ticket) {
            if let Some(attempt) = ticket.attempt() {
                match work_split::launch_in_progress(&self.worktree_home(), attempt) {
                    Ok(false) => {}
                    Ok(true) => return false,
                    Err(error) => {
                        hisyocode_core::dlog::err("work_split.observe", &error);
                        return false;
                    }
                }
            }
        }
        let remote = match remote_id {
            Some(ref id) => {
                let Some(panel) = self
                    .remotes
                    .iter()
                    .find(|panel| &panel.remote.id == id && panel.connected())
                else {
                    return false;
                };
                Some((
                    panel.agent(),
                    panel
                        .panel
                        .thread_info(&thread.0)
                        .map(|info| (info.status, info.pending_approvals_count > 0)),
                ))
            }
            None => None,
        };
        let supervisor = self.live.supervisor_handle();
        let observation = match &remote {
            Some((_, observation)) => *observation,
            None => supervisor.as_ref().and_then(|supervisor| {
                supervisor.status(&thread).map(|status| {
                    (
                        status,
                        !supervisor.pending_requests(&thread).is_empty(),
                    )
                })
            }),
        };
        let stopping = self.work_splits.plans[&ticket.0].steps[ticket.1].state == State::Stopping;
        if stopping && (observation.is_some() || remote.is_none()) {
            if observation.is_none_or(|(status, _)| status.is_exited()) {
                if let Some(id) = remote_id {
                    self.confirm_remote_child_stopped(id, thread);
                }
                return self.update_work_split_step(&ticket, State::Stopped, None);
            }
            self.stop_launched_child(
                remote_id,
                thread,
                self.work_splits.plans[&ticket.0].parent.clone(),
            );
            return false;
        }
        if let Some((status, approval)) = observation {
            if approval || status == SessionStatus::WaitingApproval {
                return self.update_work_split_step(&ticket, State::Approval, None);
            }
            if status == SessionStatus::Running {
                return self.update_work_split_step(&ticket, State::Running, None);
            }
        }
        let home = self.worktree_home();
        self.work_splits.watching.insert(ticket.clone());
        let observed = ticket.clone();
        let observed_thread = thread.clone();
        let result = self.background_transfer(
            "work_split.observe",
            move || {
                let (reply, ended) = match remote {
                    Some((remote, _)) => {
                        let ended = remote.list().map(|threads| {
                            threads
                                .iter()
                                .find(|info| info.thread_id == thread)
                                .is_none_or(|info| info.status.is_exited())
                        })?;
                        let reply = if stopping {
                            None
                        } else {
                            remote.first_reply(&thread)?
                        };
                        (reply, ended)
                    }
                    None => {
                        let ended = supervisor
                            .as_ref()
                            .and_then(|supervisor| supervisor.status(&thread))
                            .is_none_or(SessionStatus::is_exited);
                        (
                            saved_first_reply(&home, &thread, supervisor.as_ref()),
                            ended,
                        )
                    }
                };
                Ok::<_, String>((reply, ended))
            },
            move |root, result| {
                root.work_splits.watching.remove(&observed);
                match result {
                    Ok((_, true)) if stopping => {
                        if let Some(id) = remote_id {
                            root.confirm_remote_child_stopped(id, observed_thread);
                        }
                        root.update_work_split_step(&observed, State::Stopped, None);
                    }
                    Ok((_, false)) if stopping => {
                        if let Some(plan) = root.work_splits.plans.get_mut(&observed.0) {
                            if observed
                                .current(plan)
                                .is_some_and(|step| step.state == State::Stopping)
                            {
                                let parent = plan.parent.clone();
                                root.stop_launched_child(remote_id, observed_thread, parent);
                            }
                        }
                    }
                    Ok((Some(reply), _)) => {
                        let (state, result) = result_state(reply);
                        root.update_work_split_step(&observed, state, result);
                    }
                    Ok((None, true)) => {
                        root.update_work_split_step(
                            &observed,
                            State::Failed,
                            Some(RESULT_MISSING.into()),
                        );
                    }
                    Ok((None, false)) => {
                        root.update_work_split_step(&observed, State::Running, None);
                    }
                    Err(error) => hisyocode_core::dlog::err("work_split.observe", &error),
                }
                Ok(())
            },
        );
        if let Err(error) = result {
            self.work_splits.watching.remove(&ticket);
            hisyocode_core::dlog::err("work_split.observe", &error);
        }
        true
    }

    fn recover_work_split_child(&mut self, ticket: Ticket) -> bool {
        let home = self.worktree_home();
        let plan = &self.work_splits.plans[&ticket.0];
        let step = &plan.steps[ticket.1];
        let Some(attempt) = ticket.attempt().cloned() else {
            return self.mark_work_split_launch_lost(&ticket);
        };
        match work_split::launch_in_progress(&home, &attempt) {
            Ok(true) => return false,
            Ok(false) => {}
            Err(error) => {
                hisyocode_core::dlog::err("work_split.recover", &error);
                return false;
            }
        }
        let parent = plan.parent.clone();
        let Some((parent_remote, mut parent_thread)) = child_identity(&parent) else {
            return self.mark_work_split_launch_lost(&ticket);
        };
        if parent_remote.is_none() {
            if let Some(session) = self.sidebar_session(&parent) {
                let id = self.active_switch_thread_id(session);
                parent_thread = self
                    .live
                    .thread_info(id)
                    .map_or_else(|| ThreadId(id.to_owned()), |info| info.thread_id.clone());
            }
        }
        let assignment = step.assignment.clone();
        let remote_panel = assignment.remote.as_ref().and_then(|id| {
            self.remotes
                .iter()
                .find(|panel| &panel.remote.id == id && panel.connected())
        });
        let remote = remote_panel.map(|panel| panel.agent());
        let remote_sessions = remote_panel.map(|panel| {
            panel
                .panel
                .threads
                .iter()
                .filter_map(|info| {
                    let cwd = panel.session(&info.thread_id)?.cwd.clone()?;
                    Some((info.thread_id.0.clone(), cwd))
                })
                .collect::<BTreeMap<_, _>>()
        });
        let remote_name = remote_panel.map(|panel| panel.remote.name.clone());
        let supervisor = self.live.supervisor_handle();
        let observed = ticket.clone();
        self.work_splits.watching.insert(ticket.clone());
        let started = self.background_transfer(
            "work_split.recover",
            move || {
                let found = |link: RemoteDelegation| {
                    let native_ids = super::child_controls_ui::saved_delegation_native_ids(
                        &home,
                        std::slice::from_ref(&link),
                    );
                    Recovery::Found(link, native_ids)
                };
                if let Some(link) = delegate::remote_delegations(&home)?
                    .into_iter()
                    .find(|link| {
                        link.parent_key == parent
                            && link.work_split_attempt.as_ref() == Some(&attempt)
                    })
                {
                    return Ok(found(link));
                }
                // A disconnected target cannot establish that the launch was lost.
                if assignment.remote.is_some() && remote.is_none() {
                    return Ok(Recovery::Deferred);
                }
                let marker = launch_marker(&attempt);
                let threads = match &remote {
                    Some(remote) => remote.list()?,
                    None => supervisor
                        .as_ref()
                        .map_or_else(Vec::new, |supervisor| supervisor.list()),
                };
                let mut child = None;
                for info in threads
                    .into_iter()
                    .filter(|info| info.delegated && info.provider == assignment.provider)
                {
                    let params = supervisor
                        .as_ref()
                        .filter(|_| remote.is_none())
                        .and_then(|supervisor| supervisor.start_meta(&info.thread_id))
                        .map(|(_, params, _)| params);
                    let matches = info
                        .prompt_title
                        .as_ref()
                        .is_some_and(|title| title.starts_with(&marker))
                        || params
                            .as_ref()
                            .and_then(|params| params.initial_prompt.as_deref())
                            .is_some_and(|prompt| prompt.starts_with(&marker));
                    let matches = matches
                        || if let Some(remote) = &remote {
                            let window = remote.events_since(&info.thread_id, 0)?;
                            !window.truncated && first_prompt_matches(&window.events, &marker)
                        } else {
                            false
                        };
                    if matches {
                        let cwd = params
                            .map(|params| params.cwd)
                            .or_else(|| remote_sessions.as_ref()?.get(&info.thread_id.0).cloned());
                        child = Some((info.thread_id, cwd, info.location, info.started_at_ms));
                        break;
                    }
                }
                if child.is_none() && remote.is_none() {
                    child = hisyocode_core::event_replay::list_thread_ids(&home)
                        .into_iter()
                        .find_map(|id| {
                            let meta = hisyocode_core::event_replay::load_meta(&home, &id)?;
                            if meta.agent != assignment.provider.0 {
                                return None;
                            }
                            let matches =
                                meta.title.is_some_and(|title| title.starts_with(&marker))
                                    || hisyocode_core::events::load(&home, &id)
                                        .is_ok_and(|events| first_prompt_matches(&events, &marker));
                            matches.then(|| {
                                (
                                    ThreadId(id),
                                    meta.cwd.map(PathBuf::from),
                                    meta.location.unwrap_or_default(),
                                    0,
                                )
                            })
                        });
                }
                let Some((thread, cwd, location, created_at)) = child else {
                    return Ok(Recovery::Missing);
                };
                let link = RemoteDelegation {
                    parent_key: parent,
                    parent_remote,
                    parent_thread,
                    child_key: super::delegate_ui::child_key(
                        assignment.remote.as_deref(),
                        &assignment.provider,
                        &thread,
                    ),
                    child_remote: assignment.remote,
                    child_thread: thread,
                    target_label: match remote_name {
                        Some(name) => RemotePanel::location_label_for(&name, &location),
                        None => crate::live::location_label(&location),
                    },
                    launch_route: None,
                    provider: assignment.provider,
                    model: assignment.model,
                    cwd: cwd
                        .or_else(|| assignment.folder.map(PathBuf::from))
                        .unwrap_or_default(),
                    branch: None,
                    created_at,
                    delivered: true,
                    work_split_attempt: Some(attempt),
                };
                delegate::save_remote_delegation(&home, link.clone(), &BTreeSet::new())?;
                Ok(found(link))
            },
            move |root, result: Result<_, String>| {
                root.work_splits.watching.remove(&observed);
                match result {
                    Ok(Recovery::Found(link, native_ids)) => {
                        let child = link.child_key.clone();
                        root.restore_work_split_delegation(link, native_ids);
                        root.finish_work_split_launch(observed, Ok(child))
                    }
                    Ok(Recovery::Missing) => {
                        root.mark_work_split_launch_lost(&observed);
                        Ok(())
                    }
                    Ok(Recovery::Deferred) => Ok(()),
                    Err(error) => {
                        hisyocode_core::dlog::err("work_split.recover", &error);
                        Ok(())
                    }
                }
            },
        );
        if let Err(error) = started {
            self.work_splits.watching.remove(&ticket);
            hisyocode_core::dlog::err("work_split.recover", &error);
        }
        true
    }

    fn mark_work_split_launch_lost(&mut self, ticket: &Ticket) -> bool {
        let parent = self.work_splits.plans[&ticket.0].parent.clone();
        match self.change_work_split(&ticket.0, |plan| {
            let Some(step) = ticket
                .current(plan)
                .filter(|step| step.state.active() && step.child.is_none())
            else {
                return Ok(false);
            };
            if step.state == State::Stopping {
                step.state = State::Stopped;
            } else {
                step.state = State::Failed;
                step.result = Some(LAUNCH_LOST.into());
            }
            Ok(true)
        }) {
            Ok(changed) => changed,
            Err(error) => {
                let _ = self.thread_failed(Some(parent), error);
                false
            }
        }
    }

    fn update_work_split_step(
        &mut self,
        ticket: &Ticket,
        state: State,
        result: Option<String>,
    ) -> bool {
        let parent = self.work_splits.plans[&ticket.0].parent.clone();
        match self.change_work_split(&ticket.0, |plan| {
            let Some(step) = ticket.current(plan).filter(|step| step.state.active()) else {
                return Ok(false);
            };
            if step.state == State::Stopping && state != State::Stopped {
                return Ok(false);
            }
            if step.state == state {
                return Ok(false);
            }
            step.state = state;
            step.result = result;
            Ok(true)
        }) {
            Ok(true) => {
                hisyocode_core::dlog::kv(
                    "work_split.step",
                    &[
                        ("id", &ticket.0.to_string()),
                        ("step", &ticket.1.to_string()),
                        (
                            "state",
                            self.work_splits.plans[&ticket.0].steps[ticket.1]
                                .state
                                .label(),
                        ),
                    ],
                );
                true
            }
            Ok(false) => false,
            Err(error) => {
                let _ = self.thread_failed(Some(parent), error);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests;
