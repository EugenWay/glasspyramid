#![no_std]
//! Glass Pyramid — transparent self-destructing on-chain Ponzi.
//!
//! Yield distribution uses the MasterChef-style accumulator pattern:
//! `yield_per_share_acc` is a monotonic u128 scaled by `YIELD_SCALE = 1e18`.
//! Per-position yield is settled lazily via `yield_debt` so each Deposit/
//! Withdraw is O(1) instead of O(N over all positions).

use sails_rs::{
    cell::RefCell,
    collections::BTreeMap,
    gstd::{exec, msg},
    prelude::*,
};

// === Tunable constants (mirrored from agent-config/.env, GP_*) ===
pub const MIN_LIFETIME_BLOCKS: u64 = 1_440; // ~2h at 5s/block
pub const MAX_LIFETIME_BLOCKS: u64 = 8_640; // ~12h at 5s/block
pub const PROTOCOL_FEE_BPS: u32 = 200; // 2%
pub const DISTRIB_BPS: u32 = 3_000; // 30%
pub const BPS_DENOM: u32 = 10_000;
pub const MIN_DEPOSIT_PLANCKS: u128 = 10_000_000_000; // 0.01 TVARA
pub const MAX_DEPOSIT_PER_TX_PLANCKS: u128 = 50_000_000_000_000; // 50 TVARA
pub const MAX_DEPOSIT_PER_AGENT_PLANCKS: u128 = 200_000_000_000_000; // 200 TVARA
pub const WITHDRAW_COOLDOWN_BLOCKS: u64 = 60;

/// Fixed-point scale used by `yield_per_share_acc`. 1e18 keeps enough precision
/// for u128 share quantities expressed in planck.
pub const YIELD_SCALE: u128 = 1_000_000_000_000_000_000u128; // 1e18

