mod action_log;
mod add_entry;
mod add_incentives;
mod commit_incentives;
mod initiate_payout;
mod new_epoch;
mod refresh;
mod remove_entry;
mod stake;
mod sync;
mod unstake;
mod withdraw_incentives;

pub use action_log::*;
pub use add_entry::*;
pub use add_incentives::*;
pub use commit_incentives::*;
pub use initiate_payout::*;
pub use new_epoch::*;
pub use refresh::*;
pub use remove_entry::*;
pub use stake::*;
pub use sync::*;
pub use unstake::*;
pub use withdraw_incentives::*;

use chia_sdk_types::puzzles::RewardDistributorEntryPayoutInfo;

use crate::DriverError;

use super::checked_add;

/// Calculates `bps` basis points of `amount`, rounded down to match the puzzles, which use
/// arbitrary precision integers. Fails with [`DriverError::TryFromInt`] if the result doesn't fit
/// in a [`u64`], which can only happen if `bps` is greater than 10,000.
fn bps_of(amount: u64, bps: u64) -> Result<u64, DriverError> {
    Ok(u64::try_from(u128::from(amount) * u128::from(bps) / 10000)?)
}

/// Subtracts `b` from `a`, failing with [`DriverError::ArithmeticOverflow`] instead of wrapping.
fn checked_sub(a: u64, b: u64) -> Result<u64, DriverError> {
    a.checked_sub(b).ok_or(DriverError::ArithmeticOverflow)
}

/// Calculates `shares * (cumulative_payout - initial_cumulative_payout)`, the payout owed to
/// `shares` shares of an entry multiplied by the distributor's precision.
///
/// Fails with [`DriverError::ArithmeticOverflow`] if `initial_cumulative_payout` is greater than
/// `cumulative_payout` or the product doesn't fit in a [`u128`].
fn entry_payout_precision(
    shares: u64,
    cumulative_payout: u128,
    initial_cumulative_payout: u128,
) -> Result<u128, DriverError> {
    cumulative_payout
        .checked_sub(initial_cumulative_payout)
        .and_then(|payout_per_share| payout_per_share.checked_mul(u128::from(shares)))
        .ok_or(DriverError::ArithmeticOverflow)
}

/// Calculates the payout owed to `shares` shares of an entry, which is
/// `shares * (cumulative_payout - initial_cumulative_payout) / precision` rounded down, and the
/// rounding error, as the puzzles do.
///
/// Fails with [`DriverError::ArithmeticOverflow`] if `initial_cumulative_payout` is greater than
/// `cumulative_payout`, the product doesn't fit in a [`u128`], or `precision` is zero, and with
/// [`DriverError::TryFromInt`] if the payout doesn't fit in a [`u64`].
fn entry_payout(
    shares: u64,
    cumulative_payout: u128,
    initial_cumulative_payout: u128,
    precision: u64,
) -> Result<RewardDistributorEntryPayoutInfo, DriverError> {
    let precision = u128::from(precision);

    if precision == 0 {
        return Err(DriverError::ArithmeticOverflow);
    }

    let payout_precision =
        entry_payout_precision(shares, cumulative_payout, initial_cumulative_payout)?;

    Ok(RewardDistributorEntryPayoutInfo {
        payout_amount: u64::try_from(payout_precision / precision)?,
        payout_rounding_error: payout_precision % precision,
    })
}

#[cfg(test)]
mod tests {
    use chia_protocol::{Bytes32, Coin};
    use chia_puzzle_types::{LineageProof, Proof};
    use chia_sdk_types::puzzles::{
        RewardDistributorCatLockingPuzzleSolution, RewardDistributorCatUnlockingPuzzleSolution,
        RewardDistributorCommitIncentivesActionSolution, RewardDistributorCommitmentSlotValue,
        RewardDistributorDlInfo, RewardDistributorEntryPayoutInfo, RewardDistributorEntrySlotValue,
        RewardDistributorInitiatePayoutActionSolution, RewardDistributorNewEpochActionSolution,
        RewardDistributorRefreshNftsFromDlActionSolution, RewardDistributorRefreshNftsTotals,
        RewardDistributorRewardSlotValue, RewardDistributorSlotNonce,
        RewardDistributorStakeActionSolution, RewardDistributorUnstakeActionSolution,
        RewardDistributorWithdrawIncentivesActionSolution, SlotAndNfts, SlotInfo,
    };
    use clvm_utils::ToTreeHash;
    use clvmr::NodePtr;
    use num_bigint::BigInt;

