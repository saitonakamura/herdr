---
id: herdr-fork-notification-click-switches-desktop
title: A notification click raises the terminal window herdr runs in, on its own desktop
status: in-progress
labels:
  - wayfinder:task
parent: herdr-fork-map
blocked_by:
assignee: saitonakamura
claimed_by: macos/w1:p2J/92afcda1-ced9-4142-9533-1a05b0d2c178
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
