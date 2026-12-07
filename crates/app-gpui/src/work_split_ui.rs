use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{theme, ui};
use gpui::{AnyElement, ElementId, Pixels};

use hisyocode_core::{
    agent::{
        delegate::{self, saved_first_reply, FirstReplyResult, RemoteDelegation},
        AgentEvent, ItemKind, ThreadEvent,
    },
    work_split::{self, Assignment, Plan, Proposal, State, Step, UuidString},
};

use super::fanout_ui::Destination;
use super::text_input::{input_field, InputField};
use super::*;

const SAVE_FAILED: &str = "作業分割を保存できませんでした";
const LAUNCH_FAILED: &str = "担当を起動できませんでした";
const LAUNCH_LOST: &str = "担当の起動を確認できませんでした";
const RESULT_MISSING: &str = "担当の結果を取得できませんでした";
const PARENT_REQUIRED: &str = "作業を分ける親スレッドを選んでください";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Ticket(UuidString, usize, Option<UuidString>);

impl Ticket {
    fn for_step(plan: &Plan, index: usize) -> Self {
        Self(plan.id.clone(), index, plan.steps[index].attempt.clone())
    }

    fn current<'a>(&self, plan: &'a mut Plan) -> Option<&'a mut Step> {
        plan.steps
            .get_mut(self.1)
            .filter(|step| step.attempt == self.2)
    }

    pub(super) fn attempt(&self) -> Option<&UuidString> {
        self.2.as_ref()
    }
}

#[derive(Default)]
pub(super) struct WorkSplits {
    plans: BTreeMap<UuidString, Plan>,
    pub(super) editor: Option<Editor>,
    launching: BTreeMap<Ticket, work_split::LaunchLease>,
    local_children: BTreeMap<Ticket, work_split::LaunchLease>,
    watching: BTreeSet<Ticket>,
    editor_revision: u64,
    last_poll: Option<Instant>,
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
    pub(super) fn history_kind(self) -> Self {
        match self {
            Self::Title(_) => Self::Title(0),
            Self::Task(_) => Self::Task(0),
            Self::Order(_) => Self::Order(0),
            Self::Model(_) => Self::Model(0),
            Self::Folder(_) => Self::Folder(0),
            field => field,
        }
    }

    pub(super) fn multiline(self) -> bool {
        matches!(self, Self::Request | Self::Instructions | Self::Task(_))
    }
}

pub(super) struct Editor {
    plan: Plan,
    saved: Option<Plan>,
    revision: u64,
    orders: Vec<String>,
    pub(super) field: Field,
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

