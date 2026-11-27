# Login lock and Ultra plans (2026-11-27)

## Problem 1: silent waits behind a running login

- Mechanism (reproduced live 2026-11-27 23:12): a "Lokal" login from the web UI ran `claude auth login` with inherited stdio inside the headless user unit. The URL went only to the journal and the process held the swapper lock for up to 15 min. The next Device Code login blocked in `self.lock()` and the UI stayed on "Claude-Code-Login wird gestartet ..." with no URL.
- Why possible: `lock()` waited without a deadline, web tasks queued behind each other, and "Lokal" was offered to remote browsers.
- Why unnoticed: no task state for "waiting for a running login", and the journal was the only place with the URL.
- Twins fixed: switch, save and limits now get 409 while a login runs; every `lock()` caller fails after 20 s with `SwitcherBusy` (409 in the web); usage reads give up after 2 s and use the cached value; the per-account renewal lock is bounded by the same 20 s (switch and renewal), so a switch cannot hang behind a renewal that waits to save its rotated login.
- Fix: one login at a time with a busy message, cancel or replace; local login only from the host (X-Forwarded-For check) and piped like device login, so its URL shows in the UI; Device Code is the default.

## Problem 2: "Kein aktives Abo" for a paid account

- Mechanism: the usage gate kept an inactive verdict from 2026-11-24 for profile "Pro 2003". After the relogin the saved login was "verbraucht", so `profile_usage` stopped before `refresh_subscription` and the verdict never got rechecked.
- Why possible: saving a fresh login did not drop the old verdict, and the verdict had no stored reason.
- Why unnoticed: the reason of a verdict was never logged or stored.
- Real data: Pro 2003 is Max 5x (`claude_max`, `default_claude_max_5x`, active, with a `five_hour` window). After the stale login child exited, the recheck marked it active max again. No real Ultra response was available; the parser is tolerant instead: a missing `five_hour` window means "Kein 5-Stunden-Limit", an unknown active paid `claude_*` kind is not reported inactive, a missing `seven_day` window still fails closed.
- Fix: save drops the verdict, verdict stores and logs its reason, unlimited 5h window is eligible and switches on the weekly window; ping never fires for it, window jobs run gated by the rerun gap.

## Verification

- 126 lib tests, 115 CLI tests, clippy `-D warnings`, `cargo fmt --check`.
- `auto --dry-run` with the built binary: "Auslastung Pro 2003: 5h 20%, 7d 3%", no switch.
- Temp web server through an X-Forwarded-For proxy in Moli: Lokal disabled for a remote client, enabled for the host, remote local login gets 403, Device Code is the default, an unlimited bucket renders "Kein Limit".

## Open

- A login still holds the swapper lock up to 15 min. An isolated `CLAUDE_CONFIG_DIR` login would remove that hold; not done here.
- The reason behind the 2026-11-24 inactive verdict is unknown, it was not stored then.
