# T3 bearer renewal used the wrong T3 CLI

## Cause layers
- Mechanism: bearer issued 2026-10-27 with --ttl 30d expired 2026-11-26 22:10. Renewal ran `$HOME/.local/bin/t3` (npm CLI 0.1.11) while t3code.service runs `~/.t3/runtime/versions/0.1.7/t3 serve`. The 0.1.11 CLI exits 1 with ServerOwnsDatabaseError on stdout.
- Why possible: `t3_client` in src/limit.rs hardcoded the CLI path instead of following the running server.
- Why unnoticed: the error dropped the CLI output and only logged the exit status once; the token only renewed on expiry, so a broken CLI stayed invisible for 30 days.
- Other places: `t3::Client::issue_token` is the only T3 CLI call in this repo (idle, limit and subagent compaction all go through `t3_client`).

## Fix
- `t3::server_binary` scans /proc for processes of the current uid with argv1 `serve` whose /proc/<pid>/exe is named `t3` (argv0 is never trusted) and is resolved at every renewal; ~/.local/bin/t3 is only the fallback.
- Renewal failure names binary, exit status and the last 400 chars of CLI output (only on failure, success stdout is the token).
- Tokens older than TTL minus 5 days renew proactively; a failure is logged and the still valid token is used.
- Every failed renewal is recorded in `t3-bearer.failed` and not retried for 10 minutes, so the expired path logs one identical message instead of spawning the CLI each tick.

## Gate round 1 (BLOCK)
- Forgeable argv0 from any user's process; early renewal swallowed its error; missing Ursache block. Fixed in the follow-up commit.

## Proof
- Unit tests for the resolver against a fake proc dir.
- Live: renewal into a temp token path resolved `/home/nathanael/.t3/runtime/versions/0.1.7/t3`, issued a token and listed 2431 threads; `~/.local/bin/t3 auth session issue` still fails with ServerOwnsDatabaseError.
