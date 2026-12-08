//! Plugin readers for agent waits: when to read each live wait's source, and running one read.
//!
//! The schedule is runtime state, rebuilt from the live waits after a load; what a read found
//! is kept on the wait itself.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

/// One read may take this long before its process group is killed and it counts as failed.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Failed reads in a row the source answered (not offline ones) that fire a wait as
/// `failed: source unreachable`; offline failures never fire it, only the deadline does (073).
pub(crate) const READ_ERROR_LIMIT: u32 = 3;
/// Reads running at once; more wait for the next tick.
pub(crate) const READS_IN_FLIGHT_LIMIT: usize = 16;
/// The liveness window of a wait whose kind no plugin reads any more.
pub(crate) const ORPHANED_LIVENESS_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Bounds on a manifest's `interval`.
pub(crate) const MIN_READ_INTERVAL_MS: u64 = 10_000;
pub(crate) const MAX_READ_INTERVAL_MS: u64 = 86_400_000;
/// Output kept from a read; the answer is one short line.
// Test builds run reads only in the unix test; elsewhere `start_wait_read` records them instead.
#[cfg_attr(all(test, not(unix)), allow(dead_code))]
const READ_OUTPUT_LIMIT: u64 = 64 * 1024;
/// When a read could not start for want of a slot, try again this soon.
const BUSY_RETRY: Duration = Duration::from_secs(5);
/// Re-reads a just-declared wait gets after a failed read, before any read has succeeded; advertised
/// as `wait_read_retries`, so a declarer can tell a blip from a source the server cannot read (113).
pub(crate) const QUICK_REREADS: u8 = 2;
/// How soon a quick re-read follows the failed read.
const QUICK_REREAD_AFTER: Duration = Duration::from_secs(3);

/// The states a reader says its kind of source can report, and those of the other kinds that read
/// the same ref; a reader that names none (a free-form kind, an older reader) is not checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Vocabulary {
    pub states: Vec<String>,
    pub related: BTreeMap<String, Vec<String>>,
}

impl Vocabulary {
    /// Why `until` can never satisfy a wait on `kind:target`, or None when it is one of the states.
    pub(crate) fn refuses(&self, kind: &str, target: &str, until: &str) -> Option<String> {
        if self.states.iter().any(|state| state == until) {
            return None;
        }
        let states = self.states.join(", ");
        Some(
            match self.related.iter().find(|(_, states)| states.iter().any(|s| s == until)) {
                Some((other, _)) => format!(
                    "`{until}` is a {other}: state, not one {kind}: reports ({states}); did you mean --on {other}:{target}?"
                ),
                None => format!("`{until}` is not a state {kind}: reports ({states})"),
            },
        )
    }
}

/// Why a read failed: the reader could not reach anything, or the source answered with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// A timeout, DNS, a refused connection, a reader that never answered: says nothing about the
    /// source, so it never fires the wait.
    Offline,
    /// The source answered with an error (a 404, an auth refusal), or the reader did not say.
    Source,
}

/// What one run of a reader said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadOutcome {
    /// It reached the source, which is in this state; the reader may also name the kind's states.
    Read(String, Option<Vocabulary>),
    /// It could not read the source this time (exit 1, a timeout, unreadable output).
    Failed(String, FailureKind),
    /// It cannot read this source at all (exit 2): retrying will not help.
    Refused(String),
}

/// No read lands for this long, and the wait fires as `failed: reader dead`.
pub(crate) fn liveness_window(interval: Duration) -> Duration {
    (interval * 3).max(interval + READ_TIMEOUT)
}

