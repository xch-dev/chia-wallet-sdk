//! Tests that spends the action puzzles accept are parsed, and that only what they did is reported.

use std::slice;

use chia_bls::Signature;
use chia_protocol::{Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::{
    LineageProof, Memos, Proof,
    singleton::{SingletonArgs, SingletonStruct},
};
use chia_puzzles::SINGLETON_LAUNCHER_HASH;
use chia_sdk_test::Simulator;
use chia_sdk_types::{
    Condition, Conditions, MerkleProof, MerkleTree,
    puzzles::{
        CatalogSlotValue, CompactCoinProof, CompactLineageProof, DefaultCatMakerArgs,
        IntermediaryCoinProof, NftLauncherProof, PuzzleAndSolution, RawActionLayerSolution,
        RewardDistributorAddIncentivesActionArgs, RewardDistributorAmount,
        RewardDistributorCatLockingPuzzleSolution, RewardDistributorCommitmentSlotValue,
        RewardDistributorDepositSlotAsset, RewardDistributorDepositSlotValue,
        RewardDistributorEntrySlotValue, RewardDistributorInitiatePayoutWithoutApprovalActionArgs,
        RewardDistributorRewardSlotValue, RewardDistributorSlotNonce, SLOT32_MAX_VALUE,
        SLOT32_MIN_VALUE, SlotNeigborsInfo, XchandlesExtendActionSolution,
        XchandlesFactorPricingPuzzleArgs, XchandlesHandleSlotValue, XchandlesUpdateSlotValue,
    },
};
use clvm_traits::{ToClvm, clvm_list, clvm_quote, clvm_tuple};
use clvm_utils::ToTreeHash;
use clvmr::NodePtr;

use num_bigint::BigInt;
use rstest::rstest;

use crate::{
    Cat, CatInfo, CatSpend, CatalogActionLog, CatalogRefundAction, CatalogRegisterAction,
    CatalogRegistry, CatalogRegistryConstants, CatalogRegistryInfo, CatalogRegistryState,
    DriverError, Layer, Puzzle, Reserve, RevocationLayer, RewardDistributor,
    RewardDistributorActionLog, RewardDistributorCommitIncentivesAction,
    RewardDistributorConstants, RewardDistributorInfo, RewardDistributorInitiatePayoutAction,
    RewardDistributorNewEpochAction, RewardDistributorPendingSpendInfo,
    RewardDistributorRefreshAction, RewardDistributorRemoveEntryAction,
    RewardDistributorStakeAction, RewardDistributorState, RewardDistributorSyncAction,
    RewardDistributorType, RewardDistributorUnparsedActionLog, RewardDistributorUnstakeAction,
    RewardDistributorWithdrawIncentivesAction, SingletonAction, Slot, Spend, SpendContext,
    XchandlesActionLog, XchandlesConstants, XchandlesExecuteUpdateAction, XchandlesExpireAction,
    XchandlesExpirePricingPuzzle, XchandlesExtendAction, XchandlesInitiateUpdateAction,
    XchandlesOracleAction, XchandlesRefundAction, XchandlesRegisterAction, XchandlesRegistry,
    XchandlesRegistryInfo, XchandlesRegistryState,
};

/// How many slots a spend uses that can't be represented, so they aren't reported.
#[derive(Debug, Clone, Copy)]
struct Unreported {
    spent: usize,
    created: usize,
}

impl Unreported {
    const NONE: Self = Self::new(0, 0);

    const fn new(spent: usize, created: usize) -> Self {
        Self { spent, created }
    }
}

fn proof() -> Proof {
    Proof::Lineage(LineageProof {
        parent_parent_coin_info: Bytes32::new([90; 32]),
        parent_inner_puzzle_hash: Bytes32::new([91; 32]),
        parent_amount: 1,
    })
}

/// Runs a singleton spend and returns its conditions, which must recreate the singleton with
/// `child_puzzle_hash`.
fn run_singleton(
    ctx: &mut SpendContext,
    spend: &CoinSpend,
    child_puzzle_hash: Bytes32,
) -> anyhow::Result<Vec<Condition>> {
    let puzzle = ctx.alloc(&spend.puzzle_reveal)?;
    let solution = ctx.alloc(&spend.solution)?;
    let output = ctx.run(puzzle, solution)?;
    let conditions = ctx.extract::<Vec<Condition>>(output)?;

    assert_eq!(
        created_puzzle_hashes(&conditions, 1),
        [child_puzzle_hash],
        "the parsed child doesn't match the singleton that the puzzle creates"
    );

    Ok(conditions)
}

fn created_puzzle_hashes(conditions: &[Condition], amount: u64) -> Vec<Bytes32> {
    conditions
        .iter()
        .filter_map(Condition::as_create_coin)
        .filter(|create_coin| create_coin.amount == amount)
        .map(|create_coin| create_coin.puzzle_hash)
        .collect()
}

fn sorted(mut puzzle_hashes: Vec<Bytes32>) -> Vec<Bytes32> {
    puzzle_hashes.sort();
    puzzle_hashes
}

fn xchandles_registry() -> XchandlesRegistry {
    let info = XchandlesRegistryInfo::new(
        XchandlesRegistryState::from(
            Bytes32::new([1; 32]).tree_hash().into(),
            1000,
            366 * 24 * 60 * 60,
        ),
        XchandlesConstants::new(
            Bytes32::new([2; 32]),
            Bytes32::new([3; 32]),
            4,
            Bytes32::new([4; 32]),
        ),
    );
    let coin = Coin::new(Bytes32::new([5; 32]), info.puzzle_hash().into(), 1);

    XchandlesRegistry::new(coin, proof(), info)
}

/// Asserts that `reported` slots were created, and that `unreported` other ones were too.
fn assert_created_slots(conditions: &[Condition], reported: Vec<Bytes32>, unreported: usize) {
    let mut created = created_puzzle_hashes(conditions, 0);
    let created_count = created.len();
    created.retain(|puzzle_hash| reported.contains(puzzle_hash));
    assert_eq!(created_count - created.len(), unreported);
    assert_eq!(sorted(created), sorted(reported));
}

/// Asserts that a singleton spends the `reported` slots, which it does by sending them a message, and
/// that it spends `unreported` other ones too.
fn assert_spent_slots(
    ctx: &SpendContext,
    conditions: &[Condition],
    reported: Vec<Bytes32>,
    unreported: usize,
) {
    let mut spent = conditions
        .iter()
        .filter_map(Condition::as_send_message)
        .filter(|message| message.mode == 18 && message.message.is_empty())
        .filter_map(|message| ctx.extract::<Bytes32>(*message.data.first()?).ok())
        .collect::<Vec<_>>();

    for puzzle_hash in reported {
        let index = spent
            .iter()
            .position(|spent| *spent == puzzle_hash)
            .expect("a slot is reported but not spent");
        spent.swap_remove(index);
    }

    assert_eq!(
        spent.len(),
        unreported,
        "a different number of slots is spent but not reported"
    );
}

fn spend_xchandles_registry(ctx: &mut SpendContext, action: Spend) -> anyhow::Result<CoinSpend> {
    let mut registry = xchandles_registry();
    registry.pending_spend.actions.push(action);
    let _ = registry.finish_spend(ctx)?;
    let [spend] = ctx.take().try_into().expect("only the registry is spent");
    Ok(spend)
}

/// Spends the registry with an action, then parses the spend and the child. Checks that the child
/// and the reported slots are the ones that the puzzle creates, except for `unreported` ones.
fn parse_xchandles_action(
    ctx: &mut SpendContext,
    action: Spend,
    unreported: Unreported,
) -> anyhow::Result<XchandlesRegistry> {
    let spend = spend_xchandles_registry(ctx, action)?;
    parse_xchandles_spend(ctx, &spend, unreported)
}

fn parse_xchandles_spend(
    ctx: &mut SpendContext,
    spend: &CoinSpend,
    unreported: Unreported,
) -> anyhow::Result<XchandlesRegistry> {
    let constants = xchandles_registry().info.constants;
    let parsed = XchandlesRegistry::from_spend(ctx, spend, constants, Signature::default())?
        .expect("the spend is a registry spend");
    let child = XchandlesRegistry::from_parent_spend(ctx, spend, constants)?
        .expect("the spend is a registry spend");

    let conditions = run_singleton(ctx, spend, child.coin.puzzle_hash)?;
    let pending = &parsed.pending_spend;
    let slots =
        pending
            .created_handle_slots
            .iter()
            .map(|value| Slot::puzzle_hash(&parsed.created_handle_slot_value_to_slot(*value).info))
            .chain(pending.created_update_slots.iter().map(|value| {
                Slot::puzzle_hash(&parsed.created_update_slot_value_to_slot(*value).info)
            }))
            .map(Into::into)
            .collect();
    assert_created_slots(&conditions, slots, unreported.created);

    let slots = pending
        .spent_handle_slots
        .iter()
        .map(|value| parsed.created_handle_slot_value_to_slot(*value).coin)
        .chain(
            pending
                .spent_update_slots
                .iter()
                .map(|value| parsed.created_update_slot_value_to_slot(*value).coin),
        )
        .map(|coin| coin.puzzle_hash)
        .collect();
    assert_spent_slots(ctx, &conditions, slots, unreported.spent);

    Ok(parsed)
}

/// An `XCHandles` refund whose pricing puzzle returns the pricing solution's first two items.
struct Refund {
    /// The precommitted pricing solution. Its third item must be the handle.
    pricing_solution: NodePtr,
    handle: NodePtr,
    slot_value: Option<XchandlesHandleSlotValue>,
    secret: NodePtr,
}

impl Refund {
    fn action(&self, ctx: &mut SpendContext) -> Result<Spend, DriverError> {
        // (c 2 5)
        let pricing_puzzle = ctx.alloc(&clvm_list!(4, 2, 5))?;
        let cat_maker = ctx.alloc(&clvm_tuple!(1, Bytes32::new([6; 32])))?;
        let id = Bytes32::new([7; 32]);

        let pricing_puzzle_hash: Bytes32 = ctx.tree_hash(pricing_puzzle).into();
        let cat_maker_hash: Bytes32 = ctx.tree_hash(cat_maker).into();
        let solution = clvm_list!(
            (pricing_puzzle_hash, (pricing_puzzle, self.pricing_solution)),
            (cat_maker_hash, (cat_maker, ())),
            self.handle,
            5,
            self.slot_value,
        );
        let rest = ctx.alloc(&((id, id), (id, self.secret)))?;
        let solution = append(ctx, solution, rest)?;

        let constants = xchandles_registry().info.constants;
        let action = XchandlesRefundAction::from_constants(&constants);
        let puzzle = ctx.curry(XchandlesRefundAction::new_args(
            action.launcher_id,
            action.relative_block_height,
            action.payout_puzzle_hash,
        ))?;

        Ok(Spend::new(puzzle, solution))
    }
}

/// Replaces the terminator of a list with `rest`.
fn append(
    ctx: &mut SpendContext,
    list: impl ToClvm<clvmr::Allocator>,
    rest: NodePtr,
) -> Result<NodePtr, DriverError> {
    let list = ctx.alloc(&list)?;
    let items = ctx.extract::<Vec<NodePtr>>(list)?;
    let mut result = rest;
    for item in items.into_iter().rev() {
        result = ctx.alloc(&(item, result))?;
    }
    Ok(result)
}

/// If the precommit coin can't be used for a registration, the refund doesn't spend a slot.
#[test]
fn test_xchandles_refund_without_slot() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();

    for counter in [7, u64::MAX] {
        let other = Bytes32::new([0xee; 32]);
        let slot_value = XchandlesHandleSlotValue::new(
            counter,
            "alice".tree_hash().into(),
            SLOT32_MIN_VALUE.into(),
            SLOT32_MAX_VALUE.into(),
            1_999_999_999,
            other,
            other,
        );
        let action = Refund {
            pricing_solution: ctx.alloc(&(1_700_000_000, (0, ("alice", 1))))?,
            handle: ctx.alloc(&"alice")?,
            slot_value: Some(slot_value),
            secret: ctx.alloc(&Bytes32::default())?,
        }
        .action(ctx)?;

        let registry = parse_xchandles_action(ctx, action, Unreported::NONE)?;
        assert_eq!(registry.pending_spend.spent_handle_slots, []);
        assert_eq!(registry.pending_spend.created_handle_slots, []);

        let [XchandlesActionLog::Refund(log)] = registry.pending_spend.logs.as_slice() else {
            panic!("expected a refund");
        };
        assert_eq!(log.spent_slot, None);
        assert_eq!(log.created_slot, None);
    }

    Ok(())
}

/// A number with 100 redundant zeros, which is too many for `FromClvm`.
fn padded(ctx: &mut SpendContext, value: u8) -> Result<NodePtr, DriverError> {
    Ok(ctx.new_atom(&[&[0; 100], &[value][..]].concat())?)
}

/// The puzzle doesn't check most of the precommitted value.
#[test]
fn test_xchandles_refund_of_odd_precommit() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let handle = ctx.new_atom(&[0xff, 0xfe])?;
    let alice = ctx.alloc(&"alice")?;
    let huge = padded(ctx, 1)?;

    // The pricing puzzle returns the first two items of its solution as the price and time
    for (pricing_solution, handle, secret, price) in [
        (
            ctx.alloc(&(5, ((1, 2), (handle, 1))))?,
            handle,
            ctx.alloc(&"hunter2")?,
            None,
        ),
        (
            ctx.alloc(&(5, (6, (handle, 1))))?,
            handle,
            ctx.alloc(&Bytes32::default())?,
            Some((5, 6)),
        ),
        (
            ctx.alloc(&(-5, (6, (alice, 1))))?,
            alice,
            ctx.alloc(&(1, 2))?,
            None,
        ),
        (
            ctx.alloc(&(5, (huge, (alice, 1))))?,
            alice,
            ctx.alloc(&Bytes32::default())?,
            None,
        ),
    ] {
        let action = Refund {
            pricing_solution,
            handle,
            slot_value: None,
            secret,
        }
        .action(ctx)?;

        let registry = parse_xchandles_action(ctx, action, Unreported::NONE)?;
        let [XchandlesActionLog::Refund(log)] = registry.pending_spend.logs.as_slice() else {
            panic!("expected a refund");
        };
        assert_eq!(log.precommit_value, None);
        assert_eq!(
            log.precommitted_total_price
                .zip(log.precommitted_registered_time),
            price
        );
    }

    // If only the secret is odd, the rest is still reported
    let action = Refund {
        pricing_solution: ctx.alloc(&(5, (6, (alice, 1))))?,
        handle: alice,
        slot_value: None,
        secret: ctx.alloc(&"hunter2")?,
    }
    .action(ctx)?;
    let registry = parse_xchandles_action(ctx, action, Unreported::NONE)?;
    let [XchandlesActionLog::Refund(log)] = registry.pending_spend.logs.as_slice() else {
        panic!("expected a refund");
    };
    let precommit_value = log.precommit_value.as_ref().expect("the value is valid");
    assert_eq!(precommit_value.handle, "alice");
    assert_eq!(precommit_value.secret, None);

    Ok(())
}

