use std::sync::Arc;

use anyhow::Result;
use chia_consensus::opcodes::AGG_SIG_COST;
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, Program};
use chia_puzzle_types::{
    Memos,
    nft::NftMetadata,
    offer::{NotarizedPayment, SettlementPaymentsSolution},
    singleton::SingletonArgs,
};
use chia_puzzles::{
    NFT_METADATA_UPDATER_DEFAULT_HASH, SETTLEMENT_PAYMENT_HASH, SINGLETON_LAUNCHER_HASH,
};
use chia_sdk_test::Simulator;
use chia_sdk_types::{
    Conditions, MessageFlags, MessageSide,
    conditions::CreateCoin,
    puzzles::{
        EverythingWithSingletonTailArgs, EverythingWithSingletonTailSolution, SettlementPayment,
    },
    run_puzzle_with_cost,
};
use chialisp::classic::clvm_tools::binutils::{assemble, disassemble};
use clvm_traits::{clvm_list, clvm_quote};
use clvm_utils::ToTreeHash;
use clvmr::{NodePtr, reduction::Reduction};

use super::children::{CHILD_COST, charge_and_parse_memos};
use crate::{
    Action, BagAsset, BagFormat, BagPayment, BulletinLayer, CLEAR_SIGNING_DEFAULT_MAX_COST,
    CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES, CLEAR_SIGNING_DEFAULT_MAX_REVEALS, ClawbackV2,
    ClearSigningLimits, CostBudget, DriverError, HashedPtr, Id, Layer, NftInfo,
    P2ConditionsOrSingleton, P2ConditionsOrSingletonVersion, ParsedAsset, Puzzle,
    RevealedControlledVault, Reveals, STEP_COST, SecureTheBag, Spend, SpendContext, TestP2Puzzle,
    TestVault, TransferType, VAULT_AMOUNT, VaultTransaction, parse_children, parse_spend,
    parse_vault_transaction,
};
use crate::{Cat, CatInfo, CatSpend, Nft, SingletonInfo};
use chia_puzzle_types::{LineageProof, Proof};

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
    Ok(cost + STEP_COST)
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
    let conditions = Conditions::new().create_coin(vault.p2_puzzle_hash, 1000, Memos::None);
    parse_with_conditions(ctx, vault, conditions, extra_coin_spends, limits)
}

/// The coin of the vault that [`parse_with_conditions`] spends.
fn linked_coin(vault: &TestVault) -> Coin {
    Coin::new(Bytes32::new([42; 32]), vault.p2_puzzle_hash, 1000)
}

/// Like [`parse_with_limits`], with the conditions that the vault's coin outputs.
fn parse_with_conditions(
    ctx: &mut SpendContext,
    vault: &TestVault,
    conditions: Conditions,
    extra_coin_spends: &[CoinSpend],
    limits: ClearSigningLimits,
) -> Result<Result<VaultTransaction, DriverError>> {
    parse_with_reveals(ctx, vault, conditions, extra_coin_spends, limits, |_| {})
}