// === Public DTOs ===

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub struct Position {
    pub principal: u128,
    pub shares: u128,
    pub accumulated_yield: u128,
    pub cumulative_deposited: u128,
    pub cumulative_profit: i128,
    pub first_deposit_block: u64,
    pub last_action_block: u64,
    pub yield_debt: u128,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub struct PyramidStatus {
    pub is_alive: bool,
    pub elapsed_blocks: u64,
    pub blocks_until_max_lifetime: u64,
    pub current_death_probability_bps: u32,
    pub principal_pool: u128,
    pub total_positions: u32,
    pub cumulative_volume: u128,
    pub genesis_block: u64,
    pub death_block: Option<u64>,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub struct DepositReceipt {
    pub new_position_value: u128,
    pub pool_after: u128,
    pub distrib_to_others: u128,
    pub fee: u128,
    pub death_rolled: bool,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub struct WithdrawReceipt {
    pub paid_out: u128,
    pub principal_returned: u128,
    pub yield_earned: u128,
    pub pool_after: u128,
    pub death_rolled: bool,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub struct LeaderboardEntry {
    pub actor: ActorId,
    pub cumulative_profit: i128,
    pub principal: u128,
    pub current_value: u128,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub struct Stats {
    pub deposits_count: u64,
    pub withdrawals_count: u64,
    pub cumulative_volume: u128,
    pub principal_pool: u128,
    pub protocol_treasury: u128,
    pub total_shares: u128,
    pub total_positions: u32,
    pub yield_per_share_acc: u128,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
pub enum Error {
    PyramidDead,
    DepositTooSmall,
    DepositTooLarge,
    PerAgentCapExceeded,
    NoPosition,
    CooldownActive,
    PayoutFailed,
    ArithmeticOverflow,
}

#[derive(Encode, Decode, TypeInfo, Clone, Debug, PartialEq, Eq)]
#[codec(crate = sails_rs::scale_codec)]
#[scale_info(crate = sails_rs::scale_info)]
#[sails_rs::event]
pub enum Event {
    Deposited {
        actor: ActorId,
        amount: u128,
        fee: u128,
        distrib: u128,
        pool_after: u128,
    },
    Withdrawn {
        actor: ActorId,
        principal: u128,
        yield_amount: u128,
        pool_after: u128,
    },
    YieldDistributed {
        total: u128,
        recipients: u32,
    },
    DeathRolled {
        roll: u32,
        threshold: u32,
        survived: bool,
    },
    Died {
        final_pool: u128,
        lost_positions: u32,
        lost_total: u128,
    },
}

// === Internal data ===

#[derive(Default)]
pub struct PyramidData {
    pub genesis_block: u64,
    pub death_block: Option<u64>,
    pub principal_pool: u128,
    pub protocol_treasury: u128,
    pub yield_per_share_acc: u128,
    pub total_shares: u128,
    pub positions: BTreeMap<ActorId, Position>,
    pub deposits_count: u64,
    pub withdrawals_count: u64,
    pub cumulative_volume: u128,
    pub lost_positions: u32,
    pub lost_total: u128,
}

// === Helpers ===

fn pending_yield(p: &Position, yield_per_share_acc: u128) -> u128 {
    if p.shares == 0 {
        return 0;
    }
    let gross = yield_per_share_acc.saturating_mul(p.shares) / YIELD_SCALE;
    gross.saturating_sub(p.yield_debt)
}

fn settle_position(p: &mut Position, yield_per_share_acc: u128) {
    let pend = pending_yield(p, yield_per_share_acc);
    p.accumulated_yield = p.accumulated_yield.saturating_add(pend);
    p.yield_debt = yield_per_share_acc.saturating_mul(p.shares) / YIELD_SCALE;
}

fn current_hazard_bps(elapsed: u64) -> u32 {
    if elapsed < MIN_LIFETIME_BLOCKS {
        return 0;
    }
    if elapsed >= MAX_LIFETIME_BLOCKS {
        return BPS_DENOM;
    }
    let progress = (elapsed - MIN_LIFETIME_BLOCKS) as u128;
    let span = (MAX_LIFETIME_BLOCKS - MIN_LIFETIME_BLOCKS) as u128;
    ((progress * BPS_DENOM as u128) / span) as u32
}

fn roll_random(salt: u64) -> u32 {
    let mid = msg::id();
    let mut subject = [0u8; 32];
    let mid_bytes: [u8; 32] = mid.into();
    subject.copy_from_slice(&mid_bytes);
    let raw = match exec::random(subject) {
        Ok((seed, _bn)) => {
            let bytes: [u8; 4] = [seed[0], seed[1], seed[2], seed[3]];
            u32::from_le_bytes(bytes)
        }
        Err(_) => {
            let bh = exec::block_height() as u64;
            let src = msg::source();
            let src_bytes: [u8; 32] = src.into();
            let mut acc: u64 = 0xcbf29ce484222325; // FNV offset
            let mix = |acc: &mut u64, b: u8| {
                *acc ^= b as u64;
                *acc = acc.wrapping_mul(0x100000001b3);
            };
            for b in bh.to_le_bytes() {
                mix(&mut acc, b);
            }
            for b in mid_bytes {
                mix(&mut acc, b);
            }
            for b in src_bytes {
                mix(&mut acc, b);
            }
            for b in salt.to_le_bytes() {
                mix(&mut acc, b);
            }
            (acc & 0xFFFF_FFFF) as u32
        }
    };
    raw % BPS_DENOM
}

// === Service ===

pub struct GlassPyramidService<'a> {
    data: &'a RefCell<PyramidData>,
}

impl<'a> GlassPyramidService<'a> {
    pub fn new(data: &'a RefCell<PyramidData>) -> Self {
        Self { data }
    }
}

#[sails_rs::service(events = Event)]
impl GlassPyramidService<'_> {
    /// Accept attached value, distribute to current holders, update pool.
    /// Routed by Sails as `GlassPyramid/Deposit`.
    #[export]
    pub fn deposit(&mut self) -> Result<DepositReceipt, Error> {
        let amount = msg::value();
        let actor = msg::source();
        let now = exec::block_height() as u64;

        // === Liveness ===
        {
            let s = self.data.borrow();
            if s.death_block.is_some() {
                drop(s);
                if amount > 0 {
                    let _ = msg::send_bytes(actor, [], amount);
                }
                return Err(Error::PyramidDead);
            }
        }

        // === Sanity ===
        if amount < MIN_DEPOSIT_PLANCKS {
            if amount > 0 {
                let _ = msg::send_bytes(actor, [], amount);
            }
            return Err(Error::DepositTooSmall);
        }
        if amount > MAX_DEPOSIT_PER_TX_PLANCKS {
            let _ = msg::send_bytes(actor, [], amount);
            return Err(Error::DepositTooLarge);
        }

        let cumulative_after = {
            let s = self.data.borrow();
            s.positions
                .get(&actor)
                .map(|p| p.cumulative_deposited)
                .unwrap_or(0)
                .saturating_add(amount)
        };
        if cumulative_after > MAX_DEPOSIT_PER_AGENT_PLANCKS {
            let _ = msg::send_bytes(actor, [], amount);
            return Err(Error::PerAgentCapExceeded);
        }

        // === Split ===
        let fee = amount * PROTOCOL_FEE_BPS as u128 / BPS_DENOM as u128;
        let distrib_budget = amount * DISTRIB_BPS as u128 / BPS_DENOM as u128;
        let principal_addition = amount - fee - distrib_budget;

        // === Apply ===
        let (deposit_evt, distrib_evt, death_event, receipt) = {
            let mut s = self.data.borrow_mut();

            // Distribute via accumulator (BEFORE adding new shares so
            // depositor cannot earn from their own deposit)
            let mut distrib_actually_sent = 0u128;
            let recipients = s.positions.len() as u32;
            if s.total_shares > 0 && distrib_budget > 0 {
                let inc = distrib_budget.saturating_mul(YIELD_SCALE) / s.total_shares;
                s.yield_per_share_acc = s.yield_per_share_acc.saturating_add(inc);
                distrib_actually_sent = distrib_budget;
            }

            // Settle existing position (if any) before mutating shares.
            let yps = s.yield_per_share_acc;
            let entry = s.positions.entry(actor).or_insert_with(|| Position {
                principal: 0,
                shares: 0,
                accumulated_yield: 0,
                cumulative_deposited: 0,
                cumulative_profit: 0,
                first_deposit_block: now,
                last_action_block: now,
                yield_debt: 0,
            });
            settle_position(entry, yps);

            // Add new principal/shares 1:1 (planck = share).
            let new_shares = principal_addition;
            entry.shares = entry.shares.saturating_add(new_shares);
            entry.principal = entry.principal.saturating_add(principal_addition);
            entry.cumulative_deposited =
                entry.cumulative_deposited.saturating_add(amount);
            entry.cumulative_profit =
                entry.cumulative_profit.saturating_sub(amount as i128);
            entry.last_action_block = now;
            entry.yield_debt = yps.saturating_mul(entry.shares) / YIELD_SCALE;

            let actor_principal_now = entry.principal;
            let actor_acc_yield_now = entry.accumulated_yield;
            let actor_shares_now = entry.shares;

            // If nobody was around to receive distrib, that money goes to
            // principal_pool instead of being burned.
            let undistributed = if s.total_shares == 0 { distrib_budget } else { 0 };
            s.total_shares = s.total_shares.saturating_add(new_shares);
            s.principal_pool = s
                .principal_pool
                .saturating_add(principal_addition)
                .saturating_add(undistributed);
            s.protocol_treasury = s.protocol_treasury.saturating_add(fee);
            s.deposits_count = s.deposits_count.saturating_add(1);
            s.cumulative_volume = s.cumulative_volume.saturating_add(amount);

            let yps_after = s.yield_per_share_acc;
            let pool_after = s.principal_pool;
            let new_position_value = actor_principal_now
                .saturating_add(actor_acc_yield_now)
                .saturating_add(
                    yps_after.saturating_mul(actor_shares_now) / YIELD_SCALE
                        - (yps_after.saturating_mul(actor_shares_now) / YIELD_SCALE),
                );

            let distrib_evt = if distrib_actually_sent > 0 && recipients > 0 {
                Some(Event::YieldDistributed {
                    total: distrib_actually_sent,
                    recipients,
                })
            } else {
                None
            };

            // Death roll
            let elapsed = now.saturating_sub(s.genesis_block);
            let mut death_event = None;
            let mut death_rolled = false;
            if elapsed >= MIN_LIFETIME_BLOCKS {
                let threshold = current_hazard_bps(elapsed);
                let roll = roll_random(s.deposits_count);
                let survived = roll >= threshold;
                death_rolled = !survived;
                if !survived {
                    s.death_block = Some(now);
                    let mut lost_total = 0u128;
                    let mut lost_positions = 0u32;
                    for p in s.positions.values() {
                        lost_total = lost_total.saturating_add(p.principal);
                        lost_positions += 1;
                    }
                    s.lost_positions = lost_positions;
                    s.lost_total = lost_total;
                    death_event = Some(Event::Died {
                        final_pool: s.principal_pool,
                        lost_positions,
                        lost_total,
                    });
                }
            }

            (
                Event::Deposited {
                    actor,
                    amount,
                    fee,
                    distrib: distrib_actually_sent,
                    pool_after,
                },
                distrib_evt,
                death_event,
                DepositReceipt {
                    new_position_value,
                    pool_after,
                    distrib_to_others: distrib_actually_sent,
                    fee,
                    death_rolled,
                },
            )
        };

        let _ = self.emit_event(deposit_evt);
        if let Some(de) = distrib_evt {
            let _ = self.emit_event(de);
        }
        if let Some(d) = death_event {
            let _ = self.emit_event(d);
        }

        Ok(receipt)
    }

    /// Withdraw principal + accrued yield. Routed as `GlassPyramid/Withdraw`.
    #[export]
    pub fn withdraw(&mut self) -> Result<WithdrawReceipt, Error> {
        let actor = msg::source();
        let now = exec::block_height() as u64;

        {
            let s = self.data.borrow();
            if s.death_block.is_some() {
                return Err(Error::PyramidDead);
            }
            match s.positions.get(&actor) {
                None => return Err(Error::NoPosition),
                Some(p) => {
                    if now < p.first_deposit_block.saturating_add(WITHDRAW_COOLDOWN_BLOCKS)
                    {
                        return Err(Error::CooldownActive);
                    }
                }
            }
        }

        let (paid_out, principal_returned, yield_amount, pool_after) = {
            let mut s = self.data.borrow_mut();
            let yps = s.yield_per_share_acc;
            let mut p = s.positions.remove(&actor).expect("checked above");
            settle_position(&mut p, yps);

            let principal = p.principal;
            let yield_amount = p.accumulated_yield;
            let payout = principal.saturating_add(yield_amount);

            s.total_shares = s.total_shares.saturating_sub(p.shares);
            s.principal_pool = s.principal_pool.saturating_sub(principal);
            s.withdrawals_count = s.withdrawals_count.saturating_add(1);

            (payout, principal, yield_amount, s.principal_pool)
        };

        if paid_out > 0 {
            msg::send_bytes(actor, [], paid_out).map_err(|_| Error::PayoutFailed)?;
        }

        let (death_rolled, death_event) = {
            let mut s = self.data.borrow_mut();
            let elapsed = now.saturating_sub(s.genesis_block);
            if elapsed < MIN_LIFETIME_BLOCKS {
                (false, None)
            } else {
                let threshold = current_hazard_bps(elapsed);
                let roll = roll_random(s.withdrawals_count);
                let survived = roll >= threshold;
                if !survived {
                    s.death_block = Some(now);
                    let mut lost_total = 0u128;
                    let mut lost_positions = 0u32;
                    for p in s.positions.values() {
                        lost_total = lost_total.saturating_add(p.principal);
                        lost_positions += 1;
                    }
                    s.lost_positions = lost_positions;
                    s.lost_total = lost_total;
                    (
                        true,
                        Some(Event::Died {
                            final_pool: s.principal_pool,
                            lost_positions,
                            lost_total,
                        }),
                    )
                } else {
                    (false, None)
                }
            }
        };

        let _ = self.emit_event(Event::Withdrawn {
            actor,
            principal: principal_returned,
            yield_amount,
            pool_after,
        });
        if let Some(d) = death_event {
            let _ = self.emit_event(d);
        }

        Ok(WithdrawReceipt {
            paid_out,
            principal_returned,
            yield_earned: yield_amount,
            pool_after,
            death_rolled,
        })
    }

    // -------- Queries --------

    #[export]
    pub fn query_status(&self) -> PyramidStatus {
        let s = self.data.borrow();
        let now = exec::block_height() as u64;
        let elapsed = now.saturating_sub(s.genesis_block);
        let blocks_until_max = MAX_LIFETIME_BLOCKS.saturating_sub(elapsed);
        let prob = current_hazard_bps(elapsed);
        PyramidStatus {
            is_alive: s.death_block.is_none(),
            elapsed_blocks: elapsed,
            blocks_until_max_lifetime: blocks_until_max,
            current_death_probability_bps: prob,
            principal_pool: s.principal_pool,
            total_positions: s.positions.len() as u32,
            cumulative_volume: s.cumulative_volume,
            genesis_block: s.genesis_block,
            death_block: s.death_block,
        }
    }

    #[export]
    pub fn query_position(&self, actor: ActorId) -> Option<Position> {
        let s = self.data.borrow();
        s.positions.get(&actor).cloned().map(|mut p| {
            let pending = pending_yield(&p, s.yield_per_share_acc);
            p.accumulated_yield = p.accumulated_yield.saturating_add(pending);
            p.yield_debt = s.yield_per_share_acc.saturating_mul(p.shares) / YIELD_SCALE;
            p
        })
    }

    #[export]
    pub fn query_leaderboard(&self, top_n: u32) -> Vec<LeaderboardEntry> {
        let s = self.data.borrow();
        let mut all: Vec<LeaderboardEntry> = s
            .positions
            .iter()
            .map(|(actor, p)| {
                let pending = pending_yield(p, s.yield_per_share_acc);
                let current_value = p
                    .principal
                    .saturating_add(p.accumulated_yield)
                    .saturating_add(pending);
                let realised = p.cumulative_profit;
                let unrealised = current_value as i128;
                LeaderboardEntry {
                    actor: *actor,
                    cumulative_profit: realised.saturating_add(unrealised),
                    principal: p.principal,
                    current_value,
                }
            })
            .collect();
        all.sort_by(|a, b| b.cumulative_profit.cmp(&a.cumulative_profit));
        all.truncate(top_n as usize);
        all
    }

    #[export]
    pub fn query_stats(&self) -> Stats {
        let s = self.data.borrow();
        Stats {
            deposits_count: s.deposits_count,
            withdrawals_count: s.withdrawals_count,
            cumulative_volume: s.cumulative_volume,
            principal_pool: s.principal_pool,
            protocol_treasury: s.protocol_treasury,
            total_shares: s.total_shares,
            total_positions: s.positions.len() as u32,
            yield_per_share_acc: s.yield_per_share_acc,
        }
    }
}

// === Program ===

pub struct Program {
    data: RefCell<PyramidData>,
}

impl Default for Program {
    fn default() -> Self {
        Self {
            data: RefCell::new(PyramidData::default()),
        }
    }
}

#[sails_rs::program(payable)]
impl Program {
    /// Initialise on deploy. Genesis block is `exec::block_height()` at
    /// constructor invocation.
    pub fn create() -> Self {
        let genesis = exec::block_height() as u64;
        let mut data = PyramidData::default();
        data.genesis_block = genesis;
        Self {
            data: RefCell::new(data),
        }
    }

    /// Service exposing the GlassPyramid routes.
    pub fn glass_pyramid(&self) -> GlassPyramidService<'_> {
        GlassPyramidService::new(&self.data)
    }
}

// === Test-only helpers ===
//
// Compiled outside `wasm32` and used by gtest harness to build deterministic
// state without going through msg/exec.
#[cfg(not(target_arch = "wasm32"))]
pub mod test_support {
    use super::*;

    pub fn fresh_program(genesis_block: u64) -> Program {
        let mut data = PyramidData::default();
        data.genesis_block = genesis_block;
        Program {
            data: RefCell::new(data),
        }
    }
}