    use crate::{
        Cat, CatInfo, DriverError, Reserve, RewardDistributor, RewardDistributorConstants,
        RewardDistributorInfo, RewardDistributorState, RewardDistributorStateTransition,
        RewardDistributorType, RoundRewardInfo, RoundTimeInfo, Slot, SpendContext,
    };

    use super::*;

    const EPOCH_START: u64 = 1000;

    // Half of `u64::MAX`, rounded down, as the puzzle computes it.
    const HALF: u64 = u64::MAX / 2;

    fn lineage_proof() -> LineageProof {
        LineageProof {
            parent_parent_coin_info: Bytes32::default(),
            parent_inner_puzzle_hash: Bytes32::default(),
            parent_amount: 1,
        }
    }

    fn distributor(state: RewardDistributorState, bps: u64) -> RewardDistributor {
        distributor_of_type(
            state,
            bps,
            RewardDistributorType::Managed {
                manager_singleton_launcher_id: Bytes32::new([1; 32]),
            },
        )
    }

    fn distributor_of_type(
        state: RewardDistributorState,
        bps: u64,
        distributor_type: RewardDistributorType,
    ) -> RewardDistributor {
        let constants = RewardDistributorConstants::without_launcher_id(
            distributor_type,
            Bytes32::new([2; 32]),
            100,
            1,
            0,
            1,
            false,
            bps,
            bps,
            Bytes32::new([3; 32]),
        )
        .with_launcher_id(Bytes32::new([4; 32]));

        RewardDistributor::new(
            Coin::new(Bytes32::default(), Bytes32::default(), 1),
            Proof::Lineage(lineage_proof()),
            RewardDistributorInfo::new(state, constants),
            Reserve::new(
                Bytes32::default(),
                lineage_proof(),
                constants.reserve_asset_id,
                Bytes32::default(),
                0,
                state.total_reserves,
            ),
        )
    }

    fn state(total_reserves: u64, last_update: u64, epoch_end: u64) -> RewardDistributorState {
        RewardDistributorState {
            total_reserves,
            active_shares: 0,
            round_reward_info: RoundRewardInfo {
                cumulative_payout: 0,
                remaining_rewards: 0,
            },
            round_time_info: RoundTimeInfo {
                last_update,
                epoch_end,
            },
        }
    }

    fn slot<V: ToTreeHash>(distributor: &RewardDistributor, nonce: u64, value: V) -> Slot<V> {
        Slot::new(
            lineage_proof(),
            SlotInfo::from_value(distributor.info.constants.launcher_id, nonce, value),
        )
    }

    fn reward_slot(distributor: &RewardDistributor) -> Slot<RewardDistributorRewardSlotValue> {
        slot(
            distributor,
            RewardDistributorSlotNonce::REWARD.to_u64(),
            RewardDistributorRewardSlotValue::new(0, EPOCH_START, false, u64::MAX),
        )
    }

    #[test]
    fn test_add_incentives_fee_does_not_overflow() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut distributor = distributor(state(0, 0, EPOCH_START), 5000);

        let action = distributor.new_action::<RewardDistributorAddIncentivesAction>();
        let _conditions = action.spend(ctx, &mut distributor, u64::MAX)?;

        assert_eq!(
            distributor.pending_spend.latest_state.1.total_reserves,
            u64::MAX - HALF
        );