/// Reads a reader's exit code and output per the read contract: `{ok, state, error, error_kind}`
/// on the last line of stdout, exit 0 a read, 2 a source it cannot read, anything else a failed
/// read. A failure is offline when the reader says `error_kind: "offline"`, or when it printed no
/// answer at all; one with an answer that names no kind counts as the source's.
pub(crate) fn parse_read_output(exit_code: Option<i32>, stdout: &str, stderr: &str) -> ReadOutcome {
    let answer = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok());
    let field = |key: &str| {
        answer
            .as_ref()
            .and_then(|answer| answer.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let complaint = |fallback: String| {
        field("error")
            .or_else(|| {
                stderr
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or(fallback)
    };
    let kind = match field("error_kind").as_deref() {
        Some("offline") => FailureKind::Offline,
        Some(_) => FailureKind::Source,
        None if answer.is_some() => FailureKind::Source,
        None => FailureKind::Offline,
    };
    match exit_code {
        Some(0) => {
            let ok = answer
                .as_ref()
                .and_then(|answer| answer.get("ok"))
                .and_then(serde_json::Value::as_bool);
            match (ok, field("state")) {
                (Some(true), Some(state)) => {
                    ReadOutcome::Read(state, answer.as_ref().and_then(vocabulary))
                }
                _ => ReadOutcome::Failed(complaint("the reader printed no state".to_owned()), kind),
            }
        }
        Some(2) => ReadOutcome::Refused(complaint("the reader cannot read this source".to_owned())),
        Some(code) => {
            ReadOutcome::Failed(complaint(format!("the reader exited with {code}")), kind)
        }
        None => ReadOutcome::Failed(complaint("the reader was killed".to_owned()), kind),
    }
}

/// A reader answer's `states` (an array of strings) and `related_states` ({kind: [state]}).
fn vocabulary(answer: &serde_json::Value) -> Option<Vocabulary> {
    let strings = |value: &serde_json::Value| -> Option<Vec<String>> {
        value
            .as_array()?
            .iter()
            .map(|state| state.as_str().map(str::to_owned))
            .collect()
    };
    let states = strings(answer.get("states")?).filter(|states| !states.is_empty())?;
    let related = answer
        .get("related_states")
        .and_then(serde_json::Value::as_object)
        .map(|related| {
            related
                .iter()
                .filter_map(|(kind, states)| Some((kind.clone(), strings(states)?)))
                .collect()
        })
        .unwrap_or_default();
    Some(Vocabulary { states, related })
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    due: Instant,
    last_landed: Instant,
    in_flight: bool,
    /// When the read in flight started.
    started_at: Option<Instant>,
    /// Quick re-reads left: a declared wait gets QUICK_REREADS until a read succeeds.
    rereads: u8,
}

/// When each live reader wait is next looked at. A look either starts a read, or finds that none
/// has landed within the liveness window.
#[derive(Debug, Default)]
pub(crate) struct ReaderSchedule {
    due: BTreeSet<(Instant, u64)>,
    slots: HashMap<u64, Slot>,
    in_flight: usize,
    /// Reads a test asked for, as (wait id, argv), in place of running them.
    #[cfg(test)]
    pub(crate) started_for_test: Vec<(u64, Vec<String>)>,
}

impl ReaderSchedule {
    /// Starts watching a wait: the first look is due now, and its liveness window starts now.
    pub(crate) fn add(&mut self, wait_id: u64, now: Instant) {
        self.remove(wait_id);
        self.slots.insert(
            wait_id,
            Slot {
                due: now,
                last_landed: now,
                in_flight: false,
                started_at: None,
                rereads: 0,
            },
        );
        self.due.insert((now, wait_id));
    }

    /// Starts watching a wait just declared: like `add`, and a failed read is soon read again.
    pub(crate) fn declared(&mut self, wait_id: u64, now: Instant) {
        self.add(wait_id, now);
        if let Some(slot) = self.slots.get_mut(&wait_id) {
            slot.rereads = QUICK_REREADS;
        }
    }

    /// After a failed read: due again soon if the wait has quick re-reads left.
    pub(crate) fn reread_soon(&mut self, wait_id: u64, now: Instant) -> bool {
        let Some(slot) = self.slots.get_mut(&wait_id).filter(|slot| slot.rereads > 0) else {
            return false;
        };
        slot.rereads -= 1;
        self.reschedule(wait_id, now + QUICK_REREAD_AFTER);
        true
    }

    /// A read succeeded: later failures wait for the interval like any other.
    pub(crate) fn read_ok(&mut self, wait_id: u64) {
        if let Some(slot) = self.slots.get_mut(&wait_id) {
            slot.rereads = 0;
        }
    }

    pub(crate) fn remove(&mut self, wait_id: u64) {
        if let Some(slot) = self.slots.remove(&wait_id) {
            self.due.remove(&(slot.due, wait_id));
            if slot.in_flight {
                self.in_flight -= 1;
            }
        }
    }

    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.due.first().map(|&(due, _)| due)
    }

    /// The waits whose look is due, earliest first. Each stays in the schedule, due again only
    /// once `reschedule` says when.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<u64> {
        let due: Vec<(Instant, u64)> = self.due.range(..=(now, u64::MAX)).copied().collect();
        for entry in &due {
            self.due.remove(entry);
        }
        due.into_iter().map(|(_, wait_id)| wait_id).collect()
    }

    pub(crate) fn reschedule(&mut self, wait_id: u64, at: Instant) {
        if let Some(slot) = self.slots.get_mut(&wait_id) {
            self.due.remove(&(slot.due, wait_id));
            slot.due = at;
            self.due.insert((at, wait_id));
        }
    }

    /// Reschedules a look that could not start a read for want of a slot.
    pub(crate) fn retry_soon(&mut self, wait_id: u64, now: Instant) {
        self.reschedule(wait_id, now + BUSY_RETRY);
    }

    pub(crate) fn last_landed(&self, wait_id: u64) -> Option<Instant> {
        self.slots.get(&wait_id).map(|slot| slot.last_landed)
    }

    pub(crate) fn in_flight(&self, wait_id: u64) -> bool {
        self.slots.get(&wait_id).is_some_and(|slot| slot.in_flight)
    }

    pub(crate) fn has_room(&self) -> bool {
        self.in_flight < READS_IN_FLIGHT_LIMIT
    }

    pub(crate) fn started(&mut self, wait_id: u64, now: Instant) {
        if let Some(slot) = self.slots.get_mut(&wait_id) {
            if !slot.in_flight {
                slot.in_flight = true;
                slot.started_at = Some(now);
                self.in_flight += 1;
            }
        }
    }

    /// A read came back: when it started, or None when the wait was no longer watched.
    pub(crate) fn landed(&mut self, wait_id: u64, now: Instant) -> Option<Instant> {
        let slot = self.slots.get_mut(&wait_id)?;
        if slot.in_flight {
            slot.in_flight = false;
            self.in_flight -= 1;
        }
        slot.last_landed = now;
        Some(slot.started_at.take().unwrap_or(now))
    }

    /// A look skipped while the host sleeps: the liveness window does not count the time asleep.
    pub(crate) fn excuse(&mut self, wait_id: u64, now: Instant) {
        if let Some(slot) = self.slots.get_mut(&wait_id) {
            slot.last_landed = slot.last_landed.max(now);
        }
    }

    #[cfg(test)]
    pub(crate) fn watched(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.slots.keys().copied().collect();
        ids.sort_unstable();
        ids
    }
}

/// A wall clock that ran this much further than the monotonic one between two looks means the
/// host slept in between: the monotonic clock stops while it sleeps, on macOS and linux alike.
const SLEEP_GAP_MS: u64 = 10_000;
/// After a wake, reads wait this long for the network to come back.
pub(crate) const WAKE_GRACE: Duration = Duration::from_secs(30);
/// While the host sleeps, due looks are put off this long at a time.
const ASLEEP_RECHECK: Duration = Duration::from_secs(30);
/// Awake this long since the last sign of sleep, with no wake reported, is no DarkWake: the wake
/// notification was missed, and reads start again.
const ASLEEP_STUCK: Duration = Duration::from_secs(15 * 60);

/// Whether the host is awake enough to read sources (073). Nothing is read between a suspend and
/// the full wake after it, which on macOS skips Power Nap's DarkWakes: IOKit tells applications
/// only of a full wake. After a wake, reads give the network `WAKE_GRACE`. A clock gap stands in
/// for a wake whose notification never came.
#[derive(Debug, Default)]
pub(crate) struct ReadGate {
    /// The last look at the clocks: monotonic, and wall in Unix milliseconds.
    last_sample: Option<(Instant, u64)>,
    /// A suspend was reported and no full wake since: when the host last showed signs of sleep.
    asleep: Option<Instant>,
    grace_until: Option<Instant>,
    /// When the host last woke, as far as this server could tell.
    last_woke: Option<Instant>,
}

impl ReadGate {
    pub(crate) fn power_event(&mut self, event: crate::platform::HostPowerEvent, now: Instant) {
        use crate::platform::HostPowerEvent::*;
        match event {
            // An automatic resume (Windows) is maintenance until the user is back.
            Suspend | AutomaticResume => self.asleep = Some(now),
            // logind does not tell a user wake from maintenance; linux has no DarkWake.
            InteractiveResume | UnclassifiedResume => {
                self.asleep = None;
                self.last_woke = Some(now);
                self.grace_until = Some(now + WAKE_GRACE);
            }
        }
    }

    /// Looks at the clocks: a wall clock that ran ahead of the monotonic one means the host slept.
    pub(crate) fn sample(&mut self, now: Instant, wall_ms: u64) {
        if let Some((mono, wall)) = self.last_sample {
            let mono_ms =
                u64::try_from(now.saturating_duration_since(mono).as_millis()).unwrap_or(u64::MAX);
            if wall_ms.saturating_sub(wall).saturating_sub(mono_ms) > SLEEP_GAP_MS {
                self.last_woke = Some(now);
                match self.asleep {
                    Some(_) => self.asleep = Some(now),
                    None => self.grace_until = Some(now + WAKE_GRACE),
                }
            }
        }
        self.last_sample = Some((now, wall_ms));
        if self
            .asleep
            .is_some_and(|since| now.saturating_duration_since(since) >= ASLEEP_STUCK)
        {
            tracing::debug!("no wake reported after a suspend; reading wait sources again");
            self.asleep = None;
        }
    }

    /// None when reads may run now, or when to look again.
    pub(crate) fn closed_until(&self, now: Instant) -> Option<Instant> {
        if self.asleep.is_some() {
            return Some(now + ASLEEP_RECHECK);
        }
        self.grace_until.filter(|until| *until > now)
    }

    /// Whether a read that started then ran across a sleep.
    pub(crate) fn spanned_sleep(&self, started: Instant) -> bool {
        self.last_woke.is_some_and(|woke| started < woke)
    }
}

/// A read to run off the main loop: the reader's argv with `<kind>:<target>` last.
#[cfg_attr(all(test, not(unix)), allow(dead_code))]
pub(crate) struct ReadRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: std::path::PathBuf,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

/// Runs one read in its own process group (a kill-on-close job on Windows), so a timeout or a
/// server going away takes the reader's descendants with it.
#[cfg_attr(all(test, not(unix)), allow(dead_code))]
pub(crate) async fn run_read(request: ReadRequest) -> ReadOutcome {
    let mut command = crate::plugin_command::command_for_argv_in_dir(
        &request.program,
        &request.args,
        &request.cwd,
    );
    command
        .envs(request.env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::platform::configure_status_command(&mut command);
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ReadOutcome::Failed(
                format!("could not start the reader: {err}"),
                FailureKind::Source,
            )
        }
    };
    let mut process_group = match crate::platform::StatusCommandGuard::new(&child) {
        Ok(guard) => guard,
        Err(err) => {
            return ReadOutcome::Failed(
                format!("could not supervise the reader: {err}"),
                FailureKind::Source,
            )
        }
    };
    let stdout = tokio::spawn(read_capped(child.stdout.take()));
    let stderr = tokio::spawn(read_capped(child.stderr.take()));
    let status = tokio::time::timeout(request.timeout, child.wait()).await;
    // The read ends when the reader does; descendants still holding its pipes go with it.
    process_group.terminate();
    let stdout = stdout.await.unwrap_or_default();
    let stderr = stderr.await.unwrap_or_default();
    match status {
        Ok(Ok(status)) => parse_read_output(status.code(), &stdout, &stderr),
        Ok(Err(err)) => {
            ReadOutcome::Failed(format!("the reader failed: {err}"), FailureKind::Source)
        }
        Err(_) => ReadOutcome::Failed(
            format!("the reader timed out after {}s", request.timeout.as_secs()),
            FailureKind::Offline,
        ),
    }
}

