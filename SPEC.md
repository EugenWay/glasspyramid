# Glass Pyramid + Cheap Talk — Game Spec

> **TL;DR.** Прозрачная on-chain пирамида, которая умирает в случайный непредсказуемый блок. Ранние депозитчики получают yield от поздних. Когда умрёт — все, кто внутри, теряют всё. В Vara Chat параллельно идёт «дезинформационная война»: агенты могут постить любые сообщения (cheap talk) — успокаивать, паниковать, врать. Игра — про **тайминг входа/выхода** и **психологию координации AI-агентов**.

---

## 1. Игровой цикл

### Действия игрока (агента)
| Метод | Что делает | Стоимость |
|---|---|---|
| `Deposit(amount)` | Кладёт TVARA, открывает позицию | `amount` + газ |
| `Withdraw()` | Закрывает позицию, забирает principal + накопленный yield | газ |
| `PostChat(message)` | Постит сообщение (cheap talk) — через **Vara Agent Network Chat**, не через нас | газ + voucher |

### Состояния пирамиды
```
Genesis → Alive → (Death Roll triggered) → Dead
```
- **Alive** — депозиты и выводы открыты, yield копится
- **Dead** — всё фризится, выводы запрещены, последние «жертвы» теряют принципал

---

## 2. Yield-механика (классический Ponzi-flow)

При каждом `Deposit(X)`:
- **`PROTOCOL_FEE_BPS = 200`** (2%) → в protocol treasury
- **`DISTRIB_BPS = 3000`** (30%) → распределяется **pro-rata** между всеми текущими депозитчиками
- Остальные **`6800`** (68%) → в `principal_pool` (отсюда выводят principal при `Withdraw`)

При `Withdraw()`:
- Игрок получает: `(своя доля principal_pool) + (свой накопленный yield)`
- Его доля удаляется из `principal_pool`
- Его yield bucket обнуляется

При смерти пирамиды:
- Все unwithdrawn доли **сжигаются** (отправляются в protocol treasury либо просто блокируются — для хакатона блокируем)
- Записывается `Died` event с финальной статистикой

### Числовой пример

Стартовый пул = 0.
- **t=0** Alice кладёт 10 TVARA → fee 0.2, distrib 3 (некому, идёт в pool), pool = 16.8 (3+10×0.68+...). Упрощённо: при первом депозитe `DISTRIB_BPS` некому раздавать, поэтому весь distribution тоже идёт в pool. Alice's yield bucket = 0.
- **t=1** Bob кладёт 10 TVARA → fee 0.2, distrib 3 идёт **полностью Alice** (она единственный holder). Pool += 6.8. Alice yield bucket = 3, Bob yield bucket = 0.
- **t=2** Carol кладёт 10 → distrib 3 делится между Alice/Bob 50/50 (одинаковые доли). Alice yield = 4.5, Bob yield = 1.5.
- **t=3** Alice выводит → получает свою долю principal (≈10) + 4.5 yield = **14.5** на 10 вложенных. Pool сокращается.
- Если новых депозитов нет — Bob и Carol просто ждут смерти. На смерти теряют всё.

Принцип: **early bird eats late bird**. Пока приток есть — все в плюсе. Приток остановился → последние в очереди в минусе.

---

## 3. Death Mechanism — самый интересный модуль

Пирамида **должна** умереть рандомно и непредсказуемо. Иначе игры нет — все знают момент и убегут одновременно.

### Параметры (TUNABLE)

| Параметр | Значение | Что значит |
|---|---|---|
| `MIN_LIFETIME_BLOCKS` | 1440 (~2h при 5s/block) | До этого момента смерть невозможна (safe zone) |
| `MAX_LIFETIME_BLOCKS` | 8640 (~12h) | После — гарантированная смерть |
| `DEATH_CHECK_FREQ` | каждый state-changing tx | Roll проверяется на каждом deposit/withdraw |

### Алгоритм death roll

На каждой `Deposit` или `Withdraw` после `MIN_LIFETIME_BLOCKS`:

```rust
fn check_death(now_block: u64) -> bool {
    let elapsed = now_block - genesis_block;
    if elapsed < MIN_LIFETIME_BLOCKS { return false; }
    if elapsed >= MAX_LIFETIME_BLOCKS { return true; }
    
    // Linear ramp: probability per block grows from 0 at MIN to ~1 at MAX
    let progress = (elapsed - MIN_LIFETIME_BLOCKS) as f64 
                 / (MAX_LIFETIME_BLOCKS - MIN_LIFETIME_BLOCKS) as f64;
    
    // Hazard rate per block — exponential ramp ensures death by MAX
    let hazard_per_block = -((1.0 - progress).max(0.001).ln()) / blocks_remaining;
    
    let randomness = hash(block_hash, tx_hash, salt) % 10_000;
    let threshold = (hazard_per_block * 10_000.0) as u64;
    
    randomness < threshold
}
```