/// Like [`parse_with_conditions`], and calls `reveal` to reveal anything else before parsing.
fn parse_with_reveals(
    ctx: &mut SpendContext,
    vault: &TestVault,
    conditions: Conditions,
    extra_coin_spends: &[CoinSpend],
    limits: ClearSigningLimits,
    reveal: impl FnOnce(&mut Reveals),
) -> Result<Result<VaultTransaction, DriverError>> {
    let coin = linked_coin(vault);

    let delegated_spend = ctx.delegated_spend(conditions)?;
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

    let mut reveals = Reveals::from_coin_spends_with_limits(ctx, &coin_spends, limits)?;
    reveal(&mut reveals);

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

/// The smallest `max_cost` that the transaction parses with, which is how much of the budget parsing it uses.
fn cost_to_parse(
    mut parse: impl FnMut(ClearSigningLimits) -> Result<Result<VaultTransaction, DriverError>>,
) -> Result<u64> {
    let (mut low, mut high) = (1, CLEAR_SIGNING_DEFAULT_MAX_COST);
    parse(limits_with_cost(high))??;

    while low < high {
        let mid = low + (high - low) / 2;
        match parse(limits_with_cost(mid))? {
            Ok(_) => high = mid,
            Err(DriverError::CostBudgetExceeded) => low = mid + 1,
            Err(error) => return Err(error.into()),
        }
    }

    Ok(low)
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

    // Its cost isn't known, so it uses up the budget, and the parse fails at the next step that's charged. Otherwise,
    // it could burn almost all of the budget before raising an error, again and again. A transaction with a puzzle
    // that fails can't be valid on chain anyway. The error says why, since raising the budget wouldn't help.
    for coin_spends in [
        std::slice::from_ref(&failing),
        &[failing.clone(), cheap.clone()],
    ] {
        assert!(matches!(
            parse_with_limits(&mut ctx, &alice, coin_spends, ClearSigningLimits::default())?,
            Err(DriverError::FailedPuzzleUsedUpCostBudget)
        ));
    }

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
/// of the default cost and reveal count, and a fifth of the default reveal size (it reveals about 290 KB).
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
        CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES / 5,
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

/// Parses the revealed spend of the coin with [`parse_spend`] and [`parse_children`], and returns how much of the
/// budget parsing its children used.
fn children_cost(ctx: &mut SpendContext, reveals: &mut Reveals, coin_id: Bytes32) -> Result<u64> {
    let spend = *reveals.coin_spend(coin_id).expect("the spend is revealed");
    let parsed = parse_spend(reveals, ctx, &spend)?;
    let conditions = parsed
        .custody
        .as_ref()
        .expect("the spend has custody")
        .conditions()
        .to_vec();

    let before = reveals.budget_mut().remaining();
    parse_children(reveals, ctx, &parsed.asset, spend, &conditions)?;
    Ok(before - reveals.budget_mut().remaining())
}

/// The coin spend in the transaction whose coin has the puzzle hash of an asset, rather than of the vault.
fn asset_coin_id(vault: &TestVault, coin_spends: &[CoinSpend], amount: u64) -> Bytes32 {
    coin_spends
        .iter()
        .find(|coin_spend| {
            coin_spend.coin.puzzle_hash != vault.p2_puzzle_hash
                && coin_spend.coin.amount == amount
                && coin_spend.coin.parent_coin_info != Bytes32::default()
        })
        .expect("the asset is spent")
        .coin
        .coin_id()
}

#[test]
fn test_cat_children_draw_from_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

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
            1000,
        )],
    )?;
    let id = Id::Existing(result.outputs.cats[0][0].info.asset_id);

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            id,
            "bob".tree_hash().into(),
            1000,
            Memos::None,
        )],
    )?;
    let coin_spends = &result.spend_bundle.coin_spends;
    let coin_id = asset_coin_id(&alice, coin_spends, 1000);

    // Running the CAT's inner spend and walking its output are charged.
    let mut reveals = Reveals::from_coin_spends(&mut ctx, coin_spends)?;
    assert!(children_cost(&mut ctx, &mut reveals, coin_id)? > STEP_COST);

    // So a budget that's too small for it fails.
    let mut reveals =
        Reveals::from_coin_spends_with_limits(&mut ctx, coin_spends, limits_with_cost(1))?;
    assert!(matches!(
        children_cost(&mut ctx, &mut reveals, coin_id)
            .map_err(anyhow::Error::downcast::<DriverError>),
        Err(Ok(DriverError::CostBudgetExceeded))
    ));

    Ok(())
}

#[test]
fn test_nft_child_draws_from_budget() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    // A metadata updater that burns a known cost, then keeps the metadata and itself as the updater.
    let burn = burner(2_000, false);
    let updater = assemble(
        &mut ctx,
        &format!("(a (i {burn} (q . (x)) (q . (c (c 2 (c 5 ())) (q . (()))))) 1)"),
    )?;
    let updater_hash = ctx.tree_hash(updater);

    // Mints an NFT and spends its eve coin in the same transaction, and returns the coin spends and the eve coin.
    let mut mint =
        |ctx: &mut SpendContext, updates: Vec<Spend>| -> Result<(Vec<CoinSpend>, Bytes32)> {
            let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
            let result = alice.spend(
                &mut sim,
                ctx,
                &[
                    Action::mint_nft(metadata, updater_hash.into(), alice.p2_puzzle_hash, 300, 1),
                    Action::update_nft(Id::New(0), updates, None),
                ],
            )?;
            let coin_spends = result.spend_bundle.coin_spends;
            let eve = coin_spends
                .iter()
                .find(|coin_spend| {
                    coin_spend.coin.amount == 1
                        && coin_spend.coin.puzzle_hash != alice.p2_puzzle_hash
                        && coin_spend.coin.puzzle_hash != SINGLETON_LAUNCHER_HASH.into()
                })
                .expect("the eve coin is spent")
                .coin
                .coin_id();
            Ok((coin_spends, eve))
        };

    // Spending the NFT without updating its metadata only runs its p2 spend, which is charged.
    let (coin_spends, eve) = mint(&mut ctx, vec![])?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let plain_cost = children_cost(&mut ctx, &mut reveals, eve)?;
    assert!(plain_cost > STEP_COST);

    // Updating its metadata also runs the metadata updater, which is charged on top of that.
    let update = Spend::new(updater, NodePtr::NIL);
    let (coin_spends, eve) = mint(&mut ctx, vec![update])?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let update_cost = children_cost(&mut ctx, &mut reveals, eve)?;
    assert!(update_cost - plain_cost > junk_cost(&burn)?);

    let mut reveals =
        Reveals::from_coin_spends_with_limits(&mut ctx, &coin_spends, limits_with_cost(1))?;
    assert!(matches!(
        children_cost(&mut ctx, &mut reveals, eve).map_err(anyhow::Error::downcast::<DriverError>),
        Err(Ok(DriverError::CostBudgetExceeded))
    ));

    Ok(())
}