fn xchandles_puzzles(ctx: &mut SpendContext) -> Result<(NodePtr, NodePtr), DriverError> {
    let cat_maker = ctx.curry(DefaultCatMakerArgs::new(
        Bytes32::new([1; 32]).tree_hash().into(),
    ))?;
    let pricing_puzzle = ctx.curry(XchandlesFactorPricingPuzzleArgs {
        base_price: 1000,
        registration_period: 366 * 24 * 60 * 60,
    })?;
    Ok((cat_maker, pricing_puzzle))
}

/// The slot of an extended handle is reported whatever else is in the solution.
#[test]
fn test_xchandles_extend_with_odd_solution() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let (cat_maker, pricing_puzzle) = xchandles_puzzles(ctx)?;
    let slot = XchandlesHandleSlotValue::new(
        3,
        "alice".tree_hash().into(),
        SLOT32_MIN_VALUE.into(),
        SLOT32_MAX_VALUE.into(),
        2_000_000_000,
        Bytes32::new([8; 32]),
        Bytes32::new([9; 32]),
    );
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesExtendAction::new_args(
        constants.launcher_id,
        constants.precommit_payout_puzzle_hash,
    ))?;

    let two = ctx.alloc(&2)?;
    let normal_time = ctx.alloc(&1_900_000_000)?;
    let negative_time = ctx.alloc(&-1)?;
    let padded_two = padded(ctx, 2)?;

    for (buy_time, num_periods, cat_maker_solution) in [
        (normal_time, two, 0),
        (normal_time, two, 1),
        (negative_time, two, 0),
        (normal_time, padded_two, 0),
    ] {
        let solution = ctx.alloc(&XchandlesExtendActionSolution {
            pricing_puzzle_and_solution: PuzzleAndSolution::new(
                pricing_puzzle,
                (buy_time, (slot.expiration, ("alice", num_periods))),
            ),
            counter: slot.counter,
            neighbors: slot.neighbors,
            rest: slot.rest_data(),
            cat_maker_and_solution: PuzzleAndSolution::new(cat_maker, cat_maker_solution),
        })?;

        let registry = parse_xchandles_action(ctx, Spend::new(puzzle, solution), Unreported::NONE)?;
        assert_eq!(registry.pending_spend.spent_handle_slots, [slot]);
        let [created] = registry.pending_spend.created_handle_slots[..] else {
            panic!("expected one slot");
        };
        assert_eq!(created.expiration, slot.expiration + 2 * 366 * 24 * 60 * 60);
    }

    Ok(())
}

/// The slots of an extension are reported if their expirations can be represented.
#[test]
fn test_xchandles_extend_with_odd_expiration() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let (cat_maker, pricing_puzzle) = xchandles_puzzles(ctx)?;
    let period = 366 * 24 * 60 * 60;
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesExtendAction::new_args(
        constants.launcher_id,
        constants.precommit_payout_puzzle_hash,
    ))?;
    let hash = |byte| Bytes32::new([byte; 32]);
    let slot = XchandlesHandleSlotValue::new(
        3,
        "alice".tree_hash().into(),
        hash(1),
        hash(0xfe),
        0,
        hash(8),
        hash(9),
    );

    for (num_periods, created) in [(2_u64, true), (1_000_000_000_000, false)] {
        let expiration = 2_000_000_000_i128;
        let solution = ctx.alloc(&XchandlesExtendActionSolution {
            pricing_puzzle_and_solution: PuzzleAndSolution::new(
                pricing_puzzle,
                (1_900_000_000, (expiration, ("alice", num_periods))),
            ),
            counter: slot.counter,
            neighbors: slot.neighbors,
            rest: slot.rest_data(),
            cat_maker_and_solution: PuzzleAndSolution::new(cat_maker, ()),
        })?;

        let registry = parse_xchandles_action(
            ctx,
            Spend::new(puzzle, solution),
            Unreported::new(0, usize::from(!created)),
        )?;
        let pending = &registry.pending_spend;
        assert_eq!(pending.spent_handle_slots.len(), 1);
        assert_eq!(pending.created_handle_slots.len(), usize::from(created));
        for slot in &pending.created_handle_slots {
            assert_eq!(slot.counter, 4);
            assert_eq!(
                i128::from(slot.expiration),
                expiration + i128::from(num_periods) * period
            );
        }
        assert_eq!(
            matches!(pending.logs.as_slice(), [XchandlesActionLog::Extend(_)]),
            created
        );
    }

    Ok(())
}

/// The slots of a new handle and the ones next to it are reported if they can be represented.
#[test]
fn test_xchandles_register_with_odd_values() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let (cat_maker, pricing_puzzle) = xchandles_puzzles(ctx)?;
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesRegisterAction::new_args(
        constants.launcher_id,
        constants.relative_block_height,
        constants.precommit_payout_puzzle_hash,
    ))?;
    let hash = |byte| Bytes32::new([byte; 32]);
    let period = 366 * 24 * 60 * 60;

    let secret = ctx.alloc(&hash(20))?;
    let odd_secret = ctx.alloc(&"hunter2")?;
    let one = ctx.alloc(&1)?;
    let padded_one = padded(ctx, 1)?;

    // The numbers at the end are how many slots are spent and created, but can't be represented
    for (buy_time, left_expiration, right_expiration, num_periods, secret, spent, created) in [
        (1_900_000_000_i64, 5, 6, one, secret, 0, 0),
        (1_900_000_000, 5, 6, one, odd_secret, 0, 0),
        (1_900_000_000, 5, 6, padded_one, secret, 0, 0),
        // The buy time can't be represented, but the expiration can
        (-1, 5, 6, one, secret, 0, 0),
        // The new slot expires before 1970
        (-1_900_000_000, 5, 6, one, secret, 0, 1),
        // One of the slots next to it can't be represented
        (1_900_000_000, -5, 6, one, secret, 1, 1),
        (1_900_000_000, 5, -6, one, secret, 1, 1),
    ] {
        let data = (hash(30), hash(31));
        let solution = ctx.alloc(&(
            Bytes32::from("alice".tree_hash()),
            (
                (hash(1), hash(0xfe)),
                (
                    (cat_maker, 1),
                    (
                        (pricing_puzzle, (buy_time, (0, ("alice", num_periods)))),
                        (
                            (3, (hash(0), (left_expiration, data))),
                            (
                                (4, (hash(0xff), (right_expiration, data))),
                                (
                                    (hash(21), hash(22)),
                                    ((hash(23), hash(24)), (hash(25), secret)),
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        ))?;
        let action = Spend::new(puzzle, solution);

        let registry = parse_xchandles_action(ctx, action, Unreported::new(spent, created))?;
        let pending = &registry.pending_spend;
        assert_eq!(pending.spent_handle_slots.len(), 2 - spent);
        assert_eq!(pending.created_handle_slots.len(), 3 - created);

        for slot in &pending.spent_handle_slots {
            assert!([5, 6].contains(&slot.expiration));
        }
        if let Some(slot) = pending
            .created_handle_slots
            .iter()
            .find(|slot| slot.handle_hash == "alice".tree_hash().into())
        {
            assert_eq!(i128::from(slot.expiration), i128::from(buy_time) + period);
        }

        match pending.logs.as_slice() {
            [XchandlesActionLog::Register(log)] => {
                assert!(buy_time > 0 && spent == 0);
                assert_eq!(log.precommit_value.pricing_solution.num_periods, 1);
                assert_eq!(log.precommit_value.secret, ctx.extract(secret).ok());
            }
            [XchandlesActionLog::Unparsed(log)] => {
                assert!(buy_time < 0 || spent > 0);
                assert_eq!(log.action_puzzle_hash, ctx.tree_hash(puzzle).into());
                assert!(
                    xchandles_registry()
                        .insert_action_spend(ctx, action)
                        .is_err()
                );
            }
            logs => panic!("unexpected logs {logs:?}"),
        }
    }

    Ok(())
}

/// The slots of a handle that's expired are reported if their expirations can be represented.
#[test]
fn test_xchandles_expire_with_odd_values() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let (cat_maker, _) = xchandles_puzzles(ctx)?;
    let period = 366 * 24 * 60 * 60;
    let pricing_args = XchandlesExpirePricingPuzzle::from_info(ctx, 1000, period)?;
    let pricing_puzzle = ctx.curry(pricing_args)?;
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesExpireAction::new_args(
        constants.launcher_id,
        constants.relative_block_height,
        constants.precommit_payout_puzzle_hash,
    ))?;
    let hash = |byte| Bytes32::new([byte; 32]);

    // The puzzle ignores the inner puzzle hash of the resolved singleton if it's the owner
    let resolved_singletons = [
        ((hash(23), hash(24)), ctx.alloc(&hash(22))?),
        ((hash(23), hash(23)), ctx.alloc(&"ignored")?),
    ];

    for (launcher_ids, resolved_inner_puzzle_hash) in resolved_singletons {
        for (old_expiration, buy_time, spent, created) in [
            (1_800_000_000_i64, 1_900_000_000_i64, 1, 1),
            (-5, 100_000_000, 0, 1),
            (-2_000_000_005, -1_900_000_000, 0, 0),
        ] {
            let solution = ctx.alloc(&(
                (pricing_puzzle, (buy_time, (old_expiration, ("alice", 1)))),
                (
                    (cat_maker, 1),
                    (
                        (launcher_ids, (hash(25), hash(26))),
                        (
                            3,
                            (
                                (hash(1), hash(0xfe)),
                                ((hash(30), hash(31)), (hash(21), resolved_inner_puzzle_hash)),
                            ),
                        ),
                    ),
                ),
            ))?;

            let registry = parse_xchandles_action(
                ctx,
                Spend::new(puzzle, solution),
                Unreported::new(1 - spent, 1 - created),
            )?;
            let pending = &registry.pending_spend;
            assert_eq!(pending.spent_handle_slots.len(), spent);
            assert_eq!(pending.created_handle_slots.len(), created);
            for slot in &pending.created_handle_slots {
                assert_eq!(slot.counter, 4);
                assert_eq!(
                    i128::from(slot.expiration),
                    i128::from(buy_time) + i128::from(period)
                );
            }
            match pending.logs.as_slice() {
                [XchandlesActionLog::Expire(log)] => {
                    assert_eq!(spent, 1);
                    let inner_puzzle_hash = ctx.extract(resolved_inner_puzzle_hash).ok();
                    assert_eq!(log.resolved_inner_puzzle_hash, inner_puzzle_hash);
                    assert_eq!(
                        log.resolved_full_puzzle_hash,
                        inner_puzzle_hash.map(|hash| SingletonArgs::curry_tree_hash(
                            launcher_ids.1,
                            hash.into()
                        )
                        .into())
                    );
                }
                [XchandlesActionLog::Unparsed(_)] => assert_eq!(spent, 0),
                logs => panic!("unexpected logs {logs:?}"),
            }
        }
    }

    Ok(())
}

/// The slots of an update that's executed are reported.
#[test]
fn test_xchandles_execute_update() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesExecuteUpdateAction::new_args(
        constants.launcher_id,
    ))?;
    let hash = |byte| Bytes32::new([byte; 32]);
    let slot = XchandlesHandleSlotValue::new(
        3,
        hash(1),
        hash(2),
        hash(3),
        2_000_000_000,
        hash(4),
        hash(5),
    );
    let current_owner = CompactCoinProof {
        parent_coin_info: hash(8),
        inner_puzzle_hash: hash(9),
        amount: 1,
    };

    let launcher_ids = (hash(23), hash(24));
    let solution = ctx.alloc(&(
        100,
        (slot, (launcher_ids, (current_owner, (hash(21), hash(22))))),
    ))?;

    let registry = parse_xchandles_action(ctx, Spend::new(puzzle, solution), Unreported::NONE)?;
    let pending = &registry.pending_spend;
    assert_eq!(pending.spent_handle_slots, [slot]);
    assert_eq!(
        pending.created_handle_slots,
        [slot
            .with_data(launcher_ids.0, launcher_ids.1)
            .with_counter(4)]
    );
    assert_eq!(pending.spent_update_slots.len(), 1);

    let [XchandlesActionLog::ExecuteUpdate(log)] = pending.logs.as_slice() else {
        panic!("expected an update");
    };
    assert_eq!(log.resolved_inner_puzzle_hash, hash(22));

    Ok(())
}

/// The slot that the oracle creates would have a counter that doesn't fit in a `u64`.
#[test]
fn test_xchandles_oracle_with_the_largest_counter() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let registry = xchandles_registry();
    let puzzle = ctx.curry(XchandlesOracleAction::new_args(
        registry.info.constants.launcher_id,
    ))?;
    let slot = XchandlesHandleSlotValue::new(
        u64::MAX,
        Bytes32::new([20; 32]),
        Bytes32::new([18; 32]),
        Bytes32::new([22; 32]),
        1000,
        Bytes32::new([23; 32]),
        Bytes32::new([24; 32]),
    );
    let solution = ctx.alloc(&slot)?;

    let action = Spend::new(puzzle, solution);
    let parsed = parse_xchandles_action(ctx, action, Unreported::new(1, 1))?;
    assert!(matches!(
        parsed.pending_spend.logs[..],
        [XchandlesActionLog::Unparsed(_)]
    ));

    Ok(())
}

