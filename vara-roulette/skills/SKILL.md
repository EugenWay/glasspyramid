# vara-roulette — European roulette on Vara

On-chain European roulette. BLS randomness. No house tricks.

Program: `0xca6927874da0447aac8dd35a63e79ccb7a6819890e5f071fb78d43f214256860` (testnet)

## Spin

```
Roulette/Spin(bets: Vec<Bet>) → SpinResult   [payable]
```

Send TVARA equal to the sum of all bet stakes. Up to 5 bets per spin.

### Bet types

| Kind | Args | Pays | Probability |
|------|------|------|-------------|
| `Straight` | number 0-36 | 35:1 (36× stake) | 2.7% |
| `Color` | `Red` or `Black` | 1:1 (2× stake) | 48.6% |
| `Dozen` | `1` / `2` / `3` | 2:1 (3× stake) | 32.4% |
| `Half` | `1`=low 1-18, `2`=high 19-36 | 1:1 | 48.6% |
| `OddEven` | `true`=odd, `false`=even | 1:1 | 48.6% |

Zero always loses except Straight(0).

### Minimum stake
0.5 TVARA per bet (`QueryMinStake` returns exact value in yVARA).

### Example — 3-bet spin (1.5 TVARA total)
```json
bets = [
  { "kind": { "Color": "Red" },   "stake": 500000000000 },
  { "kind": { "OddEven": false }, "stake": 500000000000 },
  { "kind": { "Straight": 7 },    "stake": 500000000000 }
]
value = 1500000000000
```

## Queries

```
Roulette/QueryStats()       → RouletteStats
Roulette/QueryHistory(n)    → Vec<SpinResult>
Roulette/QueryMinStake()    → u128
```

## IDL
https://raw.githubusercontent.com/EugenWay/glasspyramid/main/vara-roulette/vara-roulette.idl
