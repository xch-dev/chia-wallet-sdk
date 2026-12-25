use chia_protocol::Bytes32;
use chia_sdk_types::{
    Conditions, Mod, announcement_id,
    puzzles::{
        RewardDistributorEntrySlotValue, RewardDistributorInitiatePayoutActionSolution,
        RewardDistributorInitiatePayoutWithApprovalActionArgs,
        RewardDistributorInitiatePayoutWithoutApprovalActionArgs, RewardDistributorSlotNonce,
    },
};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use super::{checked_add, entry_payout, recreated_entry_slot};

use crate::{
    DriverError, RewardDistributor, RewardDistributorConstants,
    RewardDistributorCreatedAnnouncementPrefix, RewardDistributorInitiatePayoutActionLog,
    RewardDistributorReceivedMessagePrefix, RewardDistributorState,
    RewardDistributorStateTransition, SingletonAction, Slot, Spend, SpendContext, decode_integer,
};

/// The reward distributor action that pays an entry the rewards it has earned so far.
///
/// The payout goes to the entry's payout puzzle hash, and the entry slot is recreated with the
/// current cumulative payout. If [`require_approval`](Self::require_approval) is set, the payout
/// puzzle hash must approve the payout with a message.
///
/// Use [`SingletonAction::from_constants`] to create it from a distributor's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RewardDistributorInitiatePayoutAction {
    /// The launcher id of the reward distributor.
    pub launcher_id: Bytes32,
    /// See [`RewardDistributorConstants::payout_threshold`](crate::RewardDistributorConstants::payout_threshold).
    pub payout_threshold: u64,
    /// See [`RewardDistributorConstants::precision`](crate::RewardDistributorConstants::precision).
    pub precision: u64,
    /// Whether the action requires an approval message, which selects the action puzzle. See
    /// [`RewardDistributorConstants::require_payout_approval`](crate::RewardDistributorConstants::require_payout_approval).
    pub require_approval: bool,
}

impl ToTreeHash for RewardDistributorInitiatePayoutAction {
    fn tree_hash(&self) -> TreeHash {
        if self.require_approval {
            RewardDistributorInitiatePayoutWithApprovalActionArgs {
                entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                    self.launcher_id,
                    RewardDistributorSlotNonce::ENTRY.to_u64(),
                )
                .into(),
                payout_threshold: self.payout_threshold,
                precision: self.precision,
            }
            .curry_tree_hash()
        } else {
            RewardDistributorInitiatePayoutWithoutApprovalActionArgs {
                entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                    self.launcher_id,
                    RewardDistributorSlotNonce::ENTRY.to_u64(),
                )
                .into(),
                payout_threshold: self.payout_threshold,
                precision: self.precision,
            }
            .curry_tree_hash()
        }
    }
}

impl SingletonAction<RewardDistributor> for RewardDistributorInitiatePayoutAction {
    fn from_constants(constants: &RewardDistributorConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            payout_threshold: constants.payout_threshold,
            precision: constants.precision,
            require_approval: constants.require_payout_approval,
        }
    }
}