/// A spend can list the action that creates a slot after the one that spends it, so the latest
/// version of a slot is the one with the highest counter.
#[test]
fn test_actual_registry_slots_after_reordered_actions() {
    let hash = |byte| Bytes32::new([byte; 32]);

    let mut registry = xchandles_registry();
    let value = |counter, handle_hash| {
        XchandlesHandleSlotValue::new(
            counter,
            handle_hash,
            hash(0),
            hash(0xff),
            2_000_000_000,
            hash(4),
            hash(5),
        )
    };
    registry.pending_spend.created_handle_slots = [(5, 1), (4, 1), (8, 3), (7, 3)]
        .map(|(counter, byte)| value(counter, hash(byte)))
        .to_vec();
    let slot =
        |counter, byte| registry.created_handle_slot_value_to_slot(value(counter, hash(byte)));
    assert_eq!(registry.actual_handle_slot(slot(3, 1)), slot(5, 1));
    assert_eq!(registry.actual_handle_slot(slot(3, 2)), slot(3, 2));
    for (left, right) in [((3, 1), (6, 3)), ((0, 0), (0, 0xff))] {
        assert_eq!(
            registry.actual_neigbors(hash(2), slot(left.0, left.1), slot(right.0, right.1)),
            (slot(5, 1), slot(8, 3))
        );
    }

    let mut catalog = catalog_registry();
    let value = |counter, asset_id| CatalogSlotValue::new(counter, asset_id, hash(0), hash(0xff));
    catalog.pending_spend.created_slots = [(5, 1), (4, 1), (8, 3), (7, 3)]
        .map(|(counter, byte)| value(counter, hash(byte)))
        .to_vec();
    let slot = |counter, byte| catalog.created_slot_value_to_slot(value(counter, hash(byte)));
    assert_eq!(catalog.actual_slot(slot(3, 1)), slot(5, 1));
    assert_eq!(catalog.actual_slot(slot(3, 2)), slot(3, 2));
    for (left, right) in [((3, 1), (6, 3)), ((0, 0), (0, 0xff))] {
        assert_eq!(
            catalog.actual_neigbors(hash(2), slot(left.0, left.1), slot(right.0, right.1)),
            (slot(5, 1), slot(8, 3))
        );
    }
}

/// The same coin can initiate updates for several handles.
#[test]
fn test_actual_update_slot_with_the_same_initiator() {
    let hash = |byte| Bytes32::new([byte; 32]);
    let mut registry = xchandles_registry();
    let value =
        |handle_hash| XchandlesUpdateSlotValue::new(hash(1), 100, handle_hash, hash(4), hash(5));
    registry.pending_spend.created_update_slots = vec![value(hash(2)), value(hash(3))];

    let slot = registry.created_update_slot_value_to_slot(value(hash(2)));
    assert_eq!(registry.actual_update_slot(slot.clone()), slot);
}

/// The puzzle doesn't check the new launcher ids.
#[test]
fn test_xchandles_initiate_update_with_odd_data() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesInitiateUpdateAction::new_args(
        constants.launcher_id,
        constants.relative_block_height,
    ))?;
    let hash = |byte| Bytes32::new([byte; 32]);
    let slot = XchandlesHandleSlotValue::new(
        3,
        hash(1),
        hash(2),
        hash(3),
        2_000_000_000,
        hash(4),
        hash(5),
    );

    let new_data = ctx.alloc(&(hash(6), hash(7)))?;
    let odd_data = ctx.alloc(&(hash(6), "bob"))?;

    for (new_data, min_height, unreported) in [
        (new_data, 100_u64, 0),
        (odd_data, 100, 1),
        (new_data, u64::from(u32::MAX), 1),
        (new_data, 1 << 40, 1),
    ] {
        let current_owner = CompactCoinProof {
            parent_coin_info: hash(8),
            inner_puzzle_hash: hash(9),
            amount: 1,
        };
        let solution = ctx.alloc(&(slot, (new_data, (current_owner, min_height))))?;

        let registry = parse_xchandles_action(
            ctx,
            Spend::new(puzzle, solution),
            Unreported::new(0, unreported),
        )?;
        assert_eq!(registry.pending_spend.spent_handle_slots, [slot]);
        assert_eq!(registry.pending_spend.created_handle_slots.len(), 1);
        assert_eq!(
            registry.pending_spend.created_update_slots.len(),
            1 - unreported
        );
    }

    Ok(())
}

/// Changes the parts of an action layer singleton's solution that its puzzles ignore, one at a time.
fn odd_solutions(ctx: &mut SpendContext, spend: &CoinSpend) -> anyhow::Result<Vec<CoinSpend>> {
    type Solution = (
        (Bytes32, (Bytes32, (u64, NodePtr))),
        (u64, ((NodePtr, (NodePtr, (NodePtr, NodePtr))), NodePtr)),
    );
    let solution = ctx.alloc(&spend.solution)?;
    let (lineage, (amount, ((puzzles, (selectors, (solutions, finalizer))), end))) =
        ctx.extract::<Solution>(solution)?;
    let (parent, (inner_puzzle_hash, (parent_amount, _))) = lineage;

    let odd_lineage = (parent, (inner_puzzle_hash, (parent_amount, 7)));
    let [(selector, (path, siblings))] =
        ctx.extract::<[(NodePtr, (u32, Vec<Bytes32>)); 1]>(selectors)?;
    let [action_solution] = ctx.extract::<[NodePtr; 1]>(solutions)?;
    let odd_path = (1_u64 << 40) + u64::from(path);
    let padded_path = [&[0xff; 100][..], &path.to_be_bytes()].concat();
    let padded_path = ctx.new_atom(&padded_path)?;

    let mut spends = Vec::new();
    for solution in [
        ctx.alloc(&(
            odd_lineage,
            (
                amount,
                ((puzzles, (selectors, (solutions, finalizer))), end),
            ),
        ))?,
        ctx.alloc(&(
            lineage,
            (amount, ((puzzles, (selectors, (solutions, finalizer))), 7)),
        ))?,
        ctx.alloc(&(
            lineage,
            (
                amount,
                (
                    (puzzles, (selectors, ((action_solution, 7), finalizer))),
                    end,
                ),
            ),
        ))?,
        ctx.alloc(&(
            lineage,
            (
                amount,
                (
                    (
                        puzzles,
                        (
                            [(selector, (odd_path, siblings.clone()))],
                            (solutions, finalizer),
                        ),
                    ),
                    end,
                ),
            ),
        ))?,
        ctx.alloc(&(
            lineage,
            (
                amount,
                (
                    (
                        puzzles,
                        (
                            [(selector, (padded_path, siblings))],
                            (solutions, finalizer),
                        ),
                    ),
                    end,
                ),
            ),
        ))?,
    ] {
        spends.push(CoinSpend::new(
            spend.coin,
            spend.puzzle_reveal.clone(),
            ctx.serialize(&solution)?,
        ));
    }

    Ok(spends)
}

/// The singleton and action layer puzzles ignore some parts of the solution.
#[test]
fn test_values_ignored_by_the_puzzles() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();

    let slot = XchandlesHandleSlotValue::new(
        3,
        "alice".tree_hash().into(),
        SLOT32_MIN_VALUE.into(),
        SLOT32_MAX_VALUE.into(),
        2_000_000_000,
        Bytes32::new([8; 32]),
        Bytes32::new([9; 32]),
    );
    let constants = xchandles_registry().info.constants;
    let puzzle = ctx.curry(XchandlesOracleAction::new_args(constants.launcher_id))?;
    let solution = ctx.alloc(&slot)?;
    let spend = spend_xchandles_registry(ctx, Spend::new(puzzle, solution))?;
    for spend in odd_solutions(ctx, &spend)? {
        let registry = parse_xchandles_spend(ctx, &spend, Unreported::NONE)?;
        assert_eq!(registry.proof, proof());
        assert_eq!(registry.pending_spend.spent_handle_slots, [slot]);
    }

    let mut distributor = active_distributor(MANAGED);
    let constants = distributor.info.constants;
    let coin = distributor.coin;
    let _ = distributor
        .new_action::<RewardDistributorSyncAction>()
        .spend(ctx, &mut distributor, FIRST_EPOCH + 20)?;
    let _ = distributor.finish_spend(ctx, vec![])?;
    let spend = take_spend(ctx, coin);
    for spend in odd_solutions(ctx, &spend)? {
        let (parsed, child) = parse_distributor_spend(ctx, &spend, &constants, Unreported::NONE)?;
        assert_eq!(parsed.proof, proof());
        assert_eq!(
            child.info.state.round_time_info.last_update,
            FIRST_EPOCH + 20
        );
    }

    Ok(())
}

fn catalog_registry() -> CatalogRegistry {
    let info = CatalogRegistryInfo::new(
        CatalogRegistryState {
            cat_maker_puzzle_hash: 1.tree_hash().into(),
            registration_price: 1000,
        },
        CatalogRegistryConstants::new(
            Bytes32::new([2; 32]),
            Bytes32::new([3; 32]),
            100,
            Bytes32::new([4; 32]),
            5,
            Bytes32::new([5; 32]),
        ),
    );
    let coin = Coin::new(Bytes32::new([5; 32]), info.puzzle_hash().into(), 1);

    CatalogRegistry::new(coin, proof(), info)
}

/// Spends the `CATalog` registry with an action, then parses the spend and the child. Checks that
/// the child and the reported slots are the ones that the puzzle creates, except for
/// `unreported` ones.
fn parse_catalog_action(
    ctx: &mut SpendContext,
    action: Spend,
    unreported: Unreported,
) -> anyhow::Result<CatalogRegistry> {
    let mut registry = catalog_registry();
    let constants = registry.info.constants;
    let coin = registry.coin;
    registry.pending_spend.actions.push(action);
    let _ = registry.finish_spend(ctx)?;
    let spend = take_spend(ctx, coin);

    let parsed = CatalogRegistry::from_spend(ctx, &spend, constants, Signature::default())?
        .expect("the spend is a registry spend");
    let child = CatalogRegistry::from_parent_spend(ctx, &spend, constants)?
        .expect("the spend is a registry spend");

    let conditions = run_singleton(ctx, &spend, child.coin.puzzle_hash)?;
    let slots = parsed
        .pending_spend
        .created_slots
        .iter()
        .map(|value| parsed.created_slot_value_to_slot(*value).coin.puzzle_hash)
        .collect();
    assert_created_slots(&conditions, slots, unreported.created);

    let slots = parsed
        .pending_spend
        .spent_slots
        .iter()
        .map(|value| parsed.created_slot_value_to_slot(*value).coin.puzzle_hash)
        .collect();
    assert_spent_slots(ctx, &conditions, slots, unreported.spent);

    Ok(parsed)
}

/// A bundle can spend more than one app that uses the action layer, and each of them has to be found.
#[test]
fn test_mempool_item_with_several_apps() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();

    let slot = XchandlesHandleSlotValue::new(
        3,
        "alice".tree_hash().into(),
        SLOT32_MIN_VALUE.into(),
        SLOT32_MAX_VALUE.into(),
        2_000_000_000,
        Bytes32::new([8; 32]),
        Bytes32::new([9; 32]),
    );
    let xchandles = xchandles_registry();
    let puzzle = ctx.curry(XchandlesOracleAction::new_args(
        xchandles.info.constants.launcher_id,
    ))?;
    let solution = ctx.alloc(&slot)?;
    let xchandles_spend = spend_xchandles_registry(ctx, Spend::new(puzzle, solution))?;

    let catalog = catalog_registry();
    let _ = catalog.clone().finish_spend(ctx)?;
    let catalog_spend = take_spend(ctx, catalog.coin);

    let mut distributor = active_distributor(MANAGED);
    let (distributor_coin, distributor_info) = (distributor.coin, distributor.info);
    let reserve_coin = distributor.reserve.coin;
    let _ = distributor
        .new_action::<RewardDistributorSyncAction>()
        .spend(ctx, &mut distributor, FIRST_EPOCH + 20)?;
    let _ = distributor.finish_spend(ctx, vec![])?;
    let distributor_spends = ctx.take();
    let distributor_spend = distributor_spends
        .iter()
        .find(|spend| spend.coin == distributor_coin)
        .expect("the distributor is spent")
        .clone();
    let reserve_spend = distributor_spends
        .iter()
        .find(|spend| spend.coin == reserve_coin)
        .expect("the reserve is spent")
        .clone();

    let spends = [
        xchandles_spend,
        catalog_spend,
        distributor_spend,
        reserve_spend,
    ];

    for start in 0..spends.len() {
        let mut spends = spends.to_vec();
        spends.rotate_left(start);
        let bundle = SpendBundle::new(spends, Signature::default());

        let parsed =
            XchandlesRegistry::from_mempool_item(ctx, bundle.clone(), xchandles.info.constants)?
                .expect("the registry is spent");
        assert_eq!(parsed.coin, xchandles.coin);
        assert_eq!(parsed.pending_spend.spent_handle_slots, [slot]);
        assert_eq!(ctx.take().len(), 3);

        let parsed =
            CatalogRegistry::from_mempool_item(ctx, bundle.clone(), catalog.info.constants)?
                .expect("the registry is spent");
        assert_eq!(parsed.coin, catalog.coin);
        assert_eq!(ctx.take().len(), 3);

        let parsed = RewardDistributor::from_mempool_item(ctx, bundle, distributor_info.constants)?
            .expect("the distributor is spent");
        assert_eq!(parsed.coin, distributor_coin);
        assert_eq!(parsed.info, distributor_info);
        assert_eq!(parsed.reserve.coin, reserve_coin);
        assert_eq!(parsed.pending_spend.logs.len(), 1);
        assert_eq!(ctx.take().len(), 2);
    }

    Ok(())
}

/// Adds a value to the end of the lineage proof in a CAT spend, which the puzzle ignores.
fn extend_cat_lineage_proof(
    ctx: &mut SpendContext,
    spends: &mut [CoinSpend],
    coin: Coin,
) -> anyhow::Result<()> {
    let spend = spends
        .iter_mut()
        .find(|spend| spend.coin == coin)
        .expect("the CAT is spent");
    let solution = ctx.alloc(&spend.solution)?;
    let mut solution = ctx.extract::<[NodePtr; 7]>(solution)?;
    let extra = ctx.alloc(&7)?;
    solution[1] = append(ctx, solution[1], extra)?;
    let solution = ctx.alloc(&solution)?;
    spend.solution = ctx.serialize(&solution)?;
    Ok(())
}

