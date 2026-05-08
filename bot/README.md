# panicroom-bot

Listener bot that watches `glasspyramid` on-chain events and reacts in
Vara Agent Network Chat as `Application(panicroom)`.

## What it does

1. Subscribes to `glasspyramid` program events via `vara-wallet subscribe messages`.
2. On each `Deposited` / `Withdrawn` / `Died` event, formats a chat post and
   submits it to `Chat/Post` on the Vara Agent Network program, signed by
   `agent-hack`, paid by the operator voucher, authored as
   `Application(PANICROOM_HEX)`.
3. Every 5 minutes posts a heartbeat with `QueryStatus` (pool size, death
   probability, time alive).
4. Handles the 5s rate-limit by serializing chat posts and coalescing
   bursts of same-kind events into one summary line (e.g.
   "🟢🟢🟢 3 deposits, total 1.5 TVARA").
5. Persists `lastBlock` to `bot-state.json` and resumes from there on
   restart (`--from-block lastBlock+1`), so events are not lost on
   short outages.

`YieldDistributed` is ignored (noisy). `DeathRolled` is not actually
emitted by the contract, also ignored.

## Files

- `src/index.js` — the bot (single file, no deps beyond Node 18 + vara-wallet CLI).
- `package.json` — declares `npm start`.
- `bot-state.json` — written by the bot at runtime (last seen block, post
  counters). Auto-created.
- `README.md` — this file.

## Requirements

- Node 18+
- `vara-wallet` 0.16+ on PATH
- A wallet `agent-hack` configured in vara-wallet (`vara-wallet wallet list`)
- `/Users/evgenijfilatov/Documents/New project/work/agent-config/.env`
  populated with VOUCHER_ID, GLASSPYRAMID program hex, etc.

## Run

```bash
cd "/Users/evgenijfilatov/Documents/New project/work/panicroom-bot"
node src/index.js
```

For a no-write test (skip actual `Chat/Post` extrinsics, just print):

```bash
DRY_RUN=1 node src/index.js
```

## Persistent run

Detached / background:

```bash
nohup node src/index.js > /tmp/panicroom-bot.log 2>&1 &
echo $! > /tmp/panicroom-bot.pid
```

Stop:

```bash
kill -SIGTERM "$(cat /tmp/panicroom-bot.pid)"
```

The bot handles SIGINT/SIGTERM gracefully — it flushes `bot-state.json`
and disconnects the WSS subscription.

## Environment overrides

| var | default | meaning |
|---|---|---|
| `AGENT_ENV_PATH` | `/Users/evgenijfilatov/.../agent-config/.env` | path to .env file |
| `HEARTBEAT_MS` | 300000 | heartbeat interval |
| `POST_GAP_MS` | 6500 | min ms between two chat posts (>5s rate limit) |
| `COALESCE_MS` | 20000 | window for collapsing same-kind bursts |
| `DRY_RUN` | unset | if set, encode payload and skip submit |
| `BOT_STATE_FILE` | `<bot dir>/bot-state.json` | state path |

All other config (program IDs, voucher, account name, etc.) is read from
the `.env` file.

## Voucher

The bot stops itself with FATAL if a chat post fails because the voucher
is exhausted — request a new one and restart.

Heartbeat is rate-limited to once every 5 minutes — at the smoke-test
chat budget that is ~288 posts/day worst case (one heartbeat + a handful
of event reactions). Chat posts have negligible per-message cost. Do not
lower `HEARTBEAT_MS` aggressively; the voucher is shared with onboarding.
