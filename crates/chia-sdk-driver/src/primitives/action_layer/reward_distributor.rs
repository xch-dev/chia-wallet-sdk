use chia_bls::Signature;
use chia_protocol::{Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::cat::CatSolution;
use chia_puzzle_types::singleton::{LauncherSolution, SingletonArgs};
use chia_puzzle_types::{
    LineageProof, Proof,
    singleton::{SingletonSolution, SingletonStruct},
};
use chia_sdk_types::Condition;
use chia_sdk_types::puzzles::{
    RawActionLayerSolution, ReserveFinalizerSolution, RewardDistributorCommitmentSlotValue,
    RewardDistributorDepositSlotValue, RewardDistributorEntrySlotValue,
    RewardDistributorRewardSlotValue, RewardDistributorSlotNonce, SlotInfo,
};
use clvm_traits::{FromClvm, clvm_tuple, match_tuple};
use clvm_utils::ToTreeHash;
use clvmr::NodePtr;

use crate::{
    ActionLayer, ActionLayerSolution, ActionSingleton, Cat, CatSpend, CostBudget, DriverError,
    Layer, Puzzle, RewardDistributorActionLog, RewardDistributorAddEntryAction,
    RewardDistributorAddIncentivesAction, RewardDistributorCommitIncentivesAction,
    RewardDistributorInitiatePayoutAction, RewardDistributorNewEpochAction,
    RewardDistributorRefreshAction, RewardDistributorRemoveEntryAction,
    RewardDistributorStakeAction, RewardDistributorStateTransition, RewardDistributorSyncAction,
    RewardDistributorType, RewardDistributorUnstakeAction,
    RewardDistributorWithdrawIncentivesAction, SingletonAction, SingletonLayer, Slot, Spend,
    SpendContext, run_conditions,
};

use super::{
    ActionIdentifier, Reserve, RewardDistributorConstants, RewardDistributorInfo,
    RewardDistributorState,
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
            logs: vec![],
            latest_state: (NodePtr::NIL, latest_state),
            signature: Signature::default(),
            other_cats: vec![],
        }
    }

    /// Appends the actions, slots, and logs of `delta` and takes its latest state.
    ///
    /// The signature and other CATs are left unchanged.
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

        // do not change pending signature
        // or other cats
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

/// Which of the actions an action puzzle is.
#[derive(Debug, Clone, Copy)]
enum ActionKind {
    NewEpoch,
    CommitIncentives,
    AddEntry,
    RemoveEntry,
    Stake,
    Unstake,
    WithdrawIncentives,
    InitiatePayout,
    AddIncentives,
    Sync,
    Refresh,
}