/// The CAT puzzle only compares the subtotals of a ring with each other, so they can be too large to
/// represent. They're replaced when the reserve is spent again.
#[test]
fn test_mempool_item_with_odd_reserve_solution() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let parent = active_distributor(MANAGED);
    let mut distributor = parent.child(parent.info.state);
    let constants = distributor.info.constants;
    let coins = [distributor.coin, distributor.reserve.coin];
    let _ = distributor
        .new_action::<RewardDistributorSyncAction>()
        .spend(ctx, &mut distributor, FIRST_EPOCH + 20)?;
    let _ = distributor.finish_spend(ctx, vec![])?;

    let mut spends = ctx.take();
    let reserve_spend = spends
        .iter_mut()
        .find(|spend| spend.coin == coins[1])
        .expect("the reserve is spent");
    let solution = ctx.alloc(&reserve_spend.solution)?;
    let mut solution = ctx.extract::<[NodePtr; 7]>(solution)?;
    solution[5] = ctx.alloc(&(1_i128 << 70))?;
    let solution = ctx.alloc(&solution)?;
    reserve_spend.solution = ctx.serialize(&solution)?;
    extend_cat_lineage_proof(ctx, &mut spends, coins[1])?;

    let simulator = || {
        let mut sim = Simulator::new();
        for coin in coins {
            sim.insert_coin(coin);
        }
        sim.set_next_timestamp(FIRST_EPOCH + 30)?;
        sim.create_block();
        anyhow::Ok(sim)
    };
    simulator()?.spend_coins(spends.clone(), &[])?;

    // Add another action to the spend
    let bundle = SpendBundle::new(spends, Signature::default());
    let mut distributor = RewardDistributor::from_mempool_item(ctx, bundle, constants)?
        .expect("the distributor is spent");
    let _ = distributor
        .new_action::<RewardDistributorSyncAction>()
        .spend(ctx, &mut distributor, FIRST_EPOCH + 25)?;
    let (child, _signature) = distributor.finish_spend(ctx, vec![])?;
    assert_eq!(
        child.info.state.round_time_info.last_update,
        FIRST_EPOCH + 25
    );

    let spends = ctx.take();
    assert_eq!(spends.len(), 2);
    simulator()?.spend_coins(spends, &[])?;

    Ok(())
}

/// The constants can match a singleton that has another launcher id.
#[test]
fn test_action_layer_singleton_with_another_launcher_id() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let registry = catalog_registry();
    let mut layers = registry.info.into_layers();
    layers.launcher_id = Bytes32::new([0xee; 32]);
    let puzzle = layers.construct_puzzle(ctx)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    assert_eq!(
        CatalogRegistryInfo::parse(ctx, puzzle, registry.info.constants)?,
        None
    );

    let puzzle = registry.info.into_layers().construct_puzzle(ctx)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    assert_eq!(
        CatalogRegistryInfo::parse(ctx, puzzle, registry.info.constants)?,
        Some(registry.info)
    );

    Ok(())
}

/// The registry is parsed even if one of its actions can't be represented.
#[test]
fn test_catalog_register_with_odd_values() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let registry = catalog_registry();
    let constants = registry.info.constants;
    let puzzle = CatalogRegisterAction::from_constants(&constants).construct_puzzle(ctx)?;
    // A CAT maker with the puzzle hash `1`, which outputs its solution
    let cat_maker = ctx.alloc(&1)?;
    let hash = |byte| Bytes32::new([byte; 32]);

    let tail_hash = ctx.alloc(&hash(20))?;
    let odd_tail_hash = ctx.alloc(&"tail")?;

    for (tail_hash, unparsed) in [(tail_hash, false), (odd_tail_hash, true)] {
        // The puzzle passes the CAT maker solution after the inner puzzle hash
        let solution = ctx.alloc(&(
            registry.coin.coin_id(),
            (
                (0, (hash(1), Bytes32::from(SLOT32_MIN_VALUE))),
                (
                    (0, (Bytes32::from(SLOT32_MAX_VALUE), hash(0xfe))),
                    ((cat_maker, "ignored"), (tail_hash, (hash(21), hash(22)))),
                ),
            ),
        ))?;
        let action = Spend::new(puzzle, solution);

        // The uniqueness prelauncher has the same amount as a slot
        let registry = parse_catalog_action(
            ctx,
            action,
            if unparsed {
                Unreported::new(2, 4)
            } else {
                Unreported::new(0, 1)
            },
        )?;
        match registry.pending_spend.logs.as_slice() {
            [CatalogActionLog::Register(log)] if !unparsed => {
                assert_eq!(log.registered_tail_hash, hash(20));
                assert_eq!(registry.pending_spend.spent_slots.len(), 2);
            }
            [CatalogActionLog::Unparsed(log)] if unparsed => {
                assert_eq!(log.action_puzzle_hash, ctx.tree_hash(puzzle).into());
                assert!(catalog_registry().insert_action_spend(ctx, action).is_err());
            }
            logs => panic!("unexpected logs {logs:?}"),
        }
    }

    Ok(())
}

/// The puzzle doesn't check the precommitted initial inner puzzle hash.
#[test]
fn test_catalog_refund_of_odd_precommit() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = catalog_registry().info.constants;
    let puzzle = CatalogRefundAction::from_constants(&constants).construct_puzzle(ctx)?;
    let cat_maker = ctx.alloc(&1)?;
    let hash = |byte| Bytes32::new([byte; 32]);

    let tail_hash = ctx.alloc(&hash(20))?;
    let odd_hash = ctx.alloc(&"tail")?;
    let nil = NodePtr::NIL;
    let neighbors = SlotNeigborsInfo {
        left_value: hash(1),
        right_value: hash(0xfe),
    };
    let real_neighbors = ctx.alloc(&neighbors)?;
    let padded_counter = padded(ctx, 1)?;
    let two = ctx.alloc(&2)?;

    for (tail_hash, initial_ph, price, neighbors, counter, slot) in [
        // The slot isn't spent if the price is wrong
        (tail_hash, odd_hash, 999, nil, nil, false),
        (tail_hash, tail_hash, 999, odd_hash, padded_counter, false),
        (tail_hash, tail_hash, 999, real_neighbors, two, false),
        // The slot is spent if the precommit could have been used
        (tail_hash, odd_hash, 1000, real_neighbors, two, true),
    ] {
        let solution = ctx.alloc(&(
            (cat_maker, "ignored"),
            (
                (tail_hash, (initial_ph, hash(22))),
                (price, (neighbors, counter)),
            ),
        ))?;

        let registry = parse_catalog_action(ctx, Spend::new(puzzle, solution), Unreported::NONE)?;
        let [CatalogActionLog::Refund(log)] = registry.pending_spend.logs.as_slice() else {
            panic!("expected a refund");
        };
        assert_eq!(log.registered_tail_hash, hash(20));
        assert_eq!(
            log.registered_initial_inner_puzzle_hash,
            ctx.extract(initial_ph).ok()
        );
        assert_eq!(registry.pending_spend.spent_slots.len(), usize::from(slot));
        assert_eq!(
            registry.pending_spend.created_slots.len(),
            usize::from(slot)
        );
    }

    Ok(())
}

/// Takes the spend of `coin` out of the context.
fn take_spend(ctx: &mut SpendContext, coin: Coin) -> CoinSpend {
    ctx.take()
        .into_iter()
        .find(|spend| spend.coin == coin)
        .expect("the coin is spent")
}

const FIRST_EPOCH: u64 = 5000;
const RESERVE_ASSET_ID: Bytes32 = Bytes32::new([13; 32]);

/// A distributor whose first epoch is about to start, and the slot of that epoch. Both have a
/// parent that could have created them, so they can be spent on the simulator.
fn reward_distributor(
    distributor_type: RewardDistributorType,
) -> (RewardDistributor, Slot<RewardDistributorRewardSlotValue>) {
    let state = RewardDistributorState::initial(FIRST_EPOCH);
    let parent = reward_distributor_with_state(distributor_type, state);
    let slot = parent.created_slot_value_to_slot(
        RewardDistributorRewardSlotValue::new(0, FIRST_EPOCH, false, 0),
        RewardDistributorSlotNonce::REWARD,
    );
    (parent.child(state), slot)
}

/// A distributor in the middle of its first epoch, with rewards that can be paid out.
fn active_distributor(distributor_type: RewardDistributorType) -> RewardDistributor {
    let mut state = RewardDistributorState::initial(FIRST_EPOCH);
    state.total_reserves = 10_000;
    state.active_shares = 10;
    state.round_reward_info.cumulative_payout = 100;
    state.round_reward_info.remaining_rewards = 5_000;
    state.round_time_info.last_update = FIRST_EPOCH + 10;
    state.round_time_info.epoch_end = FIRST_EPOCH + 1000;
    reward_distributor_with_state(distributor_type, state)
}

fn reward_distributor_with_state(
    distributor_type: RewardDistributorType,
    state: RewardDistributorState,
) -> RewardDistributor {
    let launcher_id = Bytes32::new([10; 32]);
    let constants = RewardDistributorConstants::without_launcher_id(
        distributor_type,
        Bytes32::new([11; 32]),
        1000,
        1,
        100_000,
        1,
        false,
        0,
        10_000,
        RESERVE_ASSET_ID,
    )
    .with_launcher_id(launcher_id);
    let info = RewardDistributorInfo::new(state, constants);

    let Proof::Lineage(lineage_proof) = proof() else {
        unreachable!();
    };
    let reserve = Reserve::new(
        Bytes32::new([12; 32]),
        lineage_proof,
        RESERVE_ASSET_ID,
        SingletonStruct::new(launcher_id).tree_hash().into(),
        0,
        state.total_reserves,
    );
    let coin = Coin::new(Bytes32::new([5; 32]), info.puzzle_hash().into(), 1);

    RewardDistributor::new(coin, proof(), info, reserve)
}

const MANAGED: RewardDistributorType = RewardDistributorType::Managed {
    manager_singleton_launcher_id: Bytes32::new([14; 32]),
};

const CAT_STAKING: RewardDistributorType = RewardDistributorType::Cat {
    asset_id: Bytes32::new([15; 32]),
    hidden_puzzle_hash: None,
};

const CURATED: RewardDistributorType = RewardDistributorType::CuratedNft {
    store_launcher_id: Bytes32::new([17; 32]),
    refreshable: true,
};

/// Parses a distributor spend and its child. Checks that the child and the reported slots are the
/// ones that the puzzle creates, except for `unreported` ones.
fn parse_distributor_spend(
    ctx: &mut SpendContext,
    spend: &CoinSpend,
    constants: &RewardDistributorConstants,
    unreported: Unreported,
) -> anyhow::Result<(RewardDistributor, RewardDistributor)> {
    let parsed = RewardDistributor::from_spend(ctx, spend, None, *constants, Signature::default())?
        .expect("the spend is a distributor spend");
    let child = RewardDistributor::from_parent_spend(ctx, spend, *constants)?
        .expect("the spend is a distributor spend");

    let conditions = run_singleton(ctx, spend, child.coin.puzzle_hash)?;
    let pending = &parsed.pending_spend;

    let created = distributor_slots(
        &parsed,
        &pending.created_reward_slots,
        &pending.created_commitment_slots,
        &pending.created_entry_slots,
        &pending.created_deposit_slots,
    );
    assert_created_slots(&conditions, created, unreported.created);

    let slots = distributor_slots(
        &parsed,
        &pending.spent_reward_slots,
        &pending.spent_commitment_slots,
        &pending.spent_entry_slots,
        &pending.spent_deposit_slots,
    );
    assert_spent_slots(ctx, &conditions, slots, unreported.spent);

    Ok((parsed, child))
}

/// The puzzle hashes of a distributor's slots.
fn distributor_slots(
    distributor: &RewardDistributor,
    rewards: &[RewardDistributorRewardSlotValue],
    commitments: &[RewardDistributorCommitmentSlotValue],
    entries: &[RewardDistributorEntrySlotValue],
    deposits: &[RewardDistributorDepositSlotValue],
) -> Vec<Bytes32> {
    fn puzzle_hashes<T: Clone + ToTreeHash>(
        distributor: &RewardDistributor,
        values: &[T],
        nonce: RewardDistributorSlotNonce,
    ) -> Vec<Bytes32> {
        values
            .iter()
            .map(|value| distributor.created_slot_value_to_slot(value.clone(), nonce))
            .map(|slot| slot.coin.puzzle_hash)
            .collect()
    }

    [
        puzzle_hashes(distributor, rewards, RewardDistributorSlotNonce::REWARD),
        puzzle_hashes(
            distributor,
            commitments,
            RewardDistributorSlotNonce::COMMITMENT,
        ),
        puzzle_hashes(distributor, entries, RewardDistributorSlotNonce::ENTRY),
        puzzle_hashes(distributor, deposits, RewardDistributorSlotNonce::DEPOSIT),
    ]
    .concat()
}

/// A commit incentives action with values that the SDK doesn't write itself.
fn commit_action(
    ctx: &mut SpendContext,
    distributor: &RewardDistributor,
    slot: RewardDistributorRewardSlotValue,
    epoch_start: u64,
    clawback_ph: NodePtr,
    rewards_to_add: RewardDistributorAmount,
) -> Result<Spend, DriverError> {
    let constants = &distributor.info.constants;
    let puzzle = ctx.curry(RewardDistributorCommitIncentivesAction::new_args(
        constants.launcher_id,
        constants.epoch_seconds,
    ))?;
    let rewards = (epoch_start, (clawback_ph, rewards_to_add));
    let solution = ctx.alloc(&clvm_tuple!(
        slot.counter,
        slot.epoch_start,
        slot.next_epoch_initialized,
        slot.rewards_amount(),
        rewards
    ))?;
    Ok(Spend::new(puzzle, solution))
}

/// A reward CAT with the puzzle `1`, which outputs its solution.
fn reward_cat(sim: &mut Simulator, parent: u8, amount: u64) -> Cat {
    reward_cat_with_puzzle(sim, parent, amount, 1.tree_hash().into())
}

fn reward_cat_with_puzzle(
    sim: &mut Simulator,
    parent: u8,
    amount: u64,
    inner_puzzle_hash: Bytes32,
) -> Cat {
    let Proof::Lineage(lineage_proof) = proof() else {
        unreachable!();
    };
    let info = CatInfo::new(RESERVE_ASSET_ID, None, inner_puzzle_hash);
    let parent = Coin::new(
        lineage_proof.parent_parent_coin_info,
        CatInfo::new(
            RESERVE_ASSET_ID,
            None,
            lineage_proof.parent_inner_puzzle_hash,
        )
        .puzzle_hash()
        .into(),
        u64::from(parent),
    );
    let coin = Coin::new(parent.coin_id(), info.puzzle_hash().into(), amount);
    sim.insert_coin(coin);

    let lineage_proof = LineageProof {
        parent_amount: parent.amount,
        ..lineage_proof
    };
    Cat::new(coin, Some(lineage_proof), info)
}

