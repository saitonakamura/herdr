//! Agent waits: the API, and firing a wait as a message to its decider.

use super::responses::{encode_error, encode_error_body, encode_success};
use crate::api::schema::{
    EventData, EventEnvelope, EventKind, MessageKind, ResponseResult, TaskStatus, WaitCancelParams,
    WaitDecider, WaitDeclareParams, WaitExtendParams, WaitInfo, WaitListParams, WaitListState,
    WaitTarget,
};
use crate::app::messages::NewMessage;
use crate::app::wait_readers::{
    liveness_window, FailureKind, ReadOutcome, ORPHANED_LIVENESS_WINDOW, READ_ERROR_LIMIT,
    READ_TIMEOUT,
};
use crate::app::wait_runs::{
    check_run, parse_run_target, run_alive, run_check_line, run_outcome, run_until, RunUntil,
    RUN_CHECK_INTERVAL, RUN_SOURCE, RUN_UNTIL_EXIT, RUN_UNTIL_SUCCESS,
};
use crate::app::waits::{
    epoch_now_ms, node_outcome, node_until, task_status_name, ChangeError, DeclareError, NewWait,
    Wait, WaitOutcome, WaitRecipient, WaitSource, WaitState, LIVE_LIMIT, LIVE_PER_WAITER_LIMIT,
    MAX_EXTENSIONS, NODE_SOURCE,
};
use crate::app::App;
use crate::terminal::AgentId;

/// Source kinds herdr reads itself; advertised as `wait_sources`. Plugin readers add others.
pub(crate) const WAIT_SOURCES: &[&str] = &[NODE_SOURCE, RUN_SOURCE];

const SOURCE_UNREACHABLE: &str = "failed: source unreachable";
const READER_DEAD: &str = "failed: reader dead";
const SOURCE_REFUSED: &str = "failed: the reader cannot read this source";

/// The sender name a fired wait's message carries.
const WAIT_SENDER: &str = "herdr wait";
const SUMMARY_LIMIT: usize = 200;

impl App {
    pub(in crate::app) fn handle_wait_declare(
        &mut self,
        id: String,
        params: WaitDeclareParams,
    ) -> String {
        let summary = params.summary.trim().to_owned();
        if summary.is_empty() || summary.chars().count() > SUMMARY_LIMIT {
            return invalid_wait(id, "wait summary must be 1 to 200 characters");
        }
        let mut read = false;
        if let Some(on) = &params.on {
            read = !WAIT_SOURCES.contains(&on.kind.as_str());
            if read && self.wait_reader_for(&on.kind).is_none() {
                return encode_error(
                    id,
                    "wait_source_unsupported",
                    format!(
                        "this server cannot wait on {:?} sources; wait_sources and the plugins' readers list the kinds it can",
                        on.kind
                    ),
                );
            }
            if on.target.trim().is_empty() {
                return invalid_wait(id, "on needs a target: KIND:TARGET");
            }
            if read
                && params
                    .until
                    .as_deref()
                    .is_none_or(|until| until.trim().is_empty())
            {
                return invalid_wait(
                    id,
                    format!(
                        "a {} wait needs until: the state that satisfies it",
                        on.kind
                    ),
                );
            }
        } else if params.until.is_some() {
            return invalid_wait(id, "until needs on: it names a state of the source");
        }
        let now = epoch_now_ms();
        let deadline_at_ms = match deadline(params.deadline_at_ms, params.deadline_in_ms, now) {
            Ok(deadline) => deadline,
            Err(message) => return invalid_wait(id, message),
        };
        let waiter = match self.message_agent_id(&params.waiter) {
            Ok(agent_id) => agent_id,
            Err(err) => return encode_error_body(id, self.agent_parent_error_body(err)),
        };
        let mut run_start_token = None;
        let (on, until) = match params.on {
            Some(on) if on.kind == NODE_SOURCE => {
                let Some(until) = node_until(params.until.as_deref()) else {
                    return invalid_wait(
                        id,
                        "a node wait's until is a task status: complete, failed, closed, needs_parent or needs_user",
                    );
                };
                let node = match self.node_agent_id(&on.target) {
                    Ok(node) => node,
                    Err(err) => return encode_error_body(id, self.agent_parent_error_body(err)),
                };
                if node == waiter {
                    return invalid_wait(id, "an agent cannot wait on itself");
                }
                let on = WaitSource {
                    kind: on.kind,
                    target: node.to_string(),
                };
                (Some(on), Some(task_status_name(until).to_owned()))
            }
            Some(on) if on.kind == RUN_SOURCE => {
                let Some(until) = run_until(params.until.as_deref().map(str::trim)) else {
                    return invalid_wait(id, "a run wait's until is exit or success");
                };
                let target = match parse_run_target(on.target.trim()) {
                    Ok(target) => target,
                    Err(message) => return invalid_wait(id, message),
                };
                run_start_token = crate::platform::process_exists(target.pid)
                    .then(|| crate::platform::process_start_token(target.pid))
                    .flatten();
                let on = WaitSource {
                    kind: on.kind,
                    target: format!("{}:{}", target.pid, target.exit_file.display()),
                };
                let until = match until {
                    RunUntil::Exit => RUN_UNTIL_EXIT,
                    RunUntil::Success => RUN_UNTIL_SUCCESS,
                };
                (Some(on), Some(until.to_owned()))
            }
            on => (
                on.map(|on| WaitSource {
                    kind: on.kind,
                    target: on.target.trim().to_owned(),
                }),
                params.until.map(|until| until.trim().to_owned()),
            ),
        };
        let declared = self.state.waits.declare(NewWait {
            waiter: waiter.clone(),
            on,
            until,
            summary,
            deadline_at_ms,
            then: params.then,
            rearm: params.rearm,
            created_at_ms: now,
            run_start_token,
        });
        let wait = match declared {
            Ok(wait) => wait.info(),
            Err(DeclareError::Cycle(path)) => return self.wait_cycle_error(id, &path, &waiter),
            Err(err) => return declare_error(id, err, params.rearm, &waiter),
        };
        let wait_id = wait.wait_id;
        self.waits_changed(&waiter);
        self.emit_event(EventEnvelope {
            event: EventKind::WaitDeclared,
            data: EventData::WaitDeclared { wait },
        });
        // A node that has closed, or already reached a state the wait cares about, settles it now.
        self.settle_node_wait_now(wait_id);
        self.check_run_wait(wait_id, std::time::Instant::now());
        if read {
            self.wait_reads.declared(wait_id, std::time::Instant::now());
        }
        match self.state.waits.get(wait_id) {
            Some(wait) => encode_success(id, ResponseResult::WaitInfo { wait: wait.info() }),
            None => wait_not_found(id, wait_id),
        }
    }

