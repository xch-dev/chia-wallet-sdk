//! Checks that parsing has room for any spend that fits in a block, and that it's limited for spends that don't.

use std::{
    collections::HashSet,
    num::NonZeroU64,
    time::{Duration, Instant},
};

use chia_bls::{PublicKey, SecretKey, Signature};
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::{
    LineageProof, Memos, Proof,
    cat::CatArgs,
    did::DidSolution,
    nft::{NftMetadata, NftOwnershipLayerSolution, NftStateLayerSolution},
    offer::{NotarizedPayment, Payment},
    singleton::{SingletonArgs, SingletonSolution, SingletonStruct},
};
use chia_puzzles::{
    NFT_METADATA_UPDATER_DEFAULT_HASH, SETTLEMENT_PAYMENT_HASH, SINGLETON_TOP_LAYER_V1_1_HASH,
};
use chia_sdk_test::Simulator;
use chia_sdk_types::{
    Conditions, MerkleProof,
    conditions::{NewMetadataInfo, NewMetadataOutput, TradePrice, TransferNft},
    puzzles::{
        CatalogOtherPrecommitData, CatalogRefundActionSolution, DL_METADATA_UPDATER_PUZZLE_HASH,
        DelegationLayerArgs, DelegationLayerSolution, OptionContractSolution,
        P2MOfNDelegateDirectSolution, PuzzleAndSolution, PuzzleHashPuzzleAndSolution,
        RawActionLayerSolution, ReserveFinalizerSolution, RewardDistributorDlInfo,
        RewardDistributorInitiatePayoutWithoutApprovalActionArgs,
        RewardDistributorRefreshNftsFromDlActionSolution, RewardDistributorRefreshNftsTotals,
        RewardDistributorSlotNonce, RewardDistributorSyncActionArgs,
        RewardDistributorSyncActionSolution, SLOT32_MAX_VALUE, SLOT32_MIN_VALUE, SettlementPayment,
        SlotNeigborsInfo, StateSchedulerLayerArgs, XchandlesDataValue,
        XchandlesExpireActionSolution, XchandlesExtendActionSolution, XchandlesNewDataPuzzleHashes,
        XchandlesOtherPrecommitData, XchandlesPricingSolution, XchandlesRefundActionSolution,
        XchandlesRegisterActionSolution, XchandlesRestOfSlot,
    },
};
use clvm_traits::{ToClvm, clvm_list, clvm_quote, clvm_tuple};
use clvm_utils::ToTreeHash;
use rstest::rstest;

use crate::{
    ActionLayer, AssetInfo, Bulletin, BulletinLayer, Cat, CatAssetInfo, CatInfo, CatSpend,
    CatalogRefundAction, CatalogRegistry, CatalogRegistryConstants, CatalogRegistryInfo,
    CatalogRegistryState, Clawback, ConditionsLayer, Datastore, DatastoreMetadata, Did, DidLayer,
    HashedPtr, HintType, InnerSpend, Launcher, Layer, MOfNLayer, MedievalVault, MetadataSingleton,
    MetadataSingletonInfo, MetadataUpdate, MetadataWithRootHash, Nft, NftInfo, NftMint,
    NftStateLayer, Offer, OfferCoins, OptionContract, OptionInfo, OptionLauncher,
    OptionLauncherInfo, OptionType, OracleLayer, P2DelegatedConditionsLayer, P2ParentCoin,
    PartialOffer, PartialOfferAsset, PartialOfferBundle, PartialOfferInfo, Puzzle,
    RequestedPayments, Reserve, Reveals, RewardDistributor, RewardDistributorConstants,
    RewardDistributorInfo, RewardDistributorRefreshAction, RewardDistributorState,
    RewardDistributorType, RoyaltyInfo, SettlementLayer, SingletonAction, SingletonInfo,
    SingletonLayer, Slot, Spend, SpendContext, SpendWithConditions, StandardLayer,
    StateSchedulerLayer, StreamedAsset, UriKind, XchandlesActionLog, XchandlesConstants,
    XchandlesExpireAction, XchandlesExtendAction, XchandlesRefundAction, XchandlesRegisterAction,
    XchandlesRegistry, XchandlesRegistryInfo, XchandlesRegistryState, parse_delegated_spend,
    parse_inner_spend, spend_bundle_cost,
};

use super::*;

/// The settlement payments puzzle hash.
const SETTLEMENT: Bytes32 = Bytes32::new(SETTLEMENT_PAYMENT_HASH);

/// The coin, puzzle and solution of a spend, which are what most parsers take.
type ParentSpend = (Coin, Puzzle, NodePtr);

fn block_cost() -> u64 {
    MAINNET_CONSTANTS.max_block_cost_clvm
}

/// A budget like the one from [`CostBudget::for_runs`], with the given total cost.
fn budget(max_cost: u64) -> CostBudget {
    CostBudget {
        remaining: max_cost,
        ..CostBudget::for_runs(1)
    }
}

/// A puzzle that returns `output`, and costs a bit more than `cost` to run. It uses operators that consensus doesn't
/// know, which do nothing but have their cost in the opcode, so it's fast to run.
fn costly_puzzle(
    allocator: &mut Allocator,
    output: impl ToClvm<Allocator>,
    cost: u64,
) -> anyhow::Result<NodePtr> {
    let mut args = NodePtr::NIL;
    let mut left = cost;

    while left > 0 {
        let step = left.min(4_000_000_000);
        left -= step;

        // The last byte selects a constant cost, and the ones before it are the multiplier minus 1.
        let mut opcode = u32::try_from(step - 1)?.to_be_bytes().to_vec();
        opcode.push(0);

        // (c (opcode) args)
        args = clvm_list!(4, clvm_list!(Bytes::new(opcode)), args).to_clvm(allocator)?;
    }

    // (a (q . (q . output)) args)
    Ok(clvm_list!(2, clvm_quote!(clvm_quote!(output)), args).to_clvm(allocator)?)
}

fn coin_spend(ctx: &mut SpendContext, puzzle: NodePtr, amount: u64) -> anyhow::Result<CoinSpend> {
    Ok(CoinSpend::new(
        Coin::new(Bytes32::new([1; 32]), ctx.tree_hash(puzzle).into(), amount),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&NodePtr::NIL)?,
    ))
}

/// The lowest cost that consensus charges for the spends, on either side of the 3.0 hard fork.
fn consensus_cost(coin_spends: &[CoinSpend]) -> anyhow::Result<u64> {
    let fork_height = MAINNET_CONSTANTS.hard_fork2_height;
    let before = spend_bundle_cost(coin_spends, &MAINNET_CONSTANTS, Some(fork_height - 1))?;
    let after = spend_bundle_cost(coin_spends, &MAINNET_CONSTANTS, Some(fork_height))?;
    Ok(before.min(after))
}

fn public_key() -> PublicKey {
    SecretKey::from_seed(&[1; 32]).public_key()
}

#[test]
fn test_charge_conditions_copied_values() -> anyhow::Result<()> {
    let mut allocator = Allocator::new();

    // The tree is too large to walk, so these only succeed if it isn't.
    let shared = shared_tree(&mut allocator, 1000);
    let hash = Bytes32::new([1; 32]);
    let message = Bytes::new(vec![1; 100]);

    let item = |len: u64| PARSING_COST_FACTOR * (STEP_COST + len * TREE_ATOM_BYTE_COST);

    let conditions = [
        // The memos of a coin and the rest of a remark are pointers.
        (
            clvm_list!(51, hash, 1, shared).to_clvm(&mut allocator)?,
            NEW_CREATE_COIN_COST,
        ),
        (clvm_tuple!(1, shared).to_clvm(&mut allocator)?, 0),
        // So are the puzzles and solutions.
        (clvm_list!(-24, shared, shared).to_clvm(&mut allocator)?, 0),
        (
            clvm_list!(51, (), -113, shared, shared).to_clvm(&mut allocator)?,
            0,
        ),
        // Messages are copied.
        (
            clvm_list!(50, public_key(), message.clone()).to_clvm(&mut allocator)?,
            AGG_SIG_COST + item(48) + item(100),
        ),
        (
            clvm_list!(60, message.clone()).to_clvm(&mut allocator)?,
            item(100),
        ),
        (
            clvm_list!(62, message.clone()).to_clvm(&mut allocator)?,
            item(100),
        ),
        // The list of data is copied, but not the data.
        (
            clvm_list!(66, 63, message.clone(), shared, shared).to_clvm(&mut allocator)?,
            item(1) + item(100) + 2 * item(0),
        ),
        (
            clvm_list!(67, 63, message.clone(), shared).to_clvm(&mut allocator)?,
            item(1) + item(100) + item(0),
        ),
        // The memos of a datastore's root are copied.
        (
            clvm_list!(-13, hash, message.clone(), message.clone()).to_clvm(&mut allocator)?,
            item(32) + 2 * item(100),
        ),
        // The trade prices are copied. There are two pairs for the list, and each has two pairs, an amount, a puzzle
        // hash and a nil, with another nil at the end of the list.
        (
            TransferNft::new(
                None,
                vec![TradePrice::new(1, hash), TradePrice::new(2, hash)],
                None,
            )
            .to_clvm(&mut allocator)?,
            2 * (4 * item(0) + item(1) + item(32)) + item(0),
        ),
    ];

    for (index, (condition, expected)) in conditions.into_iter().enumerate() {
        let list = [condition].to_clvm(&mut allocator)?;

        let mut exact = budget(PARSING_COST_FACTOR * CONDITION_COST + expected);
        exact.charge_conditions(&allocator, list)?;
        assert_eq!(exact.remaining(), 0, "condition {index}");

        let parsed = Vec::<Condition>::from_clvm(&allocator, list)?;
        assert!(
            index == 1 || !matches!(parsed[0], Condition::Other(_)),
            "condition {index}"
        );
    }

    Ok(())
}

#[test]
fn test_charge_items() -> anyhow::Result<()> {
    let mut allocator = Allocator::new();
    let shared = shared_tree(&mut allocator, 1000);
    let list = clvm_list!("hello", shared, "world").to_clvm(&mut allocator)?;
    let item = |len: u64| PARSING_COST_FACTOR * (STEP_COST + len * TREE_ATOM_BYTE_COST);

    // Items that are pairs aren't walked.
    let mut limited = budget(1_000_000);
    limited.charge_items(&allocator, list, usize::MAX)?;
    assert_eq!(1_000_000 - limited.remaining(), 2 * item(5) + item(0));

    let mut limited = budget(1_000_000);
    limited.charge_items(&allocator, list, 1)?;
    assert_eq!(1_000_000 - limited.remaining(), item(5));

    // Clear signing charges for entire outputs instead.
    let mut charged = CostBudget::new(1);
    charged.charge_items(&allocator, list, usize::MAX)?;
    charged.charge_copied(&allocator, list)?;
    assert_eq!(charged.remaining(), 1);

    Ok(())
}

/// Spends whose only purpose is to output as many conditions as they can still cost less to parse than they do on
/// chain, so any spend like this that fits in a block can be parsed.
#[rstest]
#[case::create_coin(51)]
#[case::agg_sig(49)]
#[case::announcement(60)]
#[case::large_announcement(62)]
#[case::relative_timelock(80)]
#[case::remark(1)]
fn test_dense_conditions_cost_less_than_consensus(#[case] opcode: u8) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let mut conditions = Vec::new();

    for i in 0..500_u64 {
        let id: Bytes32 = i.tree_hash().into();
        let hint = ctx.hint(id)?;
        let condition: Condition = match opcode {
            51 => Condition::create_coin(id, 1, hint),
            49 => Condition::agg_sig_unsafe(public_key(), id.to_vec().into()),
            60 => Condition::create_coin_announcement(Bytes::default()),
            62 => Condition::create_puzzle_announcement(vec![1; 500].into()),
            80 => Condition::assert_seconds_relative(0),
            _ => Condition::remark(NodePtr::NIL),
        };
        conditions.push(condition);
    }

    let puzzle = ctx.alloc(&clvm_quote!(conditions))?;
    let consensus = consensus_cost(&[coin_spend(&mut ctx, puzzle, 1000)?])?;

    let mut budget = CostBudget::for_runs(1);
    let parsed = budget.run_conditions(&mut ctx, puzzle, NodePtr::NIL)?;
    assert_eq!(parsed.len(), 500);

    let cost = block_cost() - budget.remaining();
    assert!(cost < consensus, "{cost} is not less than {consensus}");

    Ok(())
}