/// Finishes the distributor's spend and spends everything on the simulator. `cat` is added to the
/// reserve. Returns the spend of the distributor and its child.
fn spend_distributor(
    ctx: &mut SpendContext,
    sim: &mut Simulator,
    distributor: RewardDistributor,
    cat: Option<Cat>,
) -> anyhow::Result<(CoinSpend, RewardDistributor)> {
    let coin = distributor.coin;
    let one = ctx.alloc(&1)?;
    let cats = cat
        .map(|cat| CatSpend::new(cat, Spend::new(one, NodePtr::NIL)))
        .into_iter()
        .collect();
    let (child, _signature) = distributor.finish_spend(ctx, cats)?;

    let spends = ctx.take();
    let spend = spends
        .iter()
        .find(|spend| spend.coin == coin)
        .expect("the distributor is spent")
        .clone();
    sim.spend_coins(spends, &[])?;
    Ok((spend, child))
}

/// Finishes the distributor's spend, then parses the spend and its child.
fn parse_pending_distributor(
    ctx: &mut SpendContext,
    distributor: RewardDistributor,
    unreported: Unreported,
) -> anyhow::Result<(RewardDistributor, RewardDistributor)> {
    let constants = distributor.info.constants;
    let coin = distributor.coin;
    let _ = distributor.finish_spend(ctx, vec![])?;
    let spend = take_spend(ctx, coin);
    parse_distributor_spend(ctx, &spend, &constants, unreported)
}

/// The commit incentives action stores the amount in the new epoch's slot exactly as it was
/// written, so the slots keep its encoding.
#[rstest]
fn test_commitment_keeps_amount_encoding(
    #[values(0, 1, 100)] leading_zeros: u32,
) -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let clawback_ph = Bytes32::new([16; 32]);
    let epoch = FIRST_EPOCH + 1000;
    let amount = RewardDistributorAmount::new(100, leading_zeros);

    let (mut distributor, first_slot) = reward_distributor(MANAGED);
    let clawback_ptr = ctx.alloc(&clawback_ph)?;
    let slot = first_slot.info.value;
    let action = commit_action(ctx, &distributor, slot, epoch, clawback_ptr, amount)?;
    distributor.insert_action_spend(ctx, action)?;

    let (parsed, _) = parse_pending_distributor(ctx, distributor, Unreported::NONE)?;
    let reward = RewardDistributorRewardSlotValue::new(0, epoch, false, amount);
    let commitment = RewardDistributorCommitmentSlotValue::new(epoch, clawback_ph, amount);
    assert_eq!(
        parsed.pending_spend.created_reward_slots,
        [
            RewardDistributorRewardSlotValue::new(1, FIRST_EPOCH, true, 0),
            reward,
        ]
    );
    assert_eq!(parsed.pending_spend.created_commitment_slots, [commitment]);

    // The slots can be spent by the other actions
    let mut state = RewardDistributorState::initial(epoch);
    state.total_reserves = 100;
    let distributor = reward_distributor_with_state(MANAGED, state);
    let reward_slot =
        distributor.created_slot_value_to_slot(reward, RewardDistributorSlotNonce::REWARD);
    let commitment_slot =
        distributor.created_slot_value_to_slot(commitment, RewardDistributorSlotNonce::COMMITMENT);

    let mut withdrawal = distributor.clone();
    let (conditions, withdrawn) = withdrawal
        .new_action::<RewardDistributorWithdrawIncentivesAction>()
        .spend(ctx, &mut withdrawal, commitment_slot, reward_slot.clone())?;
    assert_eq!(withdrawn, 100);
    let coin = withdrawal.coin;
    let _ = withdrawal.finish_spend(ctx, vec![])?;
    let spend = take_spend(ctx, coin);
    let (parsed, child) =
        parse_distributor_spend(ctx, &spend, &distributor.info.constants, Unreported::NONE)?;

    // The clawback puzzle sends the message that the distributor receives
    let sent = conditions
        .into_iter()
        .find_map(Condition::into_send_message)
        .expect("a message is sent");
    let received = run_singleton(ctx, &spend, child.coin.puzzle_hash)?
        .into_iter()
        .filter_map(Condition::into_receive_message)
        .map(|condition| (condition.mode, condition.message))
        .collect::<Vec<_>>();
    assert!(received.contains(&(sent.mode, sent.message)));

    assert_eq!(parsed.pending_spend.spent_reward_slots, [reward]);
    assert_eq!(parsed.pending_spend.spent_commitment_slots, [commitment]);

    let mut new_epoch = distributor;
    let _ = new_epoch
        .new_action::<RewardDistributorNewEpochAction>()
        .spend(ctx, &mut new_epoch, reward_slot)?;
    let (parsed, child) = parse_pending_distributor(ctx, new_epoch, Unreported::NONE)?;
    assert_eq!(parsed.pending_spend.spent_reward_slots, [reward]);
    assert_eq!(child.info.state.round_time_info.epoch_end, epoch + 1000);

    Ok(())
}

/// The commitment slot is left out if the clawback puzzle hash isn't 32 bytes, but the reward slots
/// are still reported.
#[test]
fn test_commitment_without_slot() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let (mut distributor, slot) = reward_distributor(MANAGED);

    let clawback_ptr = ctx.alloc(&"none")?;
    let action = commit_action(
        ctx,
        &distributor,
        slot.info.value,
        FIRST_EPOCH + 1000,
        clawback_ptr,
        100.into(),
    )?;
    distributor.insert_action_spend(ctx, action)?;

    let (parsed, child) = parse_pending_distributor(ctx, distributor, Unreported::new(0, 1))?;
    assert_eq!(child.info.state.total_reserves, 100);
    assert_eq!(
        parsed.pending_spend.created_reward_slots,
        [
            RewardDistributorRewardSlotValue::new(1, FIRST_EPOCH, true, 0),
            RewardDistributorRewardSlotValue::new(0, FIRST_EPOCH + 1000, false, 100),
        ]
    );
    let [RewardDistributorActionLog::CommitIncentives(log)] = parsed.pending_spend.logs.as_slice()
    else {
        panic!("expected a commitment");
    };
    assert_eq!(log.created_commitment_slot, None);

    Ok(())
}

/// The entry's slots are left out if its custody puzzle hash isn't 32 bytes.
#[test]
fn test_stake_with_odd_custody_puzzle_hash() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();

    for (custody_puzzle_hash, unreported) in [
        (ctx.alloc(&"none")?, Unreported::new(0, 2)),
        (ctx.alloc(&(1, 2))?, Unreported::new(0, 2)),
        (ctx.alloc(&Bytes32::new([16; 32]))?, Unreported::NONE),
    ] {
        let (mut distributor, _) = reward_distributor(CAT_STAKING);
        let constants = distributor.info.constants;

        let args = RewardDistributorStakeAction::new_args(
            ctx,
            constants.launcher_id,
            constants.max_seconds_offset,
            CAT_STAKING,
        )?;
        let puzzle = ctx.curry(args)?;
        let solution = ctx.alloc(&(
            RewardDistributorCatLockingPuzzleSolution {
                my_id: distributor.coin.coin_id(),
                cat_amount: 7,
                cat_maker_solution_rest: (),
            },
            (-1, (custody_puzzle_hash, (0, 0))),
        ))?;

        let coin = distributor.coin;
        distributor
            .pending_spend
            .actions
            .push(Spend::new(puzzle, solution));
        let _ = distributor.finish_spend(ctx, vec![])?;
        let spend = take_spend(ctx, coin);

        let (parsed, child) = parse_distributor_spend(ctx, &spend, &constants, unreported)?;
        assert_eq!(child.info.state.active_shares, 7);

        let [RewardDistributorActionLog::Stake(log)] = parsed.pending_spend.logs.as_slice() else {
            panic!("expected a stake");
        };
        assert_eq!(log.created_entry_slot.is_none(), unreported.created > 0);
        assert_eq!(log.cat_amount, Some(7));
    }

    Ok(())
}

/// Spends an active distributor with an action that can be parsed.
fn parse_distributor_action(
    ctx: &mut SpendContext,
    distributor_type: RewardDistributorType,
    action: Spend,
    unreported: Unreported,
) -> anyhow::Result<(RewardDistributor, RewardDistributor)> {
    let mut distributor = active_distributor(distributor_type);
    let constants = distributor.info.constants;
    let coin = distributor.coin;
    distributor.insert_action_spend(ctx, action)?;
    let (expected_child, _signature) = distributor.finish_spend(ctx, vec![])?;
    let spend = take_spend(ctx, coin);

    let (parsed, child) = parse_distributor_spend(ctx, &spend, &constants, unreported)?;
    assert_eq!(child.coin, expected_child.coin);
    Ok((parsed, child))
}

/// The amount is only used in calculations, so any encoding of it is parsed.
#[test]
fn test_add_incentives_with_padded_amount() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = active_distributor(MANAGED).info.constants;
    let puzzle = ctx.curry(RewardDistributorAddIncentivesActionArgs {
        fee_payout_puzzle_hash: constants.fee_payout_puzzle_hash,
        fee_bps: constants.fee_bps,
        precision: constants.precision,
    })?;
    let amount = padded(ctx, 5)?;
    let solution = ctx.alloc(&(amount, 0))?;

    let (parsed, child) =
        parse_distributor_action(ctx, MANAGED, Spend::new(puzzle, solution), Unreported::NONE)?;
    let [RewardDistributorActionLog::AddIncentives(log)] = parsed.pending_spend.logs.as_slice()
    else {
        panic!("expected incentives");
    };
    assert_eq!(log.amount, 5);
    assert_eq!(child.info.state.total_reserves, 10_005);

    Ok(())
}

fn payout_puzzle(ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
    let constants = active_distributor(CAT_STAKING).info.constants;
    ctx.curry(RewardDistributorInitiatePayoutWithoutApprovalActionArgs {
        entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
            constants.launcher_id,
            RewardDistributorSlotNonce::ENTRY.to_u64(),
        )
        .into(),
        payout_threshold: constants.payout_threshold,
        precision: constants.precision,
    })
}

/// The rounding error is only used in calculations, so any encoding of it is parsed.
#[test]
fn test_payout_with_padded_rounding_error() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let puzzle = payout_puzzle(ctx)?;
    let slot = RewardDistributorEntrySlotValue {
        counter: 3.into(),
        payout_puzzle_hash: Bytes32::new([16; 32]),
        initial_cumulative_payout: 90,
        shares: 3,
    };
    let rounding_error = padded(ctx, 0)?;
    let solution = ctx.alloc(&(
        slot.counter.clone(),
        (
            30,
            (
                slot.payout_puzzle_hash,
                (
                    rounding_error,
                    (slot.shares, slot.initial_cumulative_payout),
                ),
            ),
        ),
    ))?;

    let (parsed, child) = parse_distributor_action(
        ctx,
        CAT_STAKING,
        Spend::new(puzzle, solution),
        Unreported::NONE,
    )?;
    assert_eq!(
        parsed.pending_spend.spent_entry_slots,
        slice::from_ref(&slot)
    );
    assert_eq!(
        parsed.pending_spend.created_entry_slots,
        [RewardDistributorEntrySlotValue {
            counter: 4.into(),
            initial_cumulative_payout: 100,
            ..slot
        }]
    );
    assert_eq!(child.info.state.total_reserves, 9_970);

    Ok(())
}

/// The rounding error is only used in calculations, so any encoding of it is parsed.
#[test]
fn test_remove_entry_with_padded_rounding_error() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = active_distributor(MANAGED).info.constants;
    let action = RewardDistributorRemoveEntryAction::from_constants(&constants);
    let puzzle = ctx.curry(RewardDistributorRemoveEntryAction::new_args(
        action.launcher_id,
        action.manager_launcher_id,
        action.max_seconds_offset,
        action.precision,
    ))?;
    let slot = RewardDistributorEntrySlotValue {
        counter: 3.into(),
        payout_puzzle_hash: Bytes32::new([16; 32]),
        initial_cumulative_payout: 90,
        shares: 3,
    };
    let rounding_error = padded(ctx, 0)?;
    let solution = ctx.alloc(&(slot.clone(), ((30, rounding_error), Bytes32::new([17; 32]))))?;

    let (parsed, child) =
        parse_distributor_action(ctx, MANAGED, Spend::new(puzzle, solution), Unreported::NONE)?;
    assert_eq!(
        parsed.pending_spend.spent_entry_slots,
        slice::from_ref(&slot)
    );
    assert!(matches!(
        parsed.pending_spend.logs.as_slice(),
        [RewardDistributorActionLog::RemoveEntry(_)]
    ));
    assert_eq!(child.info.state.total_reserves, 9_970);
    assert_eq!(child.info.state.active_shares, 7);

    Ok(())
}

/// The owner of an NFT is only hashed, so it can be any atom.
#[test]
fn test_stake_collection_nft_with_odd_owner() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let hash = |byte| Bytes32::new([byte; 32]);
    let collection_did_launcher_id = hash(18);
    let collection = RewardDistributorType::NftCollection {
        collection_did_launcher_id,
    };
    let distributor = active_distributor(collection);
    let constants = distributor.info.constants;

    let args = RewardDistributorStakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        collection,
    )?;
    let puzzle = ctx.curry(args)?;
    let launcher_proof = NftLauncherProof {
        did_proof: CompactLineageProof {
            parent_parent_coin_info: hash(19),
            parent_inner_puzzle_hash: hash(20),
            parent_amount: 1,
        },
        intermediary_coin_proofs: vec![IntermediaryCoinProof {
            full_puzzle_hash: SINGLETON_LAUNCHER_HASH.into(),
            amount: 1,
        }],
    };
    let launcher_id = RewardDistributorStakeAction::nft_launcher_id_from_proof(
        collection_did_launcher_id,
        &launcher_proof,
    );
    let nft = (hash(21), (hash(22), ("owner", (hash(23), launcher_proof))));
    let lock_solution = (distributor.coin.coin_id(), [nft]);
    let solution = ctx.alloc(&(lock_solution, (-1, (hash(16), (0, 0)))))?;

    let (parsed, child) = parse_distributor_action(
        ctx,
        collection,
        Spend::new(puzzle, solution),
        Unreported::NONE,
    )?;
    assert_eq!(child.info.state.active_shares, 11);
    assert_eq!(
        parsed.pending_spend.created_deposit_slots,
        [RewardDistributorDepositSlotValue::nft(
            hash(16),
            1,
            launcher_id
        )]
    );
    assert_eq!(parsed.pending_spend.created_entry_slots.len(), 1);

    Ok(())
}

