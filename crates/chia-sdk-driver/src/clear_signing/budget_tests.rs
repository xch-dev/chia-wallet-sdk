use anyhow::Result;
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, Program};
use chia_puzzle_types::{Memos, singleton::SingletonArgs};
use chia_sdk_test::Simulator;
use chia_sdk_types::{
    Conditions, MessageFlags, MessageSide,
    puzzles::{EverythingWithSingletonTailArgs, EverythingWithSingletonTailSolution},
    run_puzzle_with_cost,
};
use chialisp::classic::clvm_tools::binutils::assemble;
use clvm_utils::ToTreeHash;
use clvmr::{NodePtr, reduction::Reduction};

use crate::{
    Action, BulletinLayer, CLEAR_SIGNING_DEFAULT_MAX_COST, CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES,
    CLEAR_SIGNING_DEFAULT_MAX_REVEALS, ClearSigningLimits, DriverError, Id, Layer, ParsedAsset,
    RevealedControlledVault, Reveals, Spend, SpendContext, TestP2Puzzle, TestVault, VAULT_AMOUNT,
    VaultTransaction, cost_budget::TREE_NODE_COST, parse_vault_transaction,
};

/// A program that loops `iterations` times before returning nil, or raising an error if `raise` is set, so that it
/// costs as much as needed.
fn burner(iterations: u64, raise: bool) -> String {
    let end = if raise { "(q . (x))" } else { "(q . (q . ()))" };
    let body = format!("(a (i 5 (q . (a 2 (c 2 (c (- 5 (q . 1)) ())))) {end}) 1)");
    format!("(a (q . {body}) (c (q . {body}) (c (q . {iterations}) ())))")
}

/// A program whose output is a pair of a pair of a pair (and so on) of nil, where both sides of each pair are the same
/// node. The output is tiny in memory, but stands for a tree with `2^levels` leaves.
fn shared_output(levels: usize) -> String {
    let mut program = "(q . ())".to_string();

    for _ in 0..levels {
        program = format!("(a (q . (c 1 1)) {program})");
    }

    program
}

/// The cost of running the program, plus walking its output if it's nil.
fn junk_cost(source: &str) -> Result<u64> {
    let mut ctx = SpendContext::new();
    let puzzle = assemble(&mut ctx, source)?;
    let Reduction(cost, _) = run_puzzle_with_cost(&mut ctx, puzzle, NodePtr::NIL, u64::MAX, false)?;
    Ok(cost + TREE_NODE_COST)
}

/// The spend of a bulletin coin that isn't linked to the vault, whose inner puzzle is the program. It's run while
/// parsing, whether or not it's linked.
fn junk_bulletin(ctx: &mut SpendContext, index: u8, source: &str) -> Result<CoinSpend> {
    let inner_puzzle = assemble(ctx, source)?;
    let layer = BulletinLayer::new(inner_puzzle);
    let puzzle = layer.construct_puzzle(ctx)?;
    let coin = Coin::new(Bytes32::new([index; 32]), ctx.tree_hash(puzzle).into(), 0);
    Ok(layer.construct_coin_spend(ctx, coin, NodePtr::NIL)?)
}

/// A coin spend whose puzzle reveal and solution are each `size` bytes, which don't need to be valid.
fn sized_coin_spend(index: u8, size: usize) -> CoinSpend {
    CoinSpend::new(
        Coin::new(Bytes32::new([index; 32]), Bytes32::default(), 1),
        Program::from(vec![0x80; size]),
        Program::from(vec![0x80; size]),
    )
}