    /// The node already waits on the waiter: names both, and the waits between them.
    fn wait_cycle_error(&self, id: String, path: &[u64], waiter: &AgentId) -> String {
        let node = path
            .first()
            .and_then(|first| self.state.waits.get(*first))
            .map_or_else(
                || "the node".to_owned(),
                |wait| format!("agent {}", self.agent_label(&wait.waiter)),
            );
        let path = path
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" → ");
        encode_error(
            id,
            "wait_cycle",
            format!(
                "{node} already waits on agent {} through wait {path}; waiting on it would leave both waiting for each other",
                self.agent_label(waiter)
            ),
        )
    }

    /// The node's agent id. An id that names no agent is a node that has closed.
    fn node_agent_id(
        &mut self,
        target: &str,
    ) -> Result<AgentId, crate::app::agent_identity::AgentParentError> {
        match self.message_agent_id(target) {
            Ok(node) => Ok(node),
            Err(err) => AgentId::parse(target).ok_or(err),
        }
    }

    pub(in crate::app) fn handle_wait_list(
        &mut self,
        id: String,
        params: WaitListParams,
    ) -> String {
        let waiter = match params
            .waiter
            .as_deref()
            .map(|target| self.existing_agent_id(target))
        {
            Some(Ok(agent_id)) => Some(agent_id),
            Some(Err(err)) => return encode_error_body(id, self.agent_parent_error_body(err)),
            None => None,
        };
        let waits: Vec<WaitInfo> = self
            .state
            .waits
            .iter()
            .filter(|wait| {
                // A filter naming an agent without an id matches nothing.
                waiter
                    .as_ref()
                    .is_none_or(|waiter| waiter.as_ref() == Some(&wait.waiter))
                    && state_matches(params.state, &wait.state)
            })
            .map(Wait::info)
            .collect();
        encode_success(id, ResponseResult::WaitList { waits })
    }

    pub(in crate::app) fn handle_wait_get(&mut self, id: String, target: WaitTarget) -> String {
        match self.state.waits.get(target.wait_id) {
            Some(wait) => encode_success(id, ResponseResult::WaitInfo { wait: wait.info() }),
            None => wait_not_found(id, target.wait_id),
        }
    }

    pub(in crate::app) fn handle_wait_extend(
        &mut self,
        id: String,
        params: WaitExtendParams,
    ) -> String {
        if let Err(response) = self.check_wait_asker(&id, params.wait_id, params.by.as_deref()) {
            return response;
        }
        let deadline_at_ms =
            match deadline(params.deadline_at_ms, params.deadline_in_ms, epoch_now_ms()) {
                Ok(deadline) => deadline,
                Err(message) => return invalid_wait(id, message),
            };
        match self.state.waits.extend(params.wait_id, deadline_at_ms) {
            Ok(wait) => {
                let (wait, waiter) = (wait.info(), wait.waiter.clone());
                self.waits_changed(&waiter);
                encode_success(id, ResponseResult::WaitInfo { wait })
            }
            Err(err) => change_error(id, err, params.wait_id),
        }
    }

    pub(in crate::app) fn handle_wait_cancel(
        &mut self,
        id: String,
        params: WaitCancelParams,
    ) -> String {
        if let Err(response) = self.check_wait_asker(&id, params.wait_id, params.by.as_deref()) {
            return response;
        }
        let was_live = self
            .state
            .waits
            .get(params.wait_id)
            .is_some_and(Wait::is_live);
        match self.state.waits.cancel(params.wait_id, epoch_now_ms()) {
            Ok(wait) => {
                let (wait, waiter) = (wait.info(), wait.waiter.clone());
                self.waits_changed(&waiter);
                if was_live {
                    self.emit_event(EventEnvelope {
                        event: EventKind::WaitFinished,
                        data: EventData::WaitFinished { wait: wait.clone() },
                    });
                }
                encode_success(id, ResponseResult::WaitInfo { wait })
            }
            Err(err) => change_error(id, err, params.wait_id),
        }
    }

    /// Starts the reads that are due and fires every live wait whose deadline has passed. Cheap
    /// when nothing is due: one lookup in each index.
    pub(crate) fn fire_due_waits(&mut self) {
        self.read_gate
            .sample(std::time::Instant::now(), epoch_now_ms());
        self.run_due_wait_reads(std::time::Instant::now());
        self.run_due_run_checks(std::time::Instant::now());
        let now = epoch_now_ms();
        if self
            .state
            .waits
            .next_deadline_ms()
            .is_none_or(|deadline| deadline > now)
        {
            return;
        }
        for wait_id in self.state.waits.due(now) {
            let missed = self
                .state
                .waits
                .get(wait_id)
                .is_some_and(|wait| wait.deadline_at_ms < self.state.server_started_at_ms);
            let reason = if missed {
                "deadline passed while the server was down"
            } else {
                "deadline passed"
            };
            self.fire_wait(wait_id, now, reason.to_owned());
        }
    }

    /// A node's task status changed: settles the live waits on it that this concerns.
    pub(in crate::app) fn node_task_status_changed(&mut self, node: &AgentId, status: TaskStatus) {
        for wait_id in self.state.waits.live_on_node(node) {
            self.settle_node_wait(wait_id, status);
        }
    }

    /// Settles the live waits on nodes that are gone, as `closed`.
    pub(in crate::app) fn settle_waits_on_gone_nodes(
        &mut self,
        live: &std::collections::HashSet<AgentId>,
    ) {
        for wait_id in self.state.waits.live_on_nodes_not_in(live) {
            self.settle_node_wait(wait_id, TaskStatus::Closed);
        }
    }

    fn settle_node_wait_now(&mut self, wait_id: u64) {
        let Some(node) = self
            .state
            .waits
            .get(wait_id)
            .and_then(|wait| wait.on.as_ref()?.node())
        else {
            return;
        };
        let status = match self.terminal_with_agent_id(&node) {
            Some(terminal_id) => self
                .state
                .terminals
                .get(&terminal_id)
                .and_then(|terminal| terminal.task_status),
            None => Some(TaskStatus::Closed),
        };
        if let Some(status) = status {
            self.settle_node_wait(wait_id, status);
        }
    }

    fn settle_node_wait(&mut self, wait_id: u64, status: TaskStatus) {
        let Some(wait) = self.state.waits.get(wait_id).filter(|wait| wait.is_live()) else {
            return;
        };
        let Some(node) = wait.on.as_ref().and_then(WaitSource::node) else {
            return;
        };
        let until =
            node_until(wait.until.as_deref()).unwrap_or(crate::app::waits::NODE_UNTIL_DEFAULT);
        match node_outcome(&node, until, status) {
            Some(WaitOutcome::Satisfied(reason)) => {
                self.satisfy_wait(wait_id, epoch_now_ms(), reason);
            }
            Some(WaitOutcome::Fired(reason)) => self.fire_wait(wait_id, epoch_now_ms(), reason),
            None => {}
        }
    }

    /// Marks a wait satisfied and tells its waiter, whatever its decider: this is the waiter's news.
    fn satisfy_wait(&mut self, wait_id: u64, now: u64, reason: String) {
        let Some(wait) = self.state.waits.satisfy(wait_id, now).cloned() else {
            return;
        };
        tracing::info!(wait_id, reason, "wait satisfied");
        let body = self.wait_satisfied_body(&wait);
        self.queue_message(NewMessage {
            kind: MessageKind::Tell,
            from: None,
            from_name: WAIT_SENDER.to_owned(),
            to: wait.waiter.clone(),
            summary: format!("wait {wait_id} satisfied: {reason}: {}", wait.summary),
            body: Some(body),
            reply_to: None,
            sent_at_ms: now,
            wait_id: Some(wait_id),
        });
        self.waits_changed(&wait.waiter);
        self.emit_event(EventEnvelope {
            event: EventKind::WaitFinished,
            data: EventData::WaitFinished { wait: wait.info() },
        });
    }

    /// The next deadline as an `Instant`, converted against the wall clock now, or the next read.
    pub(crate) fn next_wait_deadline(&self, now: std::time::Instant) -> Option<std::time::Instant> {
        // A deadline past what an Instant can hold needs no wake-up: the loop polls anyway.
        let deadline = self.state.waits.next_deadline_ms().and_then(|deadline| {
            let wait = deadline.saturating_sub(epoch_now_ms());
            now.checked_add(std::time::Duration::from_millis(wait))
        });
        [
            deadline,
            self.wait_reads.next_due(),
            self.wait_runs.next_due(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Watches the live reader and run waits again, after a load or handoff: each is looked at
    /// at once, and a reader's liveness window starts now.
    pub(in crate::app) fn watch_live_wait_sources(&mut self) {
        let now = std::time::Instant::now();
        let watched: Vec<(u64, bool)> = self
            .state
            .waits
            .iter()
            .filter(|wait| wait.is_live())
            .filter_map(|wait| {
                let kind = wait.on.as_ref()?.kind.as_str();
                if kind == RUN_SOURCE {
                    Some((wait.id, true))
                } else {
                    (!WAIT_SOURCES.contains(&kind)).then_some((wait.id, false))
                }
            })
            .collect();
        for (wait_id, run) in watched {
            if run {
                self.wait_runs.add(wait_id, now);
            } else {
                self.wait_reads.add(wait_id, now);
            }
        }
    }

    /// Looks at each run wait that is due.
    fn run_due_run_checks(&mut self, now: std::time::Instant) {
        if self.wait_runs.next_due().is_none_or(|due| due > now) {
            return;
        }
        for wait_id in self.wait_runs.take_due(now) {
            self.check_run_wait(wait_id, now);
        }
    }

    /// Settles a live run wait when its run has ended, and otherwise looks again later.
    fn check_run_wait(&mut self, wait_id: u64, now: std::time::Instant) {
        let Some(wait) = self.state.waits.get(wait_id).filter(|wait| wait.is_live()) else {
            return;
        };
        let Some(on) = wait.on.as_ref().filter(|on| on.kind == RUN_SOURCE) else {
            return;
        };
        let (Ok(target), Some(until)) = (
            parse_run_target(&on.target),
            run_until(wait.until.as_deref()),
        ) else {
            return;
        };
        let start_token = wait.run_start_token;
        let check = check_run(&target, |pid| run_alive(pid, start_token));
        match run_outcome(target.pid, until, &check) {
            Some(WaitOutcome::Satisfied(reason)) => {
                self.satisfy_wait(wait_id, epoch_now_ms(), reason);
            }
            Some(WaitOutcome::Fired(reason)) => self.fire_wait(wait_id, epoch_now_ms(), reason),
            None => self.wait_runs.add(wait_id, now + RUN_CHECK_INTERVAL),
        }
    }

    /// The host is going to sleep or has woken: reader waits read nothing until it is awake (073).
    pub(crate) fn host_power_event(&mut self, event: crate::platform::HostPowerEvent) {
        tracing::debug!(?event, "host power event for wait reads");
        self.read_gate.power_event(event, std::time::Instant::now());
    }

    /// Looks at each reader wait that is due: fires it when no read has landed within its
    /// liveness window, and otherwise starts a read when its kind still has a reader. While the
    /// host sleeps or the network is getting back after a wake, looks are put off instead, and
    /// the time does not count toward the liveness window.
    fn run_due_wait_reads(&mut self, now: std::time::Instant) {
        if self.wait_reads.next_due().is_none_or(|due| due > now) {
            return;
        }
        if let Some(until) = self.read_gate.closed_until(now) {
            for wait_id in self.wait_reads.take_due(now) {
                self.wait_reads.excuse(wait_id, until);
                self.wait_reads.reschedule(wait_id, until);
            }
            return;
        }
        for wait_id in self.wait_reads.take_due(now) {
            let Some(on) = self
                .state
                .waits
                .get(wait_id)
                .filter(|wait| wait.is_live())
                .and_then(|wait| wait.on.clone())
            else {
                self.wait_reads.remove(wait_id);
                continue;
            };
            let reader = self.wait_reader_for(&on.kind);
            let interval = reader
                .as_ref()
                .map(|(_, reader)| std::time::Duration::from_millis(reader.interval_ms));
            let window = interval.map_or(ORPHANED_LIVENESS_WINDOW, liveness_window);
            let last_landed = self.wait_reads.last_landed(wait_id).unwrap_or(now);
            if now.saturating_duration_since(last_landed) >= window {
                self.wait_reads.remove(wait_id);
                self.fire_wait(wait_id, epoch_now_ms(), READER_DEAD.to_owned());
                continue;
            }
            let (Some((plugin, reader)), Some(interval)) = (reader, interval) else {
                // No plugin reads this kind now: only the liveness window can end the wait early.
                self.wait_reads.reschedule(wait_id, last_landed + window);
                continue;
            };
            let next = (now + interval).min(last_landed + window);
            if self.wait_reads.in_flight(wait_id) {
                self.wait_reads.reschedule(wait_id, next);
            } else if !self.wait_reads.has_room() {
                self.wait_reads.retry_soon(wait_id, now);
            } else {
                self.start_wait_read(
                    wait_id,
                    &plugin,
                    &reader,
                    &format!("{}:{}", on.kind, on.target),
                );
                self.wait_reads.started(wait_id, now);
                self.wait_reads.reschedule(wait_id, next);
            }
        }
    }

    /// A read came back: records it on the wait, and settles the wait when the read says so. A
    /// failure that ran across a sleep, or landed while the host sleeps or the network is getting
    /// back, counts as offline whatever the reader said.
    pub(in crate::app) fn wait_read_finished(&mut self, wait_id: u64, outcome: ReadOutcome) {
        let landed_at = std::time::Instant::now();
        self.read_gate.sample(landed_at, epoch_now_ms());
        let Some(started_at) = self.wait_reads.landed(wait_id, landed_at) else {
            return;
        };
        let Some((until, on)) = self
            .state
            .waits
            .get(wait_id)
            .filter(|wait| wait.is_live())
            .and_then(|wait| Some((wait.until.clone(), wait.on.clone()?)))
        else {
            self.wait_reads.remove(wait_id);
            return;
        };
        let source = format!("{}:{}", on.kind, on.target);
        let now = epoch_now_ms();
        let settled = match outcome {
            ReadOutcome::Read(state, vocabulary) => {
                self.wait_reads.read_ok(wait_id);
                self.state
                    .waits
                    .record_read(wait_id, now, Ok(state.clone()));
                let until = until.unwrap_or_default();
                if until == state {
                    Some(WaitOutcome::Satisfied(format!("{source} is {state}")))
                } else {
                    // A state the reader says this kind never reports would hold the wait to its deadline (113).
                    vocabulary
                        .and_then(|vocabulary| vocabulary.refuses(&on.kind, &on.target, &until))
                        .map(|why| WaitOutcome::Fired(format!("failed: {why}")))
                }
            }
            ReadOutcome::Failed(error, kind) => {
                let offline = kind == FailureKind::Offline
                    || self.read_gate.spanned_sleep(started_at)
                    || self.read_gate.closed_until(landed_at).is_some();
                let errors = self
                    .state
                    .waits
                    .record_read(wait_id, now, Err((error, offline)));
                let unreachable = errors.is_some_and(|errors| errors.source >= READ_ERROR_LIMIT);
                if !unreachable && !self.wait_reads.reread_soon(wait_id, landed_at) && offline {
                    self.back_off_offline_read(wait_id, &on.kind, landed_at);
                }
                unreachable.then(|| WaitOutcome::Fired(SOURCE_UNREACHABLE.to_owned()))
            }
            ReadOutcome::Refused(error) => {
                self.state
                    .waits
                    .record_read(wait_id, now, Err((error, false)));
                Some(WaitOutcome::Fired(SOURCE_REFUSED.to_owned()))
            }
        };
        self.state.mark_session_dirty();
        self.schedule_session_save();
        if settled.is_some() {
            self.wait_reads.remove(wait_id);
        }
        match settled {
            Some(WaitOutcome::Fired(reason)) => self.fire_wait(wait_id, now, reason),
            Some(WaitOutcome::Satisfied(reason)) => self.satisfy_wait(wait_id, now, reason),
            None => {}
        }
    }

    /// After an offline failure the next read waits twice the interval, as far as the liveness
    /// window leaves room for a read that runs to its timeout.
    fn back_off_offline_read(&mut self, wait_id: u64, kind: &str, landed_at: std::time::Instant) {
        let Some((_, reader)) = self.wait_reader_for(kind) else {
            return;
        };
        let interval = std::time::Duration::from_millis(reader.interval_ms);
        let room = liveness_window(interval)
            .saturating_sub(READ_TIMEOUT + std::time::Duration::from_secs(5));
        let delay = (interval * 2).min(room);
        if delay > interval {
            self.wait_reads.reschedule(wait_id, landed_at + delay);
        }
    }

    fn fire_wait(&mut self, wait_id: u64, now: u64, reason: String) {
        let Some(wait) = self.state.waits.get(wait_id).cloned() else {
            return;
        };
        let escalated = wait.extensions >= MAX_EXTENSIONS;
        let mut deciders = vec![wait.then];
        if escalated {
            deciders.extend(one_level_up(wait.then));
        }
        let mut recipients: Vec<WaitRecipient> = Vec::new();
        for decider in deciders {
            let recipient = self.resolve_wait_decider(decider, &wait.waiter);
            if !recipients.contains(&recipient) {
                recipients.push(recipient);
            }
        }
        let Some(fired) =
            self.state
                .waits
                .fire(wait_id, now, reason.clone(), recipients.clone(), escalated)
        else {
            return;
        };
        let info = fired.info();
        tracing::info!(wait_id, reason, ?recipients, "wait fired");
        let body = self.wait_message_body(&wait, escalated);
        for recipient in &recipients {
            if let WaitRecipient::Agent(to) = recipient {
                self.queue_message(NewMessage {
                    kind: MessageKind::Tell,
                    from: None,
                    from_name: WAIT_SENDER.to_owned(),
                    to: to.clone(),
                    summary: format!("wait {wait_id} fired: {reason}: {}", wait.summary),
                    body: Some(body.clone()),
                    reply_to: None,
                    sent_at_ms: now,
                    wait_id: Some(wait_id),
                });
            }
        }
        self.waits_changed(&wait.waiter);
        self.emit_event(EventEnvelope {
            event: EventKind::WaitFired,
            data: EventData::WaitFired { wait: info },
        });
    }

    /// `self` is the waiter; `parent` its parent now, or the user when it has none.
    fn resolve_wait_decider(&self, decider: WaitDecider, waiter: &AgentId) -> WaitRecipient {
        match decider {
            WaitDecider::Waiter => WaitRecipient::Agent(waiter.clone()),
            WaitDecider::Parent => self
                .agent_parent(waiter)
                .map_or(WaitRecipient::User, WaitRecipient::Agent),
            WaitDecider::User => WaitRecipient::User,
        }
    }

    fn agent_parent(&self, agent_id: &AgentId) -> Option<AgentId> {
        self.terminal_with_agent_id(agent_id)
            .and_then(|terminal_id| self.state.terminals.get(&terminal_id))
            .and_then(|terminal| terminal.parent_agent_id.clone())
    }

    fn wait_message_body(&self, wait: &Wait, escalated: bool) -> String {
        let then = match wait.then {
            WaitDecider::Waiter => "self",
            WaitDecider::Parent => "parent",
            WaitDecider::User => "user",
        };
        let mut body = format!(
            "waiter: {}\n{}then: {then}\nextensions: {} of {MAX_EXTENSIONS}",
            self.agent_label(&wait.waiter),
            self.wait_source_lines(wait),
            wait.extensions
        );
        if escalated {
            body.push_str(", spent: escalated one level up");
        }
        body.push_str(&format!(
            "\n\nre-arm with `herdr wait declare {} --rearm {} --summary … --deadline …`, or see `herdr wait show {}`",
            wait.waiter, wait.id, wait.id
        ));
        body
    }

    fn wait_satisfied_body(&self, wait: &Wait) -> String {
        format!(
            "waiter: {}\n{}\nsee `herdr wait show {}`",
            self.agent_label(&wait.waiter),
            self.wait_source_lines(wait),
            wait.id
        )
    }

    /// What the wait watched, read again now: the node's name and where it stands.
    fn wait_source_lines(&self, wait: &Wait) -> String {
        let Some(on) = &wait.on else {
            return String::new();
        };
        if on.kind == RUN_SOURCE {
            return run_source_lines(wait, on);
        }
        let Some(node) = on.node() else {
            return self.read_source_lines(wait, on);
        };
        let until = wait.until.as_deref().unwrap_or_default();
        let now = match self
            .terminal_with_agent_id(&node)
            .and_then(|terminal_id| self.state.terminals.get(&terminal_id))
        {
            Some(terminal) => terminal
                .task_status
                .map_or("no task status reported", task_status_name)
                .to_owned(),
            None => "closed".to_owned(),
        };
        format!(
            "on: node {}, until {until}\nnode now: {now}\n",
            self.agent_label(&node)
        )
    }

    /// A reader wait's source, and what its reads found.
    fn read_source_lines(&self, wait: &Wait, on: &WaitSource) -> String {
        let until = wait.until.as_deref().unwrap_or_default();
        let mut lines = format!("on: {}:{}, until {until}\n", on.kind, on.target);
        match (&wait.last_state, wait.last_ok_at_ms) {
            (Some(state), Some(at_ms)) => lines.push_str(&format!(
                "last read: {state}, {}s ago\n",
                epoch_now_ms().saturating_sub(at_ms) / 1_000
            )),
            _ => lines.push_str("last read: none landed\n"),
        }
        if wait.errors > 0 {
            let offline = match wait.offline_errors {
                0 => String::new(),
                n => format!(" ({n} offline)"),
            };
            lines.push_str(&format!(
                "failed reads in a row: {}{offline}, last: {}\n",
                wait.errors,
                wait.last_error.as_deref().unwrap_or("unknown")
            ));
        }
        lines
    }

    /// `name (id)`, or the id alone for an agent without a name or one that has closed.
    fn agent_label(&self, agent_id: &AgentId) -> String {
        let name = self.agent_display_name(agent_id);
        if name == agent_id.to_string() {
            name
        } else {
            format!("{name} ({agent_id})")
        }
    }

    /// The waiter, its parent and the user may change a wait. A pane without an agent asks as
    /// the user, since that is a person at a shell.
    fn check_wait_asker(&self, id: &str, wait_id: u64, by: Option<&str>) -> Result<(), String> {
        let Some(wait) = self.state.waits.get(wait_id) else {
            return Err(wait_not_found(id.to_owned(), wait_id));
        };
        let Some(target) = by else {
            return Ok(());
        };
        let asker = match self.existing_agent_id(target) {
            Ok(Some(agent_id)) => agent_id,
            Ok(None) => return Ok(()),
            Err(err) => {
                return Err(encode_error_body(
                    id.to_owned(),
                    self.agent_parent_error_body(err),
                ))
            }
        };
        if asker == wait.waiter || self.agent_parent(&wait.waiter).as_ref() == Some(&asker) {
            return Ok(());
        }
        Err(encode_error(
            id.to_owned(),
            "wait_not_permitted",
            format!(
                "agent {asker} may not change wait {wait_id}: only its waiter, the waiter's parent or the user may"
            ),
        ))
    }

    /// Cancels the live waits of agents that are gone; run where gone agents are found.
    pub(in crate::app) fn cancel_waits_of_gone_agents(
        &mut self,
        live: &std::collections::HashSet<AgentId>,
    ) {
        let (cancelled, changed) = self.state.waits.cancel_waiters_not_in(live, epoch_now_ms());
        if !changed {
            return;
        }
        if !cancelled.is_empty() {
            tracing::info!(?cancelled, "cancelled the waits of agents that are gone");
        }
        self.state.mark_session_dirty();
        self.schedule_session_save();
        for wait_id in cancelled {
            if let Some(wait) = self.state.waits.get(wait_id) {
                let wait = wait.info();
                self.emit_event(EventEnvelope {
                    event: EventKind::WaitFinished,
                    data: EventData::WaitFinished { wait },
                });
            }
        }
    }

    /// The waiter reported, so what its fired waits needed from the user is settled.
    pub(in crate::app) fn clear_wait_needs_user(&mut self, waiter: &AgentId) -> bool {
        let cleared = self.state.waits.clear_needs_user(waiter);
        if cleared {
            self.state.mark_session_dirty();
            self.schedule_session_save();
        }
        cleared
    }

    /// Saves, and republishes the waiter's pane: its `live_waits` or `wait_needs_user` moved, and
    /// with them maybe whether it is awaiting.
    fn waits_changed(&mut self, waiter: &AgentId) {
        self.state.mark_session_dirty();
        self.schedule_session_save();
        if let Some((ws_idx, pane_id)) = self
            .terminal_with_agent_id(waiter)
            .and_then(|terminal_id| self.pane_for_terminal(&terminal_id))
        {
            self.emit_pane_updated(ws_idx, pane_id);
            let declared = self.state.waits.live_count(waiter) > 0;
            self.set_pane_declared_wait(pane_id, declared);
        }
    }

    /// Brings every agent's awaiting-from-a-wait in line with the store, after a load or handoff.
    pub(in crate::app) fn sync_declared_waits(&mut self) {
        let stale: Vec<crate::terminal::TerminalId> = self
            .state
            .terminals
            .values()
            .filter(|terminal| {
                let declared = terminal
                    .agent_id
                    .as_ref()
                    .is_some_and(|agent_id| self.state.waits.live_count(agent_id) > 0);
                terminal.declared_wait() != declared
            })
            .map(|terminal| terminal.id.clone())
            .collect();
        for terminal_id in stale {
            let declared = self
                .state
                .terminals
                .get(&terminal_id)
                .and_then(|terminal| terminal.agent_id.as_ref())
                .is_some_and(|agent_id| self.state.waits.live_count(agent_id) > 0);
            match self.pane_for_terminal(&terminal_id) {
                Some((_, pane_id)) => self.set_pane_declared_wait(pane_id, declared),
                None => {
                    if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                        terminal.set_declared_wait(declared, std::time::Instant::now());
                    }
                }
            }
        }
    }

    fn set_pane_declared_wait(&mut self, pane_id: crate::layout::PaneId, declared: bool) {
        if let Some(update) = self.state.set_declared_wait(pane_id, declared) {
            self.emit_pane_state_update(&update);
        }
    }
}

fn one_level_up(decider: WaitDecider) -> Option<WaitDecider> {
    match decider {
        WaitDecider::Waiter => Some(WaitDecider::Parent),
        WaitDecider::Parent => Some(WaitDecider::User),
        WaitDecider::User => None,
    }
}

fn state_matches(filter: WaitListState, state: &WaitState) -> bool {
    matches!(
        (filter, state),
        (WaitListState::All, _)
            | (WaitListState::Live, WaitState::Live)
            | (WaitListState::Fired, WaitState::Fired { .. })
            | (WaitListState::Satisfied, WaitState::Satisfied { .. })
            | (WaitListState::Cancelled, WaitState::Cancelled { .. })
    )
}

/// Exactly one of an absolute deadline and one relative to now, and not already passed.
fn deadline(at_ms: Option<u64>, in_ms: Option<u64>, now: u64) -> Result<u64, &'static str> {
    let deadline = match (at_ms, in_ms) {
        (Some(at), None) => at,
        (None, Some(after)) => now.saturating_add(after),
        _ => return Err("give exactly one of deadline_at_ms and deadline_in_ms"),
    };
    if deadline <= now {
        return Err("the deadline has already passed");
    }
    Ok(deadline)
}

