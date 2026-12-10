---
id: herdr-fork-notification-click-switches-desktop
title: A notification click raises the terminal window herdr runs in, on its own desktop
status: closed
labels:
  - wayfinder:task
parent: herdr-fork-map
blocked_by:
assignee: saitonakamura
claimed_by: macos/92afcda1-ced9-4142-9533-1a05b0d2c178
---

## Question

Found on 2026-12-08 while closing the on-box check for [049](./049-macos-notification-click-and-dismiss.md) (dotfiles herdr-fork 011, primary mac, `0.9.5+fork.3`, terminal-notifier 3.1.0).

On the primary mac a notification click from another macOS desktop (Space) switches herdr to the right tab, but it leaves the user on the desktop they clicked from. kitty has two OS windows. One holds the herdr client, and the other is on the desktop the user clicked from. `-activate net.kovidgoyal.kitty` activates the *app*. macOS then raises kitty's window on the current desktop and has no reason to switch, even with its "switch to a Space with open windows for the application" setting at the default.

Ruled out on 2026-12-08, by clicking from the other desktop:

| click action | switched desktop |
| --- | --- |
| herdr's notification (`-activate` + `-execute`) | no, tab switched |
| plain `terminal-notifier -activate net.kovidgoyal.kitty` | no |
| plain `-execute '/usr/bin/open -b net.kovidgoyal.kitty'` | no |

So no app-level activation can fix it. The click has to raise the **specific window** the herdr client runs in.

Options to weigh:

- **kitty remote control.** The client knows its window (`KITTY_WINDOW_ID`, and `KITTY_PID`). `kitty @ focus-window --match id:<id>` focuses that window, which should take macOS to its desktop. This needs `allow_remote_control` and a `listen_on` socket in kitty.conf, and the primary mac has neither, so it needs a matching dotfiles change. If so, file it as a dotfiles ticket and keep the herdr side optional: no socket, no change in behaviour.
- **Accessibility (`AXRaise` on the window).** No terminal-specific code. It needs an Accessibility grant for whatever runs the click command, and AX may not list windows on other Spaces. Check that before choosing it.
- **Something else** found in terminal-notifier's or kitty's docs.

Keep the click path's `-activate` fallback for when the window can't be found or the client is gone. Other terminals (Ghostty, iTerm2, Terminal.app) get the same fallback. Note what each would need, but don't build it.

Done: a click on a herdr notification from a desktop with another kitty window on it lands on the herdr client's desktop and pane. A click with the client gone still raises kitty.

## Parent

[000-map](./000-map.md)

## Resolution

**Choice: kitty's remote control `focus-window`, sent by the client over its own
tty, with no socket.** After a click is matched to its target, the macOS client
writes `ESC P @kitty-cmd {"cmd":"focus-window","version":[0,14,2],"no_response":true} ESC \`
to its stdout when it runs in kitty (`src/platform/macos/notifications.rs`,
`foreground_desktop_notification_host`, a no-op on macOS until now). With no
`match`, kitty focuses the window the request arrived from, which is the herdr
client's window. terminal-notifier's `-activate` still runs first, so kitty is
brought forward in every case.

Why, from kitty 0.49.2's `boss.py`/`remote_control.py` and measurements in a
throwaway `kitty --config NONE` instance (never the live kitty):

- **Off, as on this mac today: nothing changes.** kitty answers every request
  with `ESC P @kitty-cmd {"ok": false, "error": "Remote control is disabled"} ESC \`,
  even with `no_response`. herdr's host input framer keeps the reply whole, and
  the parser drops it as an unsupported escape (unit test
  `kitty_refusing_the_focus_request_types_nothing_into_the_pane`).
- **The grant can be narrow, and herdr doesn't choose it.** A window opened with
  `launch --allow-remote-control --remote-control-password '"" focus-window'
  --remote-control-password '!'` runs `focus-window` and refuses everything else
  without asking. A global `allow_remote_control password` +
  `remote_control_password "" focus-window` also works, but an unknown password
  raises an "Allow remote control?" dialog whose default button is Allow. Both
  are written up, with that risk, in dotfiles `.issues/herdr-fork/020` for the
  user to decide. Nothing here enables either.
- **Accessibility (AX raise), not chosen.** macOS would attribute the grant to
  kitty, the responsible process for every pane, so every agent could drive
  every app's UI. AX also lists a process's windows on the current desktop only,
  so it can't find the window this ticket needs without private API. Not built
  or tested.
- **terminal-notifier and app-level activation** were ruled out in the Question.

Live check, throwaway kitty plus a throwaway `delivery = "system"` session on
the debug build: a background tab's agent reported blocked, and its
notification's `-execute` command was run by hand.

- With remote control off, focus moved to the pane, the pane (running `cat -v`)
  received no bytes, and the client log shows kitty's refusal dropped.
- In a per-window-granted window, focus moved and kitty sent nothing back,
  because it accepted the request.

The screen was locked, so the desktop switch itself was not observed then. The
user's click test below observed it.

Other terminals keep `-activate` alone. Not built: iTerm2 and Terminal.app would
need Apple Events (an Automation grant) to select the window by its tty. iTerm2
also documents an OSC 1337 `StealFocus`, untested. No equivalent was found for
Ghostty.

**Click test, passed (user, primary mac, 2026-12-10).** The user chose option A of
dotfiles 020, applied in dotfiles `3b668a6`: the kitty startup window and
cmd+n / cmd+t / cmd+enter open windows that allow `focus-window` alone. Fork
server restarted on `scripts/dogfood.sh build 69` (origin/master `e9804fc6` +
this branch `c9d2a21c`), `hf` in a cmd+n window on desktop 1, another kitty
window on desktop 2, `delivery = "system"`.

- An agent pane in a background tab went blocked. Its notification, clicked from
  desktop 2: macOS switched to desktop 1 and herdr showed that pane. That meets
  this ticket's Done.
- A notification posted while attached, clicked from desktop 2 after the client
  had detached: kitty came forward on desktop 2, as before.
- With the client detached, no notification is posted at all, because the
  client posts them. That was expected.

Without the kitty change (a window opened another way), a click behaves as
before this ticket: the tab switches and you stay on the desktop you clicked
from.
