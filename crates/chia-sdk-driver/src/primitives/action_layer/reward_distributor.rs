use std::mem;

use chia_bls::Signature;
use chia_protocol::{Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::singleton::{LauncherSolution, SingletonArgs};
use chia_puzzle_types::{
    LineageProof, Proof,
    singleton::{SingletonSolution, SingletonStruct},
};
use chia_sdk_types::puzzles::{
    ReserveFinalizerSolution, RewardDistributorCommitmentSlotValue,
    RewardDistributorDepositSlotValue, RewardDistributorEntrySlotValue,
    RewardDistributorRewardSlotValue, RewardDistributorSlotNonce, SlotInfo,
};
use chia_sdk_types::{Condition, Conditions, tree_hash_ptr};
use clvm_traits::{clvm_tuple, match_tuple};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use crate::{
    ActionLayer, ActionLayerSolution, ActionSingleton, Cat, CatInfo, CatLayer, CatSpend,
    DriverError, Layer, Puzzle, RewardDistributorActionLog, RewardDistributorAddEntryAction,
    RewardDistributorAddIncentivesAction, RewardDistributorCommitIncentivesAction,
    RewardDistributorInitiatePayoutAction, RewardDistributorNewEpochAction,
    RewardDistributorRefreshAction, RewardDistributorRemoveEntryAction,
    RewardDistributorStakeAction, RewardDistributorStateTransition, RewardDistributorSyncAction,
    RewardDistributorType, RewardDistributorUnparsedActionLog, RewardDistributorUnstakeAction,
    RewardDistributorWithdrawIncentivesAction, SingletonAction, SingletonLayer, Slot, Spend,
    SpendContext, parse_singleton_solution,
};

use super::{
    Reserve, RewardDistributorConstants, RewardDistributorInfo, RewardDistributorState,
    RoundRewardInfo, RoundTimeInfo,
};

/// The actions queued for the next spend of a [`RewardDistributor`], and their effects.
#[derive(Debug, Clone)]
pub struct RewardDistributorPendingSpendInfo {
    /// The action spends, in the order they will run.
    pub actions: Vec<Spend>,

    /// The values of the reward slots the actions spend.
    pub spent_reward_slots: Vec<RewardDistributorRewardSlotValue>,
    /// The values of the commitment slots the actions spend.
    pub spent_commitment_slots: Vec<RewardDistributorCommitmentSlotValue>,
    /// The values of the entry slots the actions spend.
    pub spent_entry_slots: Vec<RewardDistributorEntrySlotValue>,
    /// The values of the deposit slots the actions spend.
    pub spent_deposit_slots: Vec<RewardDistributorDepositSlotValue>,

    /// The values of the reward slots the actions create.
    pub created_reward_slots: Vec<RewardDistributorRewardSlotValue>,
    /// The values of the commitment slots the actions create.
    pub created_commitment_slots: Vec<RewardDistributorCommitmentSlotValue>,
    /// The values of the entry slots the actions create.
    pub created_entry_slots: Vec<RewardDistributorEntrySlotValue>,
    /// The values of the deposit slots the actions create.
    pub created_deposit_slots: Vec<RewardDistributorDepositSlotValue>,

    /// The reward slots that earlier spends in the same mempool item created.
    pub earlier_reward_slots: Vec<Slot<RewardDistributorRewardSlotValue>>,
    /// The entry slots that earlier spends in the same mempool item spent and created again, with the
    /// slots that replaced them.
    pub replaced_entry_slots: Vec<(
        RewardDistributorEntrySlotValue,
        Slot<RewardDistributorEntrySlotValue>,
    )>,
    /// The deposit slots that earlier spends in the same mempool item spent and created again, with
    /// the slots that replaced them.
    pub replaced_deposit_slots: Vec<(
        RewardDistributorDepositSlotValue,
        Slot<RewardDistributorDepositSlotValue>,
    )>,

    /// A log entry for each action.
    pub logs: Vec<RewardDistributorActionLog>,

    /// The ephemeral state and distributor state after the queued actions have run.
    pub latest_state: (NodePtr, RewardDistributorState),

    /// The aggregated signature that the spend needs, such as one from a parsed mempool item.
    pub signature: Signature,
    /// Other spends of the reserve CAT that must be in the same CAT ring as the reserve.
    pub other_cats: Vec<CatSpend>,
}

impl RewardDistributorPendingSpendInfo {
    /// Creates an empty pending spend starting from the given state.
    pub fn new(latest_state: RewardDistributorState) -> Self {
        Self {
            actions: vec![],
            created_reward_slots: vec![],
            created_commitment_slots: vec![],
            created_entry_slots: vec![],
            created_deposit_slots: vec![],
            spent_reward_slots: vec![],
            spent_commitment_slots: vec![],
            spent_entry_slots: vec![],
            spent_deposit_slots: vec![],
            earlier_reward_slots: vec![],
            replaced_entry_slots: vec![],
            replaced_deposit_slots: vec![],
            logs: vec![],
            latest_state: (NodePtr::NIL, latest_state),
            signature: Signature::default(),
            other_cats: vec![],
        }
    }

    /// Appends the actions, slots, and logs of `delta` and takes its latest state.
    ///
    /// The signature, other CATs and slots from earlier spends are left unchanged.
    pub fn add_delta(&mut self, delta: RewardDistributorPendingSpendInfo) {
        self.actions.extend(delta.actions);

        self.spent_reward_slots.extend(delta.spent_reward_slots);
        self.spent_commitment_slots
            .extend(delta.spent_commitment_slots);
        self.spent_entry_slots.extend(delta.spent_entry_slots);
        self.spent_deposit_slots.extend(delta.spent_deposit_slots);

        self.created_reward_slots.extend(delta.created_reward_slots);
        self.created_commitment_slots
            .extend(delta.created_commitment_slots);
        self.created_entry_slots.extend(delta.created_entry_slots);
        self.created_deposit_slots
            .extend(delta.created_deposit_slots);

        self.logs.extend(delta.logs);

        self.latest_state = delta.latest_state;

        // do not change pending signature,
        // other cats or slots from earlier spends
    }
}

/// An action-layer singleton that distributes CAT rewards to entries over epochs.
///
/// The rewards are held in a [`Reserve`] controlled by the distributor. Anyone can add incentives,
/// or commit incentives to a future epoch. Entries own shares and are paid out in proportion to
/// them. Depending on the [`RewardDistributorType`](crate::RewardDistributorType), entries are
/// managed by a manager singleton or created by staking NFTs or CATs. The distributor keeps its
/// data in [`Slot`]s with the nonces in [`RewardDistributorSlotNonce`].
///
/// To spend the distributor, build actions with [`RewardDistributor::new_action`], spend them
/// (their `spend` methods call [`RewardDistributor::insert_action_spend`]), and then call
/// [`RewardDistributor::finish_spend`], which also spends the reserve. Use the `actual_*` methods
/// to account for slots created earlier in the same spend.
///
/// Launch a distributor with [`launch_reward_distributor`](crate::launch_reward_distributor).
#[derive(Debug, Clone)]
#[must_use]
pub struct RewardDistributor {
    /// The distributor singleton coin.
    pub coin: Coin,
    /// The proof needed to spend the singleton.
    pub proof: Proof,
    /// The state and constants of the distributor.
    pub info: RewardDistributorInfo,
    /// The reserve that holds the rewards.
    pub reserve: Reserve,

    /// The actions queued for the next spend.
    pub pending_spend: RewardDistributorPendingSpendInfo,
}

impl RewardDistributor {
    /// Creates a new [`RewardDistributor`] with no pending actions.
    pub fn new(coin: Coin, proof: Proof, info: RewardDistributorInfo, reserve: Reserve) -> Self {
        Self {
            coin,
            proof,
            info,
            reserve,
            pending_spend: RewardDistributorPendingSpendInfo::new(info.state),
        }
    }
}

impl RewardDistributor {
    /// Runs one action spend on top of the given state and identifies it.
    ///
    /// Returns a [`RewardDistributorPendingSpendInfo`] containing only this action.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::InvalidMerkleProof`] if the action isn't one of the distributor's actions.
    #[allow(clippy::type_complexity)]
    pub fn pending_info_delta_from_spend(
        ctx: &mut SpendContext,
        action_spend: Spend,
        current_state_and_ephemeral: (NodePtr, RewardDistributorState),
        constants: RewardDistributorConstants,
    ) -> Result<RewardDistributorPendingSpendInfo, DriverError> {
        let (ephemeral_state, old_state) = current_state_and_ephemeral;
        let state = ctx.alloc(&old_state)?;
        let ((new_ephemeral_state, new_state), action_puzzle_hash) =
            Self::run_action(ctx, action_spend, (ephemeral_state, state))?;
        let latest_state = (new_ephemeral_state, ctx.extract(new_state)?);

        let log = Self::action_log(
            ctx,
            action_spend.solution,
            action_puzzle_hash,
            ephemeral_state,
            RewardDistributorStateTransition {
                old_state,
                new_state: latest_state.1,
            },
            &constants,
        )?
        .ok_or(DriverError::InvalidMerkleProof)?;

        Ok(Self::pending_info_from_log(action_spend, log, latest_state))
    }

    fn pending_info_from_log(
        action_spend: Spend,
        log: RewardDistributorActionLog,
        latest_state: (NodePtr, RewardDistributorState),
    ) -> RewardDistributorPendingSpendInfo {
        let mut info = RewardDistributorPendingSpendInfo::new(latest_state.1);

        log.extend_spent_slots(
            &mut info.spent_reward_slots,
            &mut info.spent_commitment_slots,
            &mut info.spent_entry_slots,
            &mut info.spent_deposit_slots,
        );
        log.extend_created_slots(
            &mut info.created_reward_slots,
            &mut info.created_commitment_slots,
            &mut info.created_entry_slots,
            &mut info.created_deposit_slots,
        );

        info.actions.push(action_spend);
        info.logs.push(log);
        info.latest_state = latest_state;
        info
    }

    /// Runs an action, and returns the new ephemeral state, the new state, and the action's puzzle hash.
    fn run_action(
        ctx: &mut SpendContext,
        action_spend: Spend,
        ephemeral_state_and_state: (NodePtr, NodePtr),
    ) -> Result<((NodePtr, NodePtr), TreeHash), DriverError> {
        let actual_solution = ctx.alloc(&clvm_tuple!(
            ephemeral_state_and_state,
            action_spend.solution
        ))?;

        let output = ctx.run(action_spend.puzzle, actual_solution)?;
        let (new_state, _) = ctx.extract::<match_tuple!((NodePtr, NodePtr), NodePtr)>(output)?;

        Ok((new_state, ctx.tree_hash(action_spend.puzzle)))
    }

    /// Decodes the state between two actions, and returns whether it can be represented.
    ///
    /// The puzzle only checks the last state, so the reserves or shares can be negative until a later
    /// action adds to them. If so, they are zero in the returned state, which is only used to find the
    /// slots of an action. Those only depend on the cumulative payout.
    fn decode_state(
        ctx: &SpendContext,
        state: NodePtr,
    ) -> Result<(RewardDistributorState, bool), DriverError> {
        if let Ok(state) = ctx.extract::<RewardDistributorState>(state) {
            return Ok((state, true));
        }

        let (_total_reserves, (_active_shares, ((cumulative_payout, _), round_time_info))) =
            ctx.extract::<(NodePtr, (NodePtr, ((u128, NodePtr), RoundTimeInfo)))>(state)?;

        Ok((
            RewardDistributorState {
                total_reserves: 0,
                active_shares: 0,
                round_reward_info: RoundRewardInfo {
                    cumulative_payout,
                    remaining_rewards: 0,
                },
                round_time_info,
            },
            false,
        ))
    }

    /// Parses an action that has been run. Returns [`None`] if it isn't one of the distributor's
    /// actions.
    fn action_log(
        ctx: &mut SpendContext,
        solution: NodePtr,
        action_puzzle_hash: TreeHash,
        ephemeral_state: NodePtr,
        changes: RewardDistributorStateTransition,
        constants: &RewardDistributorConstants,
    ) -> Result<Option<RewardDistributorActionLog>, DriverError> {
        let new_epoch_action = RewardDistributorNewEpochAction::from_constants(constants);
        let new_epoch_hash = new_epoch_action.tree_hash();

        let commit_incentives_action =
            RewardDistributorCommitIncentivesAction::from_constants(constants);
        let commit_incentives_hash = commit_incentives_action.tree_hash();

        let add_entry_action = RewardDistributorAddEntryAction::from_constants(constants);
        let add_entry_hash = add_entry_action.tree_hash();

        let remove_entry_action = RewardDistributorRemoveEntryAction::from_constants(constants);
        let remove_entry_hash = remove_entry_action.tree_hash();

        let stake_action = RewardDistributorStakeAction::from_constants(constants);
        let stake_hash = stake_action.tree_hash();

        let unstake_action = RewardDistributorUnstakeAction::from_constants(constants);
        let unstake_hash = unstake_action.tree_hash();

        let withdraw_incentives_action =
            RewardDistributorWithdrawIncentivesAction::from_constants(constants);
        let withdraw_incentives_hash = withdraw_incentives_action.tree_hash();

        let initiate_payout_action =
            RewardDistributorInitiatePayoutAction::from_constants(constants);
        let initiate_payout_hash = initiate_payout_action.tree_hash();

        let add_incentives_action = RewardDistributorAddIncentivesAction::from_constants(constants);
        let add_incentives_hash = add_incentives_action.tree_hash();

        let sync_action = RewardDistributorSyncAction::from_constants(constants);
        let sync_hash = sync_action.tree_hash();

        let refresh_action = RewardDistributorRefreshAction::from_constants(constants);
        let refresh_hash = refresh_action.tree_hash();

        let log = if action_puzzle_hash == new_epoch_hash {
            RewardDistributorActionLog::NewEpoch(RewardDistributorNewEpochAction::get_log(
                ctx, solution, changes,
            )?)
        } else if action_puzzle_hash == commit_incentives_hash {
            RewardDistributorActionLog::CommitIncentives(
                RewardDistributorCommitIncentivesAction::get_log(
                    ctx,
                    solution,
                    changes,
                    constants.epoch_seconds,
                )?,
            )
        } else if action_puzzle_hash == add_entry_hash {
            RewardDistributorActionLog::AddEntry(RewardDistributorAddEntryAction::get_log(
                ctx, solution, changes,
            )?)
        } else if action_puzzle_hash == stake_hash {
            RewardDistributorActionLog::Stake(RewardDistributorStakeAction::get_log(
                ctx,
                solution,
                changes,
                constants.reward_distributor_type,
            )?)
        } else if action_puzzle_hash == remove_entry_hash {
            RewardDistributorActionLog::RemoveEntry(RewardDistributorRemoveEntryAction::get_log(
                ctx, solution, changes,
            )?)
        } else if action_puzzle_hash == unstake_hash {
            RewardDistributorActionLog::Unstake(RewardDistributorUnstakeAction::get_log(
                ctx,
                solution,
                changes,
                constants.launcher_id,
                constants.reward_distributor_type,
                ephemeral_state,
            )?)
        } else if action_puzzle_hash == withdraw_incentives_hash {
            RewardDistributorActionLog::WithdrawIncentives(
                RewardDistributorWithdrawIncentivesAction::get_log(
                    ctx,
                    solution,
                    changes,
                    constants.withdrawal_share_bps,
                )?,
            )
        } else if action_puzzle_hash == initiate_payout_hash {
            RewardDistributorActionLog::InitiatePayout(
                RewardDistributorInitiatePayoutAction::get_log(ctx, solution, changes)?,
            )
        } else if action_puzzle_hash == refresh_hash {
            let RewardDistributorType::CuratedNft {
                store_launcher_id, ..
            } = constants.reward_distributor_type
            else {
                return Ok(None);
            };

            RewardDistributorActionLog::RefreshNftsFromDl(RewardDistributorRefreshAction::get_log(
                ctx,
                solution,
                changes,
                store_launcher_id,
            )?)
        } else if action_puzzle_hash == add_incentives_hash {
            RewardDistributorActionLog::AddIncentives(
                RewardDistributorAddIncentivesAction::get_log(ctx, solution, changes)?,
            )
        } else if action_puzzle_hash == sync_hash {
            RewardDistributorActionLog::Sync(RewardDistributorSyncAction::get_log(
                ctx, solution, changes,
            )?)
        } else {
            return Ok(None);
        };

        Ok(Some(log))
    }

    /// Adds the slots of an action that can't be parsed to its log, except for those that can't be
    /// represented.
    ///
    /// This is expected for an entry with a negative counter, whose created slot can be represented if its
    /// counter is now zero, and for a reward slot whose rewards are negative until a later action.
    fn add_representable_slots(
        ctx: &mut SpendContext,
        log: &mut RewardDistributorUnparsedActionLog,
        solution: NodePtr,
        ephemeral_state: NodePtr,
        old_state: RewardDistributorState,
        constants: &RewardDistributorConstants,
    ) -> Result<(), DriverError> {
        let action_puzzle_hash = TreeHash::from(log.action_puzzle_hash);
        let payout_action = RewardDistributorInitiatePayoutAction::from_constants(constants);
        let unstake_action = RewardDistributorUnstakeAction::from_constants(constants);
        let commit_action = RewardDistributorCommitIncentivesAction::from_constants(constants);
        let withdraw_action = RewardDistributorWithdrawIncentivesAction::from_constants(constants);

        if action_puzzle_hash == payout_action.tree_hash() {
            log.created_entry_slots.extend(
                RewardDistributorInitiatePayoutAction::representable_slot(
                    ctx, solution, old_state,
                )?,
            );
        } else if action_puzzle_hash == unstake_action.tree_hash() {
            let (created_entry_slot, spent_deposit_slots) =
                RewardDistributorUnstakeAction::representable_slots(
                    ctx,
                    solution,
                    constants.launcher_id,
                    constants.reward_distributor_type,
                    ephemeral_state,
                )?;
            log.created_entry_slots.extend(created_entry_slot);
            log.spent_deposit_slots = spent_deposit_slots;
        } else if action_puzzle_hash == commit_action.tree_hash() {
            let (spent_reward_slot, commitment_slot, created_reward_slots) =
                RewardDistributorCommitIncentivesAction::slots(
                    ctx,
                    solution,
                    constants.epoch_seconds,
                )?;
            log.spent_reward_slots.extend(spent_reward_slot);
            log.created_commitment_slots.extend(commitment_slot);
            log.created_reward_slots
                .extend(created_reward_slots.into_iter().flatten());
        } else if action_puzzle_hash == withdraw_action.tree_hash() {
            let (spent_reward_slot, commitment_slot, created_reward_slot) =
                RewardDistributorWithdrawIncentivesAction::slots(
                    ctx,
                    solution,
                    constants.withdrawal_share_bps,
                )?;
            log.spent_reward_slots.extend(spent_reward_slot);
            log.spent_commitment_slots.extend(commitment_slot);
            log.created_reward_slots.extend(created_reward_slot);
        }

        Ok(())
    }

    /// Parses all of the actions in an action-layer inner solution into a [`RewardDistributorPendingSpendInfo`].
    ///
    /// An action that runs but can't be parsed is included as a
    /// [`RewardDistributorActionLog::Unparsed`]. Its slots are left out if they can't be represented.
    pub fn pending_info_from_spend(
        ctx: &mut SpendContext,
        inner_solution: NodePtr,
        initial_state: RewardDistributorState,
        constants: RewardDistributorConstants,
        signature: Signature,
    ) -> Result<RewardDistributorPendingSpendInfo, DriverError> {
        let inner_solution = ActionLayer::<RewardDistributorState, NodePtr>::parse_spend_solution(
            ctx,
            inner_solution,
        )?;

        Self::pending_info_from_actions(
            ctx,
            &inner_solution.action_spends,
            initial_state,
            &constants,
            signature,
        )
    }

    fn pending_info_from_actions(
        ctx: &mut SpendContext,
        action_spends: &[Spend],
        initial_state: RewardDistributorState,
        constants: &RewardDistributorConstants,
        signature: Signature,
    ) -> Result<RewardDistributorPendingSpendInfo, DriverError> {
        let mut pending_spend_info = RewardDistributorPendingSpendInfo::new(initial_state);
        let mut state = (NodePtr::NIL, ctx.alloc(&initial_state)?);

        for raw_action in action_spends {
            let (ephemeral_state, old_state) = state;
            let (new_state, action_puzzle_hash) = Self::run_action(ctx, *raw_action, state)?;
            state = new_state;

            let (old_state, is_old_state_exact) = Self::decode_state(ctx, old_state)?;
            let (new_state, is_new_state_exact) = Self::decode_state(ctx, new_state.1)?;
            let is_exact = is_old_state_exact && is_new_state_exact;
            let changes = RewardDistributorStateTransition {
                old_state,
                new_state,
            };

            let log = Self::action_log(
                ctx,
                raw_action.solution,
                action_puzzle_hash,
                ephemeral_state,
                changes,
                constants,
            );
            let log = match log {
                Ok(None) => return Err(DriverError::InvalidMerkleProof),
                Ok(Some(log)) if is_exact => log,
                Ok(Some(log)) => {
                    let mut unparsed = RewardDistributorUnparsedActionLog::new(
                        action_puzzle_hash.into(),
                        "The state before or after the action can't be represented".to_string(),
                        None,
                    );
                    unparsed.add_slots(&log);
                    RewardDistributorActionLog::Unparsed(unparsed)
                }
                Err(error) => {
                    let mut unparsed = RewardDistributorUnparsedActionLog::new(
                        action_puzzle_hash.into(),
                        error.to_string(),
                        is_exact.then_some(changes),
                    );
                    Self::add_representable_slots(
                        ctx,
                        &mut unparsed,
                        raw_action.solution,
                        ephemeral_state,
                        old_state,
                        constants,
                    )
                    .unwrap_or_default();
                    RewardDistributorActionLog::Unparsed(unparsed)
                }
            };

            pending_spend_info.add_delta(Self::pending_info_from_log(
                *raw_action,
                log,
                (state.0, new_state),
            ));
        }

        // The last state is the one of the child, so it has to be exact
        pending_spend_info.latest_state = (state.0, ctx.extract(state.1)?);
        pending_spend_info.signature = signature;
        Ok(pending_spend_info)
    }

    /// Parses a distributor and its actions from a spend of the distributor coin.
    ///
    /// The returned distributor is the spent coin, with its actions in `pending_spend`. The reserve's
    /// parent id comes from the finalizer solution and its amount from the state. If
    /// `reserve_lineage_proof` is [`None`], a placeholder proof is used and the reserve can't be spent.
    ///
    /// Returns [`None`] if the coin doesn't have amount 1 or isn't a distributor with the given constants.
    pub fn from_spend(
        ctx: &mut SpendContext,
        spend: &CoinSpend,
        reserve_lineage_proof: Option<LineageProof>,
        constants: RewardDistributorConstants,
        signature: Signature,
    ) -> Result<Option<Self>, DriverError> {
        let coin = spend.coin;
        if coin.amount != 1 {
            return Ok(None);
        }

        let puzzle_ptr = ctx.alloc(&spend.puzzle_reveal)?;
        let puzzle = Puzzle::parse(ctx, puzzle_ptr);
        let solution_ptr = ctx.alloc(&spend.solution)?;

        let Some(info) = RewardDistributorInfo::parse(ctx, puzzle, constants)? else {
            return Ok(None);
        };

        let solution = parse_singleton_solution(ctx, solution_ptr)?;
        let proof = solution.lineage_proof;

        let inner_solution = ActionLayer::<RewardDistributorState, NodePtr>::parse_spend_solution(
            ctx,
            solution.inner_solution,
        )?;
        let finalizer_solution =
            ctx.extract::<ReserveFinalizerSolution>(inner_solution.finalizer_solution)?;

        let pending_spend = Self::pending_info_from_actions(
            ctx,
            &inner_solution.action_spends,
            info.state,
            &constants,
            signature,
        )?;

        let reserve = Reserve::new(
            finalizer_solution.reserve_parent_id,
            reserve_lineage_proof.unwrap_or(LineageProof {
                parent_parent_coin_info: Bytes32::default(),
                parent_inner_puzzle_hash: Bytes32::default(),
                parent_amount: 0,
            }), // dummy default value
            constants.reserve_asset_id,
            SingletonStruct::new(info.constants.launcher_id)
                .tree_hash()
                .into(),
            0,
            info.state.total_reserves,
        );

        Ok(Some(RewardDistributor {
            coin,
            proof,
            info,
            reserve,
            pending_spend,
        }))
    }

    /// Returns the lineage proof for the child of this distributor coin, and for the slots it creates.
    ///
    /// This hashes all of the distributor's actions, so it should only be done once for many slots.
    pub fn child_lineage_proof(&self) -> LineageProof {
        LineageProof {
            parent_parent_coin_info: self.coin.parent_coin_info,
            parent_inner_puzzle_hash: self.info.inner_puzzle_hash().into(),
            parent_amount: self.coin.amount,
        }
    }

    /// Parses the distributor created by a spend of its parent distributor coin.
    ///
    /// The returned reserve has a placeholder lineage proof, since it can't be derived from the
    /// distributor spend alone. Returns [`None`] if the parent isn't a distributor with the given constants.
    pub fn from_parent_spend(
        ctx: &mut SpendContext,
        parent_spend: &CoinSpend,
        constants: RewardDistributorConstants,
    ) -> Result<Option<Self>, DriverError>
    where
        Self: Sized,
    {
        let Some(parent_registry) =
            Self::from_spend(ctx, parent_spend, None, constants, Signature::default())?
        else {
            return Ok(None);
        };

        let new_info = parent_registry
            .info
            .with_state(parent_registry.pending_spend.latest_state.1);

        Ok(Some(RewardDistributor {
            coin: Coin::new(
                parent_registry.coin.coin_id(),
                new_info.puzzle_hash().into(),
                1,
            ),
            proof: Proof::Lineage(parent_registry.child_lineage_proof()),
            info: new_info,
            reserve: parent_registry.reserve.child(new_info.state.total_reserves),
            pending_spend: RewardDistributorPendingSpendInfo::new(new_info.state),
        }))
    }

    /// Returns the distributor (and reserve) created by spending this one, with the given state.
    pub fn child(&self, child_state: RewardDistributorState) -> Self {
        let new_info = self.info.with_state(child_state);
        let new_coin = Coin::new(self.coin.coin_id(), new_info.puzzle_hash().into(), 1);
        let new_reserve = self.reserve.child(child_state.total_reserves);

        RewardDistributor {
            coin: new_coin,
            proof: Proof::Lineage(self.child_lineage_proof()),
            info: new_info,
            reserve: new_reserve,
            pending_spend: RewardDistributorPendingSpendInfo::new(new_info.state),
        }
    }

    /// Parses the constants, initial state, and eve coin of a distributor from its launcher solution.
    ///
    /// The launcher solution's key-value list must be `(first_epoch_start . constants)`, as created
    /// by [`launch_reward_distributor`](crate::launch_reward_distributor). Returns [`None`] if it
    /// can't be parsed, and an error if the constants don't match the launcher id.
    #[allow(clippy::type_complexity)]
    pub fn from_launcher_solution(
        ctx: &mut SpendContext,
        launcher_coin: Coin,
        launcher_solution: NodePtr,
    ) -> Result<Option<(RewardDistributorConstants, RewardDistributorState, Coin)>, DriverError>
    where
        Self: Sized,
    {
        let Ok(launcher_solution) =
            ctx.extract::<LauncherSolution<(u64, RewardDistributorConstants)>>(launcher_solution)
        else {
            return Ok(None);
        };

        let launcher_id = launcher_coin.coin_id();
        let (first_epoch_start, constants) = launcher_solution.key_value_list;

        if constants != constants.with_launcher_id(launcher_id) {
            return Err(DriverError::Custom(
                "Distributor constants invalid".to_string(),
            ));
        }

        let distributor_eve_coin =
            Coin::new(launcher_id, launcher_solution.singleton_puzzle_hash, 1);

        let initial_state = RewardDistributorState::initial(first_epoch_start);

        Ok(Some((constants, initial_state, distributor_eve_coin)))
    }

    /// Parses the first distributor and its first reward slot from the spend of the eve coin.
    ///
    /// Use the results of [`RewardDistributor::from_launcher_solution`] for `constants` and
    /// `initial_state`. The reserve is created with amount 0 from `reserve_parent_id` and
    /// `reserve_lineage_proof`.
    ///
    /// # Errors
    ///
    /// Returns an error if the eve coin isn't a singleton, doesn't create an odd coin, or doesn't
    /// create the expected distributor.
    #[allow(clippy::type_complexity)]
    pub fn from_eve_coin_spend(
        ctx: &mut SpendContext,
        constants: RewardDistributorConstants,
        initial_state: RewardDistributorState,
        eve_coin_spend: &CoinSpend,
        reserve_parent_id: Bytes32,
        reserve_lineage_proof: LineageProof,
    ) -> Result<Option<(RewardDistributor, Slot<RewardDistributorRewardSlotValue>)>, DriverError>
    where
        Self: Sized,
    {
        let eve_coin_puzzle_ptr = ctx.alloc(&eve_coin_spend.puzzle_reveal)?;
        let eve_coin_puzzle = Puzzle::parse(ctx, eve_coin_puzzle_ptr);
        let Some(eve_coin_puzzle) = SingletonLayer::<NodePtr>::parse_puzzle(ctx, eve_coin_puzzle)?
        else {
            return Err(DriverError::Custom("Eve coin not a singleton".to_string()));
        };

        let eve_coin_inner_puzzle_hash = tree_hash_ptr(ctx, eve_coin_puzzle.inner_puzzle);

        let eve_coin_solution_ptr = ctx.alloc(&eve_coin_spend.solution)?;
        let eve_coin_output = ctx.run(eve_coin_puzzle_ptr, eve_coin_solution_ptr)?;
        let eve_coin_output = ctx.extract::<Conditions<NodePtr>>(eve_coin_output)?;

        let Some(Condition::CreateCoin(odd_create_coin)) = eve_coin_output.into_iter().find(|c| {
            if let Condition::CreateCoin(create_coin) = c {
                // singletons with amount != 1 are weird and I don't support them
                create_coin.amount % 2 == 1
            } else {
                false
            }
        }) else {
            return Err(DriverError::Custom(
                "Eve coin did not create a coin".to_string(),
            ));
        };

        let new_coin = Coin::new(
            eve_coin_spend.coin.coin_id(),
            odd_create_coin.puzzle_hash,
            odd_create_coin.amount,
        );
        let lineage_proof = LineageProof {
            parent_parent_coin_info: eve_coin_spend.coin.parent_coin_info,
            parent_inner_puzzle_hash: eve_coin_inner_puzzle_hash.into(),
            parent_amount: eve_coin_spend.coin.amount,
        };
        let reserve = Reserve::new(
            reserve_parent_id,
            reserve_lineage_proof,
            constants.reserve_asset_id,
            SingletonStruct::new(constants.launcher_id)
                .tree_hash()
                .into(),
            0,
            0,
        );
        let new_distributor = RewardDistributor::new(
            new_coin,
            Proof::Lineage(lineage_proof),
            RewardDistributorInfo::new(initial_state, constants),
            reserve,
        );

        if SingletonArgs::curry_tree_hash(
            constants.launcher_id,
            new_distributor.info.inner_puzzle_hash(),
        ) != new_distributor.coin.puzzle_hash.into()
        {
            return Err(DriverError::Custom(
                "Distributor singleton puzzle hash mismatch".to_string(),
            ));
        }

        let slot_value = RewardDistributorRewardSlotValue::new(
            0,
            initial_state.round_time_info.epoch_end,
            false,
            0,
        );

        let slot = Slot::new(
            lineage_proof,
            SlotInfo::from_value(
                constants.launcher_id,
                RewardDistributorSlotNonce::REWARD.to_u64(),
                slot_value,
            ),
        );

        Ok(Some((new_distributor, slot)))
    }

    /// Sets the signature that will be returned by [`RewardDistributor::finish_spend`].
    pub fn set_pending_signature(&mut self, signature: Signature) {
        self.pending_spend.signature = signature;
    }

    /// Sets the other reserve CAT spends that [`RewardDistributor::finish_spend`] adds to the reserve's ring.
    pub fn set_pending_other_cats(&mut self, other_cats: Vec<CatSpend>) {
        self.pending_spend.other_cats = other_cats;
    }

    /// Parses a CAT spend that will be added to a new ring.
    ///
    /// The inner puzzle is kept as it is, even if it's a [`RevocationLayer`](crate::RevocationLayer).
    /// The values that link the spend to its current ring are ignored. They have to be replaced
    /// anyway, and the CAT puzzle accepts subtotals that can't be represented.
    fn parse_ring_cat(
        ctx: &mut SpendContext,
        spend: &CoinSpend,
    ) -> Result<Option<CatSpend>, DriverError> {
        let puzzle = ctx.alloc(&spend.puzzle_reveal)?;
        let puzzle = Puzzle::parse(ctx, puzzle);
        let Some(layer) = CatLayer::<NodePtr>::parse_puzzle(ctx, puzzle)? else {
            return Ok(None);
        };

        let solution = ctx.alloc(&spend.solution)?;
        let (inner_solution, (lineage_proof, _)) =
            ctx.extract::<(NodePtr, (Option<LineageProof>, NodePtr))>(solution)?;

        let inner_puzzle_hash = ctx.tree_hash(layer.inner_puzzle).into();
        let info = CatInfo::new(layer.asset_id, None, inner_puzzle_hash);

        Ok(Some(CatSpend::new(
            Cat::new(spend.coin, lineage_proof, info),
            Spend::new(layer.inner_puzzle, inner_solution),
        )))
    }

    /// Sets the lineage proof of the reserve to the one it's spent with.
    ///
    /// The reserve isn't always a child of the last one, since the finalizer accepts any reserve coin
    /// with the right amount.
    fn set_reserve_proof(
        &mut self,
        ctx: &mut SpendContext,
        coin_spends: &[CoinSpend],
    ) -> Result<(), DriverError> {
        let Some(reserve_spend) = coin_spends
            .iter()
            .find(|spend| spend.coin == self.reserve.coin)
        else {
            return Err(DriverError::Custom(
                "Reserve spend not found in mempool item".to_string(),
            ));
        };

        self.reserve.proof = Self::parse_ring_cat(ctx, reserve_spend)?
            .and_then(|spend| spend.cat.lineage_proof)
            .ok_or_else(|| {
                DriverError::Custom(
                    "Reserve spend in mempool item doesn't have a lineage proof".to_string(),
                )
            })?;

        Ok(())
    }

    /// Parses the latest distributor from a mempool item and prepares to spend it again.
    ///
    /// Finds the earliest distributor spend in the bundle, follows the distributor's children to the
    /// latest coin, and parses that coin's actions into `pending_spend`, with its reserve spend. Other
    /// spends of the reserve CAT are kept as pending other CATs so they are in the same ring as the
    /// new reserve spend. All remaining spends are inserted into `ctx`, and the bundle's aggregated
    /// signature becomes the pending signature.
    ///
    /// # Errors
    ///
    /// Returns an error if the bundle spends a distributor but not its reserve.
    pub fn from_mempool_item(
        ctx: &mut SpendContext,
        mempool_item: SpendBundle,
        constants: RewardDistributorConstants,
    ) -> Result<Option<Self>, DriverError> {
        let coin_spends = &mempool_item.coin_spends;
        let mut registry = None;

        for spend in coin_spends {
            registry = Self::from_spend(ctx, spend, None, constants, Signature::default())?;
            if registry.is_some() {
                break;
            }
        }

        let Some(mut registry) = registry else {
            return Ok(None);
        };

        // the spends can be in any order, so go back to the earliest one
        while let Some(parent_spend) = coin_spends
            .iter()
            .find(|c| c.coin.coin_id() == registry.coin.parent_coin_info)
            && let Some(parent) =
                Self::from_spend(ctx, parent_spend, None, constants, Signature::default())?
        {
            registry = parent;
        }

        // find next child coin, if it exists
        // amount != 0 makes sure we don't try to parse a slot
        while let Some(child_spend) = coin_spends
            .iter()
            .find(|c| c.coin.amount != 0 && c.coin.parent_coin_info == registry.coin.coin_id())
            && let Some(mut child) =
                Self::from_spend(ctx, child_spend, None, constants, Signature::default())?
        {
            child.set_earlier_slots(registry);
            registry = child;
        }

        registry.set_reserve_proof(ctx, coin_spends)?;

        let mut other_cats = vec![];

        for spend in mempool_item.coin_spends {
            // these are spent again with the new actions
            if spend.coin == registry.coin || spend.coin == registry.reserve.coin {
                continue;
            }

            // CAT spends are added to other_cats so the ring is built when the registry is spent
            if let Ok(Some(cat_spend)) = Self::parse_ring_cat(ctx, &spend)
                && cat_spend.cat.info.asset_id == constants.reserve_asset_id
            {
                other_cats.push(cat_spend);
            } else {
                ctx.insert(spend);
            }
        }

        registry.set_pending_other_cats(other_cats);
        registry.set_pending_signature(mempool_item.aggregated_signature);
        Ok(Some(registry))
    }
}

impl ActionSingleton for RewardDistributor {
    type State = RewardDistributorState;
    type Constants = RewardDistributorConstants;
}

impl RewardDistributor {
    /// Spends the distributor with all pending actions, and spends the reserve.
    ///
    /// The reserve is spent in a CAT ring with `other_cat_spends` and the pending other CATs.
    /// Returns the child distributor and the pending signature, which must be aggregated into the
    /// final spend bundle.
    ///
    /// # Errors
    ///
    /// Returns an error if a Merkle proof can't be built for one of the pending actions.
    pub fn finish_spend(
        self,
        ctx: &mut SpendContext,
        other_cat_spends: Vec<CatSpend>,
    ) -> Result<(Self, Signature), DriverError> {
        let layers = self.info.into_layers(ctx)?;

        let puzzle = layers.construct_puzzle(ctx)?;

        let action_puzzle_hashes = self
            .pending_spend
            .actions
            .iter()
            .map(|a| ctx.tree_hash(a.puzzle).into())
            .collect::<Vec<Bytes32>>();

        let finalizer_solution = ctx.alloc(&ReserveFinalizerSolution {
            reserve_parent_id: self.reserve.coin.parent_coin_info,
        })?;

        let child = self.child(self.pending_spend.latest_state.1);
        let solution = layers.construct_solution(
            ctx,
            SingletonSolution {
                lineage_proof: self.proof,
                amount: self.coin.amount,
                inner_solution: ActionLayerSolution {
                    proofs: layers
                        .inner_puzzle
                        .get_proofs(
                            &RewardDistributorInfo::action_puzzle_hashes(&self.info.constants),
                            &action_puzzle_hashes,
                        )
                        .ok_or(DriverError::Custom(
                            "Couldn't build proofs for one or more actions".to_string(),
                        ))?,
                    action_spends: self.pending_spend.actions,
                    finalizer_solution,
                },
            },
        )?;

        let my_spend = Spend::new(puzzle, solution);
        ctx.spend(self.coin, my_spend)?;

        let cat_spend = self.reserve.cat_spend_for_reserve_finalizer_controller(
            ctx,
            self.info.state,
            self.info.inner_puzzle_hash().into(),
            solution,
        )?;

        let mut cat_spends = other_cat_spends;
        cat_spends.push(cat_spend);
        cat_spends.extend(self.pending_spend.other_cats);
        Cat::spend_all(ctx, &cat_spends)?;

        Ok((child, self.pending_spend.signature))
    }

    /// Creates one of the distributor's actions from its constants.
    pub fn new_action<A>(&self) -> A
    where
        A: SingletonAction<Self>,
    {
        A::from_constants(&self.info.constants)
    }

    /// Returns the slot with the given nonce that this distributor spend creates for `slot_value`.
    pub fn created_slot_value_to_slot<SlotValue>(
        &self,
        slot_value: SlotValue,
        nonce: RewardDistributorSlotNonce,
    ) -> Slot<SlotValue>
    where
        SlotValue: Copy + ToTreeHash,
    {
        self.slot_with_proof(self.child_lineage_proof(), slot_value, nonce)
    }

    fn slot_with_proof<V>(
        &self,
        proof: LineageProof,
        value: V,
        nonce: RewardDistributorSlotNonce,
    ) -> Slot<V>
    where
        V: Copy + ToTreeHash,
    {
        Slot::new(
            proof,
            SlotInfo::from_value(self.info.constants.launcher_id, nonce.to_u64(), value),
        )
    }

    /// Adds an action spend to the pending spend, updating the state, slots, and logs.
    ///
    /// Actions call this from their `spend` methods, so you rarely need to call it directly.
    pub fn insert_action_spend(
        &mut self,
        ctx: &mut SpendContext,
        action_spend: Spend,
    ) -> Result<(), DriverError> {
        let delta = Self::pending_info_delta_from_spend(
            ctx,
            action_spend,
            self.pending_spend.latest_state,
            self.info.constants,
        )?;

        self.pending_spend.add_delta(delta);

        Ok(())
    }

    /// Keeps the slots created by `parent`, and by the spends before it in the same mempool item. They
    /// can't be found in the actions of this spend.
    fn set_earlier_slots(&mut self, mut parent: Self) {
        let mut reward_slots = mem::take(&mut parent.pending_spend.earlier_reward_slots);
        let mut entry_slots = mem::take(&mut parent.pending_spend.replaced_entry_slots);
        let mut deposit_slots = mem::take(&mut parent.pending_spend.replaced_deposit_slots);

        let proof = parent.child_lineage_proof();

        for value in &parent.pending_spend.created_reward_slots {
            reward_slots.push(parent.slot_with_proof(
                proof,
                *value,
                RewardDistributorSlotNonce::REWARD,
            ));
        }

        for log in &parent.pending_spend.logs {
            for (spent, created) in log.recreated_entry_slots() {
                let slot =
                    parent.slot_with_proof(proof, created, RewardDistributorSlotNonce::ENTRY);
                entry_slots.push((spent, slot));
            }

            for (spent, created) in log.recreated_deposit_slots() {
                let slot =
                    parent.slot_with_proof(proof, created, RewardDistributorSlotNonce::DEPOSIT);
                deposit_slots.push((spent, slot));
            }
        }

        self.pending_spend.earlier_reward_slots = reward_slots;
        self.pending_spend.replaced_entry_slots = entry_slots;
        self.pending_spend.replaced_deposit_slots = deposit_slots;
    }

    /// Follows the replacements of a slot in the `earlier` spends of the same mempool item, and then in
    /// the pending actions, until it isn't spent anymore.
    fn latest_slot<V>(
        &self,
        mut slot: Slot<V>,
        earlier: &[(V, Slot<V>)],
        nonce: RewardDistributorSlotNonce,
        recreated_slots: impl Fn(&RewardDistributorActionLog) -> Vec<(V, V)>,
    ) -> Slot<V>
    where
        V: Copy + PartialEq + ToTreeHash,
    {
        if let Some(earlier_slot) = follow_replacements(
            earlier
                .iter()
                .map(|(spent, slot)| (*spent, slot, slot.info.value)),
            slot.info.value,
        ) {
            slot = earlier_slot.clone();
        }

        let pending = self.pending_spend.logs.iter().flat_map(recreated_slots);

        if let Some(value) = follow_replacements(
            pending.map(|(spent, created)| (spent, created, created)),
            slot.info.value,
        ) {
            slot = self.created_slot_value_to_slot(value, nonce);
        }

        slot
    }

    /// Returns the latest version of a reward slot, matched by epoch start, taking pending actions into
    /// account.
    ///
    /// This includes earlier spends of the same mempool item.
    pub fn actual_reward_slot_value(
        &self,
        mut slot: Slot<RewardDistributorRewardSlotValue>,
    ) -> Slot<RewardDistributorRewardSlotValue> {
        let earlier_slots = self.pending_spend.earlier_reward_slots.iter().cloned();
        let created_slots = self.pending_spend.created_reward_slots.iter().copied();

        // The counter increases each time, but the actions aren't always listed in that order
        let is_newer = |value: &RewardDistributorRewardSlotValue, than: &Slot<_>| {
            let than: &RewardDistributorRewardSlotValue = &than.info.value;
            value.epoch_start == than.epoch_start && value.counter > than.counter
        };

        if let Some(earlier) = earlier_slots
            .filter(|earlier| is_newer(&earlier.info.value, &slot))
            .max_by_key(|earlier| earlier.info.value.counter)
        {
            slot = earlier;
        }

        if let Some(created) = created_slots
            .filter(|created| is_newer(created, &slot))
            .max_by_key(|created| created.counter)
        {
            slot = self.created_slot_value_to_slot(created, RewardDistributorSlotNonce::REWARD);
        }

        slot
    }

    /// Returns the latest version of an entry slot, taking pending actions into account.
    ///
    /// This follows the pending actions that spend the slot and create it again, including the ones in
    /// earlier spends of the same mempool item. Another entry can have the same payout puzzle hash,
    /// so it's only followed if all of its values are the same.
    pub fn actual_entry_slot_value(
        &self,
        slot: Slot<RewardDistributorEntrySlotValue>,
    ) -> Slot<RewardDistributorEntrySlotValue> {
        self.latest_slot(
            slot,
            &self.pending_spend.replaced_entry_slots,
            RewardDistributorSlotNonce::ENTRY,
            RewardDistributorActionLog::recreated_entry_slots,
        )
    }

    /// Returns the latest version of a commitment slot, taking pending actions into account.
    ///
    /// No action creates a commitment slot again after spending it, so this is always the same slot.
    /// There can be other commitments for the same epoch.
    pub fn actual_commitment_slot_value(
        &self,
        slot: Slot<RewardDistributorCommitmentSlotValue>,
    ) -> Slot<RewardDistributorCommitmentSlotValue> {
        slot
    }

    /// Returns the latest version of a deposit slot, taking pending actions into account.
    ///
    /// This follows the pending actions that spend the slot and create it again, including the ones in
    /// earlier spends of the same mempool item. Another deposit can have the same payout puzzle hash
    /// and CAT amount, so it's only followed if all of its values are the same.
    pub fn actual_deposit_slot_value(
        &self,
        slot: Slot<RewardDistributorDepositSlotValue>,
    ) -> Slot<RewardDistributorDepositSlotValue> {
        self.latest_slot(
            slot,
            &self.pending_spend.replaced_deposit_slots,
            RewardDistributorSlotNonce::DEPOSIT,
            RewardDistributorActionLog::recreated_deposit_slots,
        )
    }
}

/// Follows the replacements of a slot value until it isn't spent anymore, and returns the last one.
/// Each replacement has the spent value, the item to return, and the value that was created.
///
/// They can be in any order, because a spend can list the action that creates a slot after the one
/// that spends it. Each one is only followed once, since a deposit can be replaced by an equal one.
fn follow_replacements<V: PartialEq, T>(
    replacements: impl Iterator<Item = (V, T, V)>,
    mut value: V,
) -> Option<T> {
    let mut replacements = replacements.collect::<Vec<_>>();
    let mut latest = None;

    while let Some(index) = replacements
        .iter()
        .position(|(spent, _, _)| *spent == value)
    {
        let (_, item, created) = replacements.remove(index);
        latest = Some(item);
        value = created;
    }

    latest
}