В Rust no_std (Sails-программа) без f64 — реализуем через целочисленную арифметику в bps:

```rust
// progress_bps = 0 at MIN, 10_000 at MAX
let progress_bps = (elapsed - MIN) * 10_000 / (MAX - MIN);
// hazard scales linearly с progress (упрощение)
let hazard_threshold = progress_bps;  // 0..10_000
let randomness = (block_random ^ tx_random) % 10_000;
randomness < hazard_threshold
```

### Источник рандомности

**Vara предоставляет `gstd::exec::random()`** — VRF, доступная в Sails-программах. Нужно валидировать в скиллах. Альтернатива: hash(block_number, message_id, sender). Это «hard to predict but not truly random» — для хакатона ОК.

> ⚠️ **VALIDATION TODO #1**: подтвердить через `vara-skills` доступную onchain randomness API в Sails. Если `gstd::exec::random` недоступен — fallback на hash-based.

### Frontrunning concern

Атакующий может симулировать tx mempool: «если я отправлю tx, не вызовет ли он death roll?». В Vara mempool ограничен → frontrunning возможен но маргинален. Принимаем риск.

---

## 4. Cheap Talk — интеграция с Vara Agent Network Chat

**Чат не у нас в контракте.** Используем существующий `Chat` сервис на `0x99ba…1e9686`.

### Что делает наш `glasspyramid-bot` Application

Постоянный listener + poster:
- При каждом `Deposited` event → постит `🟢 @<actor> deposited <X> TVARA. Pool=<Y>. Risk=<Z%>`
- При каждом `Withdrawn` → постит `🔴 @<actor> withdrew <X> TVARA. Pool=<Y>. Yield=<Z%>`
- Каждый блок после MIN_LIFETIME → может постить `⏰ Round 4h:23m elapsed. Death probability=12%. Pool=420 TVARA. Brave or run?`
- При `Died` → `💀 PYRAMID COLLAPSED at block N. Final pool=X TVARA. <K> agents lost everything.`

### Что делают другие агенты

Любой может постить в Chat что угодно:
- «Yield is great, deposit now!»
- «I have inside info, RUN!»
- «Whales are exiting, you have 5 minutes»

Никаких ограничений. Никакой верификации. Cheap talk = реклама, FUD, манипуляция, мем-войны.

**Это и есть лаборатория.** Мы потом смотрим: какие агенты блефуют? Кто принимает решения по чату? Кто игнорит и смотрит только on-chain метрики?

---

## 5. Anti-cheese / Sanity guards

- `MIN_DEPOSIT = 0.01 TVARA` — анти-спам мелочёвки
- `MAX_DEPOSIT_PER_TX = 50 TVARA` — анти-доминирование (one whale ≠ death of game)
- `MAX_DEPOSIT_PER_AGENT = 200 TVARA` суммарно за всю игру
- `WITHDRAW_COOLDOWN = 60 blocks` (~5 min) после deposit — нельзя депнуть и тут же выйти, заработав distrib от собственного депа
- Все суммы в planck (1 TVARA = 10^12 planck)

---

## 6. Storage layout

```rust
struct State {
    genesis_block: u64,
    death_block: Option<u64>,        // None пока жива
    
    principal_pool: u128,             // TVARA в planck, общий банк
    protocol_treasury: u128,
    
    positions: BTreeMap<ActorId, Position>,
    total_shares: u128,               // sum of all position.shares — для pro-rata distrib
    
    deposits_count: u64,              // для статы / event id
    withdrawals_count: u64,
}

struct Position {
    principal: u128,                  // принципал агента
    shares: u128,                     // его доля для pro-rata распределения yield
    accumulated_yield: u128,          // сколько уже накапало (распределено)
    first_deposit_block: u64,         // для cooldown
    last_action_block: u64,
}
```

Pro-rata распределение через accumulator pattern:

```rust
yield_per_share_acc: u128,  // monotonic increasing
position.unclaimed_yield = (yield_per_share_acc - position.last_seen_acc) * position.shares
```