/// A run wait's source, and where the run stands now.
fn run_source_lines(wait: &Wait, on: &WaitSource) -> String {
    let until = wait.until.as_deref().unwrap_or_default();
    let Ok(target) = parse_run_target(&on.target) else {
        return format!("on: run:{}, until {until}\n", on.target);
    };
    let check = check_run(&target, |pid| run_alive(pid, wait.run_start_token));
    format!(
        "on: run {}, exit file {}, until {until}\nrun now: {}\n",
        target.pid,
        target.exit_file.display(),
        run_check_line(&check)
    )
}

fn declare_error(id: String, err: DeclareError, rearm: Option<u64>, waiter: &AgentId) -> String {
    let rearm = rearm.unwrap_or_default();
    match err {
        DeclareError::WaiterLimit => encode_error(
            id,
            "wait_limit",
            format!("agent {waiter} already has {LIVE_PER_WAITER_LIMIT} live waits"),
        ),
        DeclareError::SessionLimit => encode_error(
            id,
            "wait_limit",
            format!("the session already has {LIVE_LIMIT} live waits"),
        ),
        DeclareError::MissingDecider => invalid_wait(
            id,
            "then is required: self, parent or user (a re-arm inherits it)",
        ),
        DeclareError::RearmNotFound => wait_not_found(id, rearm),
        DeclareError::RearmNotFired => invalid_wait(
            id,
            format!("wait {rearm} has not fired, so it cannot be re-armed"),
        ),
        DeclareError::RearmOtherWaiter => invalid_wait(
            id,
            format!("wait {rearm} belongs to another agent; only its waiter can re-arm it"),
        ),
        DeclareError::RearmDeciderMismatch => invalid_wait(
            id,
            format!("a re-arm inherits then from wait {rearm}; leave then out or repeat it"),
        ),
        DeclareError::Cycle(_) => encode_error(
            id,
            "wait_cycle",
            format!("the node already waits on agent {waiter}"),
        ),
    }
}

