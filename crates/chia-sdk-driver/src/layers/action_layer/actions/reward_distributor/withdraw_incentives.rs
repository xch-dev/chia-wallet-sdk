use chia_protocol::Bytes32;
use chia_sdk_types::{
    Conditions, Mod,
    puzzles::{
        RewardDistributorAmount, RewardDistributorCommitmentSlotValue,
        RewardDistributorRewardSlotValue, RewardDistributorSlotNonce,
        RewardDistributorWithdrawIncentivesActionArgs,
        RewardDistributorWithdrawIncentivesActionSolution,
    },
};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;
use num_bigint::BigInt;

use super::{bps_of, checked_add};
use crate::{
    DriverError, RewardDistributor, RewardDistributorConstants,
    RewardDistributorReceivedMessagePrefix, RewardDistributorStateTransition,
    RewardDistributorWithdrawIncentivesActionLog, SingletonAction, Slot, Spend, SpendContext,
    decode_integer,
};

/// The reward distributor action that withdraws part of the incentives committed with a
/// [`RewardDistributorCommitIncentivesAction`](crate::RewardDistributorCommitIncentivesAction).
///
/// It spends the commitment slot and removes [`withdrawal_share_bps`](Self::withdrawal_share_bps)
/// basis points of the committed rewards from the epoch's reward slot. The commitment's clawback
/// puzzle hash must approve the withdrawal with a message.
///
/// Use [`SingletonAction::from_constants`] to create it from a distributor's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RewardDistributorWithdrawIncentivesAction {
    /// The launcher id of the reward distributor.
    pub launcher_id: Bytes32,
    /// See [`RewardDistributorConstants::withdrawal_share_bps`](crate::RewardDistributorConstants::withdrawal_share_bps).
    pub withdrawal_share_bps: u64,
}

impl ToTreeHash for RewardDistributorWithdrawIncentivesAction {
    fn tree_hash(&self) -> TreeHash {
        Self::new_args(self.launcher_id, self.withdrawal_share_bps).curry_tree_hash()
    }
}

impl SingletonAction<RewardDistributor> for RewardDistributorWithdrawIncentivesAction {
    fn from_constants(constants: &RewardDistributorConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            withdrawal_share_bps: constants.withdrawal_share_bps,
        }
    }
}

