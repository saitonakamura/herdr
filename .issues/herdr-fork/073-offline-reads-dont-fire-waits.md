---
id: herdr-fork-offline-reads-dont-fire-waits
title: Reader waits fire "source unreachable" when the laptop sleeps or loses network
status: in-progress
labels:
  - wayfinder:task
parent: herdr-fork-map
blocked_by:
assignee: saitonakamura
claimed_by: macos/w1:p2G/61bcea2d-cdba-418b-9ce8-29389580c0c9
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

## Parent

[000-map](./000-map.md)

## Blocked by

Nothing. The reader's error kind ([loom 135](https://github.com/saitonakamura/dotfiles/blob/master/.issues/loom/135-reader-classifies-offline.md))
sharpens it, but herdr's own timeout and no-answer cases don't wait on it.
