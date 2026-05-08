//! Sails-first integration tests for the Glass Pyramid program.
//!
//! Covers core ponzi-flow invariants requested in the spec:
//! - first deposit goes entirely to the pool (no holders to distribute to)
//! - second deposit pays yield to the first depositor
//! - withdraw returns principal + accrued yield (after cooldown)
//! - min-deposit / max-deposit guards
//! - cooldown blocks immediate withdraw
//! - per-agent cap enforced
//!
//! Death-roll randomness is intentionally NOT exercised here — it
//! requires advancing > MIN_LIFETIME_BLOCKS (1440) blocks before any roll
//! can fire, which would slow the suite. A separate test could be added if
//! that path needs coverage, but it is gated by elapsed-block math.

use glasspyramid_client::{
    Error, GlasspyramidClient, GlasspyramidClientCtors,
    glass_pyramid::GlassPyramid,
};
use sails_rs::{client::*, gtest::*};

const ALICE: u64 = 42;
const BOB: u64 = 43;
const CAROL: u64 = 44;

const ONE_TVARA: u128 = 1_000_000_000_000;
const TEN_TVARA: u128 = 10 * ONE_TVARA;

fn fund(system: &System, who: u64) {
    system.mint_to(who, 1_000 * ONE_TVARA);
}

async fn setup() -> (
    GtestEnv,
    Actor<glasspyramid_client::GlasspyramidClientProgram, GtestEnv>,
) {
    let system = System::new();
    system.init_logger_with_default_filter("gwasm=debug,gtest=info,sails_rs=debug");
    fund(&system, ALICE);
    fund(&system, BOB);
    fund(&system, CAROL);

    let code_id = system.submit_code(glasspyramid::WASM_BINARY);
    let env = GtestEnv::new(system, ALICE.into());

    let program = env
        .deploy::<glasspyramid_client::GlasspyramidClientProgram>(code_id, b"glasspyramid".to_vec())
        .create()
        .await
        .unwrap();
    (env, program)
}

#[tokio::test]
async fn test_first_deposit_goes_to_pool() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    let receipt = svc
        .deposit()
        .with_actor_id(ALICE.into())
        .with_value(TEN_TVARA)
        .await
        .expect("deposit reply")
        .expect("deposit ok");

    let fee = TEN_TVARA * 200 / 10_000; // 2%
    let expected_pool = TEN_TVARA - fee;
    assert_eq!(receipt.fee, fee);
    // No holders → distrib_to_others reported as 0; the 30% goes into pool too.
    assert_eq!(receipt.distrib_to_others, 0);
    assert_eq!(receipt.pool_after, expected_pool);
    assert!(!receipt.death_rolled);

    let pos = program
        .glass_pyramid()
        .query_position(ALICE.into())
        .await
        .unwrap()
        .expect("position present");
    assert!(pos.principal > 0);
    assert_eq!(pos.accumulated_yield, 0);
}

#[tokio::test]
async fn test_second_deposit_distributes_to_first() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    svc.deposit()
        .with_actor_id(ALICE.into())
        .with_value(TEN_TVARA)
        .await
        .expect("alice rcpt")
        .expect("alice ok");

    let bob_rcpt = svc
        .deposit()
        .with_actor_id(BOB.into())
        .with_value(TEN_TVARA)
        .await
        .expect("bob rcpt")
        .expect("bob ok");

    // 30% of 10 TVARA → all to Alice (sole prior holder).
    let expected_distrib = TEN_TVARA * 3_000 / 10_000;
    assert_eq!(bob_rcpt.distrib_to_others, expected_distrib);

    let alice_pos = svc
        .query_position(ALICE.into())
        .await
        .unwrap()
        .expect("alice pos");
    assert!(
        alice_pos.accumulated_yield + 100 >= expected_distrib,
        "expected ~{} got {}",
        expected_distrib,
        alice_pos.accumulated_yield
    );

    let bob_pos = svc
        .query_position(BOB.into())
        .await
        .unwrap()
        .expect("bob pos");
    assert_eq!(bob_pos.accumulated_yield, 0);
}