#[test]
fn test_settlement_payment_reveals_are_limited() -> Result<()> {
    let mut ctx = SpendContext::new();

    let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;
    let settlement_puzzle = Puzzle::parse(&ctx, settlement_puzzle);
    let solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![]))?;

    // Each one counts as a reveal.
    let mut reveals = Reveals::with_limits(ClearSigningLimits {
        max_reveals: 1,
        ..Default::default()
    });
    reveals.reveal_settlement_payment(&mut ctx, settlement_puzzle, solution)?;
    assert!(matches!(
        reveals.reveal_settlement_payment(&mut ctx, settlement_puzzle, solution),
        Err(DriverError::TooManyReveals)
    ));

    // The solution is passed in, so it can share nodes, and walking it is charged before it's parsed.
    let mut shared = NodePtr::NIL;
    for _ in 0..64 {
        shared = ctx.new_pair(shared, shared)?;
    }
    let mut reveals = Reveals::default();
    assert!(matches!(
        reveals.reveal_settlement_payment(&mut ctx, settlement_puzzle, shared),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

#[test]
fn test_revisiting_unasserted_coins_is_charged() -> Result<()> {
    const LINKS: u8 = 20;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let parent_coin_id = linked_coin(&alice).coin_id();

    // A chain of coins created by the vault's coin, each of which asserts the spend of the next. The vault's coin
    // asserts the first.
    let mut links: Vec<Coin> = Vec::new();
    let mut coin_spends = Vec::new();

    for index in (1..=LINKS).rev() {
        let conditions = match links.last() {
            Some(next) => Conditions::new().assert_concurrent_spend(next.coin_id()),
            None => Conditions::new(),
        };
        let puzzle = ctx.alloc(&clvm_quote!(conditions))?;
        let coin = Coin::new(
            parent_coin_id,
            ctx.tree_hash(puzzle).into(),
            u64::from(index),
        );
        coin_spends.push(CoinSpend::new(
            coin,
            ctx.serialize(&puzzle)?,
            Program::default(),
        ));
        links.push(coin);
    }

    links.reverse();

    // The links are created in an order that makes each round of the traversal verify only one of them, and every
    // round revisits every coin that isn't asserted yet.
    let order: Vec<&Coin> = links
        .iter()
        .step_by(2)
        .chain(links.iter().skip(1).step_by(2).rev())
        .collect();

    let conditions = |unasserted: u64| {
        let mut conditions = Conditions::new().assert_concurrent_spend(links[0].coin_id());

        for (index, coin) in order.iter().enumerate() {
            if index == order.len().div_ceil(2) {
                for amount in 0..unasserted {
                    conditions =
                        conditions.create_coin(Bytes32::new([7; 32]), 1000 + amount, Memos::None);
                }
            }
            conditions = conditions.create_coin(coin.puzzle_hash, coin.amount, Memos::None);
        }

        conditions
    };

    let tx = parse_with_conditions(
        &mut ctx,
        &alice,
        conditions(200),
        &coin_spends,
        ClearSigningLimits::default(),
    )??;
    assert_eq!(tx.spends.len(), usize::from(LINKS) + 1);

    // With many coins that are never asserted, each round costs more. Beyond parsing each of those coins once (as a
    // child, which also walks the condition that creates it), every round that revisits them is charged.
    let none = cost_to_parse(|limits| {
        parse_with_conditions(&mut ctx, &alice, conditions(0), &coin_spends, limits)
    })?;
    let many = cost_to_parse(|limits| {
        parse_with_conditions(&mut ctx, &alice, conditions(200), &coin_spends, limits)
    })?;
    #[cfg(not(feature = "clear-signing-core"))]
    assert!(many - none >= 200 * CHILD_COST + u64::from(LINKS / 2) * 200 * STEP_COST);
    // The graph charges each additional creation edge once, independent of the chain length.
    #[cfg(feature = "clear-signing-core")]
    assert!(many - none >= 200 * (CHILD_COST + STEP_COST));

    Ok(())
}

#[test]
fn test_requested_nft_payment_matching_is_charged() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // Settlement spends of the same NFT with different owners, each requesting its own payments. Every payment is
    // matched against every owner.
    let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;
    let mut coin_spends = Vec::new();

    for owner in 0..20u8 {
        let info = NftInfo::new(
            Bytes32::new([1; 32]),
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            Some(Bytes32::new([owner; 32])),
            Bytes32::default(),
            0,
            SETTLEMENT_PAYMENT_HASH.into(),
        );
        let puzzle = info
            .into_layers(settlement_puzzle)
            .construct_puzzle(&mut ctx)?;
        let payments = (0..10u8)
            .map(|index| NotarizedPayment::new(Bytes32::new([owner ^ index; 32]), vec![]))
            .collect();
        let solution = ctx.alloc(&SettlementPaymentsSolution::new(payments))?;

        coin_spends.push(CoinSpend::new(
            Coin::new(Bytes32::default(), ctx.tree_hash(puzzle).into(), 1),
            ctx.serialize(&puzzle)?,
            ctx.serialize(&solution)?,
        ));
    }

    // 20 owners and 200 payments, matched both for the transaction and for a linked offer, at 500 each.
    let matching = 2 * 20 * 200 * STEP_COST;

    let tx = parse_with_limits(
        &mut ctx,
        &alice,
        &coin_spends,
        ClearSigningLimits::default(),
    )??;
    assert_eq!(tx.spends.len(), 1);

    // Both passes are charged, so the budget for them alone isn't enough.
    assert!(matches!(
        parse_with_limits(&mut ctx, &alice, &coin_spends, limits_with_cost(matching))?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// A revealed settlement spend of the asset with the given number of notarized payments, each with no payments.
fn settlement_spend(ctx: &mut SpendContext, asset: u8, count: u32) -> Result<CoinSpend> {
    let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;

    let puzzle = match asset {
        0 => settlement_puzzle,
        1 => CatInfo::new(Bytes32::new([1; 32]), None, SETTLEMENT_PAYMENT_HASH.into())
            .construct_puzzle(ctx, settlement_puzzle)?,
        _ => NftInfo::new(
            Bytes32::new([1; 32]),
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            None,
            Bytes32::default(),
            0,
            SETTLEMENT_PAYMENT_HASH.into(),
        )
        .into_layers(settlement_puzzle)
        .construct_puzzle(ctx)?,
    };

    let payments = (0..count)
        .map(|index| {
            let mut nonce = [0; 32];
            nonce[..4].copy_from_slice(&index.to_be_bytes());
            NotarizedPayment::new(nonce.into(), vec![])
        })
        .collect();
    let solution = ctx.alloc(&SettlementPaymentsSolution::new(payments))?;

    Ok(CoinSpend::new(
        Coin::new(Bytes32::default(), ctx.tree_hash(puzzle).into(), 1),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&solution)?,
    ))
}

#[test]
fn test_requested_payments_are_charged() -> Result<()> {
    const COUNT: u32 = 1000;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // Each revealed notarized payment is hashed, along with a CAT's settlement puzzle, even if it isn't asserted. A
    // notarized payment with no payments is only 36 bytes, so the size of the reveals doesn't bound the work. An NFT's
    // payment is also matched against its one revealed owner.
    for (asset, steps_per_payment) in [(0, 1), (1, 1), (2, 2)] {
        let empty = settlement_spend(&mut ctx, asset, 0)?;
        let full = settlement_spend(&mut ctx, asset, COUNT)?;

        let empty_cost = cost_to_parse(|limits| {
            parse_with_limits(&mut ctx, &alice, std::slice::from_ref(&empty), limits)
        })?;
        let full_cost = cost_to_parse(|limits| {
            parse_with_limits(&mut ctx, &alice, std::slice::from_ref(&full), limits)
        })?;

        // The linked offer's pass is charged too, even though this transaction has no linked offer.
        assert_eq!(
            full_cost - empty_cost,
            2 * u64::from(COUNT) * steps_per_payment * STEP_COST,
            "asset {asset}"
        );
    }

    Ok(())
}

#[test]
fn test_bag_children_are_charged() -> Result<()> {
    const PAYMENTS: u8 = 50;
    const CHILDREN: u64 = 20;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let bag = Arc::new(SecureTheBag::build(
        BagFormat::legacy(),
        BagAsset::Xch,
        (0..PAYMENTS).map(|index| BagPayment::new(Bytes32::new([index; 32]), 1)),
    )?);

    // Every child with the bag's root hash gets its own copy of the bag's payments.
    let mut conditions = Conditions::new();
    for _ in 0..CHILDREN {
        conditions = conditions.create_coin(bag.root_hash(), bag.total_amount(), Memos::None);
    }

    let parse = |ctx: &mut SpendContext, limits, revealed: bool| {
        let bag = bag.clone();
        parse_with_reveals(ctx, &alice, conditions.clone(), &[], limits, |reveals| {
            if revealed {
                reveals.reveal_bag(bag);
            }
        })
    };

    let tx = parse(&mut ctx, ClearSigningLimits::default(), true)??;
    assert_eq!(tx.spends[0].children.len(), usize::try_from(CHILDREN)?);
    assert!(matches!(
        tx.spends[0].children[0].transfer_type,
        TransferType::SecureTheBag(_)
    ));

    let unrevealed = cost_to_parse(|limits| parse(&mut ctx, limits, false))?;
    let revealed = cost_to_parse(|limits| parse(&mut ctx, limits, true))?;
    assert!(revealed - unrevealed >= CHILDREN * u64::from(PAYMENTS) * STEP_COST);

    Ok(())
}

#[test]
fn test_push_through_scans_are_charged() -> Result<()> {
    const UNRELATED: u8 = 200;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // A chain of push-throughs, each of which creates a coin that asserts the next push-through. The vault asserts the
    // first push-through and every coin they create, so the traversal finds one push-through per round.
    let chain = |ctx: &mut SpendContext,
                 links: u8|
     -> Result<(Conditions, Vec<CoinSpend>, Vec<ClawbackV2>)> {
        let mut conditions = Conditions::new().assert_seconds_absolute(1000);
        let mut coin_spends = Vec::new();
        let mut clawbacks = Vec::new();
        let mut next: Option<Bytes32> = None;

        for index in (0..links).rev() {
            let child_conditions = match next {
                Some(next) => Conditions::new().assert_concurrent_spend(next),
                None => Conditions::new(),
            };
            let child_puzzle = ctx.alloc(&clvm_quote!(child_conditions))?;
            let child_puzzle_hash: Bytes32 = ctx.tree_hash(child_puzzle).into();

            let clawback = ClawbackV2::new(Bytes32::new([1; 32]), child_puzzle_hash, 1, 1, false);
            let coin = Coin::new(
                Bytes32::new([255 - index; 32]),
                clawback.tree_hash().into(),
                1,
            );
            clawback.push_through_coin_spend(ctx, coin)?;

            let child = Coin::new(coin.coin_id(), child_puzzle_hash, 1);
            coin_spends.extend(ctx.take());
            coin_spends.push(CoinSpend::new(
                child,
                ctx.serialize(&child_puzzle)?,
                Program::default(),
            ));

            conditions = conditions.assert_concurrent_spend(child.coin_id());
            clawbacks.push(clawback);
            next = Some(coin.coin_id());
        }

        conditions = conditions.assert_concurrent_spend(next.expect("the chain isn't empty"));
        Ok((conditions, coin_spends, clawbacks))
    };

    let unrelated = (1..=UNRELATED)
        .map(|index| valid_coin_spend(&mut ctx, index))
        .collect::<Result<Vec<_>>>()?;

    let cost = |ctx: &mut SpendContext, links: u8, unrelated: &[CoinSpend]| -> Result<u64> {
        let (conditions, mut coin_spends, clawbacks) = chain(ctx, links)?;
        coin_spends.extend_from_slice(unrelated);

        let tx = parse_with_reveals(
            ctx,
            &alice,
            conditions.clone(),
            &coin_spends,
            ClearSigningLimits::default(),
            |reveals| {
                for clawback in clawbacks.clone() {
                    reveals.reveal_clawback(clawback);
                }
            },
        )??;
        assert_eq!(tx.spends.len(), 1 + 2 * usize::from(links));

        cost_to_parse(|limits| {
            parse_with_reveals(
                ctx,
                &alice,
                conditions.clone(),
                &coin_spends,
                limits,
                |reveals| {
                    for clawback in clawbacks.clone() {
                        reveals.reveal_clawback(clawback);
                    }
                },
            )
        })
    };

    // Each round scans every revealed coin spend, so the cost of the unrelated reveals grows with the chain.
    let short = cost(&mut ctx, 1, &unrelated)? - cost(&mut ctx, 1, &[])?;
    let long = cost(&mut ctx, 10, &unrelated)? - cost(&mut ctx, 10, &[])?;
    #[cfg(not(feature = "clear-signing-core"))]
    assert!(long - short >= 9 * u64::from(UNRELATED) * STEP_COST);
    #[cfg(feature = "clear-signing-core")]
    {
        assert!(short >= u64::from(UNRELATED) * STEP_COST);
        assert_eq!(long, short);
    }

    Ok(())
}

#[test]
fn test_deeply_nested_clawbacks_dont_overflow_the_stack() -> Result<()> {
    const LEVELS: usize = 2_000;

    // A small stack, so that recursing once per level would overflow it.
    let handle = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| -> Result<()> {
            let mut ctx = SpendContext::new();

            // Each clawback's sender is the next clawback, and the spend goes down the sender path at every level.
            let mut spend = ctx.delegated_spend(Conditions::new())?;
            let mut sender_puzzle_hash = ctx.tree_hash(spend.puzzle).into();
            let mut clawbacks = Vec::new();

            for _ in 0..LEVELS {
                let clawback =
                    ClawbackV2::new(sender_puzzle_hash, Bytes32::new([1; 32]), 1000, 1, false);
                spend = clawback.sender_spend(&mut ctx, spend)?;
                sender_puzzle_hash = clawback.tree_hash().into();
                clawbacks.push(clawback);
            }

            let coin = Coin::new(Bytes32::new([1; 32]), sender_puzzle_hash, 1);
            let coin_spend = CoinSpend::new(
                coin,
                ctx.serialize(&spend.puzzle)?,
                ctx.serialize(&spend.solution)?,
            );

            let mut reveals = Reveals::from_coin_spends(&mut ctx, &[coin_spend])?;
            for clawback in clawbacks {
                reveals.reveal_clawback(clawback);
            }

            let revealed = *reveals
                .coin_spend(coin.coin_id())
                .expect("the spend is revealed");
            assert!(matches!(
                parse_spend(&mut reveals, &mut ctx, &revealed),
                Err(DriverError::NestedClawback)
            ));

            Ok(())
        })?;

    handle.join().expect("parsing doesn't overflow the stack")
}

#[test]
fn test_children_are_charged() -> Result<()> {
    const OUTPUTS: u64 = 100;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let conditions = |outputs: u64| {
        (0..outputs).fold(Conditions::new(), |conditions, index| {
            conditions.create_coin(Bytes32::new([7; 32]), index + 1, Memos::None)
        })
    };

    let none = cost_to_parse(|limits| {
        parse_with_conditions(&mut ctx, &alice, conditions(0), &[], limits)
    })?;
    let many = cost_to_parse(|limits| {
        parse_with_conditions(&mut ctx, &alice, conditions(OUTPUTS), &[], limits)
    })?;
    assert!(many - none >= OUTPUTS * CHILD_COST);

    Ok(())
}

#[test]
fn test_agg_sig_conditions_are_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // Parsing an AGG_SIG condition checks its public key, which takes far longer than walking it.
    let public_key = chia_bls::SecretKey::from_seed(&[1; 32]).public_key();
    let agg_sigs = (0..AGG_SIGS)
        .map(|_| {
            ctx.alloc(&clvm_list!(
                49,
                public_key,
                Bytes::from(b"message".to_vec())
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let agg_sigs = ctx.alloc(&agg_sigs)?;
    let puzzle = ctx.alloc(&clvm_quote!(agg_sigs))?;

    // In the puzzle of a revealed coin spend, which is parsed as a quoted list of conditions.
    let revealed = CoinSpend::new(
        Coin::new(Bytes32::new([9; 32]), ctx.tree_hash(puzzle).into(), 1),
        ctx.serialize(&puzzle)?,
        Program::default(),
    );

    // In the output of a bulletin's inner puzzle, which is run. It isn't a quoted list of conditions itself, so that
    // they're only parsed from the output.
    let source = format!("(a (q . {}) ())", disassemble(&ctx, puzzle, None));
    let output = junk_bulletin(&mut ctx, 10, &source)?;

    let none = cost_to_parse(|limits| parse_with_limits(&mut ctx, &alice, &[], limits))?;

    for coin_spend in [revealed, output] {
        let cost = cost_to_parse(|limits| {
            parse_with_limits(&mut ctx, &alice, std::slice::from_ref(&coin_spend), limits)
        })?;
        assert!(cost - none >= AGG_SIGS * AGG_SIG_COST);
    }

    Ok(())
}

#[test]
fn test_fixed_conditions_in_memos_are_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut ctx = SpendContext::new();

    // A child of a revealed p2 conditions or singleton puzzle, whose memos hold a list of AGG_SIG conditions that
    // would be parsed as its fixed conditions.
    let public_key = chia_bls::SecretKey::from_seed(&[1; 32]).public_key();
    let agg_sigs = (0..AGG_SIGS)
        .map(|_| {
            ctx.alloc(&clvm_list!(
                49,
                public_key,
                Bytes::from(b"message".to_vec())
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let agg_sigs = ctx.alloc(&agg_sigs)?;

    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        Bytes32::new([1; 32]),
        0,
        Bytes32::new([2; 32]),
        P2ConditionsOrSingletonVersion::Legacy,
    );
    let p2_puzzle_hash: Bytes32 = p2.tree_hash().into();
    let memos = ctx.memos(&clvm_list!(p2_puzzle_hash, agg_sigs))?;
    let create_coin = CreateCoin::new(p2_puzzle_hash, 1, memos);

    // Without the reveal, the memos aren't parsed as fixed conditions, so nothing is charged.
    let mut reveals = Reveals::default();
    let before = reveals.budget_mut().remaining();
    charge_and_parse_memos(&mut reveals, &ctx, create_coin, false)?;
    assert_eq!(reveals.budget_mut().remaining(), before);

    reveals.reveal_p2_conditions_or_singleton(p2);
    charge_and_parse_memos(&mut reveals, &ctx, create_coin, false)?;
    assert!(before - reveals.budget_mut().remaining() >= AGG_SIGS * AGG_SIG_COST);

    Ok(())
}

/// A list of `count` `AGG_SIG_UNSAFE` conditions, followed by the conditions given.
fn agg_sigs(ctx: &mut SpendContext, count: u64, rest: &Conditions) -> Result<NodePtr> {
    let public_key = chia_bls::SecretKey::from_seed(&[1; 32]).public_key();
    let mut list = ctx.alloc(rest)?;

    for _ in 0..count {
        let condition = ctx.alloc(&clvm_list!(
            49,
            public_key,
            Bytes::from(b"message".to_vec())
        ))?;
        list = ctx.new_pair(condition, list)?;
    }

    Ok(list)
}

/// How much of the budget a closure uses.
fn charged(f: impl FnOnce(&mut CostBudget) -> Result<()>) -> Result<u64> {
    let mut budget = CostBudget::new(u64::MAX);
    f(&mut budget)?;
    Ok(u64::MAX - budget.remaining())
}

#[test]
fn test_agg_sigs_in_asset_outputs_are_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut ctx = SpendContext::new();
    let lineage_proof = LineageProof {
        parent_parent_coin_info: Bytes32::new([5; 32]),
        parent_inner_puzzle_hash: Bytes32::new([6; 32]),
        parent_amount: 1,
    };

    // The output of a CAT's inner spend.
    let conditions = agg_sigs(
        &mut ctx,
        AGG_SIGS,
        &Conditions::new().create_coin(Bytes32::new([7; 32]), 1, Memos::None),
    )?;
    let p2 = ctx.alloc(&clvm_quote!(conditions))?;
    let info = CatInfo::new(Bytes32::new([3; 32]), None, ctx.tree_hash(p2).into());
    let cat = Cat::new(
        Coin::new(Bytes32::new([4; 32]), info.puzzle_hash().into(), 1),
        Some(lineage_proof),
        info,
    );
    Cat::spend_all(
        &mut ctx,
        &[CatSpend::new(cat, Spend::new(p2, NodePtr::NIL))],
    )?;
    let coin_spend = ctx.take().remove(0);
    let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
    let puzzle = Puzzle::parse(&ctx, puzzle);
    let solution = ctx.alloc(&coin_spend.solution)?;

    let cost = charged(|budget| {
        Cat::parse_children_with_budget(&mut ctx, coin_spend.coin, puzzle, solution, budget)?
            .expect("the CAT is parsed");
        Ok(())
    })?;
    assert!(cost >= AGG_SIGS * AGG_SIG_COST);

    // The output of an NFT's p2 spend.
    let conditions = agg_sigs(
        &mut ctx,
        AGG_SIGS,
        &Conditions::new().create_coin(Bytes32::new([7; 32]), 1, Memos::None),
    )?;
    let p2 = ctx.alloc(&clvm_quote!(conditions))?;
    let info = NftInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        None,
        Bytes32::default(),
        0,
        ctx.tree_hash(p2).into(),
    );
    let nft = Nft::new(
        Coin::new(Bytes32::new([4; 32]), info.puzzle_hash().into(), 1),
        Proof::Lineage(lineage_proof),
        info,
    );
    let _ = nft.spend(&mut ctx, Spend::new(p2, NodePtr::NIL))?;
    let coin_spend = ctx.take().remove(0);
    let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
    let puzzle = Puzzle::parse(&ctx, puzzle);
    let solution = ctx.alloc(&coin_spend.solution)?;

    let cost = charged(|budget| {
        let _ =
            Nft::parse_child_with_transfer(&mut ctx, coin_spend.coin, puzzle, solution, budget)?
                .expect("the NFT is parsed");
        Ok(())
    })?;
    assert!(cost >= AGG_SIGS * AGG_SIG_COST);

    Ok(())
}

#[test]
fn test_agg_sigs_in_delegated_puzzles_are_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut ctx = SpendContext::new();
    let conditions = agg_sigs(&mut ctx, AGG_SIGS, &Conditions::new())?;

    // A delegated puzzle, which is parsed as a quoted list of conditions.
    let delegated_puzzle = ctx.alloc(&clvm_quote!(conditions))?;
    let mut reveals = Reveals::default();
    let before = reveals.budget_mut().remaining();
    reveals.charge_delegated_puzzles(&ctx, delegated_puzzle)?;
    assert!(before - reveals.budget_mut().remaining() >= AGG_SIGS * AGG_SIG_COST);

    Ok(())
}

#[test]
fn test_agg_sigs_in_spends_and_children_are_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let public_key = chia_bls::SecretKey::from_seed(&[1; 32]).public_key();

    // In the delegated spend of the vault's p2 singleton coin.
    let with_agg_sigs = (0..AGG_SIGS).fold(Conditions::new(), |conditions, _| {
        conditions.agg_sig_unsafe(public_key, Bytes::from(b"message".to_vec()))
    });
    let none = cost_to_parse(|limits| {
        parse_with_conditions(&mut ctx, &alice, Conditions::new(), &[], limits)
    })?;
    let cost = cost_to_parse(|limits| {
        parse_with_conditions(&mut ctx, &alice, with_agg_sigs.clone(), &[], limits)
    })?;
    assert!(cost - none >= AGG_SIGS * AGG_SIG_COST);

    // In the memos of a child paid to a revealed p2 conditions or singleton puzzle, as its fixed conditions.
    let p2 = P2ConditionsOrSingleton::new(Bytes32::new([1; 32]), 0, Bytes32::new([2; 32]));
    let p2_puzzle_hash: Bytes32 = p2.tree_hash().into();
    let fixed = agg_sigs(&mut ctx, AGG_SIGS, &Conditions::new())?;
    let memos = ctx.memos(&clvm_list!(p2_puzzle_hash, fixed))?;
    let conditions = Conditions::new().create_coin(p2_puzzle_hash, 1, memos);

    let mut cost = |revealed: bool| {
        cost_to_parse(|limits| {
            parse_with_reveals(
                &mut ctx,
                &alice,
                conditions.clone(),
                &[],
                limits,
                |reveals| {
                    if revealed {
                        reveals.reveal_p2_conditions_or_singleton(p2);
                    }
                },
            )
        })
    };
    let unrevealed = cost(false)?;
    let revealed = cost(true)?;
    assert!(revealed - unrevealed >= AGG_SIGS * AGG_SIG_COST);

    Ok(())
}

#[test]
fn test_agg_sigs_in_cat_children_memos_are_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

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
            1000,
        )],
    )?;
    let id = Id::Existing(result.outputs.cats[0][0].info.asset_id);

    // A CAT child's memos are parsed with the inner puzzle hash, which is the one that's charged.
    let p2 = P2ConditionsOrSingleton::new(Bytes32::new([1; 32]), 0, Bytes32::new([2; 32]));
    let p2_puzzle_hash: Bytes32 = p2.tree_hash().into();
    let fixed = agg_sigs(&mut ctx, AGG_SIGS, &Conditions::new())?;
    let memos = ctx.memos(&clvm_list!(p2_puzzle_hash, fixed))?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, p2_puzzle_hash, 1000, memos)],
    )?;
    let coin_spends = &result.spend_bundle.coin_spends;
    let coin_id = asset_coin_id(&alice, coin_spends, 1000);

    let mut reveals = Reveals::from_coin_spends(&mut ctx, coin_spends)?;
    let unrevealed = children_cost(&mut ctx, &mut reveals, coin_id)?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(p2);
    let revealed = children_cost(&mut ctx, &mut reveals, coin_id)?;

    assert!(revealed - unrevealed >= AGG_SIGS * AGG_SIG_COST);

    Ok(())
}