    pub(super) fn text(&self, field: Field) -> &str {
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

    pub(super) fn editable(&self) -> bool {
        !self.proposal
    }

    pub(super) fn history_scope(&self, field: Field) -> String {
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

    pub(super) fn set_text(&mut self, field: Field, text: String) {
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
    pub(super) fn open_work_split(&mut self, id: Option<UuidString>) -> Result<(), String> {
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

    pub(super) fn close_work_split(&mut self) {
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

    pub(super) fn work_split_launch_uncertain(&mut self, ticket: &Ticket) {
        self.work_splits.launching.remove(ticket);
    }

    pub(super) fn finish_work_split_launch(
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

    pub(super) fn stop_work_splits_for_parent(&mut self, parent: &ThreadKey) -> Result<(), String> {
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

    pub(super) fn mark_work_split_child_stopping(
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

    pub(super) fn drive_work_splits(&mut self) -> bool {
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
        let mut changed = false;
        match work_split::load_new(&home, |_| false) {
            Ok(plans) => {
                for plan in plans {
                    if self.work_splits.plans.get(&plan.id) != Some(&plan) {
                        self.work_splits.plans.insert(plan.id.clone(), plan);
                        changed = true;
                    }
                }
            }
            Err(error) => hisyocode_core::dlog::err("work_split.scan", &error),
        }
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
                        supervisor
                            .pending_ids(&thread)
                            .is_some_and(|ids| !ids.is_empty()),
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

impl RootView {
    fn work_split_button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        selected: bool,
        enabled: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self) -> Result<(), String> + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        ui::compact_button(
            id,
            self.label(label),
            ButtonVariant::Secondary,
            selected,
            enabled,
            Theme::current(),
        )
        .on_click(cx.listener(move |root, _, window, cx| {
            if enabled {
                if let Err(error) = action(root) {
                    if let Some(editor) = &mut root.work_splits.editor {
                        editor.error = Some(error);
                    } else {
                        let _ = root.thread_failed(root.displayed_key(), error);
                    }
                }
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }
        }))
    }

    pub(super) fn render_work_splits(
        &self,
        max_height: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parent = self.displayed_key().filter(|_| !self.displaying_hermes())?;
        let mut plans = self
            .work_splits
            .plans
            .values()
            .filter(|plan| plan.parent == parent)
            .peekable();
        plans.peek()?;
        Some(
            div()
                .id("work-splits")
                .px(theme::SP_4)
                .py(theme::SP_1)
                .max_h(max_height)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .children(plans.map(|plan| self.render_work_split_card(plan, cx)))
                .into_any_element(),
        )
    }

    fn render_work_split_card(&self, plan: &Plan, cx: &mut Context<Self>) -> impl IntoElement {
        let id = plan.id.clone();
        let settled = plan.settled();
        let label = if !plan.started {
            "下書き"
        } else if settled {
            "作業分割の結果"
        } else {
            "作業分割の進行"
        };
        let mut card = div()
            .id(SharedString::from(format!("work-split-{}", plan.id)))
            .debug_selector(|| "work-split-card".into())
            .flex()
            .flex_col()
            .gap_1()
            .text_size(theme::TEXT_SM)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(theme::single_line(self.label(label)))
                    .child(div().child(plan.request.lines().next().unwrap_or_default().to_owned())),
            );
        if !plan.started {
            return card.child(self.work_split_button(
                SharedString::from(format!("work-split-edit-{id}")),
                "編集",
                false,
                true,
                cx,
                move |root| root.open_work_split(Some(id.clone())),
            ));
        }
        if plan.can_stop() {
            card = card.child(
                div().child(
                    self.work_split_button(
                        SharedString::from(format!("work-split-stop-{id}")),
                        "中断",
                        false,
                        true,
                        cx,
                        move |root| root.stop_work_split(&id),
                    )
                    .debug_selector(|| "work-split-stop".into()),
                ),
            );
        }
        let mut steps: Vec<_> = plan.steps.iter().enumerate().collect();
        steps.sort_by_key(|(_, step)| step.assignment.order);
        card.children(steps.into_iter().map(|(index, step)| {
            let ticket = Ticket::for_step(plan, index);
            let retry = matches!(step.state, State::Failed | State::Stopped)
                && !self.work_splits.launching.contains_key(&ticket)
                && !self.work_splits.watching.contains(&ticket);
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(format!(
                    "{}. {} · {} · {}",
                    step.assignment.order,
                    step.assignment.title,
                    step.assignment.assignee(),
                    self.label(step.state.label())
                ));
            if let Some(key) = &step.child {
                let key = key.clone();
                row = row.child(self.work_split_button(
                    (
                        SharedString::from(format!("work-split-child-{}", plan.id)),
                        index,
                    ),
                    "子スレッドを開く",
                    false,
                    true,
                    cx,
                    move |root| {
                        root.open_work_split_child(&key);
                        Ok(())
                    },
                ));
            }
            if retry {
                row = row.child(self.work_split_button(
                    (
                        SharedString::from(format!("work-split-retry-{}", plan.id)),
                        index,
                    ),
                    "担当を再実行",
                    false,
                    true,
                    cx,
                    move |root| root.retry_work_split_step(ticket.clone()),
                ));
            }
            div().flex().flex_col().gap_1().child(row).when_some(
                step.result.as_ref(),
                |row, result| {
                    let text = if step.state == State::Failed {
                        hisyocode_core::i18n::format_error(self.fill.prefs.language, result)
                    } else {
                        result.clone()
                    };
                    row.child(
                        div()
                            .id(("work-split-result", index))
                            .debug_selector(|| "work-split-result".into())
                            .text_size(theme::TEXT_XS)
                            .child(text),
                    )
                },
            )
        }))
    }

    pub(super) fn render_work_split_editor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.work_splits.editor.as_ref()?;
        let theme = Theme::current();
        let enabled = !editor.proposal;
        let field = |field, label, cx: &mut Context<Self>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(theme::single_line(self.label(label)))
                .child(
                    ui::input_shell(
                        SharedString::from(format!("split-{field:?}")),
                        editor.field == field,
                        false,
                        theme,
                    )
                    .px(theme::SP_2)
                    .py(theme::SP_1)
                    .child(input_field(
                        &self.text_input,
                        InputField::WorkSplit(field),
                        editor.text(field),
                        self.label(label),
                        cx,
                    )),
                )
        };
        let mut body = div()
            .id("work-split-fields")
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .min_h_0()
            .child(field(Field::Request, "元の依頼", cx))
            .child(div().child(self.work_split_button(
                "work-split-propose",
                if enabled {
                    "秘書に分割案を頼む"
                } else {
                    "分割案を作成中…"
                },
                false,
                enabled,
                cx,
                Self::propose_work_split,
            )))
            .child(field(Field::Instructions, "共通の指示", cx))
            .child(self.label("同じ順番の作業は並行して進みます。"));
        for (index, step) in editor.plan.steps.iter().enumerate() {
            let item = &step.assignment;
            let destination = Destination {
                remote: item.remote.clone(),
                location: if item.remote == editor.parent_destination.remote {
                    editor.parent_destination.location.clone()
                } else {
                    Location::Native
                },
            };
            let mut providers = self.fanout_providers(&destination);
            if !providers.contains(&item.provider.0) {
                providers.insert(0, item.provider.0.clone());
            }
            let mut provider_buttons = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(self.label("担当"));
            for (i, name) in providers.into_iter().enumerate() {
                let selected = item.provider.0 == name;
                let mut button = ui::compact_button(
                    (
                        SharedString::from(format!("work-split-provider-{index}")),
                        i,
                    ),
                    crate::live::provider_label(&name).to_owned(),
                    ButtonVariant::Secondary,
                    selected,
                    enabled,
                    theme,
                );
                if enabled {
                    button = button.on_click(cx.listener(move |root, _, _, cx| {
                        let Some(editor) = &mut root.work_splits.editor else {
                            return;
                        };
                        let item = &mut editor.plan.steps[index].assignment;
                        if item.provider.0 != name {
                            item.provider.0.clone_from(&name);
                            item.model = None;
                        }
                        cx.notify();
                    }));
                }
                provider_buttons = provider_buttons.child(button);
            }
            let mut pcs = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(self.label("実行先"));
            let connected = self
                .remotes
                .iter()
                .filter(|pc| pc.connected() || item.remote.as_ref() == Some(&pc.remote.id));
            for (i, (id, name)) in std::iter::once((None, self.label("この PC").to_owned()))
                .chain(connected.map(|pc| (Some(pc.remote.id.clone()), pc.remote.name.clone())))
                .enumerate()
            {
                let mut button = ui::compact_button(
                    (SharedString::from(format!("work-split-pc-{index}")), i),
                    name,
                    ButtonVariant::Secondary,
                    item.remote == id,
                    enabled,
                    theme,
                );
                if enabled {
                    button = button.on_click(cx.listener(move |root, _, _, cx| {
                        let Some(editor) = &mut root.work_splits.editor else {
                            return;
                        };
                        let item = &mut editor.plan.steps[index].assignment;
                        if item.remote != id {
                            item.remote.clone_from(&id);
                            item.model = None;
                            item.folder = None;
                        }
                        cx.notify();
                    }));
                }
                pcs = pcs.child(button);
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p(theme::SP_2)
                    .child(field(Field::Title(index), "タイトル", cx))
                    .child(field(Field::Task(index), "依頼内容", cx))
                    .child(field(Field::Order(index), "順番", cx))
                    .child(pcs)
                    .child(provider_buttons)
                    .child(field(Field::Model(index), "モデル（任意）", cx))
                    .child(field(Field::Folder(index), "フォルダ（任意）", cx))
                    .child(div().child(self.work_split_button(
                        ("work-split-remove", index),
                        "作業を削除",
                        false,
                        enabled,
                        cx,
                        move |root| {
                            if let Some(editor) = &mut root.work_splits.editor {
                                editor.orders.remove(index);
                                editor.plan.steps.remove(index);
                                editor.field = Field::Instructions;
                                root.reset_work_split_input();
                            }
                            Ok(())
                        },
                    ))),
            );
        }
        body = body.child(div().child(self.work_split_button(
            "work-split-add",
            "作業を追加",
            false,
            enabled,
            cx,
            |root| {
                if let Some(editor) = &mut root.work_splits.editor {
                    editor.add_step();
                }
                Ok(())
            },
        )));
        let footer = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(self.work_split_button(
                "work-split-close",
                "閉じる",
                false,
                true,
                cx,
                |root| {
                    root.close_work_split();
                    Ok(())
                },
            ))
            .child(self.work_split_button(
                "work-split-save",
                "下書きを保存",
                false,
                enabled,
                cx,
                |root| root.confirm_work_split(false),
            ))
            .child(
                self.work_split_button(
                    "work-split-start",
                    "作業を開始",
                    false,
                    enabled,
                    cx,
                    |root| root.confirm_work_split(true),
                )
                .debug_selector(|| "work-split-start".into()),
            );
        Some(
            div()
                .id("work-split-editor")
                .debug_selector(|| "work-split-editor".into())
                .absolute()
                .inset_0()
                .p(theme::SP_4)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("work-split-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude(),
                )
                .child(
                    ui::modal_surface(theme)
                        .w(px(640.))
                        .max_w_full()
                        .max_h_full()
                        .overflow_hidden()
                        .text_size(theme::TEXT_SM)
                        .child(
                            div()
                                .text_size(theme::TEXT_LG)
                                .child(self.label(work_split::TITLE)),
                        )
                        .child(body)
                        .when_some(editor.error.as_ref(), |surface, error| {
                            surface.child(ui::error_banner_shell(theme).child(
                                hisyocode_core::i18n::format_error(self.fill.prefs.language, error),
                            ))
                        })
                        .child(footer),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{
        AgentEvent, FakeScript, ItemKind, ItemPhase, RunStatus, TurnOutcome,
    };

    fn parent_session(home: &std::path::Path) -> Session {
        let mut parent =
            super::super::tests::session("split-parent", "Parent", TurnStatus::Completed);
        parent.cwd = Some(home.to_owned());
        parent
    }

    fn editing_root(home: &std::path::Path) -> RootView {
        let parent = parent_session(home);
        let key = ThreadKey::of(&parent);
        let mut root = RootView::with_sessions(vec![parent]);
        root.set_worktree_test_home(home);
        root.select_key(&key);
        root
    }

    fn assignment(order: u32) -> Assignment {
        Assignment {
            title: "Review".into(),
            task: "Review the request".into(),
            provider: ProviderId("codex".into()),
            model: None,
            remote: None,
            folder: None,
            order,
        }
    }

    #[test]
    fn work_split_never_prefills_question_answers() {
        use hisyocode_core::agent::{ApprovalKind, ApprovalRequest, InputQuestion};
        let home = tempfile::tempdir().unwrap();
        for is_secret in [false, true] {
            let mut script = FakeScript::new("split-question");
            script.provider_id = Some("codex".into());
            script.after_start = vec![AgentEvent::Approval {
                request: ApprovalRequest {
                    id: "question".into(),
                    turn_id: "turn".into(),
                    item_id: None,
                    kind: ApprovalKind::UserInput {
                        prompt: "enter value".into(),
                        questions: vec![InputQuestion {
                            id: "value".into(),
                            header: String::new(),
                            question: "enter value".into(),
                            options: Vec::new(),
                            is_secret,
                            is_other: true,
                            multi_select: false,
                        }],
                    },
                    detail: None,
                    reason: None,
                    diff: None,
                },
            }];
            let mut live = LivePanel::fake(script);
            live.cwd = home.path().display().to_string();
            let thread = live.start().unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while live.pending.is_empty() {
                assert!(Instant::now() < until, "question did not arrive");
                live.refresh();
                std::thread::yield_now();
            }
            let mut parent = parent_session(home.path());
            parent.id = hisyocode_core::session::SessionId(thread.0);
            let key = ThreadKey::of(&parent);
            let mut root = RootView::with_sessions(vec![parent]);
            root.set_worktree_test_home(home.path());
            root.live = live;
            root.select_key(&key);
            root.composer.set_draft("private answer");
            assert_eq!(root.composer_secret(), is_secret);
            assert!(root.composer_answers_question());
            root.open_work_split(None).unwrap();
            assert_eq!(
                root.work_splits
                    .editor
                    .as_ref()
                    .unwrap()
                    .text(Field::Request),
                ""
            );
        }
        let mut root = editing_root(home.path());
        root.composer.set_draft("ordinary draft");
        root.open_work_split(None).unwrap();
        assert_eq!(
            root.work_splits
                .editor
                .as_ref()
                .unwrap()
                .text(Field::Request),
            "ordinary draft"
        );
    }

    #[gpui::test]
    fn work_split_proposal_wait_disables_edits_and_ime(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler;

        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = editing_root(home.path());
            root.open_work_split(None).unwrap();
            root.insert_input(InputField::WorkSplit(Field::Request), "🙂末尾");
            root.work_splits.editor.as_mut().unwrap().proposal = true;
            root
        });
        cx.update(|window, cx| {
            view.update(cx, |root, cx| {
                root.ensure_focus(cx).focus(window);
                let field = InputField::WorkSplit(Field::Request);
                root.type_text("追記");
                root.on_text_edit_key("backspace", window, cx);
                root.on_text_edit_key("delete", window, cx);
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("paste".into()));
                root.text_edit_action(field, super::super::text_input::EditMenuAction::Paste, cx);
                root.replace_and_mark_text_in_range(None, "候補", Some(2..2), window, cx);
                root.replace_text_in_range(None, "確定", window, cx);
                assert!(root.selected_text_range(false, window, cx).is_none());
                assert!(root.marked_text_range(window, cx).is_none());
                assert!(root.text_for_range(0..99, &mut None, window, cx).is_none());
                assert!(!root.apply_text_history(field, false));
                let editor = root.work_splits.editor.as_mut().unwrap();
                assert_eq!(editor.text(Field::Request), "🙂末尾");
                editor.proposal = false;
                assert_eq!(
                    root.selected_text_range(false, window, cx).unwrap().range,
                    4..4
                );
                assert!(root.apply_text_history(field, false));
                assert_eq!(
                    root.work_splits
                        .editor
                        .as_ref()
                        .unwrap()
                        .text(Field::Request),
                    ""
                );
            });
        });
    }

    #[test]
    fn work_split_history_tracks_the_plan_and_the_surviving_step() {
        let home = tempfile::tempdir().unwrap();
        let mut root = editing_root(home.path());
        let title = InputField::WorkSplit(Field::Title(0));
        let next_title = InputField::WorkSplit(Field::Title(1));
        root.open_work_split(None).unwrap();
        root.commit_input(title, "first".into(), 5);
        root.commit_input(title, "same".into(), 4);
        let first_key = root.history_key(title);
        root.work_splits.editor.as_mut().unwrap().add_step();
        root.commit_input(next_title, "second".into(), 6);
        root.commit_input(next_title, "same".into(), 4);
        let survivor_key = root.history_key(next_title);
        let editor = root.work_splits.editor.as_mut().unwrap();
        editor.plan.steps.remove(0);
        editor.orders.remove(0);
        assert_ne!(first_key, root.history_key(title));
        assert_eq!(survivor_key, root.history_key(title));
        assert!(root.apply_text_history(title, false));
        assert_eq!(
            root.work_splits
                .editor
                .as_ref()
                .unwrap()
                .text(Field::Title(0)),
            "second"
        );
        assert!(root.apply_text_history(title, true));
        let editor = root.work_splits.editor.as_mut().unwrap();
        let mut replacement = assignment(1);
        replacement.title = "same".into();
        editor.apply_proposal(Proposal {
            instructions: String::new(),
            steps: vec![replacement],
        });
        assert!(!root.apply_text_history(title, false));
        let request = InputField::WorkSplit(Field::Request);
        root.commit_input(request, "old plan".into(), 8);
        root.commit_input(request, "same".into(), 4);
        root.close_work_split();
        root.composer.set_draft("same");
        root.open_work_split(None).unwrap();
        assert!(!root.apply_text_history(request, false));
        assert!(!root.apply_text_history(request, true));
    }

    #[test]
    fn work_split_ignores_proposals_from_a_closed_editor_and_earlier_requests() {
        let home = tempfile::tempdir().unwrap();
        let mut root = editing_root(home.path());
        root.open_work_split(None).unwrap();
        root.confirm_work_split(false).unwrap();
        let id = root.work_splits.plans.keys().next().unwrap().clone();
        root.open_work_split(Some(id.clone())).unwrap();
        root.work_splits.editor.as_mut().unwrap().plan.request = "first request".into();
        // Queue the request without starting a configured model.
        root.desktop_services = true;
        root.propose_work_split().unwrap();
        let old = root.work_splits.editor.as_ref().unwrap().revision;
        root.local_jobs.clear();
        root.close_work_split();
        root.open_work_split(Some(id)).unwrap();
        root.work_splits.editor.as_mut().unwrap().plan.request = "new request".into();
        root.propose_work_split().unwrap();
        root.local_jobs.clear();
        let editor = root.work_splits.editor.as_mut().unwrap();
        assert!(editor.revision > old);
        editor.plan.instructions = "my edits".into();
        assert!(!editor.finish_proposal(old, Ok(Proposal::default())));
        assert_eq!(editor.plan.instructions, "my edits");
        assert!(editor.proposal);
        let current = editor.revision;
        assert!(editor.finish_proposal(
            current,
            Ok(Proposal {
                instructions: "current".into(),
                steps: Vec::new()
            })
        ));
        assert_eq!(editor.plan.instructions, "current");
    }

    #[test]
    fn work_split_recovers_child_when_launch_callback_was_lost() {
        use hisyocode_core::agent::delegate::{save_remote_delegation, RemoteDelegation};
        let home = tempfile::tempdir().unwrap();
        let mut root = editing_root(home.path());
        let parent = root.displayed_key().unwrap();
        let mut plan = Plan::new(
            parent.clone(),
            "Request".into(),
            Proposal {
                instructions: String::new(),
                steps: vec![assignment(1), assignment(1)],
            },
        );
        plan.start().unwrap();
        work_split::save(home.path(), &plan).unwrap();
        let (plan, leases) = work_split::update(home.path(), &plan.id, |saved| {
            saved
                .steps
                .iter_mut()
                .map(|step| step.claim(home.path()))
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap();
        assert!(root.drive_work_splits());
        assert!(root.work_splits.plans[&plan.id]
            .steps
            .iter()
            .all(|step| step.state == State::Running));
        let child = ThreadKey("codex/recovered".into());
        let record = RemoteDelegation {
            parent_key: parent.clone(),
            parent_remote: None,
            parent_thread: ThreadId("split-parent".into()),
            child_key: child.clone(),
            child_remote: None,
            child_thread: ThreadId("recovered".into()),
            target_label: "Local".into(),
            launch_route: None,
            provider: ProviderId("codex".into()),
            model: None,
            cwd: home.path().into(),
            branch: None,
            created_at: 0,
            delivered: true,
            work_split_attempt: plan.steps[0].attempt.clone(),
        };
        let mut unrelated = record.clone();
        unrelated.parent_key = ThreadKey("codex/unrelated".into());
        unrelated.child_key = ThreadKey("codex/wrong".into());
        unrelated.work_split_attempt = plan.steps[1].attempt.clone();
        for link in [record, unrelated] {
            save_remote_delegation(home.path(), link, &BTreeSet::new()).unwrap();
        }
        drop(leases);
        let mut reopened = editing_root(home.path());
        assert!(reopened.drive_work_splits());
        let saved = &reopened.work_splits.plans[&plan.id];
        assert_eq!(saved.steps[0].child.as_ref(), Some(&child));
        assert_eq!(saved.steps[0].state, State::Running);
        assert_eq!(saved.steps[1].state, State::Failed);
        assert_eq!(
            work_split::load_new(home.path(), |_| false).unwrap(),
            [saved.clone()]
        );
        assert_eq!(reopened.remote_delegations.len(), 1);
        assert_eq!(reopened.remote_delegations[0].parent_key, parent);
        assert!(reopened.toggle_child_controls().is_ok());
    }

    #[test]
    fn work_split_second_desktop_does_not_observe_another_local_desktops_child() {
        let home = tempfile::tempdir().unwrap();
        let mut first = editing_root(home.path());
        let mut second = editing_root(home.path());
        let mut plan = Plan::new(
            first.displayed_key().unwrap(),
            "Request".into(),
            Proposal {
                instructions: String::new(),
                steps: vec![assignment(1)],
            },
        );
        plan.start().unwrap();
        work_split::save(home.path(), &plan).unwrap();
        let (plan, lease) = work_split::update(home.path(), &plan.id, |saved| {
            saved.steps[0].claim(home.path())
        })
        .unwrap();
        let ticket = Ticket::for_step(&plan, 0);
        first.work_splits.launching.insert(ticket.clone(), lease);
        first
            .finish_work_split_launch(ticket, Ok(ThreadKey("codex/first-desktop-child".into())))
            .unwrap();
        second.drive_work_splits();
        assert_eq!(
            second.work_splits.plans[&plan.id].steps[0].state,
            State::Running
        );
        second.stop_work_split(&plan.id).unwrap();
        second.work_splits.last_poll = None;
        second.drive_work_splits();
        assert_eq!(
            second.work_splits.plans[&plan.id].steps[0].state,
            State::Stopping
        );
    }

    #[test]
    fn work_split_recovers_completed_child_from_saved_launch_marker() {
        check_saved_child_recovery("codex", false);
    }

    #[test]
    fn work_split_recovers_renamed_agy_child_and_opens_its_native_session() {
        check_saved_child_recovery("agy", true);
    }

    fn check_saved_child_recovery(provider: &str, renamed: bool) {
        let home = tempfile::tempdir().unwrap();
        let parent = parent_session(home.path());
        let parent_key = ThreadKey::of(&parent);
        let step = Assignment {
            provider: ProviderId(provider.into()),
            ..assignment(1)
        };
        let mut plan = Plan::new(
            parent_key.clone(),
            "Request".into(),
            Proposal {
                instructions: String::new(),
                steps: vec![step],
            },
        );
        plan.start().unwrap();
        work_split::save(home.path(), &plan).unwrap();
        let (plan, lease) = work_split::update(home.path(), &plan.id, |saved| {
            saved.steps[0].claim(home.path())
        })
        .unwrap();
        let marker = launch_marker(plan.steps[0].attempt.as_ref().unwrap());
        let thread = ThreadId("completed-before-link".into());
        let native_id = "native-recovered-child";
        let hint = hisyocode_core::event_replay::MetaHint {
            side_session: false,
            account_profile: None,
            agent: provider.into(),
            cwd: Some(home.path().display().to_string()),
            model: None,
            native_session_id: Some(native_id.into()),
            location: Some(Location::Native),
            parent: None,
            title: Some(marker.clone()),
        };
        let mut events = Vec::new();
        if renamed {
            events.push(AgentEvent::Item {
                turn_id: "initial".into(),
                item_id: "prompt".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: format!("{marker} Review\n\nReview the request"),
                exit_code: None,
                outcome: None,
            });
            events.push(AgentEvent::Title {
                title: "Renamed by provider".into(),
            });
        }
        events.extend([
            AgentEvent::Item {
                turn_id: "initial".into(),
                item_id: "answer".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "Recovered answer".into(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::TurnCompleted {
                turn_id: "initial".into(),
                outcome: TurnOutcome::Completed,
            },
        ]);
        for (index, event) in events.into_iter().enumerate() {
            hisyocode_core::event_replay::persist(
                home.path(),
                &hisyocode_core::agent::ThreadEvent {
                    thread_id: thread.clone(),
                    seq: index as u64 + 1,
                    at_ms: 0,
                    event,
                },
                Some(&hint),
            )
            .unwrap();
        }
        let child_session = hisyocode_core::event_replay::replay(home.path(), &thread.0).unwrap();
        let native_key = ThreadKey::of(&child_session);
        let prefix = if provider == "agy" {
            "other:agy"
        } else {
            "codex"
        };
        assert_eq!(native_key, ThreadKey(format!("{prefix}/{native_id}")));
        if renamed {
            assert_eq!(child_session.title.as_deref(), Some("Renamed by provider"));
        }
        let mut root = RootView::with_sessions(vec![parent, child_session]);
        root.set_worktree_test_home(home.path());
        root.select_key(&parent_key);
        drop(lease);
        root.drive_work_splits();
        let child = ThreadKey(format!("{prefix}/{}", thread.0));
        assert_eq!(
            root.work_splits.plans[&plan.id].steps[0].child.as_ref(),
            Some(&child)
        );
        let links = delegate::remote_delegations(home.path()).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].parent_key, parent_key);
        assert_eq!(links[0].child_key, child);
        assert!(links[0].delivered);
        assert!(root.toggle_child_controls().is_ok());
        root.open_work_split_child(&child);
        assert_eq!(root.displayed_key(), Some(native_key));
        root.work_splits.last_poll = None;
        root.drive_work_splits();
        let step = &root.work_splits.plans[&plan.id].steps[0];
        assert_eq!(step.state, State::Done);
        assert_eq!(step.result.as_deref(), Some("Recovered answer"));
    }

    #[test]
    fn work_split_remote_stop_survives_disconnect_until_exit_is_observed() {
        check_remote_stop_after_reconnect(false);
    }

    #[test]
    fn work_split_remote_stop_finishes_when_fresh_list_has_no_child() {
        check_remote_stop_after_reconnect(true);
    }

    fn check_remote_stop_after_reconnect(missing: bool) {
        let home = tempfile::tempdir().unwrap();
        let mut root = editing_root(home.path());
        let parent = root.displayed_key().unwrap();
        let thread = ThreadId("h-remote".into());
        let mut plan = Plan::new(
            parent,
            "Request".into(),
            Proposal {
                instructions: String::new(),
                steps: vec![assignment(1), assignment(2)],
            },
        );
        plan.start().unwrap();
        plan.steps[0].state = State::Approval;
        plan.steps[0].assignment.remote = Some("peer".into());
        plan.steps[0].child = Some(ThreadKey(format!("@peer:{}", thread.0)));
        work_split::save(home.path(), &plan).unwrap();
        root.work_splits.plans.insert(plan.id.clone(), plan.clone());
        root.stop_work_split(&plan.id).unwrap();
        assert!(root
            .pending_remote_stop_ids()
            .contains(&("peer".into(), thread.0.clone())));
        let mut reopened = editing_root(home.path());
        reopened.drive_work_splits();
        assert_eq!(
            reopened.work_splits.plans[&plan.id].steps[0].state,
            State::Stopping
        );
        assert_eq!(
            reopened.work_splits.plans[&plan.id].steps[1].state,
            State::Stopped
        );
        assert!(!reopened.work_splits.plans[&plan.id].settled());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        reopened.set_remotes(vec![hisyocode_core::links::Remote {
            id: "peer".into(),
            name: "Peer".into(),
            origin: format!("http://{}", listener.local_addr().unwrap()),
            token: "test".into(),
            routes: Vec::new(),
        }]);
        reopened.remotes[0].state = crate::remote::RemoteState::Connected;
        let server = missing.then(|| {
            std::thread::spawn(move || {
                use hisyocode_server::http::{read_request, write_response};

                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let request = read_request(&mut stream).unwrap();
                let rpc: hisyocode_server::RpcRequest =
                    serde_json::from_slice(&request.body).unwrap();
                assert_eq!(rpc.method, "agent.list");
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    "application/json",
                    br#"{"id":"1","body":[]}"#,
                )
                .unwrap();
            })
        });
        if !missing {
            reopened.remotes[0]
                .panel
                .threads
                .push(hisyocode_core::agent::ThreadInfo {
                    thread_id: thread,
                    provider: ProviderId("codex".into()),
                    parent: None,
                    delegated: true,
                    account_profile: None,
                    native_session_id: None,
                    status: SessionStatus::Exited { code: Some(0) },
                    pending_approvals_count: 0,
                    started_at_ms: 0,
                    location: Location::Native,
                    supports_images: false,
                    prompt_title: None,
                    available_commands: None,
                    sidebar: None,
                });
        }
        reopened.work_splits.last_poll = None;
        assert!(reopened.drive_work_splits());
        assert_eq!(
            reopened.work_splits.plans[&plan.id].steps[0].state,
            State::Stopped
        );
        assert!(reopened.work_splits.plans[&plan.id].settled());
        assert!(reopened.pending_remote_stop_ids().is_empty());
        if let Some(server) = server {
            server.join().unwrap();
        }
    }

    #[gpui::test]
    fn work_split_failed_predecessor_leaves_stop_button_for_waiting_steps(
        cx: &mut gpui::TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = editing_root(home.path());
            let mut plan = Plan::new(
                root.displayed_key().unwrap(),
                "Request".into(),
                Proposal {
                    instructions: String::new(),
                    steps: vec![assignment(1), assignment(2)],
                },
            );
            plan.start().unwrap();
            plan.steps[0].state = State::Failed;
            work_split::save(home.path(), &plan).unwrap();
            root.drive_work_splits();
            root
        });
        cx.simulate_resize(size(px(1200.), px(900.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let stop = cx.debug_bounds("work-split-stop").unwrap().center();
        cx.simulate_click(stop, gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.work_splits.plans.values().next().unwrap().steps[1].state,
                State::Stopped
            );
        });
    }

    #[gpui::test]
    fn work_split_language_editor_and_saved_parent_result(cx: &mut gpui::TestAppContext) {
        use crate::theme::hover_test::Labels;

        let home = tempfile::tempdir().unwrap();
        let parent = parent_session(home.path());
        let parent_key = ThreadKey::of(&parent);
        let mut plan = Plan::new(
            parent_key.clone(),
            "Original work".into(),
            Proposal::default(),
        );
        let mut step = Step::new(Assignment {
            title: "Planning".into(),
            task: "Review notes".into(),
            provider: ProviderId("codex".into()),
            model: Some("test-model".into()),
            remote: None,
            folder: None,
            order: 1,
        });
        step.state = State::Done;
        step.result = Some("Final handoff".into());
        plan.steps.push(step);
        plan.start().unwrap();
        work_split::save(home.path(), &plan).unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![parent]);
            root.set_worktree_test_home(home.path());
            root.fill.prefs.language = UiLanguage::En;
            root.select_key(&parent_key);
            assert!(root.drive_work_splits());
            root
        });
        cx.simulate_resize(size(px(1200.), px(900.)));
        let labels = [
            "Split work with the secretary",
            "Work split results",
            "Shared instructions",
            "Start work",
        ];
        cx.update(|_, app| {
            app.set_global(Labels(
                labels
                    .into_iter()
                    .map(|label| (label.into(), None))
                    .collect(),
            ))
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("work-split-card").is_some());
        assert!(cx.debug_bounds("work-split-result").is_some());
        for label in &labels[1..2] {
            assert!(
                cx.update(|_, app| app
                    .global::<Labels>()
                    .0
                    .get(*label)
                    .is_some_and(Option::is_some)),
                "{label}"
            );
        }

        let menu = cx.debug_bounds("thread-actions").unwrap().center();
        cx.simulate_click(menu, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let other = cx.debug_bounds("thread-menu-other").unwrap().center();
        cx.simulate_mouse_move(other, None, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let opener = cx.debug_bounds("thread.workSplit").unwrap().center();
        assert!(cx.update(|_, app| {
            app.global::<Labels>()
                .0
                .get(labels[0])
                .is_some_and(Option::is_some)
        }));
        cx.simulate_click(opener, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("work-split-editor").is_some());
        assert!(cx.debug_bounds("work-split-start").is_some());
        for label in &labels[2..] {
            assert!(
                cx.update(|_, app| app
                    .global::<Labels>()
                    .0
                    .get(*label)
                    .is_some_and(Option::is_some)),
                "{label}"
            );
        }
        view.update(cx, |root, _| {
            root.insert_input(InputField::WorkSplit(Field::Request), "New request");
            assert_eq!(
                root.work_splits.editor.as_ref().unwrap().plan.request,
                "New request"
            );
            root.handle_key("escape").unwrap();
            assert!(root.work_splits.editor.is_none());
        });
    }

    #[test]
    fn work_split_uses_delegated_children_and_advances_in_the_background() {
        let home = tempfile::tempdir().unwrap();
        let parent = parent_session(home.path());
        let other = super::super::tests::session("unrelated", "Unrelated", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);
        let key = ThreadKey::of(&parent);
        let mut root = RootView::with_sessions(vec![parent, other]);
        root.set_worktree_test_home(home.path());
        root.select_key(&key);
        root.fill.prefs.language = UiLanguage::En;
        let mut fake = FakeScript::new("fake-split-child");
        fake.provider_id = Some("codex".into());
        fake.after_start = vec![
            AgentEvent::Status {
                status: RunStatus::Running,
            },
            AgentEvent::Item {
                turn_id: "initial".into(),
                item_id: "answer".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "test child result".into(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::TurnCompleted {
                turn_id: "initial".into(),
                outcome: TurnOutcome::Completed,
            },
            AgentEvent::Status {
                status: RunStatus::Idle,
            },
        ];
        root.live = LivePanel::fake(fake);

        root.dispatch("thread.workSplit").unwrap();
        let editor = root.work_splits.editor.as_mut().unwrap();
        editor.plan.request = "Parent request".into();
        editor.apply_proposal(Proposal {
            instructions: "Shared constraint".into(),
            steps: ["Explore", "Check", "Write"]
                .into_iter()
                .enumerate()
                .map(|(index, title)| Assignment {
                    title: title.into(),
                    task: format!("Task {index}"),
                    provider: ProviderId("codex".into()),
                    model: None,
                    remote: None,
                    folder: None,
                    order: if index < 2 { 1 } else { 2 },
                })
                .collect(),
        });
        let id = editor.plan.id.clone();
        root.confirm_work_split(true).unwrap();
        assert_eq!(root.remote_delegations.len(), 2);
        assert!(root.work_splits.plans[&id].steps[2].child.is_none());

        root.select_key(&other_key);
        let until = Instant::now() + Duration::from_secs(5);
        while !root.work_splits.plans[&id].settled() {
            assert!(Instant::now() < until, "{:?}", root.work_splits.plans[&id]);
            root.work_splits.last_poll = None;
            root.drive_work_splits();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(root.displayed_key(), Some(other_key));
        let plan = &root.work_splits.plans[&id];
        assert!(
            plan.steps.iter().all(|step| step.state == State::Done),
            "{plan:?}"
        );
        assert_eq!(root.remote_delegations.len(), 3);
        let supervisor = root.live.supervisor_handle().unwrap();
        for (index, step) in plan.steps.iter().enumerate() {
            let (_, child) = child_identity(step.child.as_ref().unwrap()).unwrap();
            let events = supervisor.events_since(&child, 0).unwrap().events;
            let text = events
                .iter()
                .find_map(|event| match &event.event {
                    AgentEvent::Item {
                        kind: ItemKind::UserMessage,
                        text,
                        ..
                    } => Some(text),
                    _ => None,
                })
                .unwrap();
            assert!(text.contains("Shared constraint") && text.contains(&format!("Task {index}")));
            assert_eq!(
                text.matches("test child result").count(),
                if index == 2 { 2 } else { 0 }
            );
        }
        let loaded = work_split::load_new(home.path(), |_| false).unwrap();
        assert_eq!(loaded, [plan.clone()]);
        assert!(loaded[0]
            .summary(UiLanguage::En)
            .contains("2. Write · codex · Completed"));
    }
}