#[test]
fn test_spend_close_to_block_cost() -> anyhow::Result<()> {
    let mut allocator = Allocator::new();
    let conditions = Conditions::new().create_coin(Bytes32::default(), 1, Memos::None);

    // There's room for the condition, but not much more.
    let puzzle = costly_puzzle(
        &mut allocator,
        conditions.clone(),
        block_cost() - NEW_CREATE_COIN_COST - 10_000,
    )?;
    let parsed = run_conditions(&mut allocator, puzzle, NodePtr::NIL)?;
    assert_eq!(parsed, Vec::from_iter(conditions.clone()));

    let puzzle = costly_puzzle(&mut allocator, conditions, block_cost())?;
    assert!(matches!(
        run_conditions(&mut allocator, puzzle, NodePtr::NIL),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

#[test]
fn test_shared_memos_are_parsed() -> anyhow::Result<()> {
    let mut allocator = Allocator::new();

    // The values stand for a tree with 2^1000 leaves, which is valid on chain since consensus doesn't walk them.
    let shared = shared_tree(&mut allocator, 1000);
    let conditions = Conditions::new()
        .create_coin(Bytes32::default(), 1, Memos::Some(shared))
        .remark(shared);
    let puzzle = clvm_quote!(conditions.clone()).to_clvm(&mut allocator)?;

    let parsed = run_conditions(&mut allocator, puzzle, NodePtr::NIL)?;
    assert_eq!(parsed, Vec::from_iter(conditions));

    Ok(())
}

#[test]
fn test_shared_messages_are_limited() -> anyhow::Result<()> {
    let mut allocator = Allocator::new();

    // The message is copied for every condition, so it's charged for each one.
    let message = allocator.new_atom(&[1; 1_000_000])?;
    let condition = clvm_list!(60, message).to_clvm(&mut allocator)?;
    let puzzle = clvm_quote!(vec![condition; 2000]).to_clvm(&mut allocator)?;
    assert!(matches!(
        run_conditions(&mut allocator, puzzle, NodePtr::NIL),
        Err(DriverError::CostBudgetExceeded)
    ));

    let puzzle = clvm_quote!(vec![condition; 100]).to_clvm(&mut allocator)?;
    assert_eq!(
        run_conditions(&mut allocator, puzzle, NodePtr::NIL)?.len(),
        100
    );

    Ok(())
}

#[test]
fn test_streamed_asset_memos_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();

    let mut parse = |memos: usize| -> anyhow::Result<Result<_, DriverError>> {
        let puzzle = repeated_memos(&mut ctx, memos)?;
        let coin_spend = coin_spend(&mut ctx, puzzle, 1)?;

        Ok(StreamedAsset::from_parent_spend(&mut ctx, &coin_spend))
    };

    assert_eq!(parse(100)??, (None, false, 0));
    assert!(matches!(
        parse(20_000)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

#[test]
fn test_actions_share_budget() -> anyhow::Result<()> {
    type Layer = ActionLayer<u64, NodePtr>;

    let mut allocator = Allocator::new();
    let proof = MerkleProof {
        path: 0,
        proof: Vec::new(),
    };

    // An action that returns the ephemeral state, state and conditions.
    let action = clvm_tuple!(clvm_tuple!((), 42), ());
    let action = costly_puzzle(&mut allocator, action, block_cost() / 5 * 2)?;

    // A selector that returns the action.
    let selector = costly_puzzle(&mut allocator, action, block_cost() / 5 * 2)?;

    let mut solution = |actions: usize| {
        clvm_tuple!(
            (),
            clvm_tuple!(
                vec![clvm_tuple!(selector, proof.clone()); actions],
                clvm_tuple!(vec![NodePtr::NIL; actions], ())
            )
        )
        .to_clvm(&mut allocator)
    };
    let fits = solution(2)?;
    let too_many = solution(3)?;

    // Selecting two actions and then running them both fit in a block.
    assert_eq!(Layer::get_new_state(&mut allocator, 1, fits)?, 42);
    assert!(matches!(
        Layer::parse_spend_solution(&mut allocator, too_many),
        Err(DriverError::CostBudgetExceeded)
    ));

    // Actions that are cheap to select also share the budget.
    let solution = clvm_tuple!(
        action,
        clvm_tuple!(
            vec![clvm_tuple!(1, proof); 3],
            clvm_tuple!(vec![NodePtr::NIL; 3], ())
        )
    )
    .to_clvm(&mut allocator)?;
    assert_eq!(
        Layer::parse_spend_solution(&mut allocator, solution)?
            .action_spends
            .len(),
        3
    );
    assert!(matches!(
        Layer::get_new_state(&mut allocator, 1, solution),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

#[test]
fn test_selected_actions_are_limited() -> anyhow::Result<()> {
    type Layer = ActionLayer<u64, NodePtr>;

    let mut allocator = Allocator::new();
    let proof = MerkleProof {
        path: 0,
        proof: Vec::new(),
    };

    // The selector returns the revealed puzzles, which are too large to hash.
    let puzzles = shared_tree(&mut allocator, 1000);
    let solution = clvm_tuple!(puzzles, clvm_tuple!([clvm_tuple!(1, proof)], ([()], ())))
        .to_clvm(&mut allocator)?;
    assert!(matches!(
        Layer::parse_spend_solution(&mut allocator, solution),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Checks that a distributor spend that repeats an action with each of the solutions is parsed. The context can have other
/// spends that the action needs. Returns what they cost on chain after the 3.0 hard fork, which fails if it's more than a
/// transaction can (half of a block).
///
/// The puzzle only checks a repeated action once, so far more of them fit in a transaction than if they were all
/// different.
fn repeated_action_cost(
    ctx: &mut SpendContext,
    constants: &RewardDistributorConstants,
    action: NodePtr,
    solutions: Vec<NodePtr>,
    last_update: u64,
) -> anyhow::Result<u64> {
    let actions = solutions.len();
    let mut state = RewardDistributorState::initial(1);
    state.round_time_info.epoch_end = 1_000_000;
    let info = RewardDistributorInfo::new(state, *constants);

    // The selectors are in reverse order, and only the first one needs a proof.
    let layers = info.into_layers(ctx)?;
    let proof = layers.inner_puzzle.get_proofs(
        &RewardDistributorInfo::action_puzzle_hashes(constants),
        &[ctx.tree_hash(action).into()],
    );
    let mut selectors_and_proofs = vec![(2, None); actions];
    selectors_and_proofs[0].1 = proof.expect("the distributor has the action").pop();

    let proof = lineage_proof();
    let parent_reserve = Coin::new(
        proof.parent_parent_coin_info,
        CatArgs::curry_tree_hash(
            constants.reserve_asset_id,
            proof.parent_inner_puzzle_hash.into(),
        )
        .into(),
        proof.parent_amount,
    );
    let solution = ctx.alloc(&singleton_solution(RawActionLayerSolution {
        puzzles: vec![action],
        selectors_and_proofs,
        solutions,
        finalizer_solution: ReserveFinalizerSolution {
            reserve_parent_id: parent_reserve.coin_id(),
        },
    }))?;

    let puzzle = layers.construct_puzzle(ctx)?;
    let coin = Coin::new(singleton_parent_id(), info.puzzle_hash().into(), 1);
    ctx.spend(coin, Spend::new(puzzle, solution))?;

    let reserve = Reserve::new(
        parent_reserve.coin_id(),
        proof,
        constants.reserve_asset_id,
        SingletonStruct::new(LAUNCHER_ID).tree_hash().into(),
        0,
        0,
    );
    let reserve_spend = reserve.cat_spend_for_reserve_finalizer_controller(
        ctx,
        state,
        info.inner_puzzle_hash().into(),
        solution,
    )?;
    Cat::spend_all(ctx, &[reserve_spend])?;

    let coin_spends = ctx.take();
    let cost = spend_bundle_cost(
        &coin_spends,
        &MAINNET_CONSTANTS,
        Some(MAINNET_CONSTANTS.hard_fork2_height),
    )?;

    let coin_spend = coin_spends
        .iter()
        .find(|coin_spend| coin_spend.coin == coin)
        .expect("the distributor is spent");
    let signature = Signature::default();
    let pending_spend =
        RewardDistributor::from_spend(ctx, coin_spend, None, *constants, signature)?
            .expect("the distributor is parsed")
            .pending_spend;
    state.round_time_info.last_update = last_update;
    assert_eq!(pending_spend.logs.len(), actions);
    assert_eq!(pending_spend.latest_state.1, state);

    Ok(cost)
}

/// An action layer solution that repeats an action with the same solution.
fn repeated_action(
    ctx: &mut SpendContext,
    action: NodePtr,
    solution: NodePtr,
    actions: usize,
) -> Result<NodePtr, DriverError> {
    let selector = ctx.alloc(&2)?;
    repeated_action_with_selector(ctx, selector, Spend::new(action, solution), actions)
}

/// An action layer solution like the one from [`repeated_action`], with a selector that can be any program that returns the
/// action.
fn repeated_action_with_selector(
    ctx: &mut SpendContext,
    selector: NodePtr,
    action: Spend,
    actions: usize,
) -> Result<NodePtr, DriverError> {
    let proof = MerkleProof::new(0, Vec::new());
    // Selectors are usually paths, so the type of `RawActionLayerSolution` doesn't allow programs.
    ctx.alloc(&clvm_tuple!(
        [action.puzzle],
        clvm_tuple!(
            vec![clvm_tuple!(selector, proof); actions],
            clvm_tuple!(
                vec![action.solution; actions],
                ReserveFinalizerSolution {
                    reserve_parent_id: Bytes32::default(),
                }
            )
        )
    ))
}

/// A spend of an action layer singleton with the full puzzle and inner solution.
fn action_layer_spend(
    ctx: &mut SpendContext,
    puzzle: NodePtr,
    inner_solution: NodePtr,
) -> Result<CoinSpend, DriverError> {
    let solution = ctx.alloc(&singleton_solution(inner_solution))?;
    Ok(CoinSpend::new(
        Coin::new(singleton_parent_id(), ctx.tree_hash(puzzle).into(), 1),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&solution)?,
    ))
}

/// Selecting two actions and running them share a budget, whether the entire spend is parsed or only its inner solution.
#[rstest]
#[case(4, true)]
#[case(6, false)]
fn test_catalog_selectors_share_budget(
    #[case] tenths_of_block: u64,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let (state, constants) = catalog_registry();
    let cost = block_cost() / 10 * tenths_of_block;
    let cat_maker = costly_puzzle(&mut ctx, Bytes32::default(), cost)?;
    let refund = catalog_refund(&mut ctx, &constants, cat_maker)?;
    let selector = costly_puzzle(&mut ctx, refund.puzzle, cost)?;
    let solution = repeated_action_with_selector(&mut ctx, selector, refund, 2)?;
    let puzzle = CatalogRegistryInfo::new(state, constants)
        .into_layers()
        .construct_puzzle(&mut ctx)?;
    let spend = action_layer_spend(&mut ctx, puzzle, solution)?;
    let signature = Signature::default();

    let inner = CatalogRegistry::pending_info_from_spend(
        &mut ctx,
        solution,
        state,
        constants,
        signature.clone(),
    );
    let outer = CatalogRegistry::from_spend(&mut ctx, &spend, constants, signature);

    if fits {
        assert_eq!(inner?.logs.len(), 2);
        assert_eq!(outer?.expect("a registry").pending_spend.logs.len(), 2);
    } else {
        assert!(matches!(inner, Err(DriverError::CostBudgetExceeded)));
        assert!(matches!(outer, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// Like [`test_catalog_selectors_share_budget`], but there's room for running the pricing puzzle again for each log.
#[rstest]
#[case(6, true)]
#[case(7, false)]
fn test_xchandles_selectors_share_budget(
    #[case] tenths_of_block: u64,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let cost = block_cost() / 10 * tenths_of_block;
    let pricing_puzzle = costly_puzzle(&mut ctx, (1, 1), cost)?;
    let (refund, state, constants) =
        xchandles_action(&mut ctx, PricedAction::Refund, pricing_puzzle, "handle")?;
    let selector = costly_puzzle(&mut ctx, refund.puzzle, cost)?;
    let solution = repeated_action_with_selector(&mut ctx, selector, refund, 2)?;
    let puzzle = XchandlesRegistryInfo::new(state, constants)
        .into_layers()
        .construct_puzzle(&mut ctx)?;
    let spend = action_layer_spend(&mut ctx, puzzle, solution)?;
    let signature = Signature::default();

    let inner = XchandlesRegistry::pending_info_from_spend(
        &mut ctx,
        solution,
        state,
        constants,
        signature.clone(),
    );
    let outer = XchandlesRegistry::from_spend(&mut ctx, &spend, constants, signature);

    if fits {
        assert_eq!(inner?.logs.len(), 2);
        assert_eq!(outer?.expect("a registry").pending_spend.logs.len(), 2);
    } else {
        assert!(matches!(inner, Err(DriverError::CostBudgetExceeded)));
        assert!(matches!(outer, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// Like [`test_catalog_selectors_share_budget`], but running a payout costs very little.
#[rstest]
#[case(9, true)]
#[case(11, false)]
fn test_distributor_selectors_are_limited(
    #[case] tenths_of_block: u64,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let constants = reward_distributor_constants();
    let state = payable_state();
    let counter = ctx.alloc(&1)?;
    let payout = payout_action(&mut ctx, &constants, counter)?;
    let selector = costly_puzzle(&mut ctx, payout.puzzle, block_cost() / 10 * tenths_of_block)?;
    let solution = repeated_action_with_selector(&mut ctx, selector, payout, 2)?;
    let puzzle = RewardDistributorInfo::new(state, constants)
        .into_layers(&mut ctx)?
        .construct_puzzle(&mut ctx)?;
    let spend = action_layer_spend(&mut ctx, puzzle, solution)?;
    let signature = Signature::default();

    let inner = RewardDistributor::pending_info_from_spend(
        &mut ctx,
        solution,
        state,
        constants,
        signature.clone(),
    );
    let outer = RewardDistributor::from_spend(&mut ctx, &spend, None, constants, signature);

    if fits {
        assert_eq!(inner?.logs.len(), 2);
        assert_eq!(outer?.expect("a distributor").pending_spend.logs.len(), 2);
    } else {
        assert!(matches!(inner, Err(DriverError::CostBudgetExceeded)));
        assert!(matches!(outer, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// A single action can cost as much as a block, and an `XCHandles` action can run its pricing puzzle again for its log.
#[rstest]
#[case(9, true)]
#[case(11, false)]
fn test_single_actions_are_limited(
    #[case] tenths_of_block: u64,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let cost = block_cost() / 10 * tenths_of_block;

    let (state, constants) = catalog_registry();
    let cat_maker = costly_puzzle(&mut ctx, Bytes32::default(), cost)?;
    let refund = catalog_refund(&mut ctx, &constants, cat_maker)?;
    let state = (NodePtr::NIL, state);
    let catalog =
        CatalogRegistry::pending_info_delta_from_spend(&mut ctx, refund, state, constants);

    let pricing_puzzle = costly_puzzle(&mut ctx, (1, 1), cost)?;
    let (refund, state, constants) =
        xchandles_action(&mut ctx, PricedAction::Refund, pricing_puzzle, "handle")?;
    let state = (NodePtr::NIL, state);
    let xchandles =
        XchandlesRegistry::pending_info_delta_from_spend(&mut ctx, refund, state, constants);

    if fits {
        assert!(catalog.is_ok());
        assert!(xchandles.is_ok());
    } else {
        assert!(matches!(catalog, Err(DriverError::CostBudgetExceeded)));
        assert!(matches!(xchandles, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// The state of a `CATalog` registry and its constants.
fn catalog_registry() -> (CatalogRegistryState, CatalogRegistryConstants) {
    (
        CatalogRegistryState {
            cat_maker_puzzle_hash: Bytes32::default(),
            registration_price: 1,
        },
        CatalogRegistryConstants::new(
            LAUNCHER_ID,
            Bytes32::default(),
            0,
            Bytes32::default(),
            1,
            Bytes32::default(),
        ),
    )
}

/// A `CATalog` refund, which runs the CAT maker in its solution.
fn catalog_refund(
    ctx: &mut SpendContext,
    constants: &CatalogRegistryConstants,
    cat_maker: NodePtr,
) -> Result<Spend, DriverError> {
    let solution = ctx.alloc(&CatalogRefundActionSolution {
        precommited_cat_maker_and_solution: PuzzleAndSolution::new(cat_maker, ()),
        other_precommit_data: CatalogOtherPrecommitData::new(
            Bytes32::default(),
            Bytes32::default(),
            Bytes32::default(),
        ),
        precommit_amount: 1,
        neighbors: None,
        slot_counter: 0,
    })?;
    let puzzle = CatalogRefundAction::from_constants(constants).construct_puzzle(ctx)?;
    Ok(Spend::new(puzzle, solution))
}

#[test]
fn test_catalog_actions_share_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let (state, constants) = catalog_registry();
    let cat_maker = costly_puzzle(&mut ctx, Bytes32::default(), block_cost() / 5 * 2)?;
    let refund = catalog_refund(&mut ctx, &constants, cat_maker)?;

    let mut parse = |actions| {
        let solution = repeated_action(&mut ctx, refund.puzzle, refund.solution, actions)?;
        CatalogRegistry::pending_info_from_spend(
            &mut ctx,
            solution,
            state,
            constants,
            Signature::default(),
        )
    };
    assert_eq!(parse(4)?.logs.len(), 4);
    assert!(matches!(parse(5), Err(DriverError::CostBudgetExceeded)));

    Ok(())
}

/// The `XCHandles` actions that run a pricing puzzle.
#[derive(Debug, Clone, Copy)]
enum PricedAction {
    Refund,
    Extend,
    Expire,
    Register,
}

/// An `XCHandles` action that runs the pricing puzzle, and the state and constants of a registry that it's valid for.
fn xchandles_action(
    ctx: &mut SpendContext,
    action: PricedAction,
    pricing_puzzle: NodePtr,
    handle: &str,
) -> Result<(Spend, XchandlesRegistryState, XchandlesConstants), DriverError> {
    let id = Bytes32::default();
    let constants = XchandlesConstants::new(LAUNCHER_ID, id, 1, id);

    let pricing_puzzle_hash: Bytes32 = ctx.tree_hash(pricing_puzzle).into();
    let pricing_solution = XchandlesPricingSolution {
        buy_time: 1,
        // A handle that isn't registered yet doesn't have an expiration.
        current_expiration: match action {
            PricedAction::Register => 0,
            _ => 2,
        },
        handle: handle.to_string(),
        num_periods: 1,
    };
    let pricing = PuzzleAndSolution::new(pricing_puzzle, pricing_solution.clone());

    let cat_maker = ctx.alloc(&clvm_quote!(id))?;
    let cat_maker_puzzle_hash = ctx.tree_hash(cat_maker).into();
    let cat_maker_and_solution = PuzzleAndSolution::new(cat_maker, ());

    let neighbors = SlotNeigborsInfo {
        left_value: SLOT32_MIN_VALUE.into(),
        right_value: SLOT32_MAX_VALUE.into(),
    };
    let data = XchandlesDataValue {
        owner_launcher_id: id,
        resolved_launcher_id: id,
    };
    let other_precommit_data = XchandlesOtherPrecommitData::new(id, id, id, id);
    let inner_puzzle_hashes = XchandlesNewDataPuzzleHashes::new(id, id);
    let slot = XchandlesRestOfSlot::new(0, id, 3, data);

    let (puzzle, solution) = match action {
        PricedAction::Refund => (
            ctx.curry(XchandlesRefundAction::new_args(
                constants.launcher_id,
                constants.relative_block_height,
                constants.precommit_payout_puzzle_hash,
            ))?,
            ctx.alloc(&XchandlesRefundActionSolution {
                precommited_pricing_puzzle_and_solution: PuzzleHashPuzzleAndSolution::new(
                    pricing_puzzle_hash,
                    pricing_puzzle,
                    pricing_solution,
                ),
                precommited_cat_maker_and_solution: PuzzleHashPuzzleAndSolution::new(
                    cat_maker_puzzle_hash,
                    cat_maker,
                    (),
                ),
                handle: handle.to_string(),
                precommit_amount: 1,
                slot_value: None,
                other_precommit_data,
            })?,
        ),
        PricedAction::Extend => (
            ctx.curry(XchandlesExtendAction::new_args(
                constants.launcher_id,
                constants.precommit_payout_puzzle_hash,
            ))?,
            ctx.alloc(&XchandlesExtendActionSolution {
                pricing_puzzle_and_solution: pricing,
                counter: 0,
                neighbors,
                rest: data,
                cat_maker_and_solution,
            })?,
        ),
        PricedAction::Expire => (
            ctx.curry(XchandlesExpireAction::new_args(
                constants.launcher_id,
                constants.relative_block_height,
                constants.precommit_payout_puzzle_hash,
            ))?,
            ctx.alloc(&XchandlesExpireActionSolution {
                expired_handle_pricing_puzzle_and_solution: pricing,
                cat_maker_and_solution,
                other_precommit_data,
                counter: 0,
                neighbors,
                old_rest: data,
                new_inner_puzzle_hashes: inner_puzzle_hashes,
            })?,
        ),
        PricedAction::Register => (
            ctx.curry(XchandlesRegisterAction::new_args(
                constants.launcher_id,
                constants.relative_block_height,
                constants.precommit_payout_puzzle_hash,
            ))?,
            ctx.alloc(&XchandlesRegisterActionSolution {
                handle_hash: handle.tree_hash().into(),
                neighbors,
                cat_maker_puzzle_and_solution: cat_maker_and_solution,
                pricing_puzzle_and_solution: pricing,
                left_rest_of_slot: slot,
                right_rest_of_slot: slot,
                data_puzzle_hashes: inner_puzzle_hashes,
                other_precommit_data,
            })?,
        ),
    };

    // If the registry has the pricing puzzle that's refunded, the refund has to spend a slot.
    let is_refund = matches!(action, PricedAction::Refund);
    let pricing_puzzle_hash = if is_refund { id } else { pricing_puzzle_hash };
    let state = XchandlesRegistryState {
        cat_maker_puzzle_hash,
        pricing_puzzle_hash,
        expired_handle_pricing_puzzle_hash: pricing_puzzle_hash,
    };

    Ok((Spend::new(puzzle, solution), state, constants))
}

/// These actions run the pricing puzzle in their solution, and so does parsing their log, which also copies the handle.
/// It's an error if the budget runs out in the log, even though a refund leaves out a price that can't be parsed.
#[rstest]
#[case::refund(PricedAction::Refund, 6, 4, 4)]
#[case::extend(PricedAction::Extend, 6, 4, 4)]
#[case::expire(PricedAction::Expire, 6, 4, 4)]
#[case::register(PricedAction::Register, 6, 4, 4)]
#[case::log(PricedAction::Refund, 6, 22, 0)]
#[case::handle(PricedAction::Refund, 30_000_000, 4, 3)]
fn test_xchandles_actions_share_budget(
    #[case] action: PricedAction,
    #[case] handle_length: usize,
    #[case] tenths_of_block: u64,
    #[case] max_actions: usize,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let pricing_puzzle = costly_puzzle(&mut ctx, (1, 1), block_cost() / 10 * tenths_of_block)?;
    let handle = "a".repeat(handle_length);
    let (action, state, constants) = xchandles_action(&mut ctx, action, pricing_puzzle, &handle)?;

    let mut parse = |actions| {
        let solution = repeated_action(&mut ctx, action.puzzle, action.solution, actions)?;
        XchandlesRegistry::pending_info_from_spend(
            &mut ctx,
            solution,
            state,
            constants,
            Signature::default(),
        )
    };
    let logs = parse(max_actions)?.logs;
    assert_eq!(logs.len(), max_actions);
    assert!(
        !logs
            .iter()
            .any(|log| matches!(log, XchandlesActionLog::Unparsed(_)))
    );
    assert!(matches!(
        parse(max_actions + 1),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// The new expiration doesn't fit in an integer, so the log can't be parsed. Then the pricing puzzle is run a third time
/// to find the slots. It's an error if the budget runs out in either one, and all of the actions share it.
#[rstest]
fn test_xchandles_unparsed_actions_are_limited(
    #[values(
        (PricedAction::Extend, 1, 0),
        (PricedAction::Expire, 1, 0),
        (PricedAction::Register, 2, 2)
    )]
    (action, spent_slots, created_slots): (PricedAction, usize, usize),
    #[values(
        // Everything fits
        (9, 1, true),
        // The budget runs out in the second action, but the slots of each one would fit in a block
        (9, 2, false),
        // The budget runs out while finding the slots
        (14, 1, false),
        // The budget runs out while parsing the log
        (22, 1, false)
    )]
    (tenths_of_block, actions, fits): (u64, usize, bool),
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let cost = block_cost() / 10 * tenths_of_block;
    let pricing_puzzle = costly_puzzle(&mut ctx, (1, u64::MAX), cost)?;
    let (action, state, constants) = xchandles_action(&mut ctx, action, pricing_puzzle, "handle")?;
    let solution = repeated_action(&mut ctx, action.puzzle, action.solution, actions)?;

    let result = XchandlesRegistry::pending_info_from_spend(
        &mut ctx,
        solution,
        state,
        constants,
        Signature::default(),
    );

    if fits {
        let pending_spend = result?;
        assert!(matches!(
            pending_spend.logs[..],
            [XchandlesActionLog::Unparsed(_)]
        ));
        assert_eq!(pending_spend.spent_handle_slots.len(), spent_slots);
        assert_eq!(pending_spend.created_handle_slots.len(), created_slots);
    } else {
        assert!(matches!(result, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// A distributor state with enough rewards for a few payouts from [`payout_action`].
fn payable_state() -> RewardDistributorState {
    let mut state = RewardDistributorState::initial(1);
    state.total_reserves = 10_000;
    state.active_shares = 10;
    state.round_reward_info.cumulative_payout = 100;
    state
}

/// A payout for an entry slot with the counter.
fn payout_action(
    ctx: &mut SpendContext,
    constants: &RewardDistributorConstants,
    counter: NodePtr,
) -> Result<Spend, DriverError> {
    let puzzle = ctx.curry(RewardDistributorInitiatePayoutWithoutApprovalActionArgs {
        entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
            constants.launcher_id,
            RewardDistributorSlotNonce::ENTRY.to_u64(),
        )
        .into(),
        payout_threshold: constants.payout_threshold,
        precision: constants.precision,
    })?;
    let solution = ctx.alloc(&(counter, (70, (Bytes32::new([1; 32]), (0, (7, 90))))))?;
    Ok(Spend::new(puzzle, solution))
}

/// The counter of an entry slot can have any size, and is copied for each action.
#[test]
fn test_distributor_actions_share_budget() -> anyhow::Result<()> {
    const COUNTER_LENGTH: u64 = 1_000_000;

    let mut ctx = SpendContext::new();
    let constants = reward_distributor_constants();
    let state = payable_state();
    let counter = ctx.new_atom(&[0x85; 1_000_000])?;
    let payout = payout_action(&mut ctx, &constants, counter)?;

    let mut parse = |actions: usize, budget: &mut CostBudget| {
        RewardDistributor::pending_info_from_actions(
            &mut ctx,
            budget,
            &vec![payout; actions],
            state,
            &constants,
            Signature::default(),
        )
    };

    // The counters are charged as well as running the puzzle, which costs less than this on its own.
    let max_cost = block_cost();
    let mut unlimited = budget(max_cost);
    let info = parse(5, &mut unlimited)?;
    let cost = max_cost - unlimited.remaining();
    assert_eq!(info.logs.len(), 5);
    assert_eq!(info.spent_entry_slots.len(), 5);
    let counter_cost = PARSING_COST_FACTOR * COUNTER_LENGTH * TREE_ATOM_BYTE_COST;
    assert!(cost > 5 * counter_cost, "{cost}");

    assert_eq!(parse(5, &mut budget(cost))?.logs.len(), 5);
    for too_low in [cost - 1, cost - counter_cost, cost / 2] {
        assert!(matches!(
            parse(5, &mut budget(too_low)),
            Err(DriverError::CostBudgetExceeded)
        ));
    }

    Ok(())
}

/// All of the spends in a mempool item have to fit in the same block.
#[rstest]
#[case(2, true)]
#[case(3, false)]
fn test_catalog_mempool_item_shares_budget(
    #[case] spends: usize,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let (state, constants) = catalog_registry();
    let info = CatalogRegistryInfo::new(state, constants);
    let cat_maker = costly_puzzle(&mut ctx, Bytes32::default(), block_cost() / 10 * 9)?;
    let refund = catalog_refund(&mut ctx, &constants, cat_maker)?;

    let coin = Coin::new(singleton_parent_id(), info.puzzle_hash().into(), 1);
    let mut registry = CatalogRegistry::new(coin, Proof::Lineage(lineage_proof()), info);
    for _ in 0..spends {
        registry.insert_action_spend(&mut ctx, refund)?;
        registry = registry.finish_spend(&mut ctx)?.0;
    }

    let bundle = SpendBundle::new(ctx.take(), Signature::default());
    let result = CatalogRegistry::from_mempool_item(&mut ctx, bundle, constants);

    if fits {
        let parsed = result?.expect("the registry is parsed");
        assert_eq!(parsed.coin.coin_id(), registry.coin.parent_coin_info);
    } else {
        assert!(matches!(result, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// Each refund runs the pricing puzzle twice, once for its log.
#[rstest]
#[case(2, true)]
#[case(3, false)]
fn test_xchandles_mempool_item_shares_budget(
    #[case] spends: usize,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let pricing_puzzle = costly_puzzle(&mut ctx, (1, 1), block_cost() / 10 * 9)?;
    let (refund, state, constants) =
        xchandles_action(&mut ctx, PricedAction::Refund, pricing_puzzle, "handle")?;
    let info = XchandlesRegistryInfo::new(state, constants);

    let coin = Coin::new(singleton_parent_id(), info.puzzle_hash().into(), 1);
    let mut registry = XchandlesRegistry::new(coin, Proof::Lineage(lineage_proof()), info);
    for _ in 0..spends {
        registry.insert_action_spend(&mut ctx, refund)?;
        registry = registry.finish_spend(&mut ctx)?.0;
    }

    let bundle = SpendBundle::new(ctx.take(), Signature::default());
    let result = XchandlesRegistry::from_mempool_item(&mut ctx, bundle, constants);

    if fits {
        let parsed = result?.expect("the registry is parsed");
        assert_eq!(parsed.coin.coin_id(), registry.coin.parent_coin_info);
    } else {
        assert!(matches!(result, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// Going back to the earliest distributor spend, and then to the latest one again, parses most of them twice. There's
/// room for that however the spends are ordered.
#[rstest]
#[case(2, 9, true)]
#[case(4, 5, true)]
#[case(3, 9, false)]
fn test_distributor_mempool_item_shares_budget(
    #[case] spends: usize,
    #[case] tenths_of_block: u64,
    #[case] fits: bool,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let constants = reward_distributor_constants();
    let mut state = RewardDistributorState::initial(1);
    state.round_time_info.epoch_end = 1_000_000;
    let info = RewardDistributorInfo::new(state, constants);

    let coin = Coin::new(singleton_parent_id(), info.puzzle_hash().into(), 1);
    let reserve = Reserve::new(
        Bytes32::default(),
        lineage_proof(),
        constants.reserve_asset_id,
        SingletonStruct::new(LAUNCHER_ID).tree_hash().into(),
        0,
        0,
    );
    let mut distributor =
        RewardDistributor::new(coin, Proof::Lineage(lineage_proof()), info, reserve);

    // A selector can be any program that returns the action.
    let sync = ctx.alloc_mod::<RewardDistributorSyncActionArgs>()?;
    let selector = costly_puzzle(&mut ctx, sync, block_cost() / 10 * tenths_of_block)?;

    let mut coin_spends = Vec::new();
    for update_time in 2.. {
        if coin_spends.len() == 2 * spends {
            break;
        }

        let coin = distributor.coin;
        let solution = ctx.alloc(&RewardDistributorSyncActionSolution { update_time })?;
        distributor.insert_action_spend(&mut ctx, Spend::new(sync, solution))?;
        distributor = distributor.finish_spend(&mut ctx, Vec::new())?.0;

        for mut spend in ctx.take() {
            if spend.coin == coin {
                let solution = ctx.alloc(&spend.solution)?;
                let mut solution = ctx.extract::<SingletonSolution<NodePtr>>(solution)?;
                let (puzzles, (((_, proof), ()), rest)) =
                    ctx.extract::<(NodePtr, (((u32, NodePtr), ()), NodePtr))>(
                        solution.inner_solution,
                    )?;
                solution.inner_solution = ctx.alloc(&(puzzles, (((selector, proof), ()), rest)))?;
                spend.solution = ctx.serialize(&solution)?;
            }
            coin_spends.push(spend);
        }
    }

    // The latest spend is first, so it's parsed before finding the earliest one.
    coin_spends.reverse();
    let bundle = SpendBundle::new(coin_spends, Signature::default());
    let result = RewardDistributor::from_mempool_item(&mut ctx, bundle, constants);

    if fits {
        let parsed = result?.expect("the distributor is parsed");
        assert_eq!(parsed.coin.coin_id(), distributor.coin.parent_coin_info);
    } else {
        assert!(matches!(result, Err(DriverError::CostBudgetExceeded)));
    }

    Ok(())
}

/// The reserve's conditions come from running all of the actions, which have to fit in a block together.
#[test]
fn test_reserve_finalizer_actions_share_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let state = RewardDistributorState::initial(1);
    let reserve = Reserve::new(
        Bytes32::default(),
        lineage_proof(),
        Bytes32::default(),
        Bytes32::default(),
        0,
        0,
    );
    let action = costly_puzzle(&mut ctx, (((), state), ()), block_cost() / 10 * 6)?;

    let mut run = |actions| {
        let solution = repeated_action(&mut ctx, action, NodePtr::NIL, actions)?;
        let solution = ctx.alloc(&singleton_solution(solution))?;
        reserve.delegated_puzzle_for_finalizer_controller(&mut ctx, state, solution)
    };
    assert!(run(1).is_ok());
    assert!(matches!(run(2), Err(DriverError::CostBudgetExceeded)));

    Ok(())
}

/// The state of an auction's child comes from running all of the actions, which have to fit in a block together.
#[cfg(feature = "auction")]
#[test]
fn test_auction_actions_share_budget() -> anyhow::Result<()> {
    use chia_puzzle_types::EveProof;
    use chia_sdk_types::puzzles::{
        AuctionBpsPayment, AuctionPayments, AuctionState, AuctionTimings,
    };

    use crate::{Auction, AuctionBidVerifier, AuctionInfo, AuctionReserve, AuctionSettings};

    let mut ctx = SpendContext::new();
    let one = NonZeroU64::MIN;
    let hash = Bytes32::default();
    let settings = AuctionSettings::new(
        AuctionBidVerifier::Flat {
            minimum_bid: one,
            bid_increment: one,
        },
        AuctionTimings::new(1000, 0),
        AuctionPayments::new(
            AuctionBpsPayment::new(0, hash),
            AuctionBpsPayment::new(0, hash),
            hash,
        ),
        None,
    );
    let state = AuctionState::initial(hash);
    let info = AuctionInfo::new(
        LAUNCHER_ID,
        settings,
        hash,
        RoyaltyInfo::new(hash, hash, 0),
        state,
        AuctionReserve::Xch(Coin::new(hash, hash, 0)),
    );
    let proof = Proof::Eve(EveProof {
        parent_parent_coin_info: hash,
        parent_amount: 1,
    });
    let auction = Auction::new(Coin::new(LAUNCHER_ID, hash, 1), proof, info);

    let puzzle = costly_puzzle(&mut ctx, (((), state), ()), block_cost() / 10 * 6)?;
    let spend = Spend::new(puzzle, NodePtr::NIL);

    assert_eq!(auction.child_state(&mut ctx, &[spend])?.state, state);
    assert!(matches!(
        auction.child_state(&mut ctx, &[spend; 2]),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// The coin id of the singleton that [`lineage_proof`] is for.
fn singleton_parent_id() -> Bytes32 {
    let proof = lineage_proof();
    let puzzle_hash =
        SingletonArgs::curry_tree_hash(LAUNCHER_ID, proof.parent_inner_puzzle_hash.into());
    Coin::new(
        proof.parent_parent_coin_info,
        puzzle_hash.into(),
        proof.parent_amount,
    )
    .coin_id()
}

/// Syncing is the smallest action. Before the 3.0 hard fork, a transaction can only have 1,024 announcements.
#[test]
fn test_repeated_syncs_close_to_transaction_cost() -> anyhow::Result<()> {
    const SYNCS: u64 = 34_000;

    let mut ctx = SpendContext::new();
    let puzzle = ctx.alloc_mod::<RewardDistributorSyncActionArgs>()?;
    let solutions = (2..=SYNCS)
        .map(|update_time| ctx.alloc(&RewardDistributorSyncActionSolution { update_time }))
        .collect::<Result<_, _>>()?;

    let constants = reward_distributor_constants();
    let cost = repeated_action_cost(&mut ctx, &constants, puzzle, solutions, SYNCS)?;
    assert!(cost > block_cost() / 2 / 4 * 3);

    Ok(())
}

/// Refreshing is a large action, but it's cheap to run if there's nothing to refresh.
#[test]
fn test_repeated_refreshes_close_to_transaction_cost() -> anyhow::Result<()> {
    const REFRESHES: usize = 17_000;

    let mut ctx = SpendContext::new();
    let constants = RewardDistributorConstants {
        reward_distributor_type: RewardDistributorType::CuratedNft {
            store_launcher_id: LAUNCHER_ID,
            refreshable: true,
        },
        max_seconds_offset: 300,
        ..reward_distributor_constants()
    };

    // The store announces its root.
    let store_conditions = Conditions::new()
        .create_puzzle_announcement(Bytes::new(b"$".to_vec()))
        .create_coin(Bytes32::default(), 1, Memos::None);
    let store_puzzle = ctx.alloc(&clvm_quote!(store_conditions))?;
    let store = NftStateLayer::new(
        DatastoreMetadata::root_hash_only(Bytes32::default()),
        DL_METADATA_UPDATER_PUZZLE_HASH.into(),
        store_puzzle,
    );
    let store = SingletonLayer::new(LAUNCHER_ID, store);
    let store_solution = singleton_solution(NftStateLayerSolution {
        inner_solution: NodePtr::NIL,
    });
    let store_spend = store.construct_spend(&mut ctx, store_solution)?;
    let store_coin = Coin::new(
        singleton_parent_id(),
        ctx.tree_hash(store_spend.puzzle).into(),
        1,
    );
    ctx.spend(store_coin, store_spend)?;

    let puzzle = ctx.curry(RewardDistributorRefreshAction::new_args(
        constants.launcher_id,
        constants.max_seconds_offset,
        constants.reward_distributor_type,
        constants.precision,
    )?)?;
    let solution = ctx.alloc(&RewardDistributorRefreshNftsFromDlActionSolution {
        dl_root_hash: Bytes32::default(),
        dl_info: RewardDistributorDlInfo {
            dl_metadata_rest_hash: None,
            dl_metadata_updater_hash_hash: Bytes32::from(DL_METADATA_UPDATER_PUZZLE_HASH)
                .tree_hash()
                .into(),
            dl_inner_puzzle_hash: ctx.tree_hash(store_puzzle).into(),
        },
        totals: RewardDistributorRefreshNftsTotals {
            total_entry_payout_amount: 0,
            total_shares_delta: 0,
            total_payout_rounding_error: 0,
        },
        slots_and_nfts: Vec::new(),
    })?;

    let cost = repeated_action_cost(&mut ctx, &constants, puzzle, vec![solution; REFRESHES], 1)?;
    assert!(cost > block_cost() / 2 / 4 * 3);

    Ok(())
}

/// Actions which repeat an earlier selector each get a copy of its proof.
#[test]
fn test_repeated_merkle_proofs_are_limited() -> anyhow::Result<()> {
    type Layer = ActionLayer<u64, NodePtr>;

    let mut allocator = Allocator::new();
    let proof = MerkleProof {
        path: 0,
        proof: vec![Bytes32::default(); 32],
    };

    let mut solution = |actions: usize| {
        let mut selectors = vec![(2, None); actions];
        selectors[0].1 = Some(proof.clone());
        clvm_tuple!(
            [()],
            clvm_tuple!(selectors, clvm_tuple!(vec![NodePtr::NIL; actions], ()))
        )
        .to_clvm(&mut allocator)
    };
    let fits = solution(10)?;
    let too_many = solution(70_000)?;

    let expected = vec![proof; 10];
    assert_eq!(
        Layer::parse_spend_solution(&mut allocator, fits)?.proofs,
        expected
    );
    assert_eq!(Layer::parse_solution(&allocator, fits)?.proofs, expected);

    // An empty atom that isn't the nil pointer is a missing proof too.
    let bytes = allocator.new_atom(&[1; 100])?;
    let empty = allocator.new_substr(bytes, 0, 0)?;
    assert_ne!(empty, NodePtr::NIL);
    let proof_ptr = expected[0].to_clvm(&mut allocator)?;
    let empty_proof = clvm_tuple!(
        [()],
        clvm_tuple!(
            [clvm_tuple!(2, proof_ptr), clvm_tuple!(2, empty)],
            clvm_tuple!([(), ()], ())
        )
    )
    .to_clvm(&mut allocator)?;
    assert_eq!(
        Layer::parse_spend_solution(&mut allocator, empty_proof)?.proofs,
        expected[..2]
    );
    assert_eq!(
        Layer::parse_solution(&allocator, empty_proof)?.proofs,
        expected[..2]
    );

    assert!(matches!(
        Layer::parse_spend_solution(&mut allocator, too_many),
        Err(DriverError::CostBudgetExceeded)
    ));
    assert!(matches!(
        Layer::parse_solution(&allocator, too_many),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Parses the spends of an offer, and returns how much of the budget it used.
fn parse_offer_coins(
    ctx: &mut SpendContext,
    coin_spends: &[CoinSpend],
    max_cost: u64,
) -> Result<(OfferCoins, u64), DriverError> {
    let mut coins = OfferCoins::new();
    let mut asset_info = AssetInfo::new();
    let mut budget = budget(max_cost);

    for coin_spend in coin_spends {
        let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
        let puzzle = Puzzle::parse(ctx, puzzle);
        let solution = ctx.alloc(&coin_spend.solution)?;

        coins.parse_with_budget(
            ctx,
            &mut asset_info,
            &HashSet::new(),
            coin_spend.coin,
            puzzle,
            solution,
            &mut budget,
        )?;
    }

    Ok((coins, max_cost - budget.remaining()))
}

/// Parsing the spends of an offer costs less than twice what they do on chain, so any offer that can be taken fits in
/// [`OfferCoins::parse_budget`].
#[test]
fn test_offer_coins_cost() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(1000);
    let p2 = StandardLayer::new(alice.pk);

    // Issue a CAT, and mint an option, and an NFT and a metadata singleton with some metadata.
    let metadata = ctx.alloc_hashed(&NftMetadata {
        data_uris: vec!["https://example.com/an/ordinary/path.png".to_string(); 50],
        ..Default::default()
    })?;

    let hint = ctx.hint(alice.puzzle_hash)?;
    let (issue_cat, cats) = Cat::single_issuance(
        ctx,
        alice.coin.coin_id(),
        None,
        100,
        Conditions::new().create_coin(alice.puzzle_hash, 100, hint),
    )?;
    let mint = NftMint::new(metadata, alice.puzzle_hash, 300, None);
    let (mint_nft, nft) = Launcher::new(alice.coin.coin_id(), 1).mint_nft(ctx, &mint)?;
    let (launch, singleton) = Launcher::new(alice.coin.coin_id(), 3)
        .create_eve_metadata_singleton(
            ctx,
            metadata,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            alice.puzzle_hash,
        )?;
    let strike_type = OptionType::Xch { amount: 1 };
    let option_info =
        OptionLauncherInfo::new(alice.puzzle_hash, alice.puzzle_hash, 10, 1, strike_type);
    let (mint_option, option) =
        OptionLauncher::with_amount(ctx, alice.coin.coin_id(), 5, option_info, 5)?
            .with_underlying(Bytes32::new([2; 32]))
            .mint(ctx)?;
    p2.spend(
        ctx,
        alice.coin,
        issue_cat
            .extend(mint_nft)
            .extend(launch)
            .extend(mint_option)
            .create_coin(alice.puzzle_hash, 500, Memos::None),
    )?;
    let xch = Coin::new(alice.coin.coin_id(), alice.puzzle_hash, 500);
    sim.spend_coins(ctx.take(), std::slice::from_ref(&alice.sk))?;

    let update = MetadataUpdate {
        kind: UriKind::Data,
        uri: "https://example.com/another.png".to_string(),
    };

    // Offer all of them, where each spend does as much as it can.
    p2.spend(
        ctx,
        xch,
        Conditions::new()
            .create_coin(SETTLEMENT, 400, Memos::None)
            .create_coin(alice.puzzle_hash, 90, hint)
            .reserve_fee(10),
    )?;

    let inner = p2.spend_with_conditions(
        ctx,
        Conditions::new()
            .create_coin(SETTLEMENT, 60, Memos::None)
            .create_coin(alice.puzzle_hash, 40, hint),
    )?;
    Cat::spend_all(ctx, &[CatSpend::new(cats[0], inner)])?;

    let updater = update.clone().spend(ctx)?;
    let (_, nft) = nft.assign_owner(
        ctx,
        &p2,
        SETTLEMENT,
        TransferNft::new(None, Vec::new(), None),
        Conditions::new().update_nft_metadata(updater.puzzle, updater.solution),
    )?;

    let updater = update.spend(ctx)?;
    let singleton =
        singleton.transfer_with_metadata(ctx, &p2, SETTLEMENT, updater, Conditions::new())?;

    let option = option.transfer(ctx, &p2, SETTLEMENT, Conditions::new())?;

    let coin_spends = ctx.take();
    assert_eq!(coin_spends.len(), 5);

    let mut total = 0;

    for coin_spend in &coin_spends {
        let consensus = consensus_cost(std::slice::from_ref(coin_spend))?;
        let (_, cost) = parse_offer_coins(ctx, std::slice::from_ref(coin_spend), block_cost())?;
        assert!(
            cost < 2 * consensus,
            "{cost} is not less than twice {consensus}"
        );
        total += cost;
    }

    // The spends share the budget, and need all of it.
    let (coins, cost) = parse_offer_coins(ctx, &coin_spends, total)?;
    assert_eq!(cost, total);
    assert_eq!(coins.xch.len(), 1);
    assert_eq!(coins.cats[&cats[0].info.asset_id].len(), 1);
    assert_eq!(coins.nfts[&nft.info.launcher_id], nft);
    assert_eq!(
        coins.metadata_singletons[&singleton.info.launcher_id],
        singleton
    );
    assert_eq!(coins.options[&option.info.launcher_id], option);
    assert_eq!(coins.fee, 10);
    assert!(matches!(
        parse_offer_coins(ctx, &coin_spends, total - 1),
        Err(DriverError::CostBudgetExceeded)
    ));

    // The same goes for the children on their own, which are only run once.
    let nft_spend = &coin_spends[2];
    let puzzle = ctx.alloc(&nft_spend.puzzle_reveal)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    let solution = ctx.alloc(&nft_spend.solution)?;
    let mut budget = CostBudget::for_runs(1);
    assert!(
        Nft::parse_child_with_transfer(ctx, nft_spend.coin, puzzle, solution, &mut budget)?
            .is_some()
    );
    let cost = block_cost() - budget.remaining();
    assert!(cost < consensus_cost(std::slice::from_ref(nft_spend))?);

    Ok(())
}

/// Spends a CAT with the p2 puzzle, whose parent has the given id.
fn spend_cat(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
    parent_id: Bytes32,
) -> anyhow::Result<Cat> {
    let info = CatInfo::new(Bytes32::new([2; 32]), None, ctx.tree_hash(p2_puzzle).into());
    let parent = Coin::new(parent_id, info.puzzle_hash().into(), 1);
    let lineage_proof = LineageProof {
        parent_parent_coin_info: parent.parent_coin_info,
        parent_inner_puzzle_hash: info.p2_puzzle_hash,
        parent_amount: parent.amount,
    };
    let coin = Coin::new(parent.coin_id(), parent.puzzle_hash, 1);
    let cat = Cat::new(coin, Some(lineage_proof), info);
    Cat::spend_all(
        ctx,
        &[CatSpend::new(cat, Spend::new(p2_puzzle, NodePtr::NIL))],
    )?;
    Ok(cat)
}

/// The spends of an offer can use up almost a block's worth of cost, even though CATs are run twice.
#[test]
fn test_offer_close_to_block_cost() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let conditions = Conditions::new().create_coin(SETTLEMENT, 1, Memos::None);
    let puzzle = costly_puzzle(&mut ctx, conditions, block_cost() - 20_000_000)?;
    let cat = spend_cat(&mut ctx, puzzle, Bytes32::new([1; 32]))?;

    let spend_bundle = SpendBundle::new(ctx.take(), Signature::default());
    let offer = Offer::from_spend_bundle(&mut ctx, &spend_bundle)?;
    assert_eq!(offer.offered_coins().cats[&cat.info.asset_id].len(), 1);
    assert_eq!(offer.cancellable_coin_spends()?.len(), 1);
    assert_eq!(offer.fee()?, 0);

    Ok(())
}

/// CATs are run twice, so each of these takes 60% of the budget.
#[test]
fn test_offer_cats_share_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let conditions = Conditions::new().create_coin(SETTLEMENT, 1, Memos::None);
    let puzzle = costly_puzzle(&mut ctx, conditions, block_cost() / 10 * 6)?;

    let cat = spend_cat(&mut ctx, puzzle, Bytes32::new([6; 32]))?;
    let one = SpendBundle::new(ctx.take(), Signature::default());
    let offer = Offer::from_spend_bundle(&mut ctx, &one)?;
    assert_eq!(offer.offered_coins().cats[&cat.info.asset_id].len(), 1);

    let _cat = spend_cat(&mut ctx, puzzle, Bytes32::new([7; 32]))?;
    let coin_spends = [one.coin_spends, ctx.take()].concat();
    let both = SpendBundle::new(coin_spends, Signature::default());
    assert!(matches!(
        Offer::from_spend_bundle(&mut ctx, &both),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// The p2 puzzles of singletons are run twice too, so each of these takes 60% of the budget.
#[rstest]
#[case::nft(nft_spend)]
#[case::option(option_spend)]
#[case::metadata_singleton(metadata_singleton_spend)]
fn test_offer_singletons_share_budget(
    #[case] spend: fn(&mut SpendContext, NodePtr) -> anyhow::Result<ParentSpend>,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let conditions = Conditions::new().create_coin(SETTLEMENT, 1, Memos::None);
    let puzzle = costly_puzzle(&mut ctx, conditions, block_cost() / 10 * 6)?;

    let (coin, puzzle, solution) = spend(&mut ctx, puzzle)?;
    let coin_spend = CoinSpend::new(
        coin,
        ctx.serialize(&puzzle.ptr())?,
        ctx.serialize(&solution)?,
    );

    let one = [coin_spend.clone()];
    let (coins, _) = parse_offer_coins(&mut ctx, &one, 2 * block_cost())?;
    assert_eq!(
        coins.nfts.len() + coins.options.len() + coins.metadata_singletons.len(),
        1
    );

    let both = [coin_spend.clone(), coin_spend];
    assert!(matches!(
        parse_offer_coins(&mut ctx, &both, 2 * block_cost()),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Spends which cost more than a block in total can't be part of the same transaction.
#[test]
fn test_offer_spends_share_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let conditions = Conditions::new().create_coin(SETTLEMENT, 1, Memos::None);
    let puzzle = costly_puzzle(&mut ctx, conditions, block_cost() / 10 * 9)?;

    let mut spend_bundle = |spends: u64| -> anyhow::Result<SpendBundle> {
        let coin_spends = (1..=spends)
            .map(|amount| coin_spend(&mut ctx, puzzle, amount))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(SpendBundle::new(coin_spends, Signature::default()))
    };
    let two_spends = spend_bundle(2)?;
    let three_spends = spend_bundle(3)?;

    // These spends are only run once, so two of them fit in the budget for parsing, but not in a block.
    let offer = Offer::from_spend_bundle(&mut ctx, &two_spends)?;
    assert_eq!(offer.offered_coins().xch.len(), 2);
    assert!(matches!(
        offer.cancellable_coin_spends(),
        Err(DriverError::CostBudgetExceeded)
    ));
    assert!(matches!(offer.fee(), Err(DriverError::CostBudgetExceeded)));

    assert!(matches!(
        Offer::from_spend_bundle(&mut ctx, &three_spends),
        Err(DriverError::CostBudgetExceeded)
    ));
    assert!(matches!(
        Offer::from_input_spend_bundle(
            &mut ctx,
            three_spends,
            RequestedPayments::new(),
            AssetInfo::new()
        ),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

const LAUNCHER_ID: Bytes32 = Bytes32::new([3; 32]);

fn lineage_proof() -> LineageProof {
    LineageProof {
        parent_parent_coin_info: Bytes32::new([4; 32]),
        parent_inner_puzzle_hash: Bytes32::new([5; 32]),
        parent_amount: 1,
    }
}

/// The spend of a singleton with the inner puzzle and solution, and its puzzle and solution.
fn singleton_spend(ctx: &mut SpendContext, inner: Spend) -> anyhow::Result<(CoinSpend, Spend)> {
    let layer = SingletonLayer::new(LAUNCHER_ID, inner.puzzle);
    let puzzle = layer.construct_puzzle(ctx)?;
    let solution = layer.construct_solution(ctx, singleton_solution(inner.solution))?;
    let mut coin_spend = coin_spend(ctx, puzzle, 1)?;
    coin_spend.solution = ctx.serialize(&solution)?;
    Ok((coin_spend, Spend::new(puzzle, solution)))
}

/// Parses the spend of a DID whose p2 puzzle is `p2_puzzle`.
fn parse_did(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<(), DriverError>> {
    let layer = DidLayer::new(LAUNCHER_ID, None, 1, HashedPtr::NIL, p2_puzzle);
    let inner = layer.construct_spend(ctx, DidSolution::Spend(NodePtr::NIL))?;
    let (coin_spend, spend) = singleton_spend(ctx, inner)?;
    let puzzle = Puzzle::parse(ctx, spend.puzzle);
    Ok(Did::parse_child(
        ctx,
        coin_spend.coin,
        puzzle,
        spend.solution,
        coin_spend.coin,
    )
    .map(|did| assert!(did.is_some())))
}

// The signature is the same as the other parsers.
#[allow(clippy::unnecessary_wraps)]
fn parse_clawbacks(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<(), DriverError>> {
    let puzzle = Puzzle::parse(ctx, p2_puzzle);
    Ok(Clawback::parse_children(ctx, puzzle, NodePtr::NIL)
        .map(|clawbacks| assert_eq!(clawbacks, Some(Vec::new()))))
}

fn parse_p2_parent(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<(), DriverError>> {
    let coin = coin_spend(ctx, p2_puzzle, 1)?.coin;
    let puzzle = Puzzle::parse(ctx, p2_puzzle);
    Ok(
        P2ParentCoin::parse_children(ctx, coin, puzzle, NodePtr::NIL)
            .map(|children| assert!(children.is_empty())),
    )
}

fn parse_partial_offer(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<(), DriverError>> {
    let maker_spend = coin_spend(ctx, p2_puzzle, 1)?;
    let info = PartialOfferInfo::from_amounts(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        Bytes32::default(),
        NonZeroU64::MIN,
        NonZeroU64::MIN,
    );
    let coin = Coin::new(maker_spend.coin.coin_id(), info.puzzle_hash(), 1);
    let mut spend_bundle =
        PartialOfferBundle::from_coin(PartialOffer::new(coin, None, info)).to_spend_bundle(ctx)?;
    spend_bundle.coin_spends.push(maker_spend);

    // The offer coin isn't created by the spend.
    Ok(
        match PartialOfferBundle::from_spend_bundle(ctx, &spend_bundle) {
            Err(DriverError::PartialOfferNotCreated) => Ok(()),
            result => result.map(|_| panic!("the offer coin isn't created")),
        },
    )
}

fn reward_distributor_constants() -> RewardDistributorConstants {
    RewardDistributorConstants::without_launcher_id(
        RewardDistributorType::Managed {
            manager_singleton_launcher_id: Bytes32::default(),
        },
        Bytes32::default(),
        100,
        1,
        0,
        1,
        false,
        100,
        100,
        Bytes32::default(),
    )
    .with_launcher_id(LAUNCHER_ID)
}

fn parse_reward_distributor(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<(), DriverError>> {
    let (coin_spend, _) = singleton_spend(ctx, Spend::new(p2_puzzle, NodePtr::NIL))?;
    // The coin that's created isn't the distributor.
    Ok(
        match RewardDistributor::from_eve_coin_spend(
            ctx,
            reward_distributor_constants(),
            RewardDistributorState::initial(0),
            &coin_spend,
            Bytes32::default(),
            lineage_proof(),
        ) {
            Err(DriverError::Custom(_)) => Ok(()),
            result => result.map(|_| panic!("the distributor isn't created")),
        },
    )
}

/// Parses the spend of a vault whose delegated puzzle is `p2_puzzle`.
fn parse_medieval_vault(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<MedievalVault, DriverError>> {
    let inner = MOfNLayer::new(1, vec![public_key()]).construct_spend(
        ctx,
        P2MOfNDelegateDirectSolution {
            selectors: vec![true],
            delegated_puzzle: p2_puzzle,
            delegated_solution: NodePtr::NIL,
        },
    )?;
    let (coin_spend, _) = singleton_spend(ctx, inner)?;
    Ok(MedievalVault::from_parent_spend(ctx, &coin_spend).map(Option::unwrap))
}

fn datastore_spend(ctx: &mut SpendContext, inner: Spend) -> anyhow::Result<CoinSpend> {
    let state_layer = NftStateLayer::new(
        <DatastoreMetadata as MetadataWithRootHash>::root_hash_only(Bytes32::default()),
        DL_METADATA_UPDATER_PUZZLE_HASH.into(),
        inner.puzzle,
    );
    let state_spend = state_layer.construct_spend(
        ctx,
        NftStateLayerSolution {
            inner_solution: inner.solution,
        },
    )?;
    Ok(singleton_spend(ctx, state_spend)?.0)
}

/// Parses the spend of a datastore whose owner puzzle is `p2_puzzle`, without a delegation layer.
fn parse_datastore(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<Datastore, DriverError>> {
    let coin_spend = datastore_spend(ctx, Spend::new(p2_puzzle, NodePtr::NIL))?;
    Ok(Datastore::from_spend(ctx, &coin_spend, &[]).map(Option::unwrap))
}

/// Parses the spend of a datastore whose owner puzzle is `p2_puzzle`, with a delegation layer.
fn parse_delegated_datastore(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<Datastore, DriverError>> {
    let owner_puzzle_hash = ctx.tree_hash(p2_puzzle).into();
    let puzzle = ctx.curry(DelegationLayerArgs::new(
        LAUNCHER_ID,
        owner_puzzle_hash,
        Bytes32::default(),
    ))?;
    let solution = ctx.alloc(&DelegationLayerSolution {
        merkle_proof: None,
        puzzle_reveal: p2_puzzle,
        puzzle_solution: NodePtr::NIL,
    })?;
    let coin_spend = datastore_spend(ctx, Spend::new(puzzle, solution))?;
    Ok(Datastore::from_spend(ctx, &coin_spend, &[]).map(Option::unwrap))
}

/// A spend of the layers, and its coin.
fn layer_spend<L: Layer>(
    ctx: &mut SpendContext,
    layers: &L,
    solution: L::Solution,
) -> anyhow::Result<ParentSpend> {
    let spend = layers.construct_spend(ctx, solution)?;
    let coin = coin_spend(ctx, spend.puzzle, 1)?.coin;
    Ok((coin, Puzzle::parse(ctx, spend.puzzle), spend.solution))
}

fn singleton_solution<T>(inner_solution: T) -> SingletonSolution<T> {
    SingletonSolution {
        lineage_proof: Proof::Lineage(lineage_proof()),
        amount: 1,
        inner_solution,
    }
}

fn parse_cat(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<Vec<Cat>, DriverError>> {
    let _cat = spend_cat(ctx, p2_puzzle, Bytes32::default())?;
    let coin_spend = ctx.take().remove(0);
    let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    let solution = ctx.alloc(&coin_spend.solution)?;
    Ok(Cat::parse_children(ctx, coin_spend.coin, puzzle, solution).map(Option::unwrap))
}

/// A spend of an NFT whose p2 puzzle is `p2_puzzle`.
fn nft_spend(ctx: &mut SpendContext, p2_puzzle: NodePtr) -> anyhow::Result<ParentSpend> {
    let layers = NftInfo::new(
        LAUNCHER_ID,
        HashedPtr::NIL,
        Bytes32::default(),
        None,
        Bytes32::default(),
        0,
        ctx.tree_hash(p2_puzzle).into(),
    )
    .into_layers(p2_puzzle);
    let solution = singleton_solution(NftStateLayerSolution {
        inner_solution: NftOwnershipLayerSolution {
            inner_solution: NodePtr::NIL,
        },
    });
    layer_spend(ctx, &layers, solution)
}

fn parse_nft(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<Nft, DriverError>> {
    let (coin, puzzle, solution) = nft_spend(ctx, p2_puzzle)?;
    Ok(Nft::parse_child(ctx, coin, puzzle, solution).map(Option::unwrap))
}

/// A spend of an option contract whose p2 puzzle is `p2_puzzle`.
fn option_spend(ctx: &mut SpendContext, p2_puzzle: NodePtr) -> anyhow::Result<ParentSpend> {
    let layers = OptionInfo::new(
        LAUNCHER_ID,
        Bytes32::default(),
        Bytes32::default(),
        ctx.tree_hash(p2_puzzle).into(),
    )
    .into_layers(p2_puzzle);
    let solution = singleton_solution(OptionContractSolution::new(NodePtr::NIL));
    layer_spend(ctx, &layers, solution)
}

fn parse_option(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<OptionContract, DriverError>> {
    let (coin, puzzle, solution) = option_spend(ctx, p2_puzzle)?;
    Ok(OptionContract::parse_child(ctx, coin, puzzle, solution).map(Option::unwrap))
}

/// A spend of a metadata singleton whose p2 puzzle is `p2_puzzle`.
fn metadata_singleton_spend(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<ParentSpend> {
    let layers = MetadataSingletonInfo::new(
        LAUNCHER_ID,
        HashedPtr::NIL,
        Bytes32::default(),
        ctx.tree_hash(p2_puzzle).into(),
    )
    .into_layers(p2_puzzle);
    let solution = singleton_solution(NftStateLayerSolution {
        inner_solution: NodePtr::NIL,
    });
    layer_spend(ctx, &layers, solution)
}

fn parse_metadata_singleton(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<MetadataSingleton, DriverError>> {
    let (coin, puzzle, solution) = metadata_singleton_spend(ctx, p2_puzzle)?;
    Ok(MetadataSingleton::parse_child(ctx, coin, puzzle, solution).map(Option::unwrap))
}

// The signatures are the same as the other parsers.
#[allow(clippy::unnecessary_wraps)]
fn parse_delegated(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<Vec<Condition>, DriverError>> {
    Ok(parse_delegated_spend(
        ctx,
        Spend::new(p2_puzzle, NodePtr::NIL),
    ))
}

#[allow(clippy::unnecessary_wraps)]
fn parse_inner(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<InnerSpend, DriverError>> {
    let puzzle = Puzzle::parse(ctx, p2_puzzle);
    Ok(parse_inner_spend(
        &Reveals::default(),
        ctx,
        puzzle,
        NodePtr::NIL,
    ))
}

fn parse_streamed_asset(
    ctx: &mut SpendContext,
    p2_puzzle: NodePtr,
) -> anyhow::Result<Result<(), DriverError>> {
    let coin_spend = coin_spend(ctx, p2_puzzle, 1)?;
    Ok(StreamedAsset::from_parent_spend(ctx, &coin_spend)
        .map(|result| assert_eq!(result, (None, false, 0))))
}

/// Every parser that takes a spend has a limit on the conditions that it outputs.
#[rstest]
#[case::cat(parse_cat)]
#[case::nft(parse_nft)]
#[case::option(parse_option)]
#[case::metadata_singleton(parse_metadata_singleton)]
#[case::did(parse_did)]
#[case::clawbacks(parse_clawbacks)]
#[case::p2_parent(parse_p2_parent)]
#[case::partial_offer(parse_partial_offer)]
#[case::streamed_asset(parse_streamed_asset)]
#[case::reward_distributor(parse_reward_distributor)]
#[case::medieval_vault(parse_medieval_vault)]
#[case::datastore(parse_datastore)]
#[case::delegated_datastore(parse_delegated_datastore)]
#[case::delegated_spend(parse_delegated)]
#[case::inner_spend(parse_inner)]
fn test_parsers_limit_conditions<T>(
    #[case] parse: fn(&mut SpendContext, NodePtr) -> anyhow::Result<Result<T, DriverError>>,
) -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let hint = ctx.hint(Bytes32::default())?;
    let create_coin = Condition::<NodePtr>::create_coin(Bytes32::default(), 1, hint);
    let create_coin = ctx.alloc(&create_coin)?;

    // Datastores have twice the budget, so this is too many for them as well.
    let agg_sig = Condition::<NodePtr>::agg_sig_unsafe(public_key(), Bytes::default());
    let agg_sig = ctx.alloc(&agg_sig)?;
    let mut puzzle = |agg_sigs: usize| {
        let mut conditions = vec![agg_sig; agg_sigs];
        conditions.push(create_coin);
        ctx.alloc(&clvm_quote!(conditions))
    };
    let allowed = puzzle(100)?;
    let too_many = puzzle(20_000)?;

    parse(&mut ctx, allowed)??;
    assert!(matches!(
        parse(&mut ctx, too_many)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// The owner puzzle of a datastore with a delegation layer is run twice, so it can still use most of a block.
#[test]
fn test_delegated_datastore_close_to_block_cost() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let conditions = Conditions::new().create_coin(Bytes32::new([6; 32]), 1, Memos::None);
    let puzzle = costly_puzzle(&mut ctx, conditions.clone(), block_cost() / 10 * 9)?;

    let datastore = parse_delegated_datastore(&mut ctx, puzzle)??;
    assert_eq!(datastore.info.owner_puzzle_hash, Bytes32::new([6; 32]));

    // This fits in the budget once, but not twice.
    let puzzle = costly_puzzle(&mut ctx, conditions, block_cost() / 10 * 11)?;
    assert!(matches!(
        parse_delegated_datastore(&mut ctx, puzzle)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// The metadata updater is charged to the same budget as the p2 puzzle.
#[test]
fn test_metadata_singleton_updater_shares_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();

    let mut parse = |cost: u64| -> anyhow::Result<Result<_, DriverError>> {
        let output = NewMetadataOutput {
            metadata_info: NewMetadataInfo {
                new_metadata: 42,
                new_updater_puzzle_hash: Bytes32::default(),
            },
            conditions: (),
        };
        let updater = costly_puzzle(&mut ctx, output, cost)?;
        let conditions = Conditions::new()
            .create_coin(Bytes32::default(), 1, Memos::None)
            .update_nft_metadata(updater, NodePtr::NIL);
        let p2_puzzle = costly_puzzle(&mut ctx, conditions, cost)?;
        let info = MetadataSingletonInfo::new(
            LAUNCHER_ID,
            HashedPtr::NIL,
            ctx.tree_hash(updater).into(),
            ctx.tree_hash(p2_puzzle).into(),
        );
        Ok(info.child_from_p2_spend(&mut ctx, Spend::new(p2_puzzle, NodePtr::NIL)))
    };

    assert!(parse(block_cost() / 10 * 4)??.is_some());
    assert!(matches!(
        parse(block_cost() / 10 * 6)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Copying the new metadata is charged to the same budget as running the owner puzzle.
#[test]
fn test_datastore_metadata_shares_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();

    let mut parse = |label: usize| -> anyhow::Result<Result<_, DriverError>> {
        let metadata = DatastoreMetadata {
            label: Some("a".repeat(label)),
            ..DatastoreMetadata::root_hash_only(Bytes32::default())
        };
        let update = Datastore::new_metadata_condition(&mut ctx, metadata)?;
        let conditions = Conditions::new()
            .create_coin(Bytes32::default(), 1, Memos::None)
            .with(update);
        let puzzle = costly_puzzle(&mut ctx, conditions, 2 * block_cost() - 3_000_000)?;
        parse_datastore(&mut ctx, puzzle)
    };

    assert_eq!(parse(1000)??.info.metadata.label, Some("a".repeat(1000)));
    assert!(matches!(
        parse(200_000)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// A datastore can have a long list of delegated puzzles in its memos, which is parsed in linear time.
#[test]
fn test_datastore_with_many_delegated_puzzles() -> anyhow::Result<()> {
    let mut memos = vec![LAUNCHER_ID.into(), Bytes::from(vec![7; 32])];
    for i in 0..400_000_u64 {
        let hash: Bytes32 = i.tree_hash().into();
        memos.extend([Bytes::from(vec![HintType::WriterPuzzle as u8]), hash.into()]);
    }

    let start = Instant::now();
    let datastore = Datastore::build_datastore(
        Coin::new(Bytes32::default(), Bytes32::default(), 1),
        LAUNCHER_ID,
        Proof::Lineage(lineage_proof()),
        DatastoreMetadata::root_hash_only(Bytes32::default()),
        Bytes32::default(),
        memos,
    )?;
    assert_eq!(datastore.info.delegated_puzzles.len(), 400_000);
    assert!(!datastore.info.matches_puzzle_hash(Bytes32::default())?);
    assert!(start.elapsed() < Duration::from_secs(30));

    Ok(())
}

/// Every delegated puzzle in the memos of a datastore has to be hashed, so they're charged for that too.
#[test]
fn test_delegated_puzzles_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let hint_type = ctx.alloc(&Bytes::from(vec![HintType::WriterPuzzle as u8]))?;
    let hash = ctx.alloc(&Bytes32::new([7; 32]))?;

    let mut parse = |delegated_puzzles: usize| -> anyhow::Result<Result<_, DriverError>> {
        let memos = [ctx.alloc(&LAUNCHER_ID)?, hash]
            .into_iter()
            .chain([hint_type, hash].repeat(delegated_puzzles));
        let memos = ctx.alloc(&memos.collect::<Vec<_>>())?;
        let conditions = Conditions::new().create_coin(Bytes32::default(), 1, Memos::Some(memos));
        // This leaves enough of the budget to copy all of the memos, but not to hash them.
        let puzzle = costly_puzzle(&mut ctx, conditions, 2 * block_cost() - 200_000_000)?;
        parse_datastore(&mut ctx, puzzle)
    };

    // The memos don't match the coin, which is only checked once they're parsed.
    assert!(matches!(parse(1000)?, Err(DriverError::WrongPuzzleHash)));
    assert!(matches!(
        parse(10_000)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Conditions that share a message are only parsed if they can belong to the terms of a partial offer.
#[test]
fn test_partial_offer_conditions_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let info =
        |ctx: &SpendContext, puzzle| PartialOfferInfo::parse_persistent_conditions(ctx, puzzle);

    let terms = Conditions::new()
        .assert_before_seconds_absolute(5)
        .reserve_fee(7);
    let puzzle = ctx.alloc(&clvm_quote!(terms))?;
    assert_eq!(info(&ctx, puzzle)?, (Some(5), Some(7)));

    // Copying the message for each of these would take 1 TB of memory.
    let message = ctx.alloc(&Bytes::new(vec![1; 1_000_000]))?;
    let condition = ctx.alloc(&clvm_list!(60, message))?;
    let puzzle = ctx.alloc(&clvm_quote!(vec![condition; 1_000_000]))?;
    assert!(matches!(
        info(&ctx, puzzle),
        Err(DriverError::UnsupportedPartialOfferConditions)
    ));

    Ok(())
}

/// The layers that contain a list of conditions or payments copy them.
#[test]
fn test_layers_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let message = ctx.alloc(&Bytes::new(vec![1; 1_000_000]))?;
    let condition = ctx.alloc(&clvm_list!(60, message))?;
    let payment = Payment::new(Bytes32::default(), 1, Memos::None);
    let payment = ctx.alloc(&payment)?;

    let mut parse = |count: usize| -> anyhow::Result<[Result<(), DriverError>; 4]> {
        let conditions = vec![condition; count];
        let quoted = ctx.alloc(&clvm_quote!(conditions.clone()))?;
        let scheduler = ctx.curry(StateSchedulerLayerArgs {
            singleton_mod_hash: SINGLETON_TOP_LAYER_V1_1_HASH.into(),
            receiver_singleton_struct_hash: Bytes32::default(),
            prefix_and_message: Bytes::default(),
            inner_puzzle: quoted,
        })?;
        let delegated = ctx.alloc(&clvm_list!(conditions))?;
        let notarized_payment = clvm_tuple!(Bytes32::default(), vec![payment; count]);
        let notarized_payment = ctx.alloc(&notarized_payment)?;
        let payments = ctx.alloc(&vec![notarized_payment; count])?;

        Ok([
            ConditionsLayer::<NodePtr>::parse_puzzle(&ctx, Puzzle::parse(&ctx, quoted)).map(drop),
            StateSchedulerLayer::parse_puzzle(&ctx, Puzzle::parse(&ctx, scheduler)).map(drop),
            P2DelegatedConditionsLayer::parse_solution(&ctx, delegated).map(drop),
            SettlementLayer::parse_solution(&ctx, payments).map(drop),
        ])
    };

    // The state scheduler's conditions aren't the ones it needs, which is only checked once they're parsed.
    let [conditions, scheduler, delegated, settlement] = parse(100)?;
    conditions?;
    assert!(matches!(scheduler, Err(DriverError::NonStandardLayer)));
    delegated?;
    settlement?;

    for result in parse(3000)? {
        assert!(matches!(result, Err(DriverError::CostBudgetExceeded)));
    }

    // The oracle layer always has two conditions.
    let puzzle = ctx.alloc(&clvm_quote!(vec![condition; 1_000_000]))?;
    assert_eq!(
        OracleLayer::parse_puzzle(&ctx, Puzzle::parse(&ctx, puzzle))?,
        None
    );

    Ok(())
}

/// Offers with many coins are combined, and their royalties are matched, in linear time.
#[test]
fn test_offers_with_many_coins() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let id = |i: u64| -> Bytes32 { i.tree_hash().into() };

    let coins = |start: u64| {
        let mut coins = OfferCoins::new();
        for i in start..start + 20_000 {
            coins.xch.push(Coin::new(id(i), SETTLEMENT, 1));
            let info = CatInfo::new(id(0), None, SETTLEMENT);
            let coin = Coin::new(id(i), info.puzzle_hash().into(), 1);
            coins
                .cats
                .entry(id(0))
                .or_default()
                .push(Cat::new(coin, None, info));
        }
        coins
    };

    let start = Instant::now();
    let mut combined = coins(0);
    combined.extend(coins(20_000))?;
    assert_eq!(combined.xch.len(), 40_000);
    assert_eq!(combined.cats[&id(0)].len(), 40_000);
    assert!(matches!(
        combined.extend(coins(39_999)),
        Err(DriverError::ConflictingOfferInputs)
    ));

    // An NFT that reveals a trade price for each of many CATs, where half of the royalties are already paid. It also
    // reveals many for XCH, where all of the royalties are the same.
    let nft_info = NftInfo::new(
        LAUNCHER_ID,
        HashedPtr::NIL,
        Bytes32::default(),
        None,
        id(1),
        1000,
        SETTLEMENT,
    );
    let mut asset_info = AssetInfo::new();
    let mut offered = OfferCoins::new();
    offered.nfts.insert(
        LAUNCHER_ID,
        Nft::new(
            Coin::new(Bytes32::default(), nft_info.puzzle_hash().into(), 1),
            Proof::Lineage(lineage_proof()),
            nft_info,
        ),
    );

    for i in 0..10_000 {
        asset_info.insert_cat(id(i), CatAssetInfo::new(None))?;
        let puzzle_hash = asset_info.settlement_puzzle_hash(Some(id(i)))?;
        offered
            .nft_trade_prices
            .entry(LAUNCHER_ID)
            .or_default()
            .push(TradePrice::new(1000, puzzle_hash));

        if i % 2 == 0 {
            let payment = RoyaltyInfo::new(LAUNCHER_ID, id(1), 1000).payment(&mut ctx, 100)?;
            offered
                .prepaid_royalties
                .fungible_mut(Some(id(i)))
                .push(payment);
        }
    }

    offered
        .nft_trade_prices
        .entry(LAUNCHER_ID)
        .or_default()
        .extend(vec![TradePrice::new(1000, SETTLEMENT); 300_000]);
    for _ in 0..14_000 {
        let payment = RoyaltyInfo::new(LAUNCHER_ID, id(1), 1000).payment(&mut ctx, 99)?;
        offered.prepaid_royalties.xch.push(payment);
    }

    let offer = Offer::new(
        SpendBundle::new(Vec::new(), Signature::default()),
        offered,
        RequestedPayments::new(),
        asset_info,
    );
    let amounts = offer.requested_royalty_amounts()?;
    assert_eq!(amounts.xch, 100);
    assert_eq!(amounts.cats.len(), 5000);
    assert_eq!(amounts.cats.get(&id(1)), Some(&100));
    assert_eq!(amounts.cats.get(&id(2)), None);
    assert!(start.elapsed() < Duration::from_secs(30));

    Ok(())
}

/// Notarized payments can share the same list of payments, and each of them is copied.
#[test]
fn test_repeated_payments_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let coin = coin_spend(&mut ctx, settlement, 1)?.coin;
    let puzzle = Puzzle::parse(&ctx, settlement);

    let mut solution = |size: usize| {
        let payment = Payment::new(Bytes32::default(), 1, Memos::None);
        let payment = ctx.alloc(&payment)?;
        let notarized_payment = clvm_tuple!(Bytes32::default(), vec![payment; size]);
        let notarized_payment = ctx.alloc(&notarized_payment)?;
        ctx.alloc(&vec![notarized_payment; size])
    };
    let fits = solution(50)?;
    let too_many = solution(3000)?;

    let mut requested = RequestedPayments::new();
    requested.parse(&ctx, &mut AssetInfo::new(), puzzle, fits)?;
    assert_eq!(requested.xch.len(), 50);
    assert!(matches!(
        requested.parse(&ctx, &mut AssetInfo::new(), puzzle, too_many),
        Err(DriverError::CostBudgetExceeded)
    ));

    // The settlement puzzle hashes the memos of a payment, so they can't be too large either.
    let memos = Memos::Some(shared_tree(&mut ctx, 1000));
    let payment = Payment::new(Bytes32::default(), 1, memos);
    let large_memos = ctx.alloc(&[clvm_list!(Bytes32::default(), payment)])?;
    assert!(matches!(
        requested.parse(&ctx, &mut AssetInfo::new(), puzzle, large_memos),
        Err(DriverError::CostBudgetExceeded)
    ));

    let mut parse_offered = |solution: NodePtr, max_cost: u64| {
        OfferCoins::new().parse_with_budget(
            &mut ctx,
            &mut AssetInfo::new(),
            &HashSet::new(),
            coin,
            puzzle,
            solution,
            &mut budget(max_cost),
        )
    };
    parse_offered(fits, 2 * block_cost())?;
    assert!(matches!(
        parse_offered(too_many, 2 * block_cost()),
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// An offer can't request more payments than fit in a block, in total for every asset. Each payment has a different
/// nonce but creates the same coin, so taking the offer needs a separate settlement coin for each.
#[test]
fn test_requested_payments_share_budget() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();

    let mut parse = |payments: u64| -> anyhow::Result<Result<Offer, DriverError>> {
        let mut requested = RequestedPayments::new();
        let mut asset_info = AssetInfo::new();
        let asset_id = Bytes32::new([1; 32]);
        asset_info.insert_cat(asset_id, CatAssetInfo::new(None))?;

        for i in 0..payments {
            let asset_id = (i % 2 == 0).then_some(asset_id);
            let payment = Payment::new(Bytes32::default(), 1, Memos::None);
            requested
                .fungible_mut(asset_id)
                .push(NotarizedPayment::new(i.tree_hash().into(), vec![payment]));
        }

        let spend_bundle = SpendBundle::new(Vec::new(), Signature::default());
        let offer = Offer::new(spend_bundle, OfferCoins::new(), requested, asset_info);
        let spend_bundle = offer.to_spend_bundle(&mut ctx)?;
        Ok(Offer::from_spend_bundle(&mut ctx, &spend_bundle))
    };

    // The highest number of coins that consensus allows in a block after the 3.0 hard fork is 8148.
    let offer = parse(8000)??;
    assert_eq!(offer.requested_payments().xch.len(), 4000);
    assert!(matches!(parse(8149)?, Err(DriverError::CostBudgetExceeded)));

    Ok(())
}

/// A puzzle that creates a coin with memos that repeat the same large value, which is small when it's serialized.
fn repeated_memos(ctx: &mut SpendContext, memos: usize) -> anyhow::Result<NodePtr> {
    let mut list = NodePtr::NIL;
    for _ in 0..memos {
        list = ctx.alloc(&clvm_list!(4, 1, list))?;
    }

    // (c (c (q . 51) (c (q . puzzle_hash) (c (q . 1) (c list ())))) ())
    let condition = clvm_list!(
        4,
        clvm_quote!(51),
        clvm_list!(
            4,
            clvm_quote!(Bytes32::default()),
            clvm_list!(4, clvm_quote!(1), clvm_list!(4, list, ()))
        )
    );
    let body = clvm_list!(4, condition, ());
    let memo = clvm_quote!(Bytes::new(vec![1; 65_536]));
    Ok(ctx.alloc(&clvm_list!(2, clvm_quote!(body), memo))?)
}

#[test]
fn test_datastore_memos_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();

    // The memos don't describe a datastore, so they're rejected once they're parsed.
    let puzzle = repeated_memos(&mut ctx, 100)?;
    let result = parse_datastore(&mut ctx, puzzle)?;
    assert!(!matches!(
        result,
        Ok(_) | Err(DriverError::CostBudgetExceeded)
    ));

    let puzzle = repeated_memos(&mut ctx, 40_000)?;
    assert!(matches!(
        parse_datastore(&mut ctx, puzzle)?,
        Err(DriverError::CostBudgetExceeded)
    ));

    Ok(())
}

/// Only public keys are slow to parse, so other memos are left to the limit on running the puzzle.
#[test]
fn test_medieval_vault_memos() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let key = ctx.alloc(&public_key())?;
    let not_key = ctx.alloc(&Bytes::new(vec![1; 48]))?;

    let mut parse = |memos: Vec<NodePtr>| -> anyhow::Result<Result<usize, DriverError>> {
        let memos = ctx.alloc(&clvm_tuple!(LAUNCHER_ID, 1, memos))?;
        let conditions = Conditions::new().create_coin(Bytes32::default(), 1, Memos::Some(memos));
        let puzzle = ctx.alloc(&clvm_quote!(conditions))?;
        Ok(parse_medieval_vault(&mut ctx, puzzle)?.map(|vault| vault.info.public_key_list.len()))
    };

    assert_eq!(parse(vec![key; 5])??, 5);

    // Other memos don't change the keys, however many there are.
    assert_eq!(parse(vec![NodePtr::NIL; 50_000])??, 1);

    // This is more keys than fit in a block. They start with one that's invalid, so that they aren't all parsed if
    // there's no limit.
    let mut keys = vec![key; 25_000];
    keys[0] = not_key;
    assert!(matches!(parse(keys)?, Err(DriverError::CostBudgetExceeded)));

    Ok(())
}

#[test]
fn test_bulletin_messages_are_limited() -> anyhow::Result<()> {
    let mut ctx = SpendContext::new();
    let content = ctx.alloc(&Bytes::new(vec![b'a'; 1_000_000]))?;
    let remark = ctx.alloc(&clvm_list!(1, "topic", content))?;

    let mut parse = |messages: usize| -> anyhow::Result<Result<_, DriverError>> {
        let inner_puzzle = ctx.alloc(&clvm_quote!(vec![remark; messages]))?;
        let puzzle = BulletinLayer::new(inner_puzzle).construct_puzzle(&mut ctx)?;
        let coin = Coin::new(Bytes32::default(), ctx.tree_hash(puzzle).into(), 0);
        let puzzle = Puzzle::parse(&ctx, puzzle);
        Ok(Bulletin::parse(&mut ctx, coin, puzzle, NodePtr::NIL))
    };

    assert_eq!(parse(100)??.unwrap().0.messages.len(), 100);
    assert!(matches!(parse(2000)?, Err(DriverError::CostBudgetExceeded)));

    Ok(())
}