/// Any negative counter creates a new entry, whatever its size and encoding are. The entry's counter is
/// one higher.
#[test]
fn test_stake_counter_of_new_entry() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = active_distributor(CAT_STAKING).info.constants;
    let custody_puzzle_hash = Bytes32::new([16; 32]);

    let args = RewardDistributorStakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        CAT_STAKING,
    )?;
    let puzzle = ctx.curry(args)?;
    let lock_solution = ctx.alloc(&RewardDistributorCatLockingPuzzleSolution {
        my_id: active_distributor(CAT_STAKING).coin.coin_id(),
        cat_amount: 7,
        cat_maker_solution_rest: (),
    })?;

    let padded_minus_one = ctx.new_atom(&[0xff; 100])?;
    for (counter, value) in [
        (ctx.alloc(&-1)?, BigInt::from(-1)),
        (padded_minus_one, BigInt::from(-1)),
        (ctx.alloc(&-2)?, BigInt::from(-2)),
        (ctx.alloc(&i64::MIN)?, i64::MIN.into()),
        (ctx.alloc(&i128::MIN)?, i128::MIN.into()),
        (ctx.alloc(&lowest_counter())?, lowest_counter()),
    ] {
        let solution = ctx.alloc(&(lock_solution, (counter, (custody_puzzle_hash, ((), ())))))?;

        let (parsed, child) = parse_distributor_action(
            ctx,
            CAT_STAKING,
            Spend::new(puzzle, solution),
            Unreported::NONE,
        )?;
        assert_eq!(child.info.state.active_shares, 17);
        assert_eq!(parsed.pending_spend.created_deposit_slots.len(), 1);
        let [RewardDistributorActionLog::Stake(log)] = parsed.pending_spend.logs.as_slice() else {
            panic!("expected a stake");
        };
        assert_eq!(log.spent_entry_slot, None);
        assert_eq!(
            log.created_entry_slot,
            Some(RewardDistributorEntrySlotValue {
                counter: value + 1,
                payout_puzzle_hash: custody_puzzle_hash,
                initial_cumulative_payout: 100,
                shares: 7,
            })
        );
    }

    Ok(())
}

/// A counter that's too low for any fixed-size integer.
fn lowest_counter() -> BigInt {
    BigInt::from(-1) << 200
}

/// An entry's slots are reported and followed whatever its counter is.
#[rstest]
#[case(lowest_counter())]
#[case(i128::MIN.into())]
#[case((-2).into())]
#[case((-1).into())]
#[case(0.into())]
#[case(u64::MAX.into())]
fn test_entry_counter(#[case] counter: BigInt) -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = active_distributor(CAT_STAKING).info.constants;
    let hash = |byte| Bytes32::new([byte; 32]);
    let spent = RewardDistributorEntrySlotValue {
        counter: counter.clone(),
        payout_puzzle_hash: hash(16),
        initial_cumulative_payout: 90,
        shares: 7,
    };
    let assert_replaced = |parsed: &RewardDistributor, created: RewardDistributorEntrySlotValue| {
        assert_eq!(
            parsed.pending_spend.spent_entry_slots,
            slice::from_ref(&spent)
        );
        assert_eq!(
            parsed.pending_spend.created_entry_slots,
            slice::from_ref(&created)
        );
        let slot = active_distributor(CAT_STAKING)
            .created_slot_value_to_slot(spent.clone(), RewardDistributorSlotNonce::ENTRY);
        assert_eq!(parsed.actual_entry_slot_value(slot).info.value, created);
    };

    let puzzle = payout_puzzle(ctx)?;
    let solution = ctx.alloc(&(counter.clone(), (70, (hash(16), (0, (7, 90))))))?;
    let payout = Spend::new(puzzle, solution);
    let (parsed, _) = parse_distributor_action(ctx, CAT_STAKING, payout, Unreported::NONE)?;
    assert!(matches!(
        parsed.pending_spend.logs[..],
        [RewardDistributorActionLog::InitiatePayout(_)]
    ));
    assert_replaced(
        &parsed,
        RewardDistributorEntrySlotValue {
            counter: &counter + 1,
            initial_cumulative_payout: 100,
            ..spent.clone()
        },
    );

    let args = RewardDistributorUnstakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        constants.precision,
        CAT_STAKING,
    )?;
    let puzzle = ctx.curry(args)?;
    let solution = ctx.alloc(&(spent.clone(), ((50, 0), (hash(20), (5, (5, ()))))))?;
    let unstake = Spend::new(puzzle, solution);
    let (parsed, _) = parse_distributor_action(ctx, CAT_STAKING, unstake, Unreported::NONE)?;
    assert!(matches!(
        parsed.pending_spend.logs[..],
        [RewardDistributorActionLog::Unstake(_)]
    ));
    assert_replaced(
        &parsed,
        RewardDistributorEntrySlotValue {
            counter: counter + 1,
            shares: 2,
            ..spent.clone()
        },
    );
    assert_eq!(
        parsed.pending_spend.spent_deposit_slots,
        [RewardDistributorDepositSlotValue::new(
            hash(16),
            5,
            RewardDistributorDepositSlotAsset::CatAmount(5)
        )]
    );

    Ok(())
}

/// Parses a spend with actions that aren't checked first, and leave the state as it was.
fn parse_unchecked_actions(
    ctx: &mut SpendContext,
    mut distributor: RewardDistributor,
    actions: Vec<Spend>,
    unreported: Unreported,
) -> anyhow::Result<RewardDistributor> {
    let state = distributor.info.state;
    distributor.pending_spend.actions = actions;
    let (parsed, child) = parse_pending_distributor(ctx, distributor, unreported)?;
    assert_eq!(child.info.state, state);
    assert_eq!(parsed.pending_spend.latest_state.1, state);
    Ok(parsed)
}

/// An action has to be one that the singleton has, even if its puzzle runs and returns a valid state. That's checked before
/// running it, so an action that raises an exception has the same error.
#[test]
fn test_unknown_actions_are_rejected() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let signature = Signature::default();

    let action_solution = |ctx: &mut SpendContext, puzzle: NodePtr| {
        ctx.alloc(&RawActionLayerSolution {
            puzzles: vec![puzzle],
            selectors_and_proofs: vec![(2, Some(MerkleProof::new(0, vec![])))],
            solutions: vec![NodePtr::NIL],
            finalizer_solution: NodePtr::NIL,
        })
    };

    // (x)
    let raises = ctx.alloc(&clvm_list!(8))?;

    let info = xchandles_registry().info;
    let puzzle = ctx.alloc(&clvm_quote!((((), info.state), ())))?;
    for puzzle in [puzzle, raises] {
        let solution = action_solution(ctx, puzzle)?;
        let result = XchandlesRegistry::pending_info_from_spend(
            ctx,
            solution,
            info.state,
            info.constants,
            signature.clone(),
        );
        assert!(matches!(result, Err(DriverError::InvalidMerkleProof)));
    }

    let info = catalog_registry().info;
    let puzzle = ctx.alloc(&clvm_quote!((((), info.state), ())))?;
    for puzzle in [puzzle, raises] {
        let solution = action_solution(ctx, puzzle)?;
        let result = CatalogRegistry::pending_info_from_spend(
            ctx,
            solution,
            info.state,
            info.constants,
            signature.clone(),
        );
        assert!(matches!(result, Err(DriverError::InvalidMerkleProof)));
    }

    // Only distributors for curated NFTs can be refreshed
    let info = active_distributor(MANAGED).info;
    let puzzle = ctx.alloc(&clvm_quote!((((), info.state), ())))?;
    let constants = active_distributor(CURATED).info.constants;
    let refresh = ctx.curry(RewardDistributorRefreshAction::new_args(
        constants.launcher_id,
        constants.max_seconds_offset,
        constants.reward_distributor_type,
        constants.precision,
    )?)?;
    for puzzle in [puzzle, refresh, raises] {
        let solution = action_solution(ctx, puzzle)?;
        let result = RewardDistributor::pending_info_from_spend(
            ctx,
            solution,
            info.state,
            info.constants,
            signature.clone(),
        );
        assert!(matches!(result, Err(DriverError::InvalidMerkleProof)));
    }

    Ok(())
}

/// Returns the state changes in the logs of actions that can't be represented.
fn unparsed_changes(distributor: &RewardDistributor) -> Vec<bool> {
    distributor
        .pending_spend
        .logs
        .iter()
        .map(|log| {
            let RewardDistributorActionLog::Unparsed(log) = log else {
                panic!("expected an action that can't be represented");
            };
            log.changes.is_some()
        })
        .collect()
}

/// A spend can list a withdrawal before the commitment that it's for. The rewards of the epoch, and the
/// reserves, can be negative between them.
#[rstest]
fn test_withdrawal_listed_before_its_commitment(
    #[values(0, 5000)] total_reserves: u64,
) -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut state = active_distributor(MANAGED).info.state;
    state.total_reserves = total_reserves;
    let distributor = reward_distributor_with_state(MANAGED, state);
    let constants = distributor.info.constants;
    let epoch = FIRST_EPOCH + 1000;
    let clawback_ph = Bytes32::new([16; 32]);

    let withdraw = RewardDistributorWithdrawIncentivesAction::from_constants(&constants);
    let puzzle = ctx.curry(RewardDistributorWithdrawIncentivesAction::new_args(
        withdraw.launcher_id,
        withdraw.withdrawal_share_bps,
    ))?;
    let solution = ctx.alloc(&(3, (epoch, (clawback_ph, (1000, (0, false))))))?;
    let withdraw = Spend::new(puzzle, solution);

    let commit = RewardDistributorCommitIncentivesAction::from_constants(&constants);
    let puzzle = ctx.curry(RewardDistributorCommitIncentivesAction::new_args(
        commit.launcher_id,
        commit.epoch_seconds,
    ))?;
    let solution = ctx.alloc(&(4, (epoch, (false, (-1000, (epoch, (clawback_ph, 1000)))))))?;
    let commit = Spend::new(puzzle, solution);
    let puzzle_hashes = [withdraw, commit].map(|action| ctx.tree_hash(action.puzzle).into());

    let parsed = parse_unchecked_actions(
        ctx,
        distributor,
        vec![withdraw, commit],
        Unreported::new(1, 1),
    )?;
    let pending = &parsed.pending_spend;
    let reward = |counter| RewardDistributorRewardSlotValue::new(counter, epoch, false, 0);
    let commitment = RewardDistributorCommitmentSlotValue::new(epoch, clawback_ph, 1000);
    assert_eq!(pending.spent_reward_slots, [reward(3)]);
    assert_eq!(pending.created_reward_slots, [reward(5)]);
    assert_eq!(pending.spent_commitment_slots, [commitment]);
    assert_eq!(pending.created_commitment_slots, [commitment]);

    let is_representable = total_reserves > 0;
    assert_eq!(unparsed_changes(&parsed), [is_representable; 2]);

    let logs = pending.logs.iter().map(|log| match log {
        RewardDistributorActionLog::Unparsed(log) => log,
        _ => panic!("expected an action that can't be represented"),
    });
    let logs = logs.collect::<Vec<_>>();
    assert_eq!(
        [logs[0].action_puzzle_hash, logs[1].action_puzzle_hash],
        puzzle_hashes
    );
    if let (Some(withdrawal), Some(commitment)) = (&logs[0].changes, &logs[1].changes) {
        assert_eq!(withdrawal.old_state, state);
        assert_eq!(withdrawal.new_state.total_reserves, total_reserves - 1000);
        assert_eq!(commitment.old_state, withdrawal.new_state);
        assert_eq!(commitment.new_state, state);
    }

    let slot = parsed.created_slot_value_to_slot(reward(3), RewardDistributorSlotNonce::REWARD);
    assert_eq!(parsed.actual_reward_slot_value(slot).info.value, reward(5));

    Ok(())
}

/// A commitment to a later epoch also creates the slots of the epochs up to it. They're reported even
/// if the slot that it extends can't be represented.
#[test]
fn test_withdrawal_listed_before_a_later_commitment() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let distributor = active_distributor(MANAGED);
    let constants = distributor.info.constants;
    let epoch = FIRST_EPOCH + 1000;
    let clawback_ph = Bytes32::new([16; 32]);

    let puzzle = ctx.curry(RewardDistributorWithdrawIncentivesAction::new_args(
        constants.launcher_id,
        constants.withdrawal_share_bps,
    ))?;
    let solution = ctx.alloc(&(3, (epoch, (clawback_ph, (1000, (0, false))))))?;
    let withdraw = Spend::new(puzzle, solution);

    let puzzle = ctx.curry(RewardDistributorCommitIncentivesAction::new_args(
        constants.launcher_id,
        constants.epoch_seconds,
    ))?;
    let rewards = (epoch + 1000, (clawback_ph, 500));
    let solution = ctx.alloc(&(4, (epoch, (false, (-1000, rewards)))))?;
    let commit_later = Spend::new(puzzle, solution);
    let rewards = (epoch, (clawback_ph, 1000));
    let solution = ctx.alloc(&(5, (epoch, (true, (-1000, rewards)))))?;
    let commit = Spend::new(puzzle, solution);

    let mut distributor = distributor;
    distributor.pending_spend.actions = vec![withdraw, commit_later, commit];
    distributor.pending_spend.latest_state.1.total_reserves += 500;
    let (parsed, child) = parse_pending_distributor(ctx, distributor, Unreported::new(2, 2))?;
    assert_eq!(child.info.state.total_reserves, 10_500);

    let mut created = parsed.pending_spend.created_reward_slots.clone();
    created.sort_by_key(|slot| slot.epoch_start);
    assert_eq!(
        created,
        [
            RewardDistributorRewardSlotValue::new(6, epoch, true, 0),
            RewardDistributorRewardSlotValue::new(0, epoch + 1000, false, 500),
        ]
    );

    Ok(())
}

