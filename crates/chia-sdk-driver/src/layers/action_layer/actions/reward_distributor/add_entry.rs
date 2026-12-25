use chia_protocol::Bytes32;
use chia_puzzle_types::singleton::SingletonStruct;
use chia_puzzles::SINGLETON_TOP_LAYER_V1_1_HASH;
use chia_sdk_types::{
    Conditions, Mod,
    puzzles::{
        RewardDistributorAddEntryActionArgs, RewardDistributorAddEntryActionSolution,
        RewardDistributorEntrySlotValue, RewardDistributorSlotNonce,
    },
};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use crate::{
    DriverError, RewardDistributor, RewardDistributorAddEntryActionLog, RewardDistributorConstants,
    RewardDistributorReceivedMessagePrefix, RewardDistributorStateTransition,
    RewardDistributorType, SingletonAction, Slot, Spend, SpendContext,
};

/// The reward distributor action that adds an entry with a number of shares, in a
/// [`RewardDistributorType::Managed`](crate::RewardDistributorType::Managed) distributor.
///
/// The manager singleton must approve the entry with a message.
///
/// Use [`SingletonAction::from_constants`] to create it from a distributor's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RewardDistributorAddEntryAction {
    /// The launcher id of the reward distributor.
    pub launcher_id: Bytes32,
    /// The launcher id of the manager singleton, or all zeros if the distributor isn't
    /// managed.
    pub manager_launcher_id: Bytes32,
    /// See [`RewardDistributorConstants::max_seconds_offset`](crate::RewardDistributorConstants::max_seconds_offset).
    pub max_second_offset: u64,
}

impl ToTreeHash for RewardDistributorAddEntryAction {
    fn tree_hash(&self) -> TreeHash {
        Self::new_args(
            self.launcher_id,
            self.manager_launcher_id,
            self.max_second_offset,
        )
        .curry_tree_hash()
    }
}

impl SingletonAction<RewardDistributor> for RewardDistributorAddEntryAction {
    fn from_constants(constants: &RewardDistributorConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            manager_launcher_id: if let RewardDistributorType::Managed {
                manager_singleton_launcher_id,
            } = constants.reward_distributor_type
            {
                manager_singleton_launcher_id
            } else {
                Bytes32::default()
            },
            max_second_offset: constants.max_seconds_offset,
        }
    }
}

impl RewardDistributorAddEntryAction {
    /// Creates the curried arguments of the action puzzle.
    pub fn new_args(
        launcher_id: Bytes32,
        manager_launcher_id: Bytes32,
        max_second_offset: u64,
    ) -> RewardDistributorAddEntryActionArgs {
        RewardDistributorAddEntryActionArgs {
            singleton_mod_hash: SINGLETON_TOP_LAYER_V1_1_HASH.into(),
            manager_singleton_struct_hash: SingletonStruct::new(manager_launcher_id)
                .tree_hash()
                .into(),
            entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                RewardDistributorSlotNonce::ENTRY.to_u64(),
            )
            .into(),
            max_second_offset,
        }
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(Self::new_args(
            self.launcher_id,
            self.manager_launcher_id,
            self.max_second_offset,
        ))
    }

    /// Parses an action solution into a [`RewardDistributorAddEntryActionLog`].
    ///
    /// `changes` is the distributor state before and after the action.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed.
    pub fn get_log(
        ctx: &SpendContext,
        solution: NodePtr,
        changes: RewardDistributorStateTransition,
    ) -> Result<RewardDistributorAddEntryActionLog, DriverError> {
        let params = ctx.extract::<RewardDistributorAddEntryActionSolution>(solution)?;

        Ok(RewardDistributorAddEntryActionLog {
            created_entry_slot: RewardDistributorEntrySlotValue {
                counter: 0.into(),
                payout_puzzle_hash: params.entry_payout_puzzle_hash,
                initial_cumulative_payout: changes.old_state.round_reward_info.cumulative_payout,
                shares: params.entry_shares,
            },
            manager_singleton_inner_puzzle_hash: params.manager_singleton_inner_puzzle_hash,
            changes,
        })
    }

    /// Adds an entry for `payout_puzzle_hash` with `shares` in the pending spend of
    /// `distributor`.
    ///
    /// `manager_singleton_inner_puzzle_hash` is the manager singleton's current inner puzzle
    /// hash. Returns the `SEND_MESSAGE` condition (mode 18) that the manager singleton must
    /// output.
    ///
    /// # Errors
    ///
    /// Returns an error if the action spend can't be created.
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        payout_puzzle_hash: Bytes32,
        shares: u64,
        manager_singleton_inner_puzzle_hash: Bytes32,
    ) -> Result<Conditions, DriverError> {
        // calculate message that the manager needs to send
        let add_entry_message = Conditions::new().send_message(
            18,
            RewardDistributorReceivedMessagePrefix::add_entry(payout_puzzle_hash, shares).into(),
            vec![ctx.alloc(&distributor.coin.puzzle_hash)?],
        );

        // spend self
        let action_solution = ctx.alloc(&RewardDistributorAddEntryActionSolution {
            manager_singleton_inner_puzzle_hash,
            entry_payout_puzzle_hash: payout_puzzle_hash,
            entry_shares: shares,
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        distributor.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;
        Ok(add_entry_message)
    }
}