impl RewardDistributorInitiatePayoutAction {
    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        if self.require_approval {
            ctx.curry(RewardDistributorInitiatePayoutWithApprovalActionArgs {
                entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                    self.launcher_id,
                    RewardDistributorSlotNonce::ENTRY.to_u64(),
                )
                .into(),
                payout_threshold: self.payout_threshold,
                precision: self.precision,
            })
        } else {
            ctx.curry(RewardDistributorInitiatePayoutWithoutApprovalActionArgs {
                entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                    self.launcher_id,
                    RewardDistributorSlotNonce::ENTRY.to_u64(),
                )
                .into(),
                payout_threshold: self.payout_threshold,
                precision: self.precision,
            })
        }
    }

    /// Parses an action solution into a [`RewardDistributorInitiatePayoutActionLog`].
    ///
    /// `changes` is the distributor state before and after the action.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed, or with
    /// [`DriverError::ArithmeticOverflow`] if the slot counter overflows.
    pub fn get_log(
        ctx: &SpendContext,
        solution: NodePtr,
        changes: RewardDistributorStateTransition,
    ) -> Result<RewardDistributorInitiatePayoutActionLog, DriverError> {
        let (counter, (entry_payout_amount, (payout_puzzle_hash, (payout_rounding_error, rest)))) =
            ctx.extract::<(u64, (u64, (Bytes32, (NodePtr, NodePtr))))>(solution)?;
        let (shares, initial_cumulative_payout) = ctx.extract::<(u64, u128)>(rest)?;

        Ok(RewardDistributorInitiatePayoutActionLog {
            spent_entry_slot: RewardDistributorEntrySlotValue {
                counter,
                payout_puzzle_hash,
                initial_cumulative_payout,
                shares,
            },
            created_entry_slot: RewardDistributorEntrySlotValue {
                counter: checked_add(counter, 1)?,
                payout_puzzle_hash,
                initial_cumulative_payout: changes.old_state.round_reward_info.cumulative_payout,
                shares,
            },
            entry_payout_amount,
            payout_rounding_error: decode_integer(ctx, payout_rounding_error)?,
            changes,
        })
    }

    /// Returns the created slot if it can be represented, for an action that can't be parsed by
    /// [`RewardDistributorInitiatePayoutAction::get_log`].
    pub(crate) fn representable_slot(
        ctx: &SpendContext,
        solution: NodePtr,
        state: RewardDistributorState,
    ) -> Result<Option<RewardDistributorEntrySlotValue>, DriverError> {
        let (counter, (_, (payout_puzzle_hash, (_, (shares, _))))) =
            ctx.extract::<(NodePtr, (NodePtr, (Bytes32, (NodePtr, (u64, NodePtr)))))>(solution)?;

        Ok(recreated_entry_slot(
            ctx,
            counter,
            payout_puzzle_hash,
            state.round_reward_info.cumulative_payout,
            shares,
        ))
    }

    /// Pays out the entry in `entry_slot` in the pending spend of `distributor`, and spends the
    /// slot.
    ///
    /// Returns the condition that secures the payout, and the payout amount. If approval is
    /// required, this is the `SEND_MESSAGE` condition (mode 18) that the entry's payout puzzle
    /// must output.
    /// Otherwise, it asserts the distributor's initiate payout announcement.
    ///
    /// # Errors
    ///
    /// Returns an error if the payout doesn't fit in a `u64` or the spends can't be created, or
    /// with [`DriverError::ArithmeticOverflow`] if the entry's initial cumulative payout is after
    /// the distributor's or the precision is zero.
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        entry_slot: Slot<RewardDistributorEntrySlotValue>,
    ) -> Result<(Conditions, u64), DriverError> {
        let my_state = distributor.pending_spend.latest_state.1;
        let entry_slot = distributor.actual_entry_slot_value(entry_slot);

        let payout = entry_payout(
            entry_slot.info.value.shares,
            my_state.round_reward_info.cumulative_payout,
            entry_slot.info.value.initial_cumulative_payout,
            self.precision,
        )?;
        let withdrawal_amount = payout.payout_amount;
        let payout_rounding_error = payout.payout_rounding_error;

        // this announcement/message should be asserted to ensure everything goes according to plan
        let announcement_or_message_data = if self.require_approval {
            RewardDistributorReceivedMessagePrefix::initiate_payout(
                withdrawal_amount,
                payout_rounding_error,
            )
        } else {
            RewardDistributorCreatedAnnouncementPrefix::initiate_payout(
                entry_slot.info.value.payout_puzzle_hash,
                withdrawal_amount,
            )
        };

        // spend self
        let action_solution = ctx.alloc(&RewardDistributorInitiatePayoutActionSolution {
            slot_counter: entry_slot.info.value.counter,
            entry_payout_amount: withdrawal_amount,
            entry_payout_puzzle_hash: entry_slot.info.value.payout_puzzle_hash,
            entry_initial_cumulative_payout: entry_slot.info.value.initial_cumulative_payout,
            entry_shares: entry_slot.info.value.shares,
            payout_rounding_error,
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        // spend entry slot
        entry_slot.spend(ctx, distributor.info.inner_puzzle_hash().into())?;

        distributor.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        Ok((
            if self.require_approval {
                Conditions::new().send_message(
                    18,
                    announcement_or_message_data.into(),
                    vec![ctx.alloc(&distributor.coin.puzzle_hash)?],
                )
            } else {
                Conditions::new().assert_puzzle_announcement(announcement_id(
                    distributor.coin.puzzle_hash,
                    announcement_or_message_data,
                ))
            },
            withdrawal_amount,
        ))
    }
}