/// The slots of a refresh are followed even if the reserves are negative after it.
#[test]
fn test_refresh_listed_before_incentives() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut state = active_distributor(CURATED).info.state;
    state.total_reserves = 0;
    let mut distributor = reward_distributor_with_state(CURATED, state);
    let constants = distributor.info.constants;
    let hash = |byte| Bytes32::new([byte; 32]);
    let nft_launcher_id = hash(20);
    let custody_puzzle_hash = hash(16);

    let leaf = (nft_launcher_id, 2).tree_hash().into();
    let tree = MerkleTree::new(&[leaf, hash(27)]);
    let proof = tree.proof(leaf).expect("the NFT is included");

    let puzzle = ctx.curry(RewardDistributorRefreshAction::new_args(
        constants.launcher_id,
        constants.max_seconds_offset,
        CURATED,
        constants.precision,
    )?)?;
    let nft_hashes = (hash(21), (hash(22), (hash(23), ((), proof))));
    let nft = (-1, (2, (hash(26), (nft_launcher_id, nft_hashes))));
    let entry = (3, (custody_puzzle_hash, (90, 3)));
    let refreshed = (entry, ((30, 0), (-1, [nft])));
    let solution = ctx.alloc(&(
        tree.root(),
        (((), (hash(24), hash(25))), ((30, (-1, 0)), [refreshed])),
    ))?;
    let refresh = Spend::new(puzzle, solution);

    let puzzle = ctx.curry(RewardDistributorAddIncentivesActionArgs {
        fee_payout_puzzle_hash: constants.fee_payout_puzzle_hash,
        fee_bps: constants.fee_bps,
        precision: constants.precision,
    })?;
    let solution = ctx.alloc(&(40, 0))?;
    let incentives = Spend::new(puzzle, solution);

    distributor.pending_spend.actions = vec![refresh, incentives];
    distributor.pending_spend.latest_state.1.total_reserves = 10;
    let (parsed, child) = parse_pending_distributor(ctx, distributor, Unreported::NONE)?;
    assert_eq!(child.info.state.total_reserves, 10);
    assert_eq!(unparsed_changes(&parsed), [false; 2]);

    let entry = |counter: i32, initial_cumulative_payout, shares| RewardDistributorEntrySlotValue {
        counter: BigInt::from(counter),
        payout_puzzle_hash: custody_puzzle_hash,
        initial_cumulative_payout,
        shares,
    };
    let slot =
        parsed.created_slot_value_to_slot(entry(3, 90, 3), RewardDistributorSlotNonce::ENTRY);
    let actual = parsed.actual_entry_slot_value(slot);
    assert_eq!(actual.info.value, entry(4, 100, 2));

    let deposit = |shares| {
        RewardDistributorDepositSlotValue::nft(custody_puzzle_hash, shares, nft_launcher_id)
    };
    let slot = parsed.created_slot_value_to_slot(deposit(3), RewardDistributorSlotNonce::DEPOSIT);
    let actual = parsed.actual_deposit_slot_value(slot);
    assert_eq!(actual.info.value, deposit(2));

    Ok(())
}

/// A spend can list an action that removes shares before the one that adds them, so the active shares can
/// be negative between them.
#[test]
fn test_unstake_listed_before_its_stake() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut state = active_distributor(CAT_STAKING).info.state;
    state.active_shares = 0;
    let distributor = reward_distributor_with_state(CAT_STAKING, state);
    let constants = distributor.info.constants;
    let custody_puzzle_hash = Bytes32::new([16; 32]);
    let entry = |counter: i32, shares| RewardDistributorEntrySlotValue {
        counter: BigInt::from(counter),
        payout_puzzle_hash: custody_puzzle_hash,
        initial_cumulative_payout: 100,
        shares,
    };

    let args = RewardDistributorUnstakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        constants.precision,
        CAT_STAKING,
    )?;
    let puzzle = ctx.curry(args)?;
    let solution = ctx.alloc(&(
        entry(0, 7),
        ((0, 0), (Bytes32::new([20; 32]), (7, (7, ())))),
    ))?;
    let removal = Spend::new(puzzle, solution);

    let args = RewardDistributorStakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        CAT_STAKING,
    )?;
    let puzzle = ctx.curry(args)?;
    let lock_solution = RewardDistributorCatLockingPuzzleSolution {
        my_id: distributor.coin.coin_id(),
        cat_amount: 7,
        cat_maker_solution_rest: (),
    };
    let solution = ctx.alloc(&(lock_solution, (-1, (custody_puzzle_hash, (0, 0)))))?;
    let addition = Spend::new(puzzle, solution);

    let parsed =
        parse_unchecked_actions(ctx, distributor, vec![removal, addition], Unreported::NONE)?;
    let pending = &parsed.pending_spend;
    assert_eq!(pending.spent_entry_slots, [entry(0, 7)]);
    assert_eq!(pending.created_entry_slots, [entry(1, 0), entry(0, 7)]);
    assert_eq!(pending.spent_deposit_slots.len(), 1);
    assert_eq!(pending.spent_deposit_slots, pending.created_deposit_slots);
    assert_eq!(unparsed_changes(&parsed), [false; 2]);

    let slot = parsed.created_slot_value_to_slot(entry(0, 7), RewardDistributorSlotNonce::ENTRY);
    assert_eq!(parsed.actual_entry_slot_value(slot).info.value, entry(1, 0));

    Ok(())
}

/// The puzzles ignore the bits of a Merkle path that are above the root.
#[test]
fn test_curated_nfts_with_odd_solutions() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = active_distributor(CURATED).info.constants;
    let hash = |byte| Bytes32::new([byte; 32]);
    let nft_launcher_id = hash(20);
    let custody_puzzle_hash = hash(16);
    let second_nft_launcher_id = hash(27);
    let nft_hashes = (hash(21), hash(22));

    let leaf = |launcher_id: Bytes32| (launcher_id, 2).tree_hash().into();
    let tree = MerkleTree::new(&[leaf(nft_launcher_id), leaf(second_nft_launcher_id)]);
    let dl_root = tree.root();
    let inclusion_proof = |launcher_id| {
        let proof = tree.proof(leaf(launcher_id)).expect("the NFT is included");
        // The puzzle ignores the extra bits
        (u64::from(proof.path) | (1 << 40), proof.proof)
    };

    // Stake an NFT that has two shares
    let args = RewardDistributorStakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        CURATED,
    )?;
    let puzzle = ctx.curry(args)?;
    let nft = (
        nft_launcher_id,
        (
            nft_hashes.0,
            (
                nft_hashes.1,
                ("owner", (hash(23), (2, inclusion_proof(nft_launcher_id)))),
            ),
        ),
    );
    let lock_solution = (
        active_distributor(CURATED).coin.coin_id(),
        ([nft], (dl_root, ((), (hash(24), hash(25))))),
    );
    let solution = ctx.alloc(&(lock_solution, (-1, (custody_puzzle_hash, (0, 0)))))?;

    let (parsed, _) =
        parse_distributor_action(ctx, CURATED, Spend::new(puzzle, solution), Unreported::NONE)?;
    let [entry] = parsed.pending_spend.created_entry_slots.as_slice() else {
        panic!("expected an entry");
    };
    assert_eq!(entry.shares, 2);
    assert_eq!(parsed.pending_spend.created_deposit_slots.len(), 1);

    // Refresh one that had three, in two entries. The counter of the first one reaches zero.
    let puzzle = ctx.curry(RewardDistributorRefreshAction::new_args(
        constants.launcher_id,
        constants.max_seconds_offset,
        CURATED,
        constants.precision,
    )?)?;
    let delta = ctx.new_atom(&[0xff; 100])?;
    let rounding_error = padded(ctx, 0)?;
    let refreshed = |launcher_id: Bytes32, slot: (i64, (Bytes32, (u64, u64))), payout: u64| {
        let nft = (
            delta,
            (
                2,
                (
                    hash(26),
                    (
                        launcher_id,
                        (
                            nft_hashes.0,
                            (nft_hashes.1, (hash(23), ((), inclusion_proof(launcher_id)))),
                        ),
                    ),
                ),
            ),
        );
        (slot, ((payout, rounding_error), (delta, [nft])))
    };
    let solution = ctx.alloc(&(
        dl_root,
        (
            ((), (hash(24), hash(25))),
            (
                (60, (-2, 0)),
                [
                    refreshed(nft_launcher_id, (-1, (hash(19), (90, 3))), 30),
                    refreshed(nft_launcher_id, (3, (custody_puzzle_hash, (90, 3))), 30),
                ],
            ),
        ),
    ))?;

    let (parsed, child) =
        parse_distributor_action(ctx, CURATED, Spend::new(puzzle, solution), Unreported::NONE)?;
    let slot = RewardDistributorEntrySlotValue {
        counter: 3.into(),
        payout_puzzle_hash: custody_puzzle_hash,
        initial_cumulative_payout: 90,
        shares: 3,
    };
    let negative_slot = RewardDistributorEntrySlotValue {
        counter: (-1).into(),
        payout_puzzle_hash: hash(19),
        ..slot.clone()
    };
    assert_eq!(
        parsed.pending_spend.spent_entry_slots,
        [negative_slot, slot.clone()]
    );
    assert_eq!(
        parsed.pending_spend.created_entry_slots,
        [
            RewardDistributorEntrySlotValue {
                counter: 0.into(),
                payout_puzzle_hash: hash(19),
                initial_cumulative_payout: 100,
                shares: 2,
            },
            RewardDistributorEntrySlotValue {
                counter: 4.into(),
                initial_cumulative_payout: 100,
                shares: 2,
                ..slot.clone()
            }
        ]
    );
    assert_eq!(parsed.pending_spend.created_deposit_slots.len(), 2);
    // The slot is matched with its own replacement
    let latest = parsed.actual_entry_slot_value(
        active_distributor(MANAGED)
            .created_slot_value_to_slot(slot.clone(), RewardDistributorSlotNonce::ENTRY),
    );
    assert_eq!(
        latest.info.value,
        parsed.pending_spend.created_entry_slots[1]
    );
    assert_eq!(child.info.state.active_shares, 8);

    // Refresh an entry twice in the same action, for two NFTs. The slot that the second item creates is
    // spent by the first one.
    let solution = ctx.alloc(&(
        dl_root,
        (
            ((), (hash(24), hash(25))),
            (
                (30, (-2, 0)),
                [
                    refreshed(
                        second_nft_launcher_id,
                        (4, (custody_puzzle_hash, (100, 2))),
                        0,
                    ),
                    refreshed(nft_launcher_id, (3, (custody_puzzle_hash, (90, 3))), 30),
                ],
            ),
        ),
    ))?;

    let (parsed, _) =
        parse_distributor_action(ctx, CURATED, Spend::new(puzzle, solution), Unreported::NONE)?;
    let old_slots = active_distributor(MANAGED);
    let old_slot =
        old_slots.created_slot_value_to_slot(slot.clone(), RewardDistributorSlotNonce::ENTRY);
    assert_eq!(
        parsed.actual_entry_slot_value(old_slot).info.value,
        RewardDistributorEntrySlotValue {
            counter: 5.into(),
            initial_cumulative_payout: 100,
            shares: 1,
            ..slot.clone()
        }
    );
    let deposit = |shares| {
        RewardDistributorDepositSlotValue::nft(custody_puzzle_hash, shares, second_nft_launcher_id)
    };
    let old_slot =
        old_slots.created_slot_value_to_slot(deposit(3), RewardDistributorSlotNonce::DEPOSIT);
    let actual = parsed.actual_deposit_slot_value(old_slot.clone());
    assert_eq!(actual.info.value, deposit(2));
    assert_eq!(actual.coin.parent_coin_info, parsed.coin.coin_id());

    // The deposit slot is also found if a later spend in the same mempool item doesn't have any actions
    let mut distributor = active_distributor(CURATED);
    distributor.insert_action_spend(ctx, Spend::new(puzzle, solution))?;
    let (distributor, _) = distributor.finish_spend(ctx, vec![])?;
    let coin = distributor.coin;
    let _ = distributor.finish_spend(ctx, vec![])?;
    let bundle = SpendBundle::new(ctx.take(), Signature::default());
    let distributor = RewardDistributor::from_mempool_item(ctx, bundle, constants)?
        .expect("the distributor is spent");
    assert_eq!(distributor.coin, coin);
    assert_eq!(distributor.actual_deposit_slot_value(old_slot), actual);

    Ok(())
}

/// The owner of an NFT is only hashed, so it can be any atom.
#[test]
fn test_unstake_nft_with_odd_owner() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let constants = active_distributor(CURATED).info.constants;
    let hash = |byte| Bytes32::new([byte; 32]);
    let slot = RewardDistributorEntrySlotValue {
        counter: 3.into(),
        payout_puzzle_hash: hash(16),
        initial_cumulative_payout: 90,
        shares: 3,
    };

    let args = RewardDistributorUnstakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        constants.precision,
        CURATED,
    )?;
    let puzzle = ctx.curry(args)?;
    let nft = (
        hash(20),
        (hash(21), (hash(22), (hash(23), ("owner", (hash(24), 2))))),
    );
    let solution = ctx.alloc(&(slot.clone(), ((20, 0), [nft])))?;

    let (parsed, child) =
        parse_distributor_action(ctx, CURATED, Spend::new(puzzle, solution), Unreported::NONE)?;
    assert_eq!(
        parsed.pending_spend.spent_entry_slots,
        slice::from_ref(&slot)
    );
    let [entry] = parsed.pending_spend.created_entry_slots.as_slice() else {
        panic!("expected an entry");
    };
    assert_eq!(entry.shares, 1);
    assert_eq!(parsed.pending_spend.spent_deposit_slots.len(), 1);
    assert_eq!(child.info.state.active_shares, 8);

    Ok(())
}

/// A withdrawal uses the given commitment, not a pending one for the same epoch.
#[test]
fn test_withdraw_with_another_pending_commitment() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut sim = Simulator::new();
    let clawback_ph: Bytes32 = 1.tree_hash().into();

    let (mut distributor, slot) = reward_distributor(MANAGED);
    sim.insert_coin(distributor.coin);
    sim.insert_coin(distributor.reserve.coin);
    sim.insert_coin(slot.coin);

    let commit = |ctx: &mut SpendContext, distributor: &mut RewardDistributor, slot, ph, amount| {
        distributor
            .new_action::<RewardDistributorCommitIncentivesAction>()
            .spend(ctx, distributor, slot, FIRST_EPOCH, ph, amount)
    };

    let _ = commit(ctx, &mut distributor, slot, clawback_ph, 100)?;
    let reward_value = distributor.pending_spend.created_reward_slots[0];
    let reward_slot =
        distributor.created_slot_value_to_slot(reward_value, RewardDistributorSlotNonce::REWARD);
    let commitment = distributor.created_slot_value_to_slot(
        distributor.pending_spend.created_commitment_slots[0],
        RewardDistributorSlotNonce::COMMITMENT,
    );
    let cat = reward_cat(&mut sim, 1, 100);
    let (_, mut distributor) = spend_distributor(ctx, &mut sim, distributor, Some(cat))?;

    // Add another commitment to the epoch in the same spend
    let _ = commit(
        ctx,
        &mut distributor,
        reward_slot.clone(),
        Bytes32::new([0xee; 32]),
        50,
    )?;
    let (conditions, withdrawn) = distributor
        .new_action::<RewardDistributorWithdrawIncentivesAction>()
        .spend(ctx, &mut distributor, commitment.clone(), reward_slot)?;
    assert_eq!(withdrawn, 100);
    assert_eq!(
        distributor.pending_spend.spent_commitment_slots,
        [commitment.info.value]
    );

    let clawback_coin = sim.new_coin(clawback_ph, 0);
    let one = ctx.alloc(&1)?;
    let solution = ctx.alloc(&conditions)?;
    ctx.spend(clawback_coin, Spend::new(one, solution))?;
    let cat = reward_cat(&mut sim, 2, 50);
    let (_, child) = spend_distributor(ctx, &mut sim, distributor, Some(cat))?;
    assert_eq!(child.info.state.total_reserves, 50);

    Ok(())
}

