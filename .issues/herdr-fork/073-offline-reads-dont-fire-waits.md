---
id: herdr-fork-offline-reads-dont-fire-waits
title: Reader waits fire "source unreachable" when the laptop sleeps or loses network
status: closed
labels:
  - wayfinder:task
parent: herdr-fork-map
blocked_by:
assignee: saitonakamura
claimed_by: macos/61bcea2d-cdba-418b-9ce8-29389580c0c9
---

## Question

Reported by the user on 2026-12-07 ("loom wait breaks when computer loses connection or goes to
sleep… which is a common thing for this laptop"). The dotfiles loom cockpit confirmed it the same day,
and the shape below was agreed with the user.

A reader wait fires `failed: source unreachable` once its errors reach `READ_ERROR_LIMIT` (3,
`src/app/api/waits.rs`). That counts attempts, and it doesn't care why a read failed. So a laptop that
sleeps or goes offline uses up the limit, and the waiter is woken although nothing changed at the
source.

**The work server's record.** Fourteen `source unreachable` fires since 2026-11-12. The last three
match `pmset -g log` (local time, +0200):

| wait | fired | last error | the laptop |
| --- | --- | --- | --- |
| 145 | 12-03 14:08 | slack reader timed out | woke at 14:06 |
| 147 | 12-03 14:54 | `curl: (7) Failed to connect to slack.com` | network gone; slept at 14:59 |
| 149 | 12-04 17:47:57 | slack reader gave no answer in 22 s | a DarkWake at 17:47:57, asleep 2 s later |

**Power Nap's DarkWakes.** The primary mac has Power Nap on (`powernap 1`), so it wakes for about 45 s
every few minutes while asleep, often before the network is up. herdr's read timers run in those
windows, and each one can spend an attempt with the lid closed.

**It costs twice.** The waiter is woken for nothing, and it has to re-declare the wait. A re-arm without
`--on` then drops the source ([069](./069-rearm-keeps-source.md)), and the wait becomes a plain deadline.

## Decided

- **An offline failure doesn't count toward firing.** A read that fails because the reader couldn't
  reach anything (a timeout, DNS, a refused connection) leaves the wait live and marks it degraded,
  shown in `wait show`/`wait list` with the last error. Reads go on with backoff.
- **"Unreachable" is measured in time, not attempts.** A wait fires it only after a long stretch of
  failing while awake and online. Choose the stretch, and say whether it should simply be the deadline.
- **A source that answered with an error still fires as now.** That covers a 404, an auth refusal and a
  bad ref. Wait 1's `404 Project Not Found` is the example.
- **Sleep.** Don't read during a DarkWake, and give the network a short grace after a real wake. Find
  how herdr can tell on macOS (a monotonic/wall clock gap, IOKit power notifications, or the network
  path), and what it does on linux.
- **The reader names the kind of failure.** dotfiles
  [loom 135 offline reads](https://github.com/saitonakamura/dotfiles/blob/master/.issues/loom/135-reader-classifies-offline.md)
  adds this to the reader answer as an additive field. herdr reads it when present. When it's absent
  (stock readers, older loom), herdr classifies what it can see itself: its own read timeout, and a
  reader that never answered.

## The wait JSON loom reads (2026-12-08)

Asked for by the loom cockpit, from [loom 135 offline reads](https://github.com/saitonakamura/dotfiles/blob/master/.issues/loom/135-reader-classifies-offline.md) (closed, `df2698f`). Its readers now answer `error_kind`: `null`, `offline` or `source`.

- **`offline_errors`** goes beside `errors` in `wait_info`. It counts the failed reads in the current run of `errors` that were offline, so `offline_errors <= errors`. A good read resets both to 0. Like `errors`, it is left out when 0 (`is_zero`), so a reader treats a missing field as 0.
- **What counts as offline:** an `error_kind` of `offline` when the reader names one. When it doesn't, herdr's own read timeout and a reader that never answered count as offline, and every other failure counts as `source`.
- **loom's check against it:** loom 135 adds a test-only invariant, `offline-never-fires`, which reads `offline_errors == errors` on fired waits. If this ticket renames the field, tell the loom cockpit and the invariant follows. loom makes it live once its suite runs clean on a herdr with 073.
- **What loom's check excludes:** it already looks only at fires whose `.fired.reason` is `failed: source unreachable`, so a deadline or node fire during an offline stretch is never flagged. A missing `offline_errors` never counts as a violation.
- **For the builder:** if an unreachable fire stays for the long awake-and-online stretch decided above, give it **its own reason string**, or a field on `.fired`, and tell the loom cockpit what it is. loom then excludes it by name instead of guessing from timing. If that stretch is simply the deadline instead, loom needs no change.

## Check

- **Tests:**
  - Three offline failures leave the wait live and degraded. Three source errors still fire it.
  - A degraded wait that reads fine again goes back to normal.
  - A sleep gap doesn't count reads that never ran.
- **Live (the user's to run):** declare a Slack or MR wait on the work server, close the lid for 15+
  minutes, open it. The wait is still live, and the waiter wasn't woken.
- **Notify without waking.** The dotfiles loom 132 live invariant `reader-wait-read` already tells the
  owning root about a reader wait with no good read. Say whether degraded should be its own state there.

## Resolution

Built 2026-12-08 on `fork/073-offline-waits`.

**Unreachable is simply the deadline.** An offline failure never fires a wait, however long the
stretch: herdr can't tell "awake and online but the source is down" from "on a plane with the lid
open", and the second is the false wake this ticket is about. So the offline wait stays live until its
deadline, which every wait has, and fires as `deadline passed` as before. **There is no new reason
string**: `failed: source unreachable` now only ever follows three source errors in the current run,
so loom's `offline-never-fires` (`offline_errors == errors` on a `source unreachable` fire) holds as a
hard rule and loom needs no change. Liveness (`failed: reader dead`) still fires when no read lands
at all, and the time asleep no longer counts toward it.

**The wait JSON, as the contract asks.** `offline_errors` sits beside `errors` in `wait_info` and in
the persisted wait, `is_zero`-omitted, `#[serde(default)]`, so a snapshot from before it loads with 0.
A good read resets both. A failure is offline when:

- the reader answers `error_kind: "offline"` (`"source"`, or an answer line with no kind or `null`,
  is the source's);
- the reader printed no answer line at all (exit 1 with only stderr, as stock readers and curl do;
  killed by a signal), or herdr's own 30 s read timeout ended it;
- it ran across a sleep, or landed while the host sleeps or within the wake grace, whatever the
  reader said (a Slack read in flight when the lid closes comes back as a connection error).

A reader that couldn't start counts as the source's, so a broken plugin still surfaces. Three source
errors in the current run fire, counted as `errors - offline_errors`, so offline ones in between
neither fire nor reset the run. After an offline failure the next read waits twice the interval when
the liveness window leaves room for a read that runs to its timeout (a 5 m reader backs off to 10 m;
a 10 s one can't). The fire message's line reads `failed reads in a row: 5 (2 offline), last: …`.

**Sleep, macOS.** herdr already had a host power monitor (IOKit `IORegisterForSystemPower`,
`src/platform/macos/power.rs`), used only by the client. The server now runs one too and feeds a
`ReadGate` (`src/app/wait_readers.rs`): from `kIOMessageSystemWillSleep` to
`kIOMessageSystemHasPoweredOn` nothing is read. IOKit tells applications only of a *full* wake, so
Power Nap's DarkWakes stay inside that window and are skipped without telling them apart ourselves.
After the full wake, reads wait a 30 s grace for the network. Due looks in that time are put off, and
the liveness window starts again when the gate opens. No new dependency or OS code; mod.rs keeps
only the shared `HostPowerEvent`.

**The cheap clock as a fallback.** `Instant` stops while the host sleeps (macOS `CLOCK_UPTIME_RAW`,
linux `CLOCK_MONOTONIC`), the wall clock doesn't. The server compares the two every loop tick
(≤ 250 ms). A gap over 10 s is a wake: a grace if no suspend was reported, which covers a missed
notification. On its own it can't tell a DarkWake from a full wake, so it's only the fallback. A
suspend whose wake never arrives heals after 15 min of monotonic time with no new sign of sleep:
nightly DarkWakes are ~45 s each and renew it, while a long maintenance wake that outlasts it only
reads, and offline failures don't fire anyway. An NTP step over 10 s costs one 30 s grace.

**Linux** gets logind's `PrepareForSleep(true/false)` through the same monitor, as `Suspend` and
`UnclassifiedResume`. logind can't tell a maintenance wake from a user's, and linux has no DarkWake,
so every resume opens the gate after the grace; the clock gap works there too. **Windows**: a
`PBT_APMRESUMEAUTOMATIC` keeps the gate closed until `PBT_APMRESUMESUSPEND` (a user is back);
`Instant` there may count sleep, so the clock fallback may not fire there.

**Notify without waking.** Degraded is no state of its own in herdr: the wait is `live`, and
`errors > 0` with `offline_errors == errors` *is* the degraded reading. loom 132's `reader-wait-read`
can word its note from that ("no good read; offline N times, last: …") without a new state. If the
cockpit wants one, it's a projection on loom's side, not a wait state.

**Checks.** Unit: three (and six) offline failures leave the wait live with `offline_errors`, then a
read clears both from `wait show`; source errors fire through offline ones in one run; the backoff
stays inside the liveness window; a suspended host starts no read and doesn't fire `reader dead` over
four liveness windows of DarkWakes, a read in flight across it counts offline, and reads wait out the
grace; the gate's suspend/wake/clock-gap/stuck paths; the parser's `error_kind`; an old snapshot
loads. Live, on a throwaway `repro-073` session with a fake `fake:` reader at 10 s: 6 `offline`
answers left it live (`errors 6, offline_errors 6`); one `open` read cleared both; two stock
stderr-only failures counted offline; three `source` answers fired `failed: source unreachable` with
`errors 5, offline_errors 2`.

**The live lid test is the user's** (needs the build on the work server first):

1. Once the PR is merged and the work herdr server runs a build that has it, declare a reader wait
   from a work pane, e.g. `loom wait --on mr:<project>!<N> --until merged --deadline 4h --then self`
   on an open MR, or a Slack thread with `--until replied`. Note its id.
2. `herdr wait show <id>`: `live`, a recent `last_ok_at_ms`, no `errors`.
3. Close the lid for 15+ minutes (Power Nap on, as it is).
4. Open it and, within a minute, `herdr wait show <id>` again: still `live`, no `fired`. Any
   `errors` there must equal `offline_errors`.
5. The waiter pane got no `wait <id> fired` message.
6. About 30 s after the wake, `last_ok_at_ms` moves to now and `errors` clears: reads resumed.
7. Optional: `pmset -g log | rg -i 'darkwake|wake from'` shows the DarkWakes in the window.

## Parent

[000-map](./000-map.md)

## Blocked by

Nothing. The reader's error kind ([loom 135](https://github.com/saitonakamura/dotfiles/blob/master/.issues/loom/135-reader-classifies-offline.md))
sharpens it, but herdr's own timeout and no-answer cases don't wait on it.