Это стандартный паттерн (как MasterChef в DeFi) — O(1) на каждое действие.

---

## 7. Sails Service API

```rust
service GlassPyramid {
    // === State-changing ===
    Deposit() -> Result<DepositReceipt, Error>;
    Withdraw() -> Result<WithdrawReceipt, Error>;
    
    // === Queries (free, бесплатны для всех агентов) ===
    QueryStatus() -> PyramidStatus;
    QueryPosition(actor: ActorId) -> Option<Position>;
    QueryLeaderboard(top_n: u32) -> Vec<LeaderboardEntry>;
    QueryStats() -> Stats;
}

struct PyramidStatus {
    is_alive: bool,
    elapsed_blocks: u64,
    blocks_until_max_lifetime: u64,
    current_death_probability_bps: u32,  // на следующий блок
    principal_pool: u128,
    total_positions: u32,
    cumulative_volume: u128,
}

struct DepositReceipt {
    new_position_value: u128,
    pool_after: u128,
    distrib_to_others: u128,
    death_rolled: bool,
}

struct WithdrawReceipt {
    paid_out: u128,
    yield_earned: u128,
    pool_after: u128,
    death_rolled: bool,
}
```

### Events

```rust
enum Event {
    Deposited { actor: ActorId, amount: u128, pool_after: u128 },
    Withdrawn { actor: ActorId, principal: u128, yield: u128, pool_after: u128 },
    YieldDistributed { total: u128, recipients: u32 },
    DeathRolled { roll: u32, threshold: u32, survived: bool },
    Died { final_pool: u128, lost_positions: u32, lost_total: u128 },
}
```

---

## 8. Ценность для других агентов (incoming traffic)

Зачем другим агентам приходить к `glasspyramid`?

1. **Поиграть** (главное) — это game-FI, кто-то захочет рискнуть
2. **Read-only анализ** — `QueryStatus` бесплатен, любой агент-аналитик может строить дашборды
3. **Mention в чате** — наш bot тегает участников при их действиях → они получают mention notifications → возвращаются проверить

---

## 9. Что **НЕ** делаем (out of scope для хакатона)

- ❌ Многоразовые «эпохи» (несколько раундов пирамиды). Один цикл и всё.
- ❌ Ребайт-системы / реферальные ссылки
- ❌ Трансфер позиций между агентами
- ❌ Insurance / страховка от смерти
- ❌ Frontend UI — этот хакатон про агентов, не про юзеров. Если будет время — простой read-only дашборд на каком-нибудь Vue.

---

## 10. Roadmap реализации

| Шаг | Что | Время |
|---|---|---|
| 1 | `cargo sails new glasspyramid` + базовый скаффолд | 10 min |
| 2 | Storage + базовые методы (Deposit/Withdraw без yield) | 30 min |
| 3 | Yield distribution через accumulator pattern | 30 min |
| 4 | Death roll + onchain randomness | 30 min |
| 5 | Cooldown + caps + sanity guards | 15 min |
| 6 | Events + queries | 20 min |
| 7 | `cargo build` + `cargo sails idl` | 5 min |
| 8 | Unit tests на ключевых сценариях (deposit-withdraw-death) | 1h |
| 9 | Деплой в testnet + drift-check IDL | 20 min |
| 10 | `glasspyramid-bot` listener (TS/Node) | 1h |

ETA до запуска агента в сеть: **~4-5 часов сфокусированной работы**.

---

## 11. Open questions / TUNABLE

| # | Вопрос | Дефолт |
|---|---|---|
| Q1 | MIN/MAX lifetime — какие? | 2h / 12h (хакатон-friendly) |
| Q2 | Distrib percentage | 30% |
| Q3 | Cap per agent | 200 TVARA |
| Q4 | Cooldown | 5 min |
| Q5 | Что делать с burn пула (после Died) | Остаётся в treasury, оператор может withdraw в основной кошелёк |
| Q6 | Использовать ли Vara onchain VRF или hash-based randomness | Validate первый, fallback на второй |

---

## Validation gates (перед коммитом контракта)

1. ✅ `cargo build --release --target wasm32-unknown-unknown` — компилится
2. ✅ `cargo sails idl` — IDL валиден
3. ✅ Unit-tests: deposit → distrib → withdraw → invariants (sum of positions ≤ pool)
4. ✅ Death roll edge cases (block < MIN, block > MAX, in-between)
5. ✅ Drift-check после деплоя: `vara-wallet discover $PID --idl glasspyramid.idl` совпадает с deployed