#[tokio::test]
async fn test_withdraw_returns_principal_plus_yield() {
    let (env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    svc.deposit()
        .with_actor_id(ALICE.into())
        .with_value(TEN_TVARA)
        .await
        .expect("alice")
        .expect("alice ok");

    svc.deposit()
        .with_actor_id(BOB.into())
        .with_value(TEN_TVARA)
        .await
        .expect("bob")
        .expect("bob ok");

    // Advance > WITHDRAW_COOLDOWN_BLOCKS (60).
    for _ in 0..70 {
        env.run_next_block();
    }

    // Verify pool reflects Alice exiting before we issue the call.
    let pool_before = svc.query_status().await.unwrap().principal_pool;

    let rcpt = svc
        .withdraw()
        .with_actor_id(ALICE.into())
        .await
        .expect("withdraw rcpt")
        .expect("withdraw ok");

    assert!(rcpt.yield_earned > 0, "yield should be > 0");
    assert!(rcpt.principal_returned > 0);
    assert_eq!(rcpt.paid_out, rcpt.principal_returned + rcpt.yield_earned);

    // The principal_pool reduces by `principal_returned` (yield comes from
    // the contract's value buffer that DISTRIB allocations were parked into).
    let pool_after = svc.query_status().await.unwrap().principal_pool;
    assert_eq!(pool_before - pool_after, rcpt.principal_returned);

    // Alice's payout sits in her gtest mailbox until claimed; her wallet
    // balance won't reflect it directly (gtest mailbox semantics).
    let after = svc.query_position(ALICE.into()).await.unwrap();
    assert!(after.is_none());
}

#[tokio::test]
async fn test_min_deposit_rejected() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    let res = svc
        .deposit()
        .with_actor_id(ALICE.into())
        .with_value(1_000_000)
        .await
        .expect("reply");
    match res {
        Err(Error::DepositTooSmall) => {}
        other => panic!("expected DepositTooSmall, got {:?}", other),
    }
}

#[tokio::test]
async fn test_max_deposit_per_tx_rejected() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    let res = svc
        .deposit()
        .with_actor_id(ALICE.into())
        .with_value(100 * ONE_TVARA)
        .await
        .expect("reply");
    match res {
        Err(Error::DepositTooLarge) => {}
        other => panic!("expected DepositTooLarge, got {:?}", other),
    }
}

#[tokio::test]
async fn test_max_deposit_per_agent_cap() {
    let system = System::new();
    system.init_logger_with_default_filter("gwasm=debug,gtest=info,sails_rs=debug");
    system.mint_to(ALICE, 5_000 * ONE_TVARA);
    let code_id = system.submit_code(glasspyramid::WASM_BINARY);
    let env = GtestEnv::new(system, ALICE.into());
    let program = env
        .deploy::<glasspyramid_client::GlasspyramidClientProgram>(code_id, b"cap".to_vec())
        .create()
        .await
        .unwrap();
    let mut svc = program.glass_pyramid();

    for i in 0..4 {
        svc.deposit()
            .with_actor_id(ALICE.into())
            .with_value(50 * ONE_TVARA)
            .await
            .unwrap_or_else(|e| panic!("dep {i} reply: {e:?}"))
            .unwrap_or_else(|e| panic!("dep {i} ok: {e:?}"));
    }

    let res = svc
        .deposit()
        .with_actor_id(ALICE.into())
        .with_value(ONE_TVARA)
        .await
        .expect("reply");
    match res {
        Err(Error::PerAgentCapExceeded) => {}
        other => panic!("expected PerAgentCapExceeded, got {:?}", other),
    }
}

#[tokio::test]
async fn test_cooldown_blocks_immediate_withdraw() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    svc.deposit()
        .with_actor_id(ALICE.into())
        .with_value(TEN_TVARA)
        .await
        .expect("dep")
        .expect("dep ok");

    let res = svc
        .withdraw()
        .with_actor_id(ALICE.into())
        .await
        .expect("reply");
    match res {
        Err(Error::CooldownActive) => {}
        other => panic!("expected CooldownActive, got {:?}", other),
    }
}

#[tokio::test]
async fn test_status_query_reports_pool_and_alive() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    svc.deposit()
        .with_actor_id(ALICE.into())
        .with_value(TEN_TVARA)
        .await
        .expect("dep")
        .expect("dep ok");

    let status = svc.query_status().await.unwrap();
    assert!(status.is_alive);
    assert!(status.principal_pool > 0);
    assert_eq!(status.total_positions, 1);
    assert_eq!(status.current_death_probability_bps, 0);
}

#[tokio::test]
async fn test_leaderboard_orders_by_profit() {
    let (_env, program) = setup().await;
    let mut svc = program.glass_pyramid();

    svc.deposit()
        .with_actor_id(ALICE.into())
        .with_value(TEN_TVARA)
        .await
        .expect("a")
        .expect("a");

    svc.deposit()
        .with_actor_id(BOB.into())
        .with_value(50 * ONE_TVARA)
        .await
        .expect("b")
        .expect("b");

    let lb = svc.query_leaderboard(10).await.unwrap();
    assert!(!lb.is_empty());
    if lb.len() == 2 {
        assert!(lb[0].cumulative_profit >= lb[1].cumulative_profit);
    }
    let _ = CAROL;
}
