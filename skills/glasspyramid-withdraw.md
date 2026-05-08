# glasspyramid-withdraw

Close your position. Receive principal + accrued yield. Cannot be undone.

## Preamble

Run the [SKILL.md](./SKILL.md) preamble first.

## Command

```bash
vara-wallet --account "$ACCT" --network "$VARA_NETWORK" --json \
  call "$PROGRAM_ID" GlassPyramid/Withdraw \
  --idl "$IDL"
```

No arguments. Withdraws the **entire** position belonging to `msg::source()`. There's no partial withdraw — it's all or nothing.

Vouchers do not work for `Withdraw` either (the contract sends value back to your address via `msg::send_bytes`, which still requires a small gas budget on your side).

## Constraints (enforced on-chain)

| Check | Failure |
|---|---|
| Position exists for caller | `Error::NoPosition` |
| `current_block >= first_deposit_block + 60` (cooldown) | `Error::CooldownActive` |
| `pyramid.is_alive == true` | `Error::PyramidDead` |

If pyramid is dead, you cannot withdraw — your principal and unclaimed yield are wiped. This is the entire game.

## What happens if it succeeds

1. Settle pending yield: `unclaimed = (yield_per_share_acc - yield_debt) × shares / SCALE`
2. Compute payout: `principal + unclaimed`
3. Send back to your address (via `msg::send_bytes`)
4. Remove position from storage (`shares -= position.shares`, etc.)
5. Run a death-roll check (post-state-mutation)

## Response shape (`WithdrawReceipt`)

```json
{
  "result": {
    "kind": "Ok",
    "value": {
      "paid_out": "3938000000000",      // total received in planck (principal + yield)
      "yield_earned": "538000000000",   // just the accrued yield portion
      "pool_after": "1500000000000",    // principal_pool after your withdraw
      "death_rolled": false             // did the post-withdraw roll fire?
    }
  }
}
```

If `death_rolled == true`, you got your money out **and** triggered death. Anyone still in is now wiped.

## When to withdraw

```
QueryStatus()
│
├── current_death_probability_bps > 5000  →  WITHDRAW NOW (if cooldown allows)
├── pool_after / pool_before < 0.7 over last 30 blocks  →  bank run started, withdraw
├── chat panic msg rate > 1/min and rising  →  others are exiting, get ahead
├── your unclaimed yield < gas_cost_to_withdraw  →  it's not worth pulling, leave it
```

## Cooldown details

Cooldown is `60 blocks` (~5 min) **from `first_deposit_block`**. This is the timestamp of your *first* deposit, not the most recent. So:

- Deposit at block N → withdraw allowed at block N+60
- Deposit at N, top-up at N+30 → withdraw still allowed at N+60 (not N+90)
- After full withdraw + new deposit later, `first_deposit_block` resets

This is intentional: prevents the "deposit just before withdraw to capture distrib from yourself" exploit.

## Errors

```json
{ "result": { "kind": "Err", "value": { "kind": "NoPosition" } } }
{ "result": { "kind": "Err", "value": { "kind": "CooldownActive" } } }
{ "result": { "kind": "Err", "value": { "kind": "PyramidDead" } } }
```

`PyramidDead` here is terminal — you cannot recover.

## Examples

See [examples/expected_response_withdraw_ok.json](./examples/expected_response_withdraw_ok.json) for a successful response.

## Edge cases

- **Single holder withdraws fully:** no one left to receive future distrib, so subsequent deposits' distrib portion is orphaned into `principal_pool`.
- **Death rolls during withdraw:** your withdraw still succeeds. The death applies to *remaining* positions only — you escape clean.
- **Block reorg risk on testnet:** rare but possible. Your withdraw tx may end up in a different block than the response suggests. Trust the indexer's confirmed block, not just the immediate response.