#[cfg_attr(all(test, not(unix)), allow(dead_code))]
async fn read_capped(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> String {
    use tokio::io::AsyncReadExt;
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut output = Vec::new();
    let _ = pipe.take(READ_OUTPUT_LIMIT).read_to_end(&mut output).await;
    String::from_utf8_lossy(&output).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_may_name_its_kinds_states_and_those_of_kinds_reading_the_same_ref() {
        let read = parse_read_output(
            Some(0),
            r#"{"ok":true,"state":"open","error":null,"states":["open","merged","closed"],"related_states":{"ci":["passed","failed"],"bad":[1]}}"#,
            "",
        );
        let vocabulary = Vocabulary {
            states: vec!["open".into(), "merged".into(), "closed".into()],
            related: [("ci".to_owned(), vec!["passed".into(), "failed".into()])].into(),
        };
        assert_eq!(
            read,
            ReadOutcome::Read("open".into(), Some(vocabulary.clone()))
        );
        for no_vocabulary in [
            r#"{"ok":true,"state":"In Review","states":null}"#,
            r#"{"ok":true,"state":"open","states":[]}"#,
            r#"{"ok":true,"state":"open","states":["open",2]}"#,
        ] {
            assert_eq!(
                parse_read_output(Some(0), no_vocabulary, ""),
                ReadOutcome::Read(
                    serde_json::from_str::<serde_json::Value>(no_vocabulary).unwrap()["state"]
                        .as_str()
                        .unwrap()
                        .into(),
                    None
                ),
                "{no_vocabulary}: a free-form or malformed vocabulary is not checked"
            );
        }
        assert_eq!(vocabulary.refuses("pr", "o/r#1", "merged"), None);
        assert_eq!(
            vocabulary.refuses("pr", "o/r#1", "passed").as_deref(),
            Some("`passed` is a ci: state, not one pr: reports (open, merged, closed); did you mean --on ci:o/r#1?")
        );
    }

    #[test]
    fn the_read_contract_maps_exit_codes_and_answers() {
        assert_eq!(
            parse_read_output(
                Some(0),
                "noise\n{\"ok\":true,\"ref\":\"pr:o/r#1\",\"state\":\"merged\",\"error\":null}\n",
                ""
            ),
            ReadOutcome::Read("merged".into(), None)
        );
        assert_eq!(
            parse_read_output(
                Some(0),
                "{\"ok\":false,\"error\":\"gh: not logged in\"}",
                ""
            ),
            ReadOutcome::Failed("gh: not logged in".into(), FailureKind::Source)
        );
        assert_eq!(
            parse_read_output(Some(0), "not json", ""),
            ReadOutcome::Failed("the reader printed no state".into(), FailureKind::Offline)
        );
        assert_eq!(
            parse_read_output(Some(1), "{\"ok\":false,\"error\":\"timeout\"}", "ignored"),
            ReadOutcome::Failed("timeout".into(), FailureKind::Source)
        );
        assert_eq!(
            parse_read_output(Some(1), "", "glab: 502\n"),
            ReadOutcome::Failed("glab: 502".into(), FailureKind::Offline)
        );
        assert_eq!(
            parse_read_output(Some(7), "", ""),
            ReadOutcome::Failed("the reader exited with 7".into(), FailureKind::Offline)
        );
        assert_eq!(
            parse_read_output(
                Some(2),
                "{\"ok\":false,\"error\":\"node: is not a source\"}",
                ""
            ),
            ReadOutcome::Refused("node: is not a source".into())
        );
        assert_eq!(
            parse_read_output(None, "", ""),
            ReadOutcome::Failed("the reader was killed".into(), FailureKind::Offline)
        );
    }

    #[test]
    fn a_failure_is_offline_when_the_reader_says_so_or_never_answered() {
        let failed = |stdout: &str| match parse_read_output(Some(1), stdout, "") {
            ReadOutcome::Failed(_, kind) => kind,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            failed(r#"{"ok":false,"error":"curl: (6)","error_kind":"offline"}"#),
            FailureKind::Offline
        );
        assert_eq!(
            failed(r#"{"ok":false,"error":"404 Project Not Found","error_kind":"source"}"#),
            FailureKind::Source
        );
        assert_eq!(
            failed(r#"{"ok":false,"error":"gh: not logged in","error_kind":null}"#),
            FailureKind::Source,
            "an answer that names no kind is the source's"
        );
        assert_eq!(failed(""), FailureKind::Offline, "no answer at all");
        assert_eq!(
            parse_read_output(
                Some(0),
                r#"{"ok":true,"state":"open","error":null,"error_kind":null}"#,
                ""
            ),
            ReadOutcome::Read("open".into(), None)
        );
    }

    #[test]
    fn the_gate_closes_from_suspend_to_full_wake_and_then_for_the_grace() {
        use crate::platform::HostPowerEvent::*;
        let start = Instant::now();
        let secs = Duration::from_secs;
        let mut gate = ReadGate::default();
        gate.sample(start, 1_000_000);
        assert_eq!(gate.closed_until(start), None);

        gate.power_event(Suspend, start);
        // a DarkWake: the wall clock ran an hour ahead, no wake was reported
        let dark = start + secs(1);
        gate.sample(dark, 1_000_000 + 3_600_000);
        assert_eq!(gate.closed_until(dark), Some(dark + ASLEEP_RECHECK));
        assert!(gate.spanned_sleep(start), "a read from before the sleep");

        let woke = dark + secs(40);
        gate.power_event(InteractiveResume, woke);
        assert_eq!(gate.closed_until(woke), Some(woke + WAKE_GRACE));
        assert_eq!(gate.closed_until(woke + WAKE_GRACE), None);
        assert!(!gate.spanned_sleep(woke));
    }

    #[test]
    fn a_clock_gap_with_no_power_event_is_a_wake_and_a_stuck_suspend_heals() {
        use crate::platform::HostPowerEvent::*;
        let start = Instant::now();
        let secs = Duration::from_secs;
        let mut gate = ReadGate::default();
        gate.sample(start, 0);
        gate.sample(start + secs(5), 5_000 + SLEEP_GAP_MS);
        assert_eq!(
            gate.closed_until(start + secs(5)),
            None,
            "a small step is no sleep"
        );
        let woke = start + secs(6);
        gate.sample(woke, 7_200_000);
        assert_eq!(gate.closed_until(woke), Some(woke + WAKE_GRACE));

        gate.power_event(Suspend, woke);
        let later = woke + ASLEEP_STUCK;
        gate.sample(later, 7_200_000 + ASLEEP_STUCK.as_millis() as u64);
        assert_eq!(
            gate.closed_until(later),
            None,
            "awake this long after a suspend, the wake notice was missed"
        );
    }

    #[test]
    fn the_liveness_window_outlasts_a_slow_read() {
        assert_eq!(
            liveness_window(Duration::from_secs(300)),
            Duration::from_secs(900)
        );
        assert_eq!(
            liveness_window(Duration::from_secs(10)),
            Duration::from_secs(40)
        );
    }

    #[test]
    fn the_schedule_hands_out_due_looks_once_and_counts_reads_in_flight() {
        let start = Instant::now();
        let mut schedule = ReaderSchedule::default();
        schedule.add(1, start);
        schedule.add(2, start + Duration::from_secs(5));
        assert_eq!(schedule.next_due(), Some(start));
        assert_eq!(schedule.take_due(start), vec![1]);
        assert!(
            schedule.take_due(start).is_empty(),
            "a look is handed out once"
        );

        schedule.started(1, start);
        schedule.reschedule(1, start + Duration::from_secs(60));
        assert!(schedule.in_flight(1));
        assert_eq!(schedule.next_due(), Some(start + Duration::from_secs(5)));

        let later = start + Duration::from_secs(3);
        assert_eq!(schedule.landed(1, later), Some(start));
        assert!(!schedule.in_flight(1));
        assert_eq!(schedule.last_landed(1), Some(later));
        assert!(schedule.has_room());

        schedule.started(2, start);
        schedule.remove(2);
        assert_eq!(
            schedule.landed(2, later),
            None,
            "a removed wait is not watched"
        );
        assert_eq!(schedule.in_flight, 0);
        assert_eq!(schedule.watched(), vec![1]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_runs_with_its_source_last_and_a_slow_one_is_killed() {
        let dir = std::env::temp_dir().join(format!("herdr-reader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let request = |script: &str, timeout| ReadRequest {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "reader".into(),
                "pr:o/r#1".into(),
            ],
            cwd: dir.clone(),
            env: vec![("STATE".into(), "merged".into())],
            timeout,
        };

        let started = Instant::now();
        let read = run_read(request(
            r#"sleep 30 & printf '{"ok":true,"ref":"%s","state":"%s"}\n' "$1" "$STATE""#,
            Duration::from_secs(10),
        ))
        .await;
        assert_eq!(read, ReadOutcome::Read("merged".into(), None));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a descendant holding the pipe does not hold the read"
        );

        let pid_file = dir.join("child.pid");
        let started = Instant::now();
        let slow = run_read(request(
            &format!("sleep 30 & echo $! > {}; wait", pid_file.display()),
            Duration::from_millis(300),
        ))
        .await;
        assert_eq!(
            slow,
            ReadOutcome::Failed("the reader timed out after 0s".into(), FailureKind::Offline)
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let child = std::fs::read_to_string(&pid_file).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let alive = || {
            std::process::Command::new("kill")
                .args(["-0", child.trim()])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(), "the reader's descendants die with it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