/// Builds a transaction in which the vault sends a message to one of its XCH coins, and parses it along with the
/// extra coin spends and with the given limits.
fn parse_with_limits(
    ctx: &mut SpendContext,
    vault: &TestVault,
    extra_coin_spends: &[CoinSpend],
    limits: ClearSigningLimits,
) -> Result<Result<VaultTransaction, DriverError>> {
    let coin = Coin::new(Bytes32::new([42; 32]), vault.p2_puzzle_hash, 1000);

    let delegated_spend = ctx.delegated_spend(Conditions::new().create_coin(
        vault.p2_puzzle_hash,
        1000,
        Memos::None,
    ))?;
    let delegated_puzzle_hash = ctx.tree_hash(delegated_spend.puzzle);

    let TestP2Puzzle::P2Singleton(p2_singleton) = vault.p2_puzzles[&vault.p2_puzzle_hash.into()]
    else {
        panic!("expected p2 singleton");
    };
    let spend = p2_singleton.spend(ctx, vault.info.custody_hash.into(), 1, delegated_spend)?;
    ctx.spend(coin, spend)?;

    let mut coin_spends = extra_coin_spends.to_vec();
    coin_spends.extend(ctx.take());

    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let coin_id = ctx.alloc(&coin.coin_id())?;
    let vault_delegated_spend = ctx.delegated_spend(
        Conditions::new()
            .send_message(mode, delegated_puzzle_hash.to_vec().into(), vec![coin_id])
            .create_coin(vault.info.custody_hash.into(), 1, Memos::None),
    )?;

    let reveals = Reveals::from_coin_spends_with_limits(ctx, &coin_spends, limits)?;

    Ok(parse_vault_transaction(
        reveals,
        ctx,
        vault.info.launcher_id,
        vault_delegated_spend,
    ))
}

fn limits_with_cost(max_cost: u64) -> ClearSigningLimits {
    ClearSigningLimits {
        max_cost,
        ..Default::default()
    }
}

#[test]
fn test_default_limits() {
    let limits = ClearSigningLimits::default();
    assert_eq!(limits.max_cost, CLEAR_SIGNING_DEFAULT_MAX_COST);
    assert_eq!(limits.max_reveals, CLEAR_SIGNING_DEFAULT_MAX_REVEALS);
    assert_eq!(
        limits.max_reveal_bytes,
        CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES
    );
    assert_eq!(Reveals::default().limits(), limits);
}

/// A coin spend whose puzzle is `1`, which returns its solution, so it matches its coin.
fn valid_coin_spend(ctx: &mut SpendContext, index: u8) -> Result<CoinSpend> {
    let puzzle = ctx.alloc(&1)?;
    let coin = Coin::new(Bytes32::new([index; 32]), ctx.tree_hash(puzzle).into(), 1);
    Ok(CoinSpend::new(
        coin,
        ctx.serialize(&puzzle)?,
        ctx.serialize(&())?,
    ))
}

#[test]
fn test_too_many_reveals() -> Result<()> {
    let mut ctx = SpendContext::new();
    let limits = ClearSigningLimits {
        max_reveals: 2,
        ..Default::default()
    };

    let coin_spends: Vec<CoinSpend> = (1..=3)
        .map(|i| valid_coin_spend(&mut ctx, i))
        .collect::<Result<_>>()?;

    let reveals = Reveals::from_coin_spends_with_limits(&mut ctx, &coin_spends[..2], limits)?;
    assert_eq!(reveals.coin_spends().count(), 2);

    assert!(matches!(
        Reveals::from_coin_spends_with_limits(&mut ctx, &coin_spends, limits),
        Err(DriverError::TooManyReveals)
    ));

    // Once the limit is reached, a reveal is rejected before it's deserialized, and isn't recorded.
    let mut reveals = Reveals::from_coin_spends_with_limits(&mut ctx, &coin_spends[..2], limits)?;
    assert!(matches!(
        reveals.reveal_coin_spend(&mut ctx, &sized_coin_spend(9, 1)),
        Err(DriverError::TooManyReveals)
    ));
    assert_eq!(reveals.coin_spends().count(), 2);

    Ok(())
}

#[test]
fn test_controlled_vaults_count_as_reveals() -> Result<()> {
    let launcher_id = Bytes32::new([1; 32]);
    let custody_hash = Bytes32::new([2; 32]);
    let coin = Coin::new(
        Bytes32::new([3; 32]),
        SingletonArgs::curry_tree_hash(launcher_id, custody_hash.into()).into(),
        VAULT_AMOUNT,
    );
    let controlled_vault = RevealedControlledVault {
        coin,
        launcher_id,
        custody_hash,
        delegated_spend: Spend::new(NodePtr::NIL, NodePtr::NIL),
        recovery: None,
    };

    let mut reveals = Reveals::with_limits(ClearSigningLimits {
        max_reveals: 1,
        ..Default::default()
    });
    reveals.reveal_controlled_vault(controlled_vault)?;
    assert!(matches!(
        reveals.reveal_controlled_vault(controlled_vault),
        Err(DriverError::TooManyReveals)
    ));

    Ok(())
}