impl RewardDistributorWithdrawIncentivesAction {
    /// Creates the curried arguments of the action puzzle.
    pub fn new_args(
        launcher_id: Bytes32,
        withdrawal_share_bps: u64,
    ) -> RewardDistributorWithdrawIncentivesActionArgs {
        RewardDistributorWithdrawIncentivesActionArgs {
            reward_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                RewardDistributorSlotNonce::REWARD.to_u64(),
            )
            .into(),
            commitment_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                RewardDistributorSlotNonce::COMMITMENT.to_u64(),
            )
            .into(),
            withdrawal_share_bps,
        }
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(Self::new_args(self.launcher_id, self.withdrawal_share_bps))
    }

    /// Parses an action solution into a [`RewardDistributorWithdrawIncentivesActionLog`].
    ///
    /// `changes` is the distributor state before and after the action, and
    /// `withdrawal_share_bps` is the distributor's withdrawal share.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed, if the withdrawal share doesn't fit in a
    /// [`u64`], which is only possible if `withdrawal_share_bps` is over 10,000, or with
    /// [`DriverError::ArithmeticOverflow`] if the withdrawal share is more than the reward slot's
    /// rewards or the slot counter overflows.
    pub fn get_log(
        ctx: &SpendContext,
        solution: NodePtr,
        changes: RewardDistributorStateTransition,
        withdrawal_share_bps: u64,
    ) -> Result<RewardDistributorWithdrawIncentivesActionLog, DriverError> {
        let (spent_reward_slot, spent_commitment_slot, created_reward_slot) =
            Self::slots(ctx, solution, withdrawal_share_bps)?;

        Ok(RewardDistributorWithdrawIncentivesActionLog {
            spent_reward_slot: spent_reward_slot.ok_or(DriverError::ArithmeticOverflow)?,
            spent_commitment_slot: spent_commitment_slot.ok_or(DriverError::ArithmeticOverflow)?,
            created_reward_slot: created_reward_slot.ok_or(DriverError::ArithmeticOverflow)?,
            changes,
        })
    }

    /// Returns the spent reward slot, the spent commitment slot, and the created reward slot. The ones
    /// that can't be represented are [`None`].
    ///
    /// The rewards of a slot can be negative if the spend lists a withdrawal before the commitment that
    /// it's for.
    #[allow(clippy::type_complexity)]
    pub(crate) fn slots(
        ctx: &SpendContext,
        solution: NodePtr,
        withdrawal_share_bps: u64,
    ) -> Result<
        (
            Option<RewardDistributorRewardSlotValue>,
            Option<RewardDistributorCommitmentSlotValue>,
            Option<RewardDistributorRewardSlotValue>,
        ),
        DriverError,
    > {
        let (counter, (epoch_start, (clawback_ph, (committed_value, rest)))) =
            ctx.extract::<(u64, (u64, (Bytes32, (NodePtr, NodePtr))))>(solution)?;
        let (total_rewards, next_epoch_initialized) = ctx.extract::<(NodePtr, bool)>(rest)?;

        let withdrawal_share = decode_integer::<BigInt>(ctx, committed_value)?
            * BigInt::from(withdrawal_share_bps)
            / BigInt::from(10000);
        let remaining_rewards = decode_integer::<BigInt>(ctx, total_rewards)? - withdrawal_share;

        let reward_slot = |counter, rewards| {
            RewardDistributorRewardSlotValue::new(
                counter,
                epoch_start,
                next_epoch_initialized,
                rewards,
            )
        };
        let new_counter = checked_add(counter, 1)?;

        Ok((
            ctx.extract::<RewardDistributorAmount>(total_rewards)
                .ok()
                .map(|rewards| reward_slot(counter, rewards)),
            ctx.extract::<RewardDistributorAmount>(committed_value)
                .ok()
                .map(|rewards| {
                    RewardDistributorCommitmentSlotValue::new(epoch_start, clawback_ph, rewards)
                }),
            u64::try_from(remaining_rewards)
                .ok()
                .map(|rewards| reward_slot(new_counter, rewards.into())),
        ))
    }

    /// Withdraws the commitment in `commitment_slot` in the pending spend of `distributor`,
    /// spending it and the epoch's `reward_slot`.
    ///
    /// Returns the conditions that must be output by the commitment's clawback puzzle (a
    /// `SEND_MESSAGE` with mode 18 and an `ASSERT_CONCURRENT_PUZZLE` for the commitment slot),
    /// and the withdrawn amount.
    ///
    /// # Errors
    ///
    /// Returns an error if any of the spends can't be created, or if the withdrawal share doesn't
    /// fit in a [`u64`], which is only possible if `withdrawal_share_bps` is over 10,000.
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        commitment_slot: Slot<RewardDistributorCommitmentSlotValue>,
        reward_slot: Slot<RewardDistributorRewardSlotValue>,
    ) -> Result<(Conditions, u64), DriverError> {
        // last u64 = withdrawn amount
        let commitment_slot = distributor.actual_commitment_slot_value(commitment_slot);
        let reward_slot = distributor.actual_reward_slot_value(reward_slot);
        let withdrawal_share = bps_of(
            commitment_slot.info.value.rewards,
            distributor.info.constants.withdrawal_share_bps,
        )?;

        // calculate message that the withdrawer needs to send
        let withdraw_incentives_conditions = Conditions::new()
            .send_message(
                18,
                RewardDistributorReceivedMessagePrefix::withdraw_incentives(
                    reward_slot.info.value.epoch_start,
                    commitment_slot.info.value.rewards_amount(),
                )
                .into(),
                vec![ctx.alloc(&distributor.coin.puzzle_hash)?],
            )
            .assert_concurrent_puzzle(commitment_slot.coin.puzzle_hash);

        // spend self
        let action_solution = ctx.alloc(&RewardDistributorWithdrawIncentivesActionSolution {
            reward_slot_counter: reward_slot.info.value.counter,
            reward_slot_epoch_time: reward_slot.info.value.epoch_start,
            reward_slot_next_epoch_initialized: reward_slot.info.value.next_epoch_initialized,
            reward_slot_total_rewards: reward_slot.info.value.rewards_amount(),
            clawback_ph: commitment_slot.info.value.clawback_ph,
            committed_value: commitment_slot.info.value.rewards_amount(),
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        distributor.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        // spend slots
        let my_inner_puzzle_hash = distributor.info.inner_puzzle_hash().into();
        reward_slot.spend(ctx, my_inner_puzzle_hash)?;
        commitment_slot.spend(ctx, my_inner_puzzle_hash)?;

        Ok((withdraw_incentives_conditions, withdrawal_share))
    }
}