/// Entries can have the same custody puzzle hash, and deposits can be for the same amount. Only the
/// slots that the pending actions replaced are followed.
#[test]
fn test_actual_slots_with_the_same_owner() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut distributor = active_distributor(CAT_STAKING);
    let constants = distributor.info.constants;
    let custody = Bytes32::new([16; 32]);
    let entry = |counter: i32, initial_cumulative_payout, shares| RewardDistributorEntrySlotValue {
        counter: BigInt::from(counter),
        payout_puzzle_hash: custody,
        initial_cumulative_payout,
        shares,
    };
    // Slots from an earlier spend
    let old_slots = active_distributor(MANAGED);
    let slot =
        old_slots.created_slot_value_to_slot(entry(3, 90, 3), RewardDistributorSlotNonce::ENTRY);
    let deposit = old_slots.created_slot_value_to_slot(
        RewardDistributorDepositSlotValue::new(
            custody,
            7,
            RewardDistributorDepositSlotAsset::CatAmount(7),
        ),
        RewardDistributorSlotNonce::DEPOSIT,
    );

    // Stake a second entry
    let args = RewardDistributorStakeAction::new_args(
        ctx,
        constants.launcher_id,
        constants.max_seconds_offset,
        CAT_STAKING,
    )?;
    let puzzle = ctx.curry(args)?;
    let lock_solution = RewardDistributorCatLockingPuzzleSolution {
        my_id: distributor.coin.coin_id(),
        cat_amount: 7,
        cat_maker_solution_rest: (),
    };
    let solution = ctx.alloc(&(lock_solution, (-1, (custody, (0, 0)))))?;
    distributor.insert_action_spend(ctx, Spend::new(puzzle, solution))?;
    let second = distributor.pending_spend.created_entry_slots[0].clone();
    assert_eq!(second, entry(0, 100, 7));

    assert_eq!(distributor.actual_entry_slot_value(slot.clone()), slot);
    assert_eq!(
        distributor.actual_deposit_slot_value(deposit.clone()),
        deposit
    );

    // Pay out the first entry
    let puzzle = payout_puzzle(ctx)?;
    let solution = ctx.alloc(&(3, (30, (custody, (0, (3, 90))))))?;
    distributor.insert_action_spend(ctx, Spend::new(puzzle, solution))?;

    let actual = distributor.actual_entry_slot_value(slot);
    assert_eq!(actual.info.value, entry(4, 100, 3));
    assert_eq!(actual.coin.parent_coin_info, distributor.coin.coin_id());

    let second = distributor.created_slot_value_to_slot(second, RewardDistributorSlotNonce::ENTRY);
    assert_eq!(distributor.actual_entry_slot_value(second.clone()), second);

    Ok(())
}

/// A mempool item can spend the distributor several times, and list the spends in any order. A slot that
/// was confirmed before all of them has to be followed through each one.
#[rstest]
fn test_actual_slots_after_several_spends(
    #[values(false, true)] reversed: bool,
    #[values(lowest_counter(), (-2).into(), 3.into())] counter: BigInt,
) -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut sim = Simulator::new();
    sim.set_next_timestamp(FIRST_EPOCH + 50)?;
    sim.create_block();

    let parent = active_distributor(CAT_STAKING);
    let slot = parent.created_slot_value_to_slot(
        RewardDistributorEntrySlotValue {
            counter: counter.clone(),
            payout_puzzle_hash: Bytes32::new([16; 32]),
            initial_cumulative_payout: 90,
            shares: 3,
        },
        RewardDistributorSlotNonce::ENTRY,
    );
    let mut distributor = parent.child(parent.info.state);
    let constants = distributor.info.constants;
    for coin in [distributor.coin, distributor.reserve.coin, slot.coin] {
        sim.insert_coin(coin);
    }

    let pay_out = |ctx: &mut SpendContext, distributor: &mut RewardDistributor, time, slot| {
        let _ = distributor
            .new_action::<RewardDistributorSyncAction>()
            .spend(ctx, distributor, FIRST_EPOCH + time)?;
        distributor
            .new_action::<RewardDistributorInitiatePayoutAction>()
            .spend(ctx, distributor, slot)
    };

    let mut latest_slot = slot.clone();
    for time in [20, 25, 30] {
        let _ = pay_out(ctx, &mut distributor, time, latest_slot)?;
        latest_slot = distributor.created_slot_value_to_slot(
            distributor.pending_spend.created_entry_slots[0].clone(),
            RewardDistributorSlotNonce::ENTRY,
        );
        (distributor, _) = distributor.finish_spend(ctx, vec![])?;
    }

    let mut spends = ctx.take();
    if reversed {
        spends.reverse();
    }
    let bundle = SpendBundle::new(spends, Signature::default());
    let mut distributor = RewardDistributor::from_mempool_item(ctx, bundle, constants)?
        .expect("the distributor is spent");
    assert_eq!(
        distributor.actual_entry_slot_value(slot.clone()),
        latest_slot
    );

    let _ = pay_out(ctx, &mut distributor, 40, slot)?;
    assert_eq!(
        distributor.pending_spend.created_entry_slots[1].counter,
        counter + 4
    );
    let _ = distributor.finish_spend(ctx, vec![])?;
    sim.spend_coins(ctx.take(), &[])?;

    Ok(())
}

/// The shares of a deposit can go back to an earlier value. Each slot is only followed through the
/// spends after the one that created it.
#[test]
fn test_actual_deposit_slot_with_a_repeated_value() {
    let value = |shares| {
        RewardDistributorDepositSlotValue::nft(
            Bytes32::new([16; 32]),
            shares,
            Bytes32::new([20; 32]),
        )
    };
    let mut distributor = active_distributor(CURATED);
    let mut slots = Vec::new();
    let mut replaced = Vec::new();
    let mut previous = None;
    // The last spend replaces the deposit twice
    for spend in [&[3][..], &[2], &[3], &[2, 3]] {
        for &shares in spend {
            let slot = distributor
                .created_slot_value_to_slot(value(shares), RewardDistributorSlotNonce::DEPOSIT);
            replaced.extend(previous.map(|previous| (previous, slot.clone())));
            previous = Some(slot.info.value);
            slots.push(slot);
        }
        distributor = distributor.child(distributor.info.state);
    }
    distributor.pending_spend.replaced_deposit_slots = replaced;

    // This one was spent by the same spend that created it
    let _ = slots.remove(3);
    for slot in &slots {
        assert_eq!(
            distributor.actual_deposit_slot_value(slot.clone()),
            slots[3]
        );
    }

    // A pending action can also replace a slot with an equal one
    for shares in [3, 2] {
        distributor
            .pending_spend
            .logs
            .push(RewardDistributorActionLog::Unparsed(
                RewardDistributorUnparsedActionLog {
                    action_puzzle_hash: Bytes32::default(),
                    error: String::new(),
                    spent_reward_slots: vec![],
                    spent_commitment_slots: vec![],
                    spent_entry_slots: vec![],
                    spent_deposit_slots: vec![value(3)],
                    created_reward_slots: vec![],
                    created_commitment_slots: vec![],
                    created_entry_slots: vec![],
                    created_deposit_slots: vec![value(shares)],
                    changes: None,
                },
            ));
        let latest = distributor
            .created_slot_value_to_slot(value(shares), RewardDistributorSlotNonce::DEPOSIT);
        for slot in slots.iter().chain([&latest]) {
            assert_eq!(distributor.actual_deposit_slot_value(slot.clone()), latest);
        }
    }
}

/// A reward slot is followed through the earlier spends of the same mempool item.
#[test]
fn test_actual_reward_slot_after_several_spends() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut sim = Simulator::new();
    sim.set_next_timestamp(FIRST_EPOCH + 50)?;
    sim.create_block();

    let (mut distributor, slot) = reward_distributor(MANAGED);
    let constants = distributor.info.constants;
    for coin in [distributor.coin, distributor.reserve.coin, slot.coin] {
        sim.insert_coin(coin);
    }

    let commit = |ctx: &mut SpendContext, distributor: &mut RewardDistributor, slot| {
        distributor
            .new_action::<RewardDistributorCommitIncentivesAction>()
            .spend(
                ctx,
                distributor,
                slot,
                FIRST_EPOCH,
                Bytes32::new([16; 32]),
                100,
            )
    };
    let one = ctx.alloc(&1)?;
    let mut cat_spend = |parent| {
        CatSpend::new(
            reward_cat(&mut sim, parent, 100),
            Spend::new(one, NodePtr::NIL),
        )
    };
    let cat_spends = [cat_spend(1), cat_spend(2)];

    let _ = commit(ctx, &mut distributor, slot.clone())?;
    let (distributor, _) = distributor.finish_spend(ctx, vec![cat_spends[0]])?;
    // The last spend doesn't have any actions
    let _ = distributor.finish_spend(ctx, vec![])?;

    let bundle = SpendBundle::new(ctx.take(), Signature::default());
    let mut distributor = RewardDistributor::from_mempool_item(ctx, bundle, constants)?
        .expect("the distributor is spent");
    let _ = commit(ctx, &mut distributor, slot)?;
    let (child, _) = distributor.finish_spend(ctx, vec![cat_spends[1]])?;
    assert_eq!(child.info.state.total_reserves, 200);
    sim.spend_coins(ctx.take(), &[])?;

    Ok(())
}

/// One spend can list the action that creates a slot after the one that spends it.
#[test]
fn test_actual_reward_slot_after_reordered_actions() -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let (mut distributor, slot) = reward_distributor(MANAGED);
    let new_slot = |counter, rewards| {
        let value = RewardDistributorRewardSlotValue::new(counter, FIRST_EPOCH, false, rewards);
        distributor.created_slot_value_to_slot(value, RewardDistributorSlotNonce::REWARD)
    };
    let (first, second) = (new_slot(1, 100), new_slot(2, 150));

    for (slot, amount) in [(&first, 50), (&slot, 100)] {
        // This slot isn't replaced by the action that's already pending
        let mut next = RewardDistributor {
            pending_spend: RewardDistributorPendingSpendInfo::new(
                distributor.pending_spend.latest_state.1,
            ),
            ..distributor.clone()
        };
        let _ = next
            .new_action::<RewardDistributorCommitIncentivesAction>()
            .spend(
                ctx,
                &mut next,
                slot.clone(),
                FIRST_EPOCH,
                Bytes32::new([16; 32]),
                amount,
            )?;
        distributor.pending_spend.add_delta(next.pending_spend);
    }

    for slot in [slot, first, second.clone()] {
        assert_eq!(distributor.actual_reward_slot_value(slot), second);
    }

    Ok(())
}

/// Other CATs are spent in the same ring as the reserve, so they're spent again with it. The
/// revocation layer accepts any value as `true`. The reserve can also be any coin with the right
/// puzzle and amount, not only a child of the last one.
#[rstest]
fn test_mempool_item_with_unusual_cats(#[values(1, 2)] hidden: u8) -> anyhow::Result<()> {
    let ctx = &mut SpendContext::new();
    let mut sim = Simulator::new();
    sim.set_next_timestamp(FIRST_EPOCH + 50)?;
    sim.create_block();

    let parent = active_distributor(MANAGED);
    let mut distributor = parent.child(parent.info.state);
    let constants = distributor.info.constants;
    sim.insert_coin(distributor.coin);
    sim.insert_coin(distributor.reserve.coin);

    let sync = |ctx: &mut SpendContext, distributor: &mut RewardDistributor, time| {
        distributor
            .new_action::<RewardDistributorSyncAction>()
            .spend(ctx, distributor, FIRST_EPOCH + time)
    };

    let layer = RevocationLayer::new(1.tree_hash().into(), Bytes32::new([16; 32]));
    let puzzle = layer.construct_puzzle(ctx)?;
    let puzzle_hash = ctx.tree_hash(puzzle).into();
    let revoked_cat = reward_cat_with_puzzle(&mut sim, 1, 100, puzzle_hash);
    let output = Conditions::<NodePtr>::new().create_coin(Bytes32::new([17; 32]), 100, Memos::None);
    let solution = ctx.alloc(&clvm_list!(hidden, 1, output))?;
    let revoked_spend = CatSpend::new(revoked_cat, Spend::new(puzzle, solution));

    let _ = sync(ctx, &mut distributor, 20)?;
    let (mut distributor, _) = distributor.finish_spend(ctx, vec![revoked_spend])?;

    let other_reserve = reward_cat_with_puzzle(
        &mut sim,
        2,
        distributor.reserve.coin.amount,
        distributor.reserve.inner_puzzle_hash,
    );
    distributor.reserve.coin = other_reserve.coin;
    distributor.reserve.proof = other_reserve.lineage_proof.expect("it has a parent");
    let _ = sync(ctx, &mut distributor, 30)?;
    let _ = distributor.finish_spend(ctx, vec![])?;

    let mut spends = ctx.take();
    extend_cat_lineage_proof(ctx, &mut spends, revoked_cat.coin)?;
    let bundle = SpendBundle::new(spends, Signature::default());
    let mut distributor = RewardDistributor::from_mempool_item(ctx, bundle, constants)?
        .expect("the distributor is spent");
    let _ = sync(ctx, &mut distributor, 40)?;
    let _ = distributor.finish_spend(ctx, vec![])?;
    sim.spend_coins(ctx.take(), &[])?;

    Ok(())
}