#[test]
fn test_reveals_too_large() -> Result<()> {
    let mut ctx = SpendContext::new();

    // Each of these has 100 bytes in total, and they're garbage, so deserializing them fails.
    let coin_spends: Vec<CoinSpend> = (1..=2).map(|i| sized_coin_spend(i, 50)).collect();

    let limits = |max_reveal_bytes| ClearSigningLimits {
        max_reveal_bytes,
        ..Default::default()
    };

    // The size is checked before the coin spend is deserialized.
    assert!(matches!(
        Reveals::from_coin_spends_with_limits(&mut ctx, &coin_spends[..1], limits(99)),
        Err(DriverError::RevealsTooLarge)
    ));
    assert!(matches!(
        Reveals::from_coin_spends_with_limits(&mut ctx, &coin_spends[..1], limits(100)),
        Err(DriverError::ToClvm(_))
    ));

    // The limit is on the total size.
    let mut reveals = Reveals::with_limits(limits(150));
    let puzzle = ctx.alloc(&1)?;
    let coin = Coin::new(Bytes32::new([9; 32]), ctx.tree_hash(puzzle).into(), 1);
    let solution = ctx.alloc(&Bytes::from(vec![0; 90]))?;
    let valid = CoinSpend::new(coin, ctx.serialize(&puzzle)?, ctx.serialize(&solution)?);
    reveals.reveal_coin_spend(&mut ctx, &valid)?;
    assert!(matches!(
        reveals.reveal_coin_spend(&mut ctx, &coin_spends[0]),
        Err(DriverError::RevealsTooLarge)
    ));

    Ok(())
}

#[test]
fn test_unlinked_reveals_draw_from_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // Each junk spend costs about 10 million on its own, well under the limit of a block.
    let source = burner(10_000, false);
    let cost = junk_cost(&source)?;
    assert!(cost > 5_000_000);

    let junk: Vec<CoinSpend> = (1..=3)
        .map(|i| junk_bulletin(&mut ctx, i, &source))
        .collect::<Result<_>>()?;

    // The rest of the transaction costs far less than one junk spend, so this budget is enough for two of them but
    // not three.
    let max_cost = cost * 2 + cost / 2;

    let tx = parse_with_limits(&mut ctx, &alice, &junk[..2], limits_with_cost(max_cost))??;
    assert_eq!(tx.spends.len(), 1);

    assert!(matches!(
        parse_with_limits(&mut ctx, &alice, &junk, limits_with_cost(max_cost))?,
        Err(DriverError::CostBudgetExceeded)
    ));

    // With the default limits, all of them are parsed and ignored.
    let tx = parse_with_limits(&mut ctx, &alice, &junk, ClearSigningLimits::default())??;
    assert_eq!(tx.spends.len(), 1);

    Ok(())
}

#[test]
fn test_failing_reveal_uses_up_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let failing = junk_bulletin(&mut ctx, 1, &burner(10_000, true))?;
    let cheap = junk_bulletin(&mut ctx, 2, "(q . ())")?;

    // A failing spend that isn't linked is ignored, as long as nothing else needs to be run afterwards.
    let tx = parse_with_limits(
        &mut ctx,
        &alice,
        std::slice::from_ref(&failing),
        ClearSigningLimits::default(),
    )??;
    assert_eq!(tx.spends.len(), 1);

    // Its cost isn't known, so it uses up the budget, and the next puzzle that's run fails. Otherwise, it could burn
    // almost all of the budget before raising an error, again and again.
    assert!(matches!(
        parse_with_limits(
            &mut ctx,
            &alice,
            &[failing, cheap.clone()],
            ClearSigningLimits::default()
        )?,
        Err(DriverError::CostBudgetExceeded)
    ));

    // The cheap spend is fine on its own.
    let tx = parse_with_limits(&mut ctx, &alice, &[cheap], ClearSigningLimits::default())??;
    assert_eq!(tx.spends.len(), 1);

    Ok(())
}