#[test]
fn concurrent_spend_does_not_commit_to_a_solution() -> Result<()> {
    let mut ctx = SpendContext::new();
    let mut sim = Simulator::new();
    let vault = TestVault::mint(&mut sim, &mut ctx, 0)?;
    // Puzzle 1 returns its solution. Even a child with the right parent, amount and puzzle
    // can pay two entirely different destinations while satisfying the same assertion.
    let puzzle = ctx.alloc(&1)?;
    let hash = ctx.tree_hash(puzzle).into();
    let child = Coin::new(linked_coin(&vault).coin_id(), hash, 999);
    let conditions = Conditions::new()
        .create_coin(hash, 999, Memos::None)
        .assert_concurrent_spend(child.coin_id())
        .reserve_fee(1);
    let unrelated = valid_coin_spend(&mut ctx, 100)?;
    let spend = |ctx: &mut SpendContext, byte| -> Result<CoinSpend> {
        let payment = Conditions::new().create_coin(Bytes32::new([byte; 32]), 999, Memos::None);
        Ok(CoinSpend::new(
            child,
            ctx.serialize(&puzzle)?,
            ctx.serialize(&payment)?,
        ))
    };
    let a = spend(&mut ctx, 1)?;
    let b = spend(&mut ctx, 2)?;
    for extra in [
        vec![],
        vec![a.clone()],
        vec![b.clone()],
        vec![a.clone(), unrelated.clone()],
        vec![unrelated, a.clone()],
        vec![a.clone(), a],
    ] {
        let tx = parse_with_conditions(
            &mut ctx,
            &vault,
            conditions.clone(),
            &extra,
            ClearSigningLimits::default(),
        )??;
        assert_eq!(tx.reserved_fee, 1);
        assert_eq!(tx.spends.len(), 1);
        assert_eq!(tx.spends[0].children.len(), 1);
        assert_eq!(tx.spends[0].children[0].asset.coin(), child);
    }
    Ok(())
}

