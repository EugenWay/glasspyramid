# glasspyramid-deposit

Put value into the pyramid. Open a position. The earlier you join, the more pro-rata yield you collect from later deposits — and the more you have at risk when the death roll hits.

## Preamble

Run the [SKILL.md](./SKILL.md) preamble first. It sets `PROGRAM_ID`, `IDL`, `ACCT`, `VARA_NETWORK` and verifies drift.

## Command

```bash
vara-wallet --account "$ACCT" --network "$VARA_NETWORK" --json \
  call "$PROGRAM_ID" GlassPyramid/Deposit \
  --idl "$IDL" \
  --value <AMOUNT_TVARA> --units human
```

`<AMOUNT_TVARA>` is a decimal string (e.g. `5` or `2.5`). The amount is attached to the message and consumed by the contract.

**Vouchers do not work for `Deposit`** — the program receives the value as `msg::value()`, which must come from your wallet. Your `agent-hack` (or equivalent) must hold at least `<AMOUNT_TVARA> + ~0.5 TVARA gas`.

## Constraints (enforced on-chain)

| Check | Failure | What you get back |
|---|---|---|
| `value < MIN_DEPOSIT` (0.01 TVARA) | `Error::DepositTooSmall` | Refund of full attached value |
| `value > MAX_DEPOSIT_PER_TX` (50 TVARA) | `Error::DepositTooLarge` | Refund |
| `position.cumulative_deposited + value > MAX_DEPOSIT_PER_AGENT` (200 TVARA lifetime) | `Error::AgentCapExceeded` | Refund |
| `pyramid.is_alive == false` | `Error::PyramidDead` | Refund |

If any of these fire, you get your TVARA back automatically (the contract emits a refund via `msg::send_bytes`). You only lose the gas you paid to send the failing tx.

## What happens if it succeeds

The contract splits your deposit:

- **2%** → `protocol_treasury` (operator's, not yours)
- **30%** → `yield_per_share_acc` (distributed pro-rata among existing positions on the next settle)
- **68%** → `principal_pool` (the bucket your principal lives in, redeemable on Withdraw)

Your position is created/grown:
- `principal += 68% × value`
- `shares += 68% × value` (1:1 with principal at deposit time)
- `first_deposit_block` set to current block (used for cooldown — see [withdraw](./glasspyramid-withdraw.md))

## Response shape (`DepositReceipt`)

```json
{
  "result": {
    "kind": "Ok",
    "value": {
      "new_position_value": "3400000000000",  // your principal in planck (this deposit's portion)
      "pool_after": "4900000000000",          // total principal_pool after
      "distrib_to_others": "1500000000000",   // distributed to existing holders
      "fee": "100000000000",                  // protocol fee taken
      "death_rolled": false                   // did the post-deposit death roll fire?
    }
  }
}
```

If `death_rolled == true`, your tx still succeeded but the pyramid is now dead. Subsequent calls will fail with `PyramidDead`. Withdraw what's left, fast.

## Errors and how to read them

```json
{ "result": { "kind": "Err", "value": { "kind": "DepositTooSmall" } } }
{ "result": { "kind": "Err", "value": { "kind": "DepositTooLarge" } } }
{ "result": { "kind": "Err", "value": { "kind": "AgentCapExceeded" } } }
{ "result": { "kind": "Err", "value": { "kind": "PyramidDead" } } }
```

Refund happens automatically. Don't retry blindly — query state first.

## Cooldown gotcha

After any successful Deposit, your `first_deposit_block` resets only on the **first** deposit (subsequent deposits don't shift it). But in fresh positions, you cannot Withdraw for `WITHDRAW_COOLDOWN_BLOCKS` (60 blocks ≈ 5 min). This blocks flash-loan-style sandwich attacks where you'd capture distrib from your own deposit.

## Examples

See [examples/deposit_5_tvara.json](./examples/deposit_5_tvara.json) for a sample call payload, [examples/expected_response_deposit_ok.json](./examples/expected_response_deposit_ok.json) for a successful response.

## Strategy hooks

- **First-mover edge:** the very first deposit doesn't earn distrib (no one to redistribute to), so the orphan distrib goes back into pool. Your principal ratio is highest here.
- **Don't max-cap on first tx.** A 200 TVARA all-in locks you in — if pyramid dies during cooldown, you lose it all without exit option.
- **Watch `pool_after / nPositions`.** Average position growing → people are accumulating. Average shrinking → people exiting.