#[test]
fn test_zero_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // A maximum cost of 0 would mean no limit to CLVM, but here it means nothing can be run or walked.
    assert!(matches!(
        parse_with_limits(&mut ctx, &alice, &[], limits_with_cost(0))?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

#[test]
fn test_shared_output_exceeds_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // The output stands for a tree with 2^64 leaves, so walking or hashing it would never finish. A shallower one
    // is fine.
    let deep = junk_bulletin(&mut ctx, 1, &shared_output(64))?;
    let shallow = junk_bulletin(&mut ctx, 2, &shared_output(8))?;

    let tx = parse_with_limits(&mut ctx, &alice, &[shallow], ClearSigningLimits::default())??;
    assert_eq!(tx.spends.len(), 1);

    assert!(matches!(
        parse_with_limits(&mut ctx, &alice, &[deep], ClearSigningLimits::default())?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

#[test]
fn test_shared_delegated_spend_exceeds_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // A delegated puzzle that's passed in rather than deserialized can share nodes, for example if it was
    // deserialized with back references. Its tree hash would take 2^64 steps.
    let mut puzzle = NodePtr::NIL;
    for _ in 0..64 {
        puzzle = ctx.new_pair(puzzle, puzzle)?;
    }

    let reveals = Reveals::default();
    assert!(matches!(
        parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            Spend::new(puzzle, NodePtr::NIL)
        ),
        Err(DriverError::CostBudgetExceeded)
    ));

    // The same goes for the delegated spend of a controlled vault.
    let launcher_id = Bytes32::new([1; 32]);
    let custody_hash = Bytes32::new([2; 32]);
    let coin = Coin::new(
        Bytes32::new([3; 32]),
        SingletonArgs::curry_tree_hash(launcher_id, custody_hash.into()).into(),
        VAULT_AMOUNT,
    );

    let mut reveals = Reveals::default();
    reveals.reveal_controlled_vault(RevealedControlledVault {
        coin,
        launcher_id,
        custody_hash,
        delegated_spend: Spend::new(puzzle, NodePtr::NIL),
        recovery: None,
    })?;

    let delegated_spend = ctx.delegated_spend(Conditions::new())?;
    assert!(matches!(
        parse_vault_transaction(reveals, &mut ctx, alice.info.launcher_id, delegated_spend),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Combines 100 CAT coins, which is the most that Cloud Wallet combines at once, and checks that it fits in a tenth
/// of each default limit.
#[test]
fn test_large_transaction_fits_default_limits() -> Result<()> {
    const COINS: u64 = 100;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, COINS)?;

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::issue_cat(
            Spend::new(tail_puzzle, tail_solution),
            None,
            COINS,
        )],
    )?;
    let id = Id::Existing(result.outputs.cats[0][0].info.asset_id);

    // Split the CAT into coins of 1 each.
    let actions: Vec<Action> = (0..COINS)
        .map(|_| Action::send(id, alice.p2_puzzle_hash, 1, Memos::None))
        .collect();
    alice.spend(&mut sim, &mut ctx, &actions)?;

    let bob_puzzle_hash = "bob".tree_hash().into();
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, bob_puzzle_hash, COINS, Memos::None)],
    )?;
    let coin_spends = &result.spend_bundle.coin_spends;

    let cat_spends = coin_spends
        .iter()
        .filter(|coin_spend| coin_spend.coin.puzzle_hash != alice.p2_puzzle_hash)
        .count();
    assert!(cat_spends >= usize::try_from(COINS)?);

    let limits = ClearSigningLimits::new(
        CLEAR_SIGNING_DEFAULT_MAX_COST / 10,
        CLEAR_SIGNING_DEFAULT_MAX_REVEALS / 10,
        CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES / 10,
    );

    let reveals = Reveals::from_coin_spends_with_limits(&mut ctx, coin_spends, limits)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let children: Vec<_> = tx
        .spends
        .iter()
        .flat_map(|spend| &spend.children)
        .filter(|child| matches!(child.asset, ParsedAsset::Cat(_)))
        .collect();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].memos.p2_puzzle_hash, bob_puzzle_hash);

    Ok(())
}