fn change_error(id: String, err: ChangeError, wait_id: u64) -> String {
    match err {
        ChangeError::NotFound => wait_not_found(id, wait_id),
        ChangeError::NotLive => encode_error(
            id,
            "wait_not_live",
            format!("wait {wait_id} has already finished"),
        ),
        ChangeError::ExtensionLimit => encode_error(
            id,
            "wait_extension_limit",
            format!(
                "wait {wait_id} has used its {MAX_EXTENSIONS} extensions; let it fire, or cancel it"
            ),
        ),
    }
}

fn invalid_wait(id: String, message: impl Into<String>) -> String {
    encode_error(id, "invalid_wait", message.into())
}

fn wait_not_found(id: String, wait_id: u64) -> String {
    encode_error(id, "wait_not_found", format!("wait {wait_id} not found"))
}

#[cfg(test)]
mod tests {
    use super::SOURCE_UNREACHABLE;
    use crate::api::schema::{
        AgentStatus, EventData, EventKind, MessageKind, MessageSendParams, Method, PaneTarget,
        Request, TaskStatus, WaitCancelParams, WaitDecider, WaitDeclareParams, WaitExtendParams,
        WaitSourceInfo,
    };
    use crate::app::wait_readers::{
        liveness_window, FailureKind, ReadOutcome, ORPHANED_LIVENESS_WINDOW, READ_ERROR_LIMIT,
        READ_TIMEOUT,
    };
    use crate::app::wait_runs::RUN_CHECK_INTERVAL;
    use crate::app::waits::{epoch_now_ms, NewWait, WaitRecipient, WaitState};
    use crate::app::App;
    use crate::detect::{Agent, AgentState};
    use crate::layout::PaneId;
    use crate::terminal::AgentId;

    const EMPTY: &str = "\u{276f} ";
    const LATER: u64 = 3_600_000;
    const READ_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

    struct Fixture {
        app: App,
        events: crate::api::EventHub,
        worker: PaneId,
        lead: PaneId,
    }