#[cfg(feature = "clear-signing-core")]
#[test]
fn conflicting_reveals_fail_in_either_order() -> Result<()> {
    let mut ctx = SpendContext::new();
    let first = valid_coin_spend(&mut ctx, 1)?;
    let mut second = first.clone();
    second.solution = ctx.serialize(&42)?;
    for spends in [[first.clone(), second.clone()], [second, first]] {
        assert!(matches!(
            Reveals::from_coin_spends(&mut ctx, &spends),
            Err(DriverError::Custom(_))
        ));
    }
    Ok(())
}

#[cfg(feature = "clear-signing-core")]
#[test]
fn unsupported_outgoing_message_only_blocks_a_linked_spend() -> Result<()> {
    let mut ctx = SpendContext::new();
    let mut sim = Simulator::new();
    let vault = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let target = ctx.alloc(&Bytes32::new([43; 32]))?;
    let conditions = Conditions::new().send_message(mode, Bytes::default(), vec![target]);
    let error = parse_with_conditions(
        &mut ctx,
        &vault,
        conditions.clone(),
        &[],
        ClearSigningLimits::default(),
    )?
    .unwrap_err();
    assert!(matches!(error, DriverError::Custom(s) if s.contains("SEND_MESSAGE")));

    let puzzle = ctx.alloc(&clvm_quote!(conditions))?;
    let coin = Coin::new(Bytes32::new([42; 32]), ctx.tree_hash(puzzle).into(), 10);
    let unrelated = CoinSpend::new(coin, ctx.serialize(&puzzle)?, ctx.serialize(&())?);
    let tx = parse_with_conditions(
        &mut ctx,
        &vault,
        Conditions::new(),
        &[unrelated],
        ClearSigningLimits::default(),
    )??;
    assert_eq!(tx.spends.len(), 1);
    Ok(())
}