impl ActionKind {
    /// Hashes each of the actions, to identify the ones in a spend.
    fn identifier(constants: &RewardDistributorConstants) -> ActionIdentifier<Self> {
        ActionIdentifier::new(vec![
            (
                RewardDistributorNewEpochAction::from_constants(constants).tree_hash(),
                Self::NewEpoch,
            ),
            (
                RewardDistributorCommitIncentivesAction::from_constants(constants).tree_hash(),
                Self::CommitIncentives,
            ),
            (
                RewardDistributorAddEntryAction::from_constants(constants).tree_hash(),
                Self::AddEntry,
            ),
            (
                RewardDistributorStakeAction::from_constants(constants).tree_hash(),
                Self::Stake,
            ),
            (
                RewardDistributorRemoveEntryAction::from_constants(constants).tree_hash(),
                Self::RemoveEntry,
            ),
            (
                RewardDistributorUnstakeAction::from_constants(constants).tree_hash(),
                Self::Unstake,
            ),
            (
                RewardDistributorWithdrawIncentivesAction::from_constants(constants).tree_hash(),
                Self::WithdrawIncentives,
            ),
            (
                RewardDistributorInitiatePayoutAction::from_constants(constants).tree_hash(),
                Self::InitiatePayout,
            ),
            (
                RewardDistributorRefreshAction::from_constants(constants).tree_hash(),
                Self::Refresh,
            ),
            (
                RewardDistributorAddIncentivesAction::from_constants(constants).tree_hash(),
                Self::AddIncentives,
            ),
            (
                RewardDistributorSyncAction::from_constants(constants).tree_hash(),
                Self::Sync,
            ),
        ])
    }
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
        let action = ActionKind::identifier(&constants).identify(ctx, action_spend.puzzle)?;
        Self::action_delta(
            ctx,
            &mut CostBudget::for_runs(1),
            action,
            action_spend,
            current_state_and_ephemeral,
            &constants,
        )
    }

    /// Runs an action spend like [`pending_info_delta_from_spend`](Self::pending_info_delta_from_spend), for an action
    /// that has already been identified. The actions of a spend share the budget.
    ///
    /// The logs of staking and unstaking run a puzzle that the action has just run, so that can't cost more than the budget.
    #[allow(clippy::type_complexity)]
    fn action_delta(
        ctx: &mut SpendContext,
        budget: &mut CostBudget,
        action: ActionKind,
        action_spend: Spend,
        current_state_and_ephemeral: (NodePtr, RewardDistributorState),
        constants: &RewardDistributorConstants,
    ) -> Result<RewardDistributorPendingSpendInfo, DriverError> {
        let mut spent_reward_slots = vec![];
        let mut spent_commitment_slots = vec![];
        let mut spent_entry_slots = vec![];
        let mut spent_deposit_slots = vec![];

        let mut created_reward_slots = vec![];
        let mut created_commitment_slots = vec![];
        let mut created_entry_slots = vec![];
        let mut created_deposit_slots = vec![];

        let actual_solution = ctx.alloc(&clvm_tuple!(
            current_state_and_ephemeral,
            action_spend.solution
        ))?;

        let output = budget.run(ctx, action_spend.puzzle, actual_solution)?;
        let (new_state_and_ephemeral, _) =
            ctx.extract::<match_tuple!((NodePtr, RewardDistributorState), NodePtr)>(output)?;

        let changes = RewardDistributorStateTransition {
            old_state: current_state_and_ephemeral.1,
            new_state: new_state_and_ephemeral.1,
        };

        let log = match action {
            ActionKind::NewEpoch => RewardDistributorActionLog::NewEpoch(
                RewardDistributorNewEpochAction::get_log(ctx, action_spend.solution, changes)?,
            ),
            ActionKind::CommitIncentives => RewardDistributorActionLog::CommitIncentives(
                RewardDistributorCommitIncentivesAction::get_log(
                    ctx,
                    action_spend.solution,
                    changes,
                    constants.epoch_seconds,
                )?,
            ),
            ActionKind::AddEntry => RewardDistributorActionLog::AddEntry(
                RewardDistributorAddEntryAction::get_log(ctx, action_spend.solution, changes)?,
            ),
            ActionKind::Stake => {
                RewardDistributorActionLog::Stake(RewardDistributorStakeAction::get_log(
                    ctx,
                    action_spend.solution,
                    changes,
                    constants.reward_distributor_type,
                )?)
            }
            ActionKind::RemoveEntry => RewardDistributorActionLog::RemoveEntry(
                RewardDistributorRemoveEntryAction::get_log(ctx, action_spend.solution, changes)?,
            ),
            ActionKind::Unstake => {
                RewardDistributorActionLog::Unstake(RewardDistributorUnstakeAction::get_log(
                    ctx,
                    action_spend.solution,
                    changes,
                    constants.launcher_id,
                    constants.reward_distributor_type,
                    current_state_and_ephemeral.0,
                )?)
            }
            ActionKind::WithdrawIncentives => RewardDistributorActionLog::WithdrawIncentives(
                RewardDistributorWithdrawIncentivesAction::get_log(
                    ctx,
                    action_spend.solution,
                    changes,
                    constants.withdrawal_share_bps,
                )?,
            ),
            ActionKind::InitiatePayout => RewardDistributorActionLog::InitiatePayout(
                RewardDistributorInitiatePayoutAction::get_log(
                    ctx,
                    action_spend.solution,
                    changes,
                )?,
            ),
            ActionKind::Refresh => {
                let RewardDistributorType::CuratedNft {
                    store_launcher_id, ..
                } = constants.reward_distributor_type
                else {
                    return Err(DriverError::InvalidMerkleProof);
                };

                RewardDistributorActionLog::RefreshNftsFromDl(
                    RewardDistributorRefreshAction::get_log(
                        ctx,
                        action_spend.solution,
                        changes,
                        store_launcher_id,
                    )?,
                )
            }
            ActionKind::AddIncentives => RewardDistributorActionLog::AddIncentives(
                RewardDistributorAddIncentivesAction::get_log(ctx, action_spend.solution, changes)?,
            ),
            ActionKind::Sync => RewardDistributorActionLog::Sync(
                RewardDistributorSyncAction::get_log(ctx, action_spend.solution, changes)?,
            ),
        };

        log.extend_spent_slots(
            &mut spent_reward_slots,
            &mut spent_commitment_slots,
            &mut spent_entry_slots,
            &mut spent_deposit_slots,
        );
        log.extend_created_slots(
            &mut created_reward_slots,
            &mut created_commitment_slots,
            &mut created_entry_slots,
            &mut created_deposit_slots,
        );

        Ok(RewardDistributorPendingSpendInfo {
            actions: vec![action_spend],
            spent_reward_slots,
            spent_commitment_slots,
            spent_entry_slots,
            spent_deposit_slots,
            created_reward_slots,
            created_commitment_slots,
            created_entry_slots,
            created_deposit_slots,
            logs: vec![log],
            latest_state: new_state_and_ephemeral,
            signature: Signature::default(),
            other_cats: vec![],
        })
    }

    /// Parses all of the actions in an action-layer inner solution into a [`RewardDistributorPendingSpendInfo`].
    pub fn pending_info_from_spend(
        ctx: &mut SpendContext,
        inner_solution: NodePtr,
        initial_state: RewardDistributorState,
        constants: RewardDistributorConstants,
        signature: Signature,
    ) -> Result<RewardDistributorPendingSpendInfo, DriverError> {
        let mut pending_spend_info = RewardDistributorPendingSpendInfo::new(initial_state);

        let inner_solution = ActionLayer::<RewardDistributorState, NodePtr>::parse_spend_solution(
            ctx,
            inner_solution,
        )?;

        let mut identifier = ActionKind::identifier(&constants);
        let mut budget = CostBudget::for_runs(1);

        for raw_action in &inner_solution.action_spends {
            let action = identifier.identify(ctx, raw_action.puzzle)?;

            let delta = Self::action_delta(
                ctx,
                &mut budget,
                action,
                *raw_action,
                pending_spend_info.latest_state,
                &constants,
            )?;

            pending_spend_info.add_delta(delta);
        }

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

        let solution = ctx.extract::<SingletonSolution<NodePtr>>(solution_ptr)?;
        let proof = solution.lineage_proof;

        let pending_spend = Self::pending_info_from_spend(
            ctx,
            solution.inner_solution,
            info.state,
            constants,
            signature,
        )?;

        let inner_solution =
            RawActionLayerSolution::<NodePtr, NodePtr, ReserveFinalizerSolution>::from_clvm(
                ctx,
                solution.inner_solution,
            )?;

        let reserve = Reserve::new(
            inner_solution.finalizer_solution.reserve_parent_id,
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

    /// Returns the lineage proof for the child of this distributor coin.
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

        let eve_coin_inner_puzzle_hash = ctx.tree_hash(eve_coin_puzzle.inner_puzzle);

        let eve_coin_solution_ptr = ctx.alloc(&eve_coin_spend.solution)?;
        let eve_coin_output = run_conditions(ctx, eve_coin_puzzle_ptr, eve_coin_solution_ptr)?;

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

        let slot_value = RewardDistributorRewardSlotValue {
            counter: 0,
            epoch_start: initial_state.round_time_info.epoch_end,
            next_epoch_initialized: false,
            rewards: 0,
        };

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

    /// Parses the latest distributor from a mempool item and prepares to spend it again.
    ///
    /// Finds the first distributor spend in the bundle and the matching reserve spend, follows the
    /// distributor's children to the latest coin, and parses that coin's actions into
    /// `pending_spend`. Other spends of the reserve CAT are kept as pending other CATs so they are
    /// in the same ring as the new reserve spend. All remaining spends are inserted into `ctx`, and
    /// the bundle's aggregated signature becomes the pending signature.
    ///
    /// # Errors
    ///
    /// Returns an error if the bundle spends a distributor but not its reserve.
    pub fn from_mempool_item(
        ctx: &mut SpendContext,
        mempool_item: SpendBundle,
        constants: RewardDistributorConstants,
    ) -> Result<Option<Self>, DriverError> {
        let mut registry = None;

        let mut other_cats = vec![];

        for spend in &mempool_item.coin_spends {
            if registry.is_none()
                && let Some(parsed_registry) =
                    Self::from_spend(ctx, spend, None, constants, Signature::default())?
            {
                registry = Some(parsed_registry);
            } else {
                // CAT spends are added to other_cats so the ring is built when the registry
                // is spent (so it includes the reserve)
                let puzzle_ptr = ctx.alloc(&spend.puzzle_reveal)?;
                let puzzle = Puzzle::parse(ctx, puzzle_ptr);
                let solution_ptr = ctx.alloc(&spend.solution)?;

                if let Ok(Some(parsed_cat)) = Cat::parse(ctx, spend.coin, puzzle, solution_ptr)
                    && parsed_cat.cat.info.asset_id == constants.reserve_asset_id
                {
                    other_cats.push(CatSpend::new(
                        parsed_cat.cat,
                        Spend::new(parsed_cat.p2_puzzle.ptr(), parsed_cat.p2_solution),
                    ));
                }
            }
        }

        let Some(registry) = registry else {
            return Ok(None);
        };

        // find & set actual reserve
        // note that we initialized the registy with reserve_lineage_proof=None, so
        // only the reserve parent id and amount are correct (but NOT puzzle hash)
        // the puzzle hash can be obtained from the registry constants
        let reserve_coin = Coin::new(
            registry.reserve.coin.parent_coin_info,
            registry.info.constants.reserve_full_puzzle_hash,
            registry.reserve.coin.amount,
        );
        let Some(reserve_spend) = mempool_item
            .coin_spends
            .iter()
            .find(|c| c.coin == reserve_coin)
        else {
            return Err(DriverError::Custom(
                "Reserve spend not found in mempool item".to_string(),
            ));
        };

        let reserve_sol_ptr = ctx.alloc(&reserve_spend.solution)?;
        let reserve_solution = ctx.extract::<CatSolution<NodePtr>>(reserve_sol_ptr)?;

        // Could theoretically be a bit more optimized, but this ensures
        //  consistent behavior even if there are future changes in the
        //  way attributes are calculated for the reward distributor
        let Some(mut registry) = RewardDistributor::from_spend(
            ctx,
            mempool_item
                .coin_spends
                .iter()
                .find(|c| c.coin == registry.coin)
                .ok_or(DriverError::Custom(
                    "Couldn't find distributor spend in mempool item".to_string(),
                ))?,
            reserve_solution.lineage_proof,
            constants,
            Signature::default(),
        )?
        else {
            return Err(DriverError::Custom(
                "Couldn't rebuild distributor from spend a second time - something's pretty off"
                    .to_string(),
            ));
        };

        while let Some(registry_spend) = mempool_item
            .coin_spends
            .iter()
            .find(|c| c.coin.amount != 0 && c.coin.parent_coin_info == registry.coin.coin_id())
        {
            let Some(new_registry) = Self::from_spend(
                ctx,
                registry_spend,
                Some(registry.reserve.child_lineage_proof()),
                registry.info.constants,
                Signature::default(),
            )?
            else {
                break;
            };

            registry = new_registry;
        }

        // insert all other spends into the context
        for spend in mempool_item.coin_spends {
            if spend.coin == registry.coin || other_cats.iter().any(|c| c.cat.coin == spend.coin) {
                continue;
            }

            ctx.insert(spend);
        }

        // filter out 'old' reserve spend from other_cats
        // finish_spend will add the latest reserve spend
        other_cats.retain(|c| c.cat.coin != registry.reserve.coin);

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
        Slot::new(
            LineageProof {
                parent_parent_coin_info: self.coin.parent_coin_info,
                parent_inner_puzzle_hash: self.info.inner_puzzle_hash().into(),
                parent_amount: self.coin.amount,
            },
            SlotInfo::from_value(self.info.constants.launcher_id, nonce.to_u64(), slot_value),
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

    /// Returns the latest version of a reward slot, matched by epoch start, taking pending actions into account.
    pub fn actual_reward_slot_value(
        &self,
        slot: Slot<RewardDistributorRewardSlotValue>,
    ) -> Slot<RewardDistributorRewardSlotValue> {
        let mut slot = slot;

        for slot_value in &self.pending_spend.created_reward_slots {
            if slot_value.epoch_start == slot.info.value.epoch_start {
                slot = self
                    .created_slot_value_to_slot(*slot_value, RewardDistributorSlotNonce::REWARD);
            }
        }

        slot
    }

    /// Returns the latest version of an entry slot, matched by payout puzzle hash, taking pending actions into account.
    pub fn actual_entry_slot_value(
        &self,
        slot: Slot<RewardDistributorEntrySlotValue>,
    ) -> Slot<RewardDistributorEntrySlotValue> {
        let mut slot = slot;

        for slot_value in &self.pending_spend.created_entry_slots {
            if slot_value.payout_puzzle_hash == slot.info.value.payout_puzzle_hash {
                slot =
                    self.created_slot_value_to_slot(*slot_value, RewardDistributorSlotNonce::ENTRY);
            }
        }

        slot
    }

    /// Returns the latest version of a commitment slot, matched by epoch start, taking pending actions into account.
    pub fn actual_commitment_slot_value(
        &self,
        slot: Slot<RewardDistributorCommitmentSlotValue>,
    ) -> Slot<RewardDistributorCommitmentSlotValue> {
        let mut slot = slot;

        for slot_value in &self.pending_spend.created_commitment_slots {
            if slot_value.epoch_start == slot.info.value.epoch_start {
                slot = self.created_slot_value_to_slot(
                    *slot_value,
                    RewardDistributorSlotNonce::COMMITMENT,
                );
            }
        }

        slot
    }

    /// Returns the latest version of a deposit slot, matched by payout puzzle hash and asset, taking pending actions into account.
    pub fn actual_deposit_slot_value(
        &self,
        slot: Slot<RewardDistributorDepositSlotValue>,
    ) -> Slot<RewardDistributorDepositSlotValue> {
        let mut slot = slot;

        for slot_value in &self.pending_spend.created_deposit_slots {
            if slot_value.payout_puzzle_hash == slot.info.value.payout_puzzle_hash
                && slot_value.launcher_id_or_cat_amount == slot.info.value.launcher_id_or_cat_amount
            {
                slot = self
                    .created_slot_value_to_slot(*slot_value, RewardDistributorSlotNonce::DEPOSIT);
            }
        }

        slot
    }
}