    fn fixture() -> Fixture {
        let events = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            events.clone(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("waits");
        let worker = workspace.tabs[0].root_pane;
        let lead = workspace.test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        let mut f = Fixture {
            app,
            events,
            worker,
            lead,
        };
        f.agent(worker, Agent::Claude, "worker");
        f.agent(lead, Agent::Pi, "lead");
        f.app.sync_agent_identities();
        f
    }

    impl Fixture {
        fn agent(&mut self, pane: PaneId, agent: Agent, name: &str) {
            let terminal = self.terminal(pane);
            terminal.set_detected_state(Some(agent), AgentState::Working);
            terminal.set_agent_name(name.into());
        }

        fn terminal(&mut self, pane: PaneId) -> &mut crate::terminal::TerminalState {
            let terminal_id = self.app.state.terminal_id_for_pane(0, pane).unwrap();
            self.app.state.terminals.get_mut(&terminal_id).unwrap()
        }

        fn id(&mut self, pane: PaneId) -> AgentId {
            self.terminal(pane).agent_id.clone().unwrap()
        }

        fn make_lead_parent(&mut self) {
            let lead = self.id(self.lead);
            self.terminal(self.worker).parent_agent_id = Some(lead);
        }

        fn public(&self, pane: PaneId) -> String {
            self.app.public_pane_id(0, pane).unwrap()
        }

        fn call(&mut self, method: Method) -> serde_json::Value {
            let response = self.app.handle_api_request(Request {
                id: "t".into(),
                method,
            });
            serde_json::from_str(&response).unwrap()
        }

        fn declare(&mut self, then: Option<WaitDecider>) -> serde_json::Value {
            let waiter = self.public(self.worker);
            self.call(Method::WaitDeclare(WaitDeclareParams {
                waiter,
                summary: "CI on !12".into(),
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                then,
                on: None,
                until: None,
                rearm: None,
            }))
        }

        /// The worker's wait, its deadline already passed while this server ran.
        fn due_wait(&mut self, then: WaitDecider, extensions: u8) -> u64 {
            let waiter = self.id(self.worker);
            // The start itself: due now, and never before the start, even within its millisecond.
            let due_at = self.app.state.server_started_at_ms;
            let waits = &mut self.app.state.waits;
            let id = waits
                .declare(NewWait {
                    waiter,
                    on: None,
                    until: None,
                    summary: "CI on !12".into(),
                    deadline_at_ms: epoch_now_ms() + LATER,
                    then: Some(then),
                    rearm: None,
                    created_at_ms: 1,
                    run_start_token: None,
                })
                .unwrap()
                .id;
            for _ in 0..extensions {
                waits.extend(id, epoch_now_ms() + LATER).unwrap();
            }
            waits.set_deadline_for_test(id, due_at);
            id
        }

        /// Messages queued so far: (to, summary, wait_id).
        fn messages(&self) -> Vec<(AgentId, String, Option<u64>)> {
            self.app
                .state
                .messages
                .iter()
                .map(|message| (message.to.clone(), message.summary.clone(), message.wait_id))
                .collect()
        }

        fn fired_to(&self, id: u64) -> (Vec<WaitRecipient>, bool) {
            match &self.app.state.waits.get(id).unwrap().state {
                WaitState::Fired { to, escalated, .. } => (to.clone(), *escalated),
                state => panic!("wait {id} has not fired: {state:?}"),
            }
        }

        /// Declares a wait of `waiter` on the agent in `node`, through the API.
        fn declare_on(
            &mut self,
            waiter: PaneId,
            node: &str,
            until: Option<&str>,
            then: WaitDecider,
        ) -> serde_json::Value {
            let waiter = self.public(waiter);
            self.call(Method::WaitDeclare(WaitDeclareParams {
                waiter,
                summary: "the worker's brief".into(),
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                then: Some(then),
                on: Some(WaitSourceInfo {
                    kind: "node".into(),
                    target: node.into(),
                }),
                until: until.map(str::to_owned),
                rearm: None,
            }))
        }

        /// Installs an enabled plugin that reads `kind` sources every 5 minutes.
        fn install_reader(&mut self, kind: &str) {
            let plugin = crate::api::schema::InstalledPluginInfo {
                plugin_id: "example.readers".into(),
                name: "Readers".into(),
                version: "0.1.0".into(),
                min_herdr_version: "0.7.0".into(),
                description: None,
                manifest_path: "/plugins/readers/herdr-plugin.toml".into(),
                plugin_root: "/plugins/readers".into(),
                enabled: true,
                platforms: None,
                build: Vec::new(),
                startup: Vec::new(),
                actions: Vec::new(),
                events: Vec::new(),
                panes: Vec::new(),
                link_handlers: Vec::new(),
                readers: vec![crate::api::schema::PluginManifestReader {
                    kind: kind.into(),
                    platforms: None,
                    command: vec!["homebase".into(), "read".into(), "--json".into()],
                    interval_ms: READ_INTERVAL.as_millis() as u64,
                }],
                source: Default::default(),
                warnings: Vec::new(),
            };
            self.app
                .state
                .installed_plugins
                .insert(plugin.plugin_id.clone(), plugin);
        }

        /// The worker declares a wait on `pr:o/r#1` until merged, decided by its parent.
        fn declare_read(&mut self, until: Option<&str>) -> serde_json::Value {
            let waiter = self.public(self.worker);
            self.call(Method::WaitDeclare(WaitDeclareParams {
                waiter,
                summary: "PR merged".into(),
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                then: Some(WaitDecider::Parent),
                on: Some(WaitSourceInfo {
                    kind: "pr".into(),
                    target: "o/r#1".into(),
                }),
                until: until.map(str::to_owned),
                rearm: None,
            }))
        }

        /// The worker declares a wait on a run of this test process, which leaves `exit_file`.
        fn declare_run(
            &mut self,
            exit_file: &std::path::Path,
            until: Option<&str>,
        ) -> serde_json::Value {
            let waiter = self.public(self.worker);
            self.call(Method::WaitDeclare(WaitDeclareParams {
                waiter,
                summary: "the build".into(),
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                then: Some(WaitDecider::Parent),
                on: Some(WaitSourceInfo {
                    kind: "run".into(),
                    target: format!("{}:{}", std::process::id(), exit_file.display()),
                }),
                until: until.map(str::to_owned),
                rearm: None,
            }))
        }

        fn reads_started(&self) -> Vec<(u64, Vec<String>)> {
            self.app.wait_reads.started_for_test.clone()
        }

        fn report(&mut self, pane: PaneId, status: TaskStatus) {
            let target = self.public(pane);
            self.app
                .set_agent_task_status(&target, status)
                .ok()
                .unwrap();
        }

        fn state(&self, id: u64) -> WaitState {
            self.app.state.waits.get(id).unwrap().state.clone()
        }

        fn agent_state(&mut self, pane: PaneId) -> AgentState {
            self.terminal(pane).state
        }

        fn agent_statuses(&self) -> Vec<AgentStatus> {
            self.events
                .events_after(0)
                .into_iter()
                .filter_map(|(_, event)| match event.data {
                    EventData::PaneAgentStatusChanged { agent_status, .. } => Some(agent_status),
                    _ => None,
                })
                .collect()
        }

        fn event_kinds(&self) -> Vec<EventKind> {
            self.events
                .events_after(0)
                .into_iter()
                .map(|(_, event)| event.event)
                .filter(|kind| {
                    matches!(
                        kind,
                        EventKind::WaitDeclared
                            | EventKind::WaitFired
                            | EventKind::WaitFinished
                            | EventKind::MessageQueued
                    )
                })
                .collect()
        }
    }

    #[test]
    fn a_due_wait_fires_a_tell_to_the_waiter_through_the_message_store() {
        let mut f = fixture();
        let worker = f.id(f.worker);
        let id = f.due_wait(WaitDecider::Waiter, 0);

        f.app.fire_due_waits();

        assert_eq!(
            f.messages(),
            vec![(
                worker.clone(),
                format!("wait {id} fired: deadline passed: CI on !12"),
                Some(id)
            )]
        );
        let message = f.app.state.messages.iter().next().unwrap();
        assert_eq!(message.kind, MessageKind::Tell);
        assert_eq!(
            (message.from.as_ref(), message.from_name.as_str()),
            (None, "herdr wait")
        );
        assert!(message.body.as_deref().unwrap().contains("--rearm"));
        assert_eq!(f.fired_to(id), (vec![WaitRecipient::Agent(worker)], false));
        assert_eq!(f.app.state.waits.next_deadline_ms(), None);
        assert_eq!(
            f.event_kinds(),
            vec![EventKind::MessageQueued, EventKind::WaitFired]
        );
        f.app.fire_due_waits();
        assert_eq!(f.messages().len(), 1, "a wait fires once");
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn nothing_fires_before_the_deadline_and_the_loop_wakes_for_it() {
        let mut f = fixture();
        let declared = f.declare(Some(WaitDecider::Waiter));
        assert_eq!(declared["result"]["wait"]["state"], "live", "{declared}");
        f.app.fire_due_waits();
        assert!(f.messages().is_empty());

        let now = std::time::Instant::now();
        let wake = f.app.next_wait_deadline(now).unwrap();
        assert!(wake > now + std::time::Duration::from_secs(3_500));
        assert!(wake <= now + std::time::Duration::from_secs(3_600));
        assert!(
            f.app
                .next_headless_loop_deadline_with_git_refresh(now, false, false)
                <= Some(wake)
        );
    }

    #[test]
    fn a_deadline_beyond_any_instant_does_not_panic_the_loop() {
        let mut f = fixture();
        let declared = f.call(Method::WaitDeclare(WaitDeclareParams {
            waiter: f.public(f.worker),
            summary: "forever".into(),
            deadline_at_ms: Some(u64::MAX),
            deadline_in_ms: None,
            then: Some(WaitDecider::Waiter),
            on: None,
            until: None,
            rearm: None,
        }));
        assert_eq!(declared["result"]["wait"]["state"], "live", "{declared}");
        let now = std::time::Instant::now();
        let day = std::time::Duration::from_secs(86_400);
        assert!(f
            .app
            .next_wait_deadline(now)
            .is_none_or(|wake| wake > now + day));
        f.app
            .next_headless_loop_deadline_with_git_refresh(now, false, false);
        f.app.fire_due_waits();
        assert!(f.messages().is_empty());
    }

    #[tokio::test]
    async fn a_fire_joins_the_recipients_backlog_as_one_block() {
        let mut f = fixture();
        let (runtime, mut typed) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        let rule = "\u{2500}".repeat(40);
        runtime.test_process_pty_bytes(
            format!("\u{25cf} Done.\r\n\r\n{rule}\r\n{EMPTY}\r\n{rule}\r\n  ~/repo\r\n").as_bytes(),
        );
        f.app.state.insert_test_runtime(f.worker, runtime);
        let to = f.public(f.worker);
        let sent = f.call(Method::MessageSend(MessageSendParams {
            to,
            summary: "heads up".into(),
            kind: MessageKind::Tell,
            body: None,
            from: None,
            reply_to: None,
        }));
        assert_eq!(sent["result"]["message"]["state"], "pending", "{sent}");
        let id = f.due_wait(WaitDecider::Waiter, 0);
        f.app.fire_due_waits();
        assert!(typed.try_recv().is_err(), "nothing typed while it works");

        let seq = f.app.state.next_agent_state_change_seq + 1;
        f.app.state.next_agent_state_change_seq = seq;
        let terminal = f.terminal(f.worker);
        terminal.set_detected_state(Some(Agent::Claude), AgentState::Idle);
        terminal.last_agent_state_change_seq = Some(seq);
        f.app.deliver_pending_messages();

        let text = typed.recv().await.expect("a block is typed");
        assert_eq!(&typed.recv().await.expect("and submitted")[..], b"\r");
        assert_eq!(
            String::from_utf8_lossy(&text),
            format!(
                "[herdr] 2 messages, oldest first: \
                 [from user] heads up (tell, just now, herdr message show 1) \
                 [from herdr wait] wait {id} fired: deadline passed: CI on !12 (tell, just now, herdr message show 2)"
            )
        );
    }

    #[test]
    fn the_parent_is_resolved_when_the_wait_fires() {
        let mut f = fixture();
        let declared = f.declare(Some(WaitDecider::Parent));
        let id = declared["result"]["wait"]["wait_id"].as_u64().unwrap();
        f.make_lead_parent();
        f.app.state.waits.set_deadline_for_test(id, 1);

        f.app.fire_due_waits();

        let lead = f.id(f.lead);
        assert_eq!(f.messages().len(), 1);
        assert_eq!(f.messages()[0].0, lead.clone());
        assert_eq!(f.fired_to(id), (vec![WaitRecipient::Agent(lead)], false));
        assert!(f
            .app
            .agent_info(0, f.worker)
            .unwrap()
            .wait_needs_user
            .is_none());
    }

    #[test]
    fn a_parentless_parent_wait_flags_the_user_until_the_waiter_reports() {
        let mut f = fixture();
        let id = f.due_wait(WaitDecider::Parent, 0);

        f.app.fire_due_waits();

        assert!(
            f.messages().is_empty(),
            "the user has no inbox: the flag is the fire"
        );
        assert_eq!(f.fired_to(id), (vec![WaitRecipient::User], false));
        let flag = f
            .app
            .agent_info(0, f.worker)
            .unwrap()
            .wait_needs_user
            .unwrap();
        assert_eq!(
            (flag.wait_id, flag.reason.as_str()),
            (id, "deadline passed")
        );
        assert_eq!(f.app.agent_info(0, f.worker).unwrap().task_status, None);

        let worker = f.public(f.worker);
        f.app
            .set_agent_task_status(&worker, TaskStatus::Running)
            .ok()
            .unwrap();
        assert!(f
            .app
            .agent_info(0, f.worker)
            .unwrap()
            .wait_needs_user
            .is_none());
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn spent_extensions_escalate_one_level_up() {
        let mut f = fixture();
        f.make_lead_parent();
        let (worker, lead) = (f.id(f.worker), f.id(f.lead));

        let to_self = f.due_wait(WaitDecider::Waiter, 2);
        f.app.fire_due_waits();
        assert_eq!(
            f.fired_to(to_self),
            (
                vec![
                    WaitRecipient::Agent(worker.clone()),
                    WaitRecipient::Agent(lead.clone())
                ],
                true
            )
        );
        let recipients: Vec<AgentId> = f.messages().into_iter().map(|(to, ..)| to).collect();
        assert_eq!(recipients, vec![worker, lead.clone()]);

        let to_parent = f.due_wait(WaitDecider::Parent, 2);
        f.app.fire_due_waits();
        assert_eq!(
            f.fired_to(to_parent),
            (vec![WaitRecipient::Agent(lead), WaitRecipient::User], true)
        );
        assert_eq!(
            f.app
                .agent_info(0, f.worker)
                .unwrap()
                .wait_needs_user
                .map(|flag| flag.wait_id),
            Some(to_parent)
        );

        let unspent = f.due_wait(WaitDecider::Parent, 1);
        f.app.fire_due_waits();
        assert!(
            !f.fired_to(unspent).1,
            "one extension left is no escalation"
        );
    }

    #[test]
    fn a_deadline_missed_while_the_server_was_down_fires_on_load_and_says_so() {
        let mut before = fixture();
        let id = before.due_wait(WaitDecider::Waiter, 0);
        let saved = serde_json::to_string(&before.app.state.waits).unwrap();

        let mut f = fixture();
        f.app.state.waits = serde_json::from_str(&saved).unwrap();
        let deadline = f.app.state.waits.get(id).unwrap().deadline_at_ms;
        f.app.state.server_started_at_ms = deadline + 1;
        let worker = before.id(before.worker);
        f.terminal(f.worker).agent_id = Some(worker);
        f.app.fire_due_waits();

        assert_eq!(
            f.messages()[0].1,
            format!("wait {id} fired: deadline passed while the server was down: CI on !12")
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_waiter_that_closes_has_its_live_waits_cancelled_silently() {
        let mut f = fixture();
        f.make_lead_parent();
        let declared = f.declare(Some(WaitDecider::Parent));
        let id = declared["result"]["wait"]["wait_id"].as_u64().unwrap();
        assert_eq!(f.app.agent_info(0, f.worker).unwrap().live_waits, Some(1));

        let pane_id = f.public(f.worker);
        let closed = f.call(Method::PaneClose(PaneTarget { pane_id }));
        assert_eq!(closed["result"]["type"], "ok", "{closed}");
        f.app.sync_agent_identities();

        assert!(matches!(
            f.app.state.waits.get(id).unwrap().state,
            WaitState::Cancelled { .. }
        ));
        assert!(f.messages().is_empty(), "nobody is told");
        assert_eq!(
            f.event_kinds(),
            vec![EventKind::WaitDeclared, EventKind::WaitFinished]
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn only_the_waiter_its_parent_or_the_user_may_extend_or_cancel() {
        let mut f = fixture();
        let declared = f.declare(Some(WaitDecider::Waiter));
        let id = declared["result"]["wait"]["wait_id"].as_u64().unwrap();
        let (worker, lead) = (f.public(f.worker), f.public(f.lead));
        let extend = |by: Option<&str>| {
            Method::WaitExtend(WaitExtendParams {
                wait_id: id,
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                by: by.map(str::to_owned),
            })
        };

        let refused = f.call(extend(Some(&lead)));
        assert_eq!(refused["error"]["code"], "wait_not_permitted", "{refused}");
        f.make_lead_parent();
        assert_eq!(
            f.call(extend(Some(&lead)))["result"]["wait"]["extensions"],
            1
        );
        assert_eq!(
            f.call(extend(Some(&worker)))["result"]["wait"]["extensions"],
            2
        );
        let spent = f.call(extend(None));
        assert_eq!(spent["error"]["code"], "wait_extension_limit", "{spent}");

        let cancelled = f.call(Method::WaitCancel(WaitCancelParams {
            wait_id: id,
            by: None,
        }));
        assert_eq!(
            cancelled["result"]["wait"]["state"], "cancelled",
            "{cancelled}"
        );
        let again = f.call(Method::WaitCancel(WaitCancelParams {
            wait_id: id,
            by: None,
        }));
        assert_eq!(again["error"]["code"], "wait_not_live");
        assert!(f.event_kinds().contains(&EventKind::WaitFinished));
    }

    #[test]
    fn declare_refuses_what_it_cannot_keep() {
        let mut f = fixture();
        let waiter = f.public(f.worker);
        let declare = |change: &dyn Fn(&mut WaitDeclareParams)| {
            let mut params = WaitDeclareParams {
                waiter: waiter.clone(),
                summary: "CI".into(),
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                then: Some(WaitDecider::Waiter),
                on: None,
                until: None,
                rearm: None,
            };
            change(&mut params);
            Method::WaitDeclare(params)
        };
        for (change, code) in [
            (
                &(|p: &mut WaitDeclareParams| {
                    p.on = Some(WaitSourceInfo {
                        kind: "mr".into(),
                        target: "herdr!12".into(),
                    })
                }) as &dyn Fn(&mut WaitDeclareParams),
                "wait_source_unsupported",
            ),
            (
                &|p: &mut WaitDeclareParams| p.until = Some("done".into()),
                "invalid_wait",
            ),
            (&|p: &mut WaitDeclareParams| p.then = None, "invalid_wait"),
            (
                &|p: &mut WaitDeclareParams| p.summary = " ".into(),
                "invalid_wait",
            ),
            (
                &|p: &mut WaitDeclareParams| p.summary = "x".repeat(201),
                "invalid_wait",
            ),
            (
                &|p: &mut WaitDeclareParams| p.deadline_in_ms = None,
                "invalid_wait",
            ),
            (
                &|p: &mut WaitDeclareParams| p.deadline_at_ms = Some(5),
                "invalid_wait",
            ),
            (
                &|p: &mut WaitDeclareParams| {
                    p.deadline_in_ms = None;
                    p.deadline_at_ms = Some(5);
                },
                "invalid_wait",
            ),
            (
                &|p: &mut WaitDeclareParams| p.rearm = Some(9),
                "wait_not_found",
            ),
        ] {
            let response = f.call(declare(change));
            assert_eq!(response["error"]["code"], code, "{response}");
        }
        assert!(f.app.state.waits.is_empty());
    }

    #[test]
    fn a_rearm_inherits_extensions_and_then_and_clears_the_users_flag() {
        let mut f = fixture();
        let fired = f.due_wait(WaitDecider::User, 2);
        f.app.fire_due_waits();
        assert!(f
            .app
            .agent_info(0, f.worker)
            .unwrap()
            .wait_needs_user
            .is_some());

        let waiter = f.public(f.worker);
        let rearmed = f.call(Method::WaitDeclare(WaitDeclareParams {
            waiter,
            summary: "CI on !12, again".into(),
            deadline_at_ms: None,
            deadline_in_ms: Some(LATER),
            then: None,
            on: None,
            until: None,
            rearm: Some(fired),
        }));
        let wait = &rearmed["result"]["wait"];
        assert_eq!(wait["then"], "user", "{rearmed}");
        assert_eq!(wait["extensions"], 2);
        assert_eq!(wait["rearm_of"], fired);
        assert_ne!(wait["wait_id"], fired);
        assert!(f
            .app
            .agent_info(0, f.worker)
            .unwrap()
            .wait_needs_user
            .is_none());
        let fired_info = f.call(Method::WaitGet(crate::api::schema::WaitTarget {
            wait_id: fired,
        }));
        assert_eq!(fired_info["result"]["wait"]["fired"]["to"][0], "user");
    }

    #[test]
    fn events_carry_the_wait() {
        let mut f = fixture();
        f.declare(Some(WaitDecider::Waiter));
        let declared = f
            .events
            .events_after(0)
            .into_iter()
            .find_map(|(_, event)| match event.data {
                EventData::WaitDeclared { wait } => Some(wait),
                _ => None,
            })
            .unwrap();
        assert_eq!(declared.summary, "CI on !12");
        assert_eq!(declared.waiter_agent_id, f.id(f.worker).to_string());
    }

    #[test]
    fn a_node_reaching_until_satisfies_the_wait_and_tells_the_waiter() {
        let mut f = fixture();
        let (worker, lead) = (f.id(f.worker), f.id(f.lead));
        let declared = f.declare_on(f.lead, &f.public(f.worker), None, WaitDecider::Parent);
        let wait = &declared["result"]["wait"];
        assert_eq!(wait["state"], "live", "{declared}");
        assert_eq!(
            wait["on"]["target"],
            worker.to_string(),
            "the node is kept by agent id"
        );
        assert_eq!(wait["until"], "complete", "until defaults to complete");
        let id = wait["wait_id"].as_u64().unwrap();

        f.report(f.worker, TaskStatus::Running);
        f.report(f.worker, TaskStatus::NeedsParent);
        assert_eq!(f.state(id), WaitState::Live);
        f.report(f.worker, TaskStatus::Complete);

        assert!(matches!(f.state(id), WaitState::Satisfied { .. }));
        assert_eq!(
            f.messages(),
            vec![(
                lead,
                format!("wait {id} satisfied: node {worker} reported complete: the worker's brief"),
                Some(id)
            )],
            "the waiter is told, not its decider"
        );
        let body = f
            .app
            .state
            .messages
            .iter()
            .next()
            .unwrap()
            .body
            .clone()
            .unwrap();
        assert!(body.contains("node now: complete"), "{body}");
        assert_eq!(
            f.event_kinds(),
            vec![
                EventKind::WaitDeclared,
                EventKind::MessageQueued,
                EventKind::WaitFinished
            ]
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_node_that_ends_another_way_fires_the_wait_to_its_decider() {
        let mut f = fixture();
        f.make_lead_parent();
        let lead = f.id(f.lead);
        let declared = f.declare_on(f.worker, &f.public(f.lead), None, WaitDecider::Parent);
        let id = declared["result"]["wait"]["wait_id"].as_u64().unwrap();

        f.report(f.lead, TaskStatus::Failed);

        assert_eq!(
            f.fired_to(id),
            (vec![WaitRecipient::Agent(lead.clone())], false)
        );
        assert_eq!(
            f.messages()[0].1,
            format!("wait {id} fired: node {lead} reported failed: the worker's brief")
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_node_that_closes_fires_its_waits_and_satisfies_a_wait_for_the_close() {
        let mut f = fixture();
        let worker = f.id(f.worker);
        let node = f.public(f.worker);
        let done = f.declare_on(f.lead, &node, Some("complete"), WaitDecider::Waiter)["result"]
            ["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        let closed = f.declare_on(f.lead, &node, Some("closed"), WaitDecider::Waiter)["result"]
            ["wait"]["wait_id"]
            .as_u64()
            .unwrap();

        let closing = f.call(Method::PaneClose(PaneTarget { pane_id: node }));
        assert_eq!(closing["result"]["type"], "ok", "{closing}");
        f.app.sync_agent_identities();

        assert!(matches!(
            f.state(done),
            WaitState::Fired { ref reason, .. } if *reason == format!("node {worker} closed")
        ));
        assert!(matches!(f.state(closed), WaitState::Satisfied { .. }));
        let summaries: Vec<String> = f
            .messages()
            .into_iter()
            .map(|(_, summary, _)| summary)
            .collect();
        assert_eq!(
            summaries,
            vec![
                format!("wait {done} fired: node {worker} closed: the worker's brief"),
                format!("wait {closed} satisfied: node {worker} closed: the worker's brief"),
            ]
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_wait_on_a_node_that_is_gone_or_already_there_settles_at_once() {
        let mut f = fixture();
        let gone = f.declare_on(f.lead, "9abcdef0", None, WaitDecider::Waiter);
        assert_eq!(gone["result"]["wait"]["state"], "fired", "{gone}");
        assert_eq!(
            gone["result"]["wait"]["fired"]["reason"],
            "node 9abcdef0 closed"
        );

        f.report(f.worker, TaskStatus::Complete);
        let there = f.declare_on(f.lead, &f.public(f.worker), None, WaitDecider::Waiter);
        assert_eq!(there["result"]["wait"]["state"], "satisfied", "{there}");
        assert_eq!(f.messages().len(), 2);
        assert_eq!(f.app.agent_info(0, f.lead).unwrap().live_waits, None);
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_node_wait_refuses_itself_an_unknown_until_and_an_unknown_name() {
        let mut f = fixture();
        let worker = f.public(f.worker);
        let itself = f.declare_on(f.worker, &worker, None, WaitDecider::Waiter);
        assert_eq!(itself["error"]["code"], "invalid_wait", "{itself}");
        let merged = f.declare_on(f.lead, &worker, Some("merged"), WaitDecider::Waiter);
        assert_eq!(merged["error"]["code"], "invalid_wait", "{merged}");
        let nobody = f.declare_on(f.lead, "nobody", None, WaitDecider::Waiter);
        assert!(nobody["error"]["code"].is_string(), "{nobody}");
        assert!(f.app.state.waits.is_empty());
    }

    #[test]
    fn a_live_wait_turns_an_idle_turn_into_awaiting_and_its_end_is_quiet() {
        let mut f = fixture();
        f.declare(Some(WaitDecider::Waiter));
        assert_eq!(
            f.agent_state(f.worker),
            AgentState::Working,
            "working outranks a wait"
        );

        f.terminal(f.worker)
            .set_detected_state(Some(Agent::Claude), AgentState::Idle);
        assert_eq!(f.agent_state(f.worker), AgentState::Awaiting);
        f.app.state.assert_invariants_for_test();

        let id = f.app.state.waits.iter().next().unwrap().id;
        f.app.state.waits.set_deadline_for_test(id, 1);
        f.app.fire_due_waits();

        assert_eq!(f.agent_state(f.worker), AgentState::Idle);
        assert_eq!(
            f.app.agent_info(0, f.worker).unwrap().agent_status,
            AgentStatus::Idle,
            "the fire is the news, so the wait's end is no completion"
        );
        assert!(!f
            .app
            .state
            .pending_agent_notifications
            .contains_key(&f.worker));
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn an_idle_agent_that_declares_a_wait_is_awaiting_until_it_ends() {
        let mut f = fixture();
        f.terminal(f.worker)
            .set_detected_state(Some(Agent::Claude), AgentState::Idle);
        let declared = f.declare(Some(WaitDecider::Waiter));
        let id = declared["result"]["wait"]["wait_id"].as_u64().unwrap();
        assert_eq!(f.agent_state(f.worker), AgentState::Awaiting);
        assert_eq!(f.agent_statuses(), vec![AgentStatus::Awaiting]);

        let cancelled = f.call(Method::WaitCancel(WaitCancelParams {
            wait_id: id,
            by: None,
        }));
        assert_eq!(
            cancelled["result"]["wait"]["state"], "cancelled",
            "{cancelled}"
        );
        assert_eq!(f.agent_state(f.worker), AgentState::Idle);
        assert_eq!(
            f.agent_statuses(),
            vec![AgentStatus::Awaiting, AgentStatus::Idle]
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn awaiting_from_a_wait_comes_back_after_a_load() {
        let mut before = fixture();
        before.declare(Some(WaitDecider::Waiter));
        let saved = serde_json::to_string(&before.app.state.waits).unwrap();

        let mut f = fixture();
        let worker = before.id(before.worker);
        f.terminal(f.worker).agent_id = Some(worker);
        f.terminal(f.worker)
            .set_detected_state(Some(Agent::Claude), AgentState::Idle);
        f.app.state.waits = serde_json::from_str(&saved).unwrap();
        f.app.state.agent_identities_dirty = true;
        f.app.sync_agent_identities();

        assert_eq!(f.agent_state(f.worker), AgentState::Awaiting);
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_reader_wait_needs_a_plugin_reader_a_target_and_until() {
        let mut f = fixture();
        let unread = f.declare_read(Some("merged"));
        assert_eq!(
            unread["error"]["code"], "wait_source_unsupported",
            "{unread}"
        );

        f.install_reader("pr");
        let no_until = f.declare_read(None);
        assert_eq!(no_until["error"]["code"], "invalid_wait", "{no_until}");
        let waiter = f.public(f.worker);
        let no_target = f.call(Method::WaitDeclare(WaitDeclareParams {
            waiter,
            summary: "PR merged".into(),
            deadline_at_ms: None,
            deadline_in_ms: Some(LATER),
            then: Some(WaitDecider::Waiter),
            on: Some(WaitSourceInfo {
                kind: "pr".into(),
                target: " ".into(),
            }),
            until: Some("merged".into()),
            rearm: None,
        }));
        assert_eq!(no_target["error"]["code"], "invalid_wait", "{no_target}");
        assert!(f.app.state.waits.is_empty());
        assert!(f.reads_started().is_empty());
    }

    #[test]
    fn a_reader_wait_is_read_at_once_and_satisfied_when_the_source_gets_there() {
        let mut f = fixture();
        f.make_lead_parent();
        f.install_reader("pr");
        let worker = f.id(f.worker);
        let declared = f.declare_read(Some("merged"));
        let id = declared["result"]["wait"]["wait_id"].as_u64().unwrap();
        let now = std::time::Instant::now();
        assert!(f
            .app
            .next_wait_deadline(now)
            .is_some_and(|wake| wake <= now + std::time::Duration::from_millis(50)));

        f.app.fire_due_waits();
        assert_eq!(
            f.reads_started(),
            vec![(
                id,
                vec![
                    "homebase".into(),
                    "read".into(),
                    "--json".into(),
                    "pr:o/r#1".into()
                ]
            )],
            "the reader gets <kind>:<target> last"
        );
        f.app.fire_due_waits();
        assert_eq!(
            f.reads_started().len(),
            1,
            "the next read waits for the interval"
        );

        f.app
            .wait_read_finished(id, ReadOutcome::Read("open".into(), None));
        let wait = f.app.state.waits.get(id).unwrap().clone();
        assert_eq!(
            (wait.state, wait.last_state.as_deref()),
            (WaitState::Live, Some("open"))
        );
        assert!(wait.last_ok_at_ms.is_some());

        f.app
            .handle_internal_event(crate::events::AppEvent::WaitReadFinished {
                wait_id: id,
                outcome: ReadOutcome::Read("merged".into(), None),
            });
        assert!(matches!(f.state(id), WaitState::Satisfied { .. }));
        assert_eq!(
            f.messages(),
            vec![(
                worker,
                format!("wait {id} satisfied: pr:o/r#1 is merged: PR merged"),
                Some(id)
            )],
            "the waiter is told, not its parent"
        );
        let body = f
            .app
            .state
            .messages
            .iter()
            .next()
            .unwrap()
            .body
            .clone()
            .unwrap();
        assert!(body.contains("on: pr:o/r#1, until merged"), "{body}");
        assert!(body.contains("last read: merged"), "{body}");
        assert!(f.app.wait_reads.watched().is_empty());
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn three_failed_reads_in_a_row_fire_the_wait_as_source_unreachable() {
        let mut f = fixture();
        f.make_lead_parent();
        f.install_reader("pr");
        let lead = f.id(f.lead);
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();

        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("gh: 502".into(), FailureKind::Source),
        );
        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("gh: 502".into(), FailureKind::Source),
        );
        assert_eq!(f.app.state.waits.get(id).unwrap().errors, 2);
        f.app
            .wait_read_finished(id, ReadOutcome::Read("open".into(), None));
        assert_eq!(
            f.app.state.waits.get(id).unwrap().errors,
            0,
            "a read resets the run"
        );
        for _ in 0..3 {
            f.app.wait_read_finished(
                id,
                ReadOutcome::Failed("gh: not logged in".into(), FailureKind::Source),
            );
        }

        assert_eq!(f.fired_to(id), (vec![WaitRecipient::Agent(lead)], false));
        assert_eq!(
            f.messages()[0].1,
            format!("wait {id} fired: failed: source unreachable: PR merged")
        );
        let body = f
            .app
            .state
            .messages
            .iter()
            .next()
            .unwrap()
            .body
            .clone()
            .unwrap();
        assert!(
            body.contains("failed reads in a row: 3, last: gh: not logged in"),
            "{body}"
        );
        assert!(body.contains("last read: open"), "{body}");
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn offline_failures_leave_the_wait_live_and_degraded_until_a_read_lands() {
        // 073: a laptop asleep or off the network spent READ_ERROR_LIMIT and woke the waiter
        let mut f = fixture();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        let info = |f: &mut Fixture| {
            f.call(Method::WaitGet(crate::api::schema::WaitTarget {
                wait_id: id,
            }))["result"]["wait"]
                .clone()
        };

        for _ in 0..READ_ERROR_LIMIT + 2 {
            f.app.wait_read_finished(
                id,
                ReadOutcome::Failed(
                    "curl: (6) Could not resolve host".into(),
                    FailureKind::Offline,
                ),
            );
        }
        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed(
                "the reader timed out after 30s".into(),
                FailureKind::Offline,
            ),
        );
        assert_eq!(
            f.state(id),
            WaitState::Live,
            "offline failures never fire it"
        );
        let degraded = info(&mut f);
        assert_eq!(degraded["errors"], 6);
        assert_eq!(degraded["offline_errors"], 6);
        assert_eq!(degraded["last_error"], "the reader timed out after 30s");

        f.app
            .wait_read_finished(id, ReadOutcome::Read("open".into(), None));
        let normal = info(&mut f);
        assert!(normal.get("errors").is_none(), "{normal}");
        assert!(normal.get("offline_errors").is_none(), "{normal}");
        assert!(normal.get("last_error").is_none(), "{normal}");
        assert!(f.messages().is_empty(), "nobody was woken");
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn source_errors_still_fire_through_offline_ones_in_the_same_run() {
        let mut f = fixture();
        f.make_lead_parent();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        let source = || ReadOutcome::Failed("404 Project Not Found".into(), FailureKind::Source);
        let offline = || ReadOutcome::Failed("timed out".into(), FailureKind::Offline);
        for outcome in [source(), offline(), source(), offline()] {
            f.app.wait_read_finished(id, outcome);
        }
        assert_eq!(f.state(id), WaitState::Live);
        f.app.wait_read_finished(id, source());

        let wait = f.app.state.waits.get(id).unwrap();
        assert!(
            matches!(&wait.state, WaitState::Fired { reason, .. } if reason == SOURCE_UNREACHABLE)
        );
        assert_eq!((wait.errors, wait.offline_errors), (5, 2));
        let body = f
            .app
            .state
            .messages
            .iter()
            .next()
            .unwrap()
            .body
            .clone()
            .unwrap();
        assert!(
            body.contains("failed reads in a row: 5 (2 offline), last: 404 Project Not Found"),
            "{body}"
        );
    }

    #[test]
    fn an_offline_failure_puts_the_next_read_off_within_the_liveness_window() {
        let mut f = fixture();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app
            .wait_read_finished(id, ReadOutcome::Read("open".into(), None));
        let start = std::time::Instant::now();
        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("timed out".into(), FailureKind::Offline),
        );
        let due = f.app.wait_reads.next_due().unwrap();
        assert!(due >= start + READ_INTERVAL * 2, "backed off");
        assert!(
            due + READ_TIMEOUT < start + liveness_window(READ_INTERVAL),
            "a read then still lands before the liveness window closes"
        );
    }

    #[test]
    fn a_sleeping_host_reads_nothing_and_its_sleep_does_not_count() {
        use crate::platform::HostPowerEvent::*;
        let mut f = fixture();
        f.make_lead_parent();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        let start = std::time::Instant::now();
        f.app.wait_reads.started(id, start);
        f.app.read_gate.power_event(Suspend, start);

        // Power Nap's DarkWakes: due looks come and go, none starts a read or fires the wait.
        let started = f.reads_started().len();
        let window = liveness_window(READ_INTERVAL);
        let mut now = start;
        for _ in 0..4 {
            now += window;
            f.app.run_due_wait_reads(now);
        }
        assert_eq!(
            f.reads_started().len(),
            started,
            "no read during a DarkWake"
        );
        assert_eq!(
            f.state(id),
            WaitState::Live,
            "time asleep is not a dead reader"
        );

        // The read in flight across the sleep fails as the source's; it still counts as offline.
        f.app.read_gate.power_event(InteractiveResume, now);
        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("curl: (7) Failed to connect".into(), FailureKind::Source),
        );
        assert_eq!(f.app.state.waits.get(id).unwrap().offline_errors, 1);

        // The network gets its grace after the wake, then reads go on.
        f.app.wait_reads.reschedule(id, now);
        f.app
            .run_due_wait_reads(now + std::time::Duration::from_secs(1));
        assert_eq!(
            f.reads_started().len(),
            started,
            "no read in the wake grace"
        );
        let after_grace = now + crate::app::wait_readers::WAKE_GRACE;
        assert_eq!(f.app.wait_reads.next_due(), Some(after_grace));
        f.app.run_due_wait_reads(after_grace);
        assert_eq!(f.reads_started().len(), started + 1);
        assert_eq!(f.state(id), WaitState::Live);
    }

    #[test]
    fn a_just_declared_wait_whose_read_fails_is_read_again_soon_until_a_read_lands() {
        // 113: one transient glab failure at declare time refused the wait; the interval is 5 min
        let mut f = fixture();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        let soon = |f: &Fixture| {
            f.app.wait_reads.next_due().is_some_and(|due| {
                due <= std::time::Instant::now() + std::time::Duration::from_secs(4)
            })
        };
        f.app.fire_due_waits();
        assert!(!soon(&f), "a started read waits for the interval");

        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("glab: timeout".into(), FailureKind::Source),
        );
        assert!(soon(&f), "the first failed read is read again in seconds");
        f.app
            .wait_read_finished(id, ReadOutcome::Read("open".into(), None));
        // the re-read's look starts a read and puts the next one an interval out
        f.app
            .wait_reads
            .reschedule(id, std::time::Instant::now() + READ_INTERVAL);
        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("glab: timeout".into(), FailureKind::Source),
        );
        assert!(
            !soon(&f),
            "once a read has landed, a failure waits for the interval"
        );
        assert_eq!(f.state(id), WaitState::Live);

        let fresh = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app.wait_reads.remove(id);
        for _ in 0..crate::app::wait_readers::QUICK_REREADS {
            f.app.wait_read_finished(
                fresh,
                ReadOutcome::Failed("glab: timeout".into(), FailureKind::Source),
            );
            assert!(soon(&f));
        }
        f.app.wait_read_finished(
            fresh,
            ReadOutcome::Failed("glab: timeout".into(), FailureKind::Source),
        );
        assert!(
            matches!(f.state(fresh), WaitState::Fired { ref reason, .. } if reason == "failed: source unreachable"),
            "the quick re-reads count toward the three failures"
        );
    }

    #[test]
    fn a_reloaded_wait_gets_no_quick_re_reads() {
        let mut f = fixture();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app.watch_live_wait_sources();
        f.app.fire_due_waits();
        f.app.wait_read_finished(
            id,
            ReadOutcome::Failed("glab: timeout".into(), FailureKind::Source),
        );
        assert!(f.app.wait_reads.next_due().is_some_and(|due| {
            due > std::time::Instant::now() + std::time::Duration::from_secs(60)
        }));
    }

    #[test]
    fn an_until_the_reader_says_its_kind_never_reports_fires_the_wait() {
        // 113: pr waits declared --until passed and --until checks-done sat live to their deadlines
        use crate::app::wait_readers::Vocabulary;
        let vocabulary = Vocabulary {
            states: vec!["open".into(), "merged".into(), "closed".into()],
            related: [(
                "ci".to_owned(),
                vec![
                    "none".into(),
                    "running".into(),
                    "passed".into(),
                    "failed".into(),
                ],
            )]
            .into(),
        };
        let mut f = fixture();
        f.install_reader("pr");
        let passed = f.declare_read(Some("passed"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app.wait_read_finished(
            passed,
            ReadOutcome::Read("open".into(), Some(vocabulary.clone())),
        );
        assert!(
            matches!(f.state(passed), WaitState::Fired { ref reason, .. }
                if reason == "failed: `passed` is a ci: state, not one pr: reports (open, merged, closed); did you mean --on ci:o/r#1?"),
            "{:?}",
            f.state(passed)
        );
        assert_eq!(
            f.app.state.waits.get(passed).unwrap().last_state.as_deref(),
            Some("open")
        );

        let nobody = f.declare_read(Some("checks-done"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app.wait_read_finished(
            nobody,
            ReadOutcome::Read("open".into(), Some(vocabulary.clone())),
        );
        assert!(
            matches!(f.state(nobody), WaitState::Fired { ref reason, .. }
            if reason == "failed: `checks-done` is not a state pr: reports (open, merged, closed)")
        );

        let fine = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app
            .wait_read_finished(fine, ReadOutcome::Read("open".into(), Some(vocabulary)));
        let free = f.declare_read(Some("In Review"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app
            .wait_read_finished(free, ReadOutcome::Read("open".into(), None));
        assert_eq!(
            (f.state(fine), f.state(free)),
            (WaitState::Live, WaitState::Live),
            "a state in the vocabulary, or a reader that names none, is not checked"
        );
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn a_refused_read_fires_at_once_and_a_late_read_is_ignored() {
        let mut f = fixture();
        f.install_reader("pr");
        let id = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();

        f.app
            .wait_read_finished(id, ReadOutcome::Refused("pr: bad ref".into()));
        assert!(matches!(
            f.state(id),
            WaitState::Fired { ref reason, .. } if reason == "failed: the reader cannot read this source"
        ));
        f.app
            .wait_read_finished(id, ReadOutcome::Read("merged".into(), None));
        assert!(
            matches!(f.state(id), WaitState::Fired { .. }),
            "a late read changes nothing"
        );
        assert_eq!(f.messages().len(), 0, "parent unset: the user is flagged");
        assert!(f
            .app
            .agent_info(0, f.worker)
            .unwrap()
            .wait_needs_user
            .is_some());
    }

    #[test]
    fn no_read_landing_within_the_liveness_window_fires_reader_dead() {
        let mut f = fixture();
        f.install_reader("pr");
        let hung = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        let start = std::time::Instant::now();
        f.app.fire_due_waits();
        assert_eq!(f.reads_started().len(), 1);

        let window = crate::app::wait_readers::liveness_window(READ_INTERVAL);
        f.app
            .run_due_wait_reads(start + window - std::time::Duration::from_secs(1));
        assert_eq!(
            f.state(hung),
            WaitState::Live,
            "a read in flight is not started twice"
        );
        assert_eq!(f.reads_started().len(), 1);
        f.app
            .run_due_wait_reads(start + window + std::time::Duration::from_secs(1));
        assert!(matches!(
            f.state(hung),
            WaitState::Fired { ref reason, .. } if reason == "failed: reader dead"
        ));

        let orphaned = f.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        f.app.state.installed_plugins.clear();
        let start = std::time::Instant::now();
        f.app
            .run_due_wait_reads(start + std::time::Duration::from_secs(60));
        assert_eq!(f.state(orphaned), WaitState::Live);
        assert_eq!(f.reads_started().len(), 1, "no reader, no read");
        f.app.run_due_wait_reads(
            start + ORPHANED_LIVENESS_WINDOW + std::time::Duration::from_secs(1),
        );
        assert!(matches!(
            f.state(orphaned),
            WaitState::Fired { ref reason, .. } if reason == "failed: reader dead"
        ));
        assert!(f.app.wait_reads.watched().is_empty());
        f.app.state.assert_invariants_for_test();
    }

    #[test]
    fn reader_waits_are_watched_again_after_a_load() {
        let mut before = fixture();
        before.install_reader("pr");
        let id = before.declare_read(Some("merged"))["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        before.declare(Some(WaitDecider::Waiter));
        let saved = serde_json::to_string(&before.app.state.waits).unwrap();
        assert!(saved.contains("\"until\":\"merged\""), "{saved}");

        let mut f = fixture();
        f.app.state.waits = serde_json::from_str(&saved).unwrap();
        f.app.watch_live_wait_sources();
        assert_eq!(
            f.app.wait_reads.watched(),
            vec![id],
            "deadline-only waits are not read"
        );
    }

    fn run_dir(name: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "herdr-run-wait-{name}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_run_wait_is_satisfied_when_its_exit_file_appears() {
        let mut f = fixture();
        let worker = f.id(f.worker);
        let dir = run_dir("satisfied");
        let exit_file = dir.join("exit");
        let pid = std::process::id();
        let declared = f.declare_run(&exit_file, None);
        let wait = &declared["result"]["wait"];
        assert_eq!(wait["state"], "live", "{declared}");
        assert_eq!(wait["until"], "exit", "until defaults to exit");
        assert_eq!(
            wait["on"]["target"],
            format!("{pid}:{}", exit_file.display())
        );
        let id = wait["wait_id"].as_u64().unwrap();
        assert_eq!(f.app.wait_runs.watched(), vec![id]);
        let now = std::time::Instant::now();
        assert!(f.app.next_wait_deadline(now).unwrap() <= now + RUN_CHECK_INTERVAL);

        // The run is this test process, so it is alive with no exit code yet.
        let later = now + RUN_CHECK_INTERVAL;
        f.app.run_due_run_checks(later);
        assert_eq!(f.state(id), WaitState::Live);

        std::fs::write(&exit_file, "1\n").unwrap();
        f.app.run_due_run_checks(later + RUN_CHECK_INTERVAL);
        assert!(matches!(f.state(id), WaitState::Satisfied { .. }));
        assert_eq!(
            f.messages(),
            vec![(
                worker,
                format!("wait {id} satisfied: run {pid} exited 1: the build"),
                Some(id)
            )],
            "until exit takes any exit code"
        );
        let body = f
            .app
            .state
            .messages
            .iter()
            .next()
            .unwrap()
            .body
            .clone()
            .unwrap();
        assert!(body.contains("run now: exited 1"), "{body}");
        assert!(f.app.wait_runs.watched().is_empty());
        f.app.state.assert_invariants_for_test();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_run_that_fails_or_vanishes_fires_its_wait_to_the_decider() {
        let mut f = fixture();
        f.make_lead_parent();
        let lead = f.id(f.lead);
        let pid = std::process::id();
        let dir = run_dir("fired");

        let exit_file = dir.join("failed");
        std::fs::write(&exit_file, "2").unwrap();
        let settled = f.declare_run(&exit_file, Some("success"));
        let id = settled["result"]["wait"]["wait_id"].as_u64().unwrap();
        assert_eq!(
            settled["result"]["wait"]["state"], "fired",
            "a run already over settles at declare: {settled}"
        );
        assert_eq!(
            f.messages(),
            vec![(
                lead.clone(),
                format!("wait {id} fired: run {pid} exited 2: the build"),
                Some(id)
            )]
        );

        // A pid that now belongs to another process is a run that is gone.
        let Some(token) = crate::platform::process_start_token(pid) else {
            return;
        };
        let worker = f.id(f.worker);
        let gone = f
            .app
            .state
            .waits
            .declare(NewWait {
                waiter: worker,
                on: Some(crate::app::waits::WaitSource {
                    kind: "run".into(),
                    target: format!("{pid}:{}", dir.join("never").display()),
                }),
                until: Some("exit".into()),
                summary: "the build".into(),
                deadline_at_ms: epoch_now_ms() + LATER,
                then: Some(WaitDecider::Parent),
                rearm: None,
                created_at_ms: 1,
                run_start_token: Some(token.wrapping_add(1)),
            })
            .unwrap()
            .id;
        f.app.check_run_wait(gone, std::time::Instant::now());
        assert_eq!(
            f.messages()[1].1,
            format!("wait {gone} fired: failed: run {pid} ended without an exit file: the build")
        );
        f.app.state.assert_invariants_for_test();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_run_wait_refuses_a_target_it_cannot_watch_and_an_unknown_until() {
        let mut f = fixture();
        let waiter = f.public(f.worker);
        for (target, until) in [
            ("4242", None),
            ("pid:/tmp/exit", None),
            ("4242:runs/exit", None),
            ("4242:/tmp/exit", Some("merged")),
        ] {
            let refused = f.call(Method::WaitDeclare(WaitDeclareParams {
                waiter: waiter.clone(),
                summary: "the build".into(),
                deadline_at_ms: None,
                deadline_in_ms: Some(LATER),
                then: Some(WaitDecider::Parent),
                on: Some(WaitSourceInfo {
                    kind: "run".into(),
                    target: target.into(),
                }),
                until: until.map(str::to_owned),
                rearm: None,
            }));
            assert_eq!(
                refused["error"]["code"], "invalid_wait",
                "{target}: {refused}"
            );
        }
        assert!(f.app.state.waits.is_empty());
    }

    #[test]
    fn run_waits_are_watched_again_after_a_load() {
        let mut before = fixture();
        let dir = run_dir("load");
        let id = before.declare_run(&dir.join("exit"), None)["result"]["wait"]["wait_id"]
            .as_u64()
            .unwrap();
        before.declare(Some(WaitDecider::Waiter));
        let saved = serde_json::to_string(&before.app.state.waits).unwrap();

        let mut f = fixture();
        f.app.state.waits = serde_json::from_str(&saved).unwrap();
        f.app.watch_live_wait_sources();
        assert_eq!(f.app.wait_runs.watched(), vec![id]);
        assert!(f.app.wait_reads.watched().is_empty());
        if crate::platform::process_start_token(std::process::id()).is_some() {
            assert!(saved.contains("run_start_token"), "{saved}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_node_wait_that_would_close_a_loop_is_refused() {
        let mut f = fixture();
        let worker = f.id(f.worker);
        let lead_waits = f.declare_on(f.lead, &f.public(f.worker), None, WaitDecider::Parent);
        let id = lead_waits["result"]["wait"]["wait_id"].as_u64().unwrap();
        let refused = f.declare_on(f.worker, &f.public(f.lead), None, WaitDecider::Parent);
        assert_eq!(refused["error"]["code"], "wait_cycle", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(&format!("through wait {id}")), "{message}");
        assert!(message.contains(&worker.to_string()), "{message}");
        assert!(
            message.starts_with("agent lead ("),
            "names the node: {message}"
        );
        assert_eq!(f.app.state.waits.live_count(&worker), 0);
    }
}