        Ok(())
    }

    #[test]
    fn test_new_epoch_fee_does_not_overflow() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut distributor = distributor(state(u64::MAX, EPOCH_START, EPOCH_START), 5000);

        let reward_slot = reward_slot(&distributor);
        let action = distributor.new_action::<RewardDistributorNewEpochAction>();
        let (_, fee) = action.spend(ctx, &mut distributor, reward_slot)?;

        assert_eq!(fee, HALF);
        assert_eq!(
            distributor.pending_spend.latest_state.1.total_reserves,
            u64::MAX - HALF
        );

        Ok(())
    }

    #[test]
    fn test_withdraw_incentives_share_does_not_overflow() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut distributor = distributor(state(u64::MAX, 0, 0), 5000);

        let reward_slot = reward_slot(&distributor);
        let commitment_slot = slot(
            &distributor,
            RewardDistributorSlotNonce::COMMITMENT.to_u64(),
            RewardDistributorCommitmentSlotValue::new(EPOCH_START, Bytes32::new([5; 32]), u64::MAX),
        );
        let action = distributor.new_action::<RewardDistributorWithdrawIncentivesAction>();
        let (_, withdrawal_share) =
            action.spend(ctx, &mut distributor, commitment_slot, reward_slot)?;

        assert_eq!(withdrawal_share, HALF);
        assert_eq!(
            distributor.pending_spend.latest_state.1.total_reserves,
            u64::MAX - HALF
        );

        let RewardDistributorActionLog::WithdrawIncentives(log) = distributor.pending_spend.logs[0]
        else {
            panic!("expected a withdraw incentives log");
        };
        assert_eq!(log.created_reward_slot.rewards, u64::MAX - HALF);

        Ok(())
    }

    #[test]
    fn test_withdraw_incentives_share_that_does_not_fit_is_an_error() {
        assert!(is_overflow(withdraw_log(0, u64::MAX, u64::MAX, 20_000)));
    }

    fn no_changes() -> RewardDistributorStateTransition {
        let state = state(0, 0, 0);
        RewardDistributorStateTransition {
            old_state: state,
            new_state: state,
        }
    }

    fn is_overflow<T>(result: Result<T, DriverError>) -> bool {
        result.is_err_and(|error| matches!(error, DriverError::ArithmeticOverflow))
    }

    fn is_invalid_epoch<T>(result: Result<T, DriverError>) -> bool {
        result.is_err_and(|error| matches!(error, DriverError::InvalidRewardDistributorEpoch))
    }

    fn withdraw_log(
        reward_slot_counter: u64,
        committed_value: u64,
        reward_slot_total_rewards: u64,
        withdrawal_share_bps: u64,
    ) -> Result<RewardDistributorWithdrawIncentivesActionLog, DriverError> {
        let ctx = &mut SpendContext::new();
        let solution = ctx.alloc(&RewardDistributorWithdrawIncentivesActionSolution {
            reward_slot_counter,
            reward_slot_epoch_time: EPOCH_START,
            clawback_ph: Bytes32::default(),
            committed_value: committed_value.into(),
            reward_slot_total_rewards: reward_slot_total_rewards.into(),
            reward_slot_next_epoch_initialized: false,
        })?;
        RewardDistributorWithdrawIncentivesAction::get_log(
            ctx,
            solution,
            no_changes(),
            withdrawal_share_bps,
        )
    }

    #[test]
    fn test_withdraw_incentives_share_over_slot_rewards_is_an_error() -> anyhow::Result<()> {
        // The slot holds less than the withdrawal share, which would underflow.
        assert!(is_overflow(withdraw_log(0, 1000, 99, 1000)));

        // Exactly the slot's rewards is fine.
        let log = withdraw_log(0, 1000, 100, 1000)?;
        assert_eq!(log.created_reward_slot.rewards, 0);
        assert_eq!(log.created_reward_slot.counter, 1);

        Ok(())
    }

    #[test]
    fn test_withdraw_incentives_counter_overflow_is_an_error() {
        assert!(is_overflow(withdraw_log(u64::MAX, 0, 0, 1000)));
    }

    fn commit_log(
        solution: RewardDistributorCommitIncentivesActionSolution,
        epoch_seconds: u64,
    ) -> Result<RewardDistributorCommitIncentivesActionLog, DriverError> {
        let ctx = &mut SpendContext::new();
        let solution = ctx.alloc(&solution)?;
        RewardDistributorCommitIncentivesAction::get_log(ctx, solution, no_changes(), epoch_seconds)
    }

    fn commit_solution(
        slot_epoch_time: u64,
        epoch_start: u64,
    ) -> RewardDistributorCommitIncentivesActionSolution {
        RewardDistributorCommitIncentivesActionSolution {
            slot_counter: 0,
            slot_epoch_time,
            slot_next_epoch_initialized: false,
            slot_total_rewards: 0.into(),
            epoch_start,
            clawback_ph: Bytes32::default(),
            rewards_to_add: 7.into(),
        }
    }

    #[test]
    fn test_commit_incentives_rewards_overflow_is_an_error() -> anyhow::Result<()> {
        let mut solution = commit_solution(EPOCH_START, EPOCH_START);
        solution.slot_total_rewards = (u64::MAX - 6).into();
        assert!(is_overflow(commit_log(solution, 100)));

        solution.slot_total_rewards = (u64::MAX - 7).into();
        let log = commit_log(solution, 100)?;
        assert_eq!(log.created_reward_slots[0].rewards, u64::MAX);

        Ok(())
    }

    #[test]
    fn test_commit_incentives_counter_overflow_is_an_error() {
        let mut solution = commit_solution(EPOCH_START, EPOCH_START);
        solution.slot_counter = u64::MAX;
        assert!(is_overflow(commit_log(solution, 100)));

        let mut solution = commit_solution(EPOCH_START, EPOCH_START + 100);
        solution.slot_counter = u64::MAX;
        assert!(is_overflow(commit_log(solution, 100)));
    }

    #[test]
    fn test_commit_incentives_creates_slots_up_to_the_target_epoch() -> anyhow::Result<()> {
        let mut solution = commit_solution(EPOCH_START, EPOCH_START + 300);
        solution.slot_counter = 4;
        solution.slot_total_rewards = 50.into();
        let log = commit_log(solution, 100)?;

        let slot = |counter, epoch_start, next_epoch_initialized, rewards: u64| {
            RewardDistributorRewardSlotValue::new(
                counter,
                epoch_start,
                next_epoch_initialized,
                rewards,
            )
        };
        assert_eq!(
            log.created_reward_slots,
            vec![
                slot(5, EPOCH_START, true, 50),
                slot(0, EPOCH_START + 300, false, 7),
                slot(0, EPOCH_START + 100, true, 0),
                slot(0, EPOCH_START + 200, true, 0),
            ]
        );

        // The next epoch needs no slots in between.
        let log = commit_log(commit_solution(EPOCH_START, EPOCH_START + 100), 100)?;
        assert_eq!(log.created_reward_slots.len(), 2);

        Ok(())
    }

    #[test]
    fn test_commit_incentives_zero_epoch_seconds_is_an_error() -> anyhow::Result<()> {
        // This used to loop forever.
        assert!(is_invalid_epoch(commit_log(
            commit_solution(EPOCH_START, EPOCH_START + 1),
            0
        )));

        // Committing to the spent slot's own epoch doesn't use the epoch length, and the puzzle
        // allows it.
        let log = commit_log(commit_solution(EPOCH_START, EPOCH_START), 0)?;
        assert_eq!(log.created_reward_slots.len(), 1);

        Ok(())
    }

    #[test]
    fn test_commit_incentives_unreachable_epoch_is_an_error() {
        // Before the spent slot's epoch.
        assert!(is_invalid_epoch(commit_log(
            commit_solution(EPOCH_START, EPOCH_START - 100),
            100
        )));

        // Not a whole number of epochs after it.
        assert!(is_invalid_epoch(commit_log(
            commit_solution(EPOCH_START, EPOCH_START + 150),
            100
        )));

        // Stepping past `u64::MAX` used to overflow.
        assert!(is_invalid_epoch(commit_log(
            commit_solution(u64::MAX - 5, u64::MAX),
            10
        )));
    }

    #[test]
    fn test_commit_incentives_near_u64_max_is_parsed() -> anyhow::Result<()> {
        let log = commit_log(commit_solution(u64::MAX - 10, u64::MAX), 5)?;
        assert_eq!(
            log.created_reward_slots
                .iter()
                .map(|slot| slot.epoch_start)
                .collect::<Vec<_>>(),
            vec![u64::MAX - 10, u64::MAX, u64::MAX - 5]
        );
        Ok(())
    }

    #[test]
    fn test_commit_incentives_slot_count_is_bounded() -> anyhow::Result<()> {
        // 8,148 `CREATE_COIN`s fit in a block, and two of them are the updated reward slot and
        // the commitment slot.
        let log = commit_log(commit_solution(0, 8146), 1)?;
        assert_eq!(log.created_reward_slots.len(), 8147);

        assert!(is_invalid_epoch(commit_log(commit_solution(0, 8147), 1)));

        // This used to push `u64::MAX` slots.
        assert!(is_invalid_epoch(commit_log(
            commit_solution(0, u64::MAX),
            1
        )));

        Ok(())
    }

    #[test]
    fn test_commit_incentives_spend_with_unreachable_epoch_is_an_error() {
        let ctx = &mut SpendContext::new();
        let mut distributor = distributor(state(0, 0, EPOCH_START), 5000);
        let reward_slot = reward_slot(&distributor);

        let action = distributor.new_action::<RewardDistributorCommitIncentivesAction>();
        assert!(is_invalid_epoch(action.spend(
            ctx,
            &mut distributor,
            reward_slot,
            EPOCH_START + 150,
            Bytes32::default(),
            1,
        )));

        // The failed spend doesn't leave the reward slot's spend behind.
        assert!(ctx.take().is_empty());
        assert!(distributor.pending_spend.logs.is_empty());
    }

    #[test]
    fn test_commit_incentives_spend_that_fails_to_parse_leaves_no_spends() {
        let ctx = &mut SpendContext::new();
        let mut distributor = distributor(state(0, 0, EPOCH_START), 5000);

        // The reward slot already holds `u64::MAX`, so adding to it overflows in `get_log`,
        // after the puzzle has run.
        let reward_slot = reward_slot(&distributor);
        let action = distributor.new_action::<RewardDistributorCommitIncentivesAction>();
        assert!(is_overflow(action.spend(
            ctx,
            &mut distributor,
            reward_slot,
            EPOCH_START,
            Bytes32::default(),
            1,
        )));

        assert!(ctx.take().is_empty());
        assert!(distributor.pending_spend.logs.is_empty());
    }

    #[test]
    fn test_entry_payout() -> anyhow::Result<()> {
        // 3 shares * (1000 - 250) / 7 = 321 remainder 3
        let payout = entry_payout(3, 1000, 250, 7)?;
        assert_eq!(payout.payout_amount, 321);
        assert_eq!(payout.payout_rounding_error, 3);

        // The entry's initial cumulative payout is after the current one.
        assert!(is_overflow(entry_payout(1, 250, 1000, 7)));

        // The product doesn't fit in a `u128`.
        assert!(is_overflow(entry_payout(u64::MAX, u128::MAX, 0, 7)));

        // Zero precision used to divide by zero.
        assert!(is_overflow(entry_payout(1, 1, 0, 0)));

        // The payout doesn't fit in a `u64`.
        assert!(
            entry_payout(u64::MAX, 2, 0, 1)
                .is_err_and(|error| matches!(error, DriverError::TryFromInt(_)))
        );

        Ok(())
    }

    #[test]
    fn test_new_epoch_counter_overflow_is_an_error() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let solution = ctx.alloc(&RewardDistributorNewEpochActionSolution {
            slot_counter: u64::MAX,
            slot_epoch_time: EPOCH_START,
            slot_next_epoch_initialized: false,
            slot_total_rewards: 0.into(),
            epoch_total_rewards: 0.into(),
        })?;
        assert!(is_overflow(RewardDistributorNewEpochAction::get_log(
            ctx,
            solution,
            no_changes()
        )));
        Ok(())
    }

    #[test]
    fn test_initiate_payout_counter_above_u64() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let solution = ctx.alloc(&RewardDistributorInitiatePayoutActionSolution {
            slot_counter: u64::MAX.into(),
            entry_payout_amount: 0,
            entry_payout_puzzle_hash: Bytes32::default(),
            payout_rounding_error: 0,
            entry_shares: 0,
            entry_initial_cumulative_payout: 0,
        })?;
        let log = RewardDistributorInitiatePayoutAction::get_log(ctx, solution, no_changes())?;
        assert_eq!(log.spent_entry_slot.counter, u64::MAX.into());
        assert_eq!(log.created_entry_slot.counter, after_u64_max());
        Ok(())
    }

    fn after_u64_max() -> BigInt {
        BigInt::from(u64::MAX) + 1
    }

    fn entry_slot(counter: impl Into<BigInt>, shares: u64) -> RewardDistributorEntrySlotValue {
        RewardDistributorEntrySlotValue {
            counter: counter.into(),
            payout_puzzle_hash: Bytes32::new([5; 32]),
            initial_cumulative_payout: 0,
            shares,
        }
    }

    /// An entry slot that claims a cumulative payout after the distributor's, as a slot from a
    /// newer distributor state would.
    fn entry_slot_ahead_of_the_distributor(
        distributor: &RewardDistributor,
    ) -> Slot<RewardDistributorEntrySlotValue> {
        let mut value = entry_slot(0, 1);
        value.initial_cumulative_payout = 1;
        slot(
            distributor,
            RewardDistributorSlotNonce::ENTRY.to_u64(),
            value,
        )
    }

    #[test]
    fn test_initiate_payout_spend_with_entry_ahead_of_the_distributor_is_an_error() {
        let ctx = &mut SpendContext::new();
        let mut distributor = distributor(state(0, 0, 0), 0);
        let entry_slot = entry_slot_ahead_of_the_distributor(&distributor);

        let action = distributor.new_action::<RewardDistributorInitiatePayoutAction>();
        assert!(is_overflow(action.spend(ctx, &mut distributor, entry_slot)));
        assert!(ctx.take().is_empty());
    }

    #[test]
    fn test_refresh_counter_above_u64() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let solution = ctx.alloc(&RewardDistributorRefreshNftsFromDlActionSolution {
            dl_root_hash: Bytes32::default(),
            dl_info: RewardDistributorDlInfo {
                dl_metadata_rest_hash: None,
                dl_metadata_updater_hash_hash: Bytes32::default(),
                dl_inner_puzzle_hash: Bytes32::default(),
            },
            totals: RewardDistributorRefreshNftsTotals {
                total_entry_payout_amount: 0,
                total_shares_delta: 0,
                total_payout_rounding_error: 0,
            },
            slots_and_nfts: vec![SlotAndNfts {
                existing_slot_value: entry_slot(u64::MAX, 1),
                entry_payout_info: RewardDistributorEntryPayoutInfo {
                    payout_amount: 0,
                    payout_rounding_error: 0,
                },
                nfts_total_shares_delta: 0,
                nfts: vec![],
            }],
        })?;
        let log = RewardDistributorRefreshAction::get_log(
            ctx,
            solution,
            no_changes(),
            Bytes32::default(),
        )?;
        assert_eq!(log.created_entry_slots, [entry_slot(after_u64_max(), 1)]);
        Ok(())
    }

    const CAT_TYPE: RewardDistributorType = RewardDistributorType::Cat {
        asset_id: Bytes32::new([6; 32]),
        hidden_puzzle_hash: None,
    };

    fn stake_solution(
        ctx: &mut SpendContext,
        existing_slot_counter: impl Into<BigInt>,
        existing_slot_shares: u64,
        cat_amount: u64,
    ) -> Result<RewardDistributorStakeActionSolution<NodePtr>, DriverError> {
        let lock_puzzle_solution = ctx.alloc(&RewardDistributorCatLockingPuzzleSolution {
            my_id: Bytes32::default(),
            cat_amount,
            cat_maker_solution_rest: (),
        })?;
        Ok(RewardDistributorStakeActionSolution {
            lock_puzzle_solution,
            existing_slot_counter: existing_slot_counter.into(),
            entry_custody_puzzle_hash: Bytes32::new([5; 32]),
            existing_slot_cumulative_payout: 0,
            existing_slot_shares,
        })
    }

    fn stake_log(
        existing_slot_counter: impl Into<BigInt>,
        existing_slot_shares: u64,
        cat_amount: u64,
    ) -> Result<RewardDistributorStakeActionLog, DriverError> {
        let ctx = &mut SpendContext::new();
        let solution =
            stake_solution(ctx, existing_slot_counter, existing_slot_shares, cat_amount)?;
        let solution = ctx.alloc(&solution)?;
        RewardDistributorStakeAction::get_log(ctx, solution, no_changes(), CAT_TYPE)
    }

    #[test]
    fn test_stake_shares_overflow_is_an_error() -> anyhow::Result<()> {
        assert!(is_overflow(stake_log(0, u64::MAX, 1)));

        let slot = stake_log(0, u64::MAX - 1, 1)?
            .created_entry_slot
            .expect("the custody puzzle hash is 32 bytes");
        assert_eq!(slot.shares, u64::MAX);
        assert_eq!(slot.counter, 1.into());

        Ok(())
    }

    #[test]
    fn test_stake_counter_above_u64() -> anyhow::Result<()> {
        let log = stake_log(u64::MAX, 2, 1)?;
        assert_eq!(log.spent_entry_slot, Some(entry_slot(u64::MAX, 2)));
        assert_eq!(log.created_entry_slot, Some(entry_slot(after_u64_max(), 3)));
        Ok(())
    }

    fn stake_cat(
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        existing_slot: Slot<RewardDistributorEntrySlotValue>,
    ) -> Result<(), DriverError> {
        let cat = Cat::new(
            Coin::new(Bytes32::default(), Bytes32::default(), 1),
            None,
            CatInfo::new(Bytes32::new([6; 32]), None, Bytes32::default()),
        );
        distributor
            .new_action::<RewardDistributorStakeAction>()
            .spend_for_cat_mode(
                ctx,
                distributor,
                cat,
                Bytes32::new([5; 32]),
                Some(existing_slot),
            )
            .map(|_| ())
    }

    fn stake_with_existing_slot(
        ctx: &mut SpendContext,
        existing_slot: RewardDistributorEntrySlotValue,
    ) -> Result<(), DriverError> {
        let mut distributor = distributor_of_type(state(0, 0, 0), 0, CAT_TYPE);
        let nonce = RewardDistributorSlotNonce::ENTRY.to_u64();
        let existing_slot = slot(&distributor, nonce, existing_slot);
        stake_cat(ctx, &mut distributor, existing_slot)
    }

    #[test]
    fn test_stake_into_an_entry_with_a_negative_counter_is_an_error() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        for shares in [0, 3] {
            let result = stake_with_existing_slot(ctx, entry_slot(-1, shares));
            assert!(matches!(result, Err(DriverError::Custom(_))));
            assert!(ctx.take().is_empty());
        }

        stake_with_existing_slot(ctx, entry_slot(0, 3))?;
        assert_eq!(ctx.take().len(), 1);

        Ok(())
    }

    #[test]
    fn test_stake_nfts_into_an_entry_with_a_negative_counter_is_an_error() {
        let ctx = &mut SpendContext::new();
        let custody = Bytes32::new([5; 32]);
        let nonce = RewardDistributorSlotNonce::ENTRY.to_u64();

        let collection = RewardDistributorType::NftCollection {
            collection_did_launcher_id: Bytes32::new([7; 32]),
        };
        let mut distributor = distributor_of_type(state(0, 0, 0), 0, collection);
        let existing_slot = slot(&distributor, nonce, entry_slot(-1, 3));
        let result = distributor
            .new_action::<RewardDistributorStakeAction>()
            .spend_for_collection_nft_mode(
                ctx,
                &mut distributor,
                &[],
                &[],
                custody,
                Some(existing_slot),
            );
        assert!(matches!(result, Err(DriverError::Custom(_))));
        assert!(ctx.take().is_empty());

        let curated = RewardDistributorType::CuratedNft {
            store_launcher_id: Bytes32::new([7; 32]),
            refreshable: false,
        };
        let mut distributor = distributor_of_type(state(0, 0, 0), 0, curated);
        let existing_slot = slot(&distributor, nonce, entry_slot(-1, 3));
        let result = distributor
            .new_action::<RewardDistributorStakeAction>()
            .spend_for_curated_nft_mode(
                ctx,
                &mut distributor,
                &[],
                &[],
                &[],
                custody,
                Some(existing_slot),
                Bytes32::default(),
                None,
                Bytes32::default(),
                Bytes32::default(),
            );
        assert!(matches!(result, Err(DriverError::Custom(_))));
        assert!(ctx.take().is_empty());
    }

    /// A pending payout adds 1 to the counter, so shares can be added to an entry that was at -1.
    #[test]
    fn test_stake_after_a_payout_of_an_entry_with_a_negative_counter() -> anyhow::Result<()> {
        for (counter, staked_counter) in [(-1, Some(1)), (-2, None)] {
            let ctx = &mut SpendContext::new();
            let mut state = state(10, 0, 0);
            state.round_reward_info.cumulative_payout = 1;
            let mut distributor = distributor_of_type(state, 0, CAT_TYPE);
            let nonce = RewardDistributorSlotNonce::ENTRY.to_u64();
            let existing_slot = slot(&distributor, nonce, entry_slot(counter, 3));

            let (_, payout_amount) = distributor
                .new_action::<RewardDistributorInitiatePayoutAction>()
                .spend(ctx, &mut distributor, existing_slot.clone())?;
            assert_eq!(payout_amount, 3);
            ctx.take();

            let result = stake_cat(ctx, &mut distributor, existing_slot);
            if let Some(staked_counter) = staked_counter {
                result?;
                let created = &distributor.pending_spend.created_entry_slots;
                assert_eq!(created[0].counter, (counter + 1).into());
                assert_eq!(created[1].counter, staked_counter.into());
                assert_eq!(created[1].shares, 4);
            } else {
                assert!(matches!(result, Err(DriverError::Custom(_))));
                assert!(ctx.take().is_empty());
            }
        }

        Ok(())
    }

    #[test]
    fn test_stake_spend_with_entry_ahead_of_the_distributor_is_an_error() {
        let ctx = &mut SpendContext::new();
        let mut existing_slot = entry_slot(0, 1);
        existing_slot.initial_cumulative_payout = 1;
        assert!(is_overflow(stake_with_existing_slot(ctx, existing_slot)));
        assert!(ctx.take().is_empty());
    }

    fn unstake_log(
        entry_slot: RewardDistributorEntrySlotValue,
        cat_shares: u64,
    ) -> Result<RewardDistributorUnstakeActionLog, DriverError> {
        let ctx = &mut SpendContext::new();
        let solution = ctx.alloc(&RewardDistributorUnstakeActionSolution {
            entry_slot,
            entry_payout_info: RewardDistributorEntryPayoutInfo {
                payout_amount: 0,
                payout_rounding_error: 0,
            },
            unlock_puzzle_solution: RewardDistributorCatUnlockingPuzzleSolution {
                cat_parent_id: Bytes32::default(),
                cat_amount: cat_shares,
                cat_shares,
                cat_maker_solution_rest: (),
            },
        })?;
        RewardDistributorUnstakeAction::get_log(
            ctx,
            solution,
            no_changes(),
            Bytes32::new([4; 32]),
            CAT_TYPE,
            NodePtr::NIL,
        )
    }

    #[test]
    fn test_unstake_more_shares_than_the_entry_is_an_error() -> anyhow::Result<()> {
        assert!(is_overflow(unstake_log(entry_slot(0, 4), 5)));

        let log = unstake_log(entry_slot(0, 5), 5)?;
        assert_eq!(log.created_entry_slot.shares, 0);

        Ok(())
    }

    #[test]
    fn test_unstake_counter_above_u64() -> anyhow::Result<()> {
        let log = unstake_log(entry_slot(u64::MAX, 5), 5)?;
        assert_eq!(log.created_entry_slot, entry_slot(after_u64_max(), 0));

        Ok(())
    }
}
