use chia_protocol::Bytes32;
use chia_puzzle_types::{nft::NftRoyaltyTransferPuzzleArgs, singleton::SingletonStruct};
use chia_sdk_types::{
    Conditions, Mod,
    puzzles::{
        NftToUnlockInfo, P2DelegatedBySingletonLayerArgs, P2DelegatedBySingletonLayerSolution,
        RewardDistributorCatUnlockingPuzzleArgs, RewardDistributorCatUnlockingPuzzleSolution,
        RewardDistributorDepositSlotAsset, RewardDistributorDepositSlotValue,
        RewardDistributorEntrySlotValue, RewardDistributorNftsUnlockingPuzzleArgs,
        RewardDistributorSlotNonce, RewardDistributorUnstakeActionArgs,
        RewardDistributorUnstakeActionSolution,
    },
};
use clvm_traits::{clvm_quote, clvm_tuple};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use super::{RawEntrySlot, checked_add, checked_sub, entry_payout, recreated_entry_slot};

use crate::{
    Cat, CatMaker, CatSpend, DriverError, Layer, Nft, P2DelegatedBySingletonLayer,
    RewardDistributor, RewardDistributorConstants, RewardDistributorNftStakeEntry,
    RewardDistributorReceivedMessagePrefix, RewardDistributorStateTransition,
    RewardDistributorType, RewardDistributorUnstakeActionLog, SingletonAction, Slot, Spend,
    SpendContext,
};

/// An [`NftToUnlockInfo`], whose owner can be any atom: the launcher id, parent id, metadata hash,
/// metadata updater hash hash, owner, transfer program hash and shares.
type UnstakedNft = (
    Bytes32,
    (NodePtr, (NodePtr, (NodePtr, (NodePtr, (NodePtr, u64))))),
);

/// The reward distributor action that unstakes assets locked with a
/// [`RewardDistributorStakeAction`](crate::RewardDistributorStakeAction).
///
/// It pays out the rewards earned by the unstaked shares, spends the deposit slots, sends the
/// locked assets back to the entry's custody puzzle hash, and recreates the entry slot without
/// those shares. The custody puzzle must approve each unstaked asset with a message.
///
/// The unlock puzzle depends on the [`RewardDistributorType`]. Unstaking isn't available in a
/// [`RewardDistributorType::Managed`] distributor.
///
/// Use [`SingletonAction::from_constants`] to create it from a distributor's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RewardDistributorUnstakeAction {
    /// The launcher id of the reward distributor.
    pub launcher_id: Bytes32,
    /// See [`RewardDistributorConstants::max_seconds_offset`](crate::RewardDistributorConstants::max_seconds_offset).
    pub max_second_offset: u64,
    /// See [`RewardDistributorConstants::precision`](crate::RewardDistributorConstants::precision).
    pub precision: u64,
    /// The type of the distributor, which determines the unlock puzzle.
    pub distributor_type: RewardDistributorType,
}

impl ToTreeHash for RewardDistributorUnstakeAction {
    fn tree_hash(&self) -> TreeHash {
        Self::new_args_treehash(
            self.launcher_id,
            self.max_second_offset,
            self.precision,
            self.distributor_type,
        )
        .curry_tree_hash()
    }
}

impl SingletonAction<RewardDistributor> for RewardDistributorUnstakeAction {
    fn from_constants(constants: &RewardDistributorConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            max_second_offset: constants.max_seconds_offset,
            precision: constants.precision,
            distributor_type: constants.reward_distributor_type,
        }
    }
}

impl RewardDistributorUnstakeAction {
    fn unstake_cat_and_nft_from_solution(
        ctx: &SpendContext,
        unlock_puzzle_solution: NodePtr,
        distributor_type: RewardDistributorType,
    ) -> Result<(Option<u64>, Option<Vec<RewardDistributorNftStakeEntry>>), DriverError> {
        match distributor_type {
            RewardDistributorType::Cat { .. } => {
                let unlock_solution = ctx
                    .extract::<RewardDistributorCatUnlockingPuzzleSolution<NodePtr>>(
                        unlock_puzzle_solution,
                    )?;
                Ok((Some(unlock_solution.cat_amount), None))
            }
            RewardDistributorType::NftCollection { .. }
            | RewardDistributorType::CuratedNft { .. } => {
                let entries = ctx
                    .extract::<Vec<UnstakedNft>>(unlock_puzzle_solution)?
                    .into_iter()
                    .map(|(launcher_id, (_, (_, (_, (_, (_, shares))))))| {
                        RewardDistributorNftStakeEntry {
                            launcher_id,
                            shares,
                        }
                    })
                    .collect();
                Ok((None, Some(entries)))
            }
            RewardDistributorType::Managed { .. } => Ok((None, None)),
        }
    }

    /// Constructs the unlock puzzle for `distributor_type`, which the action puzzle is curried
    /// with.
    ///
    /// # Errors
    ///
    /// Returns an error for a [`RewardDistributorType::Managed`] distributor, or if the puzzle
    /// can't be allocated.
    pub fn unlock_puzzle(
        ctx: &mut SpendContext,
        launcher_id: Bytes32,
        distributor_type: RewardDistributorType,
    ) -> Result<NodePtr, DriverError> {
        match distributor_type {
            RewardDistributorType::NftCollection { .. }
            | RewardDistributorType::CuratedNft { .. } => {
                ctx.curry(RewardDistributorNftsUnlockingPuzzleArgs::new(
                    Self::my_p2_puzzle_hash(launcher_id),
                    Self::deposit_slot_1st_curry_hash(launcher_id),
                ))
            }
            RewardDistributorType::Cat {
                asset_id,
                hidden_puzzle_hash,
            } => {
                let cat_maker = if let Some(hidden_puzzle_hash) = hidden_puzzle_hash {
                    CatMaker::Revocable {
                        tail_hash_hash: asset_id.tree_hash(),
                        hidden_puzzle_hash_hash: hidden_puzzle_hash.tree_hash(),
                    }
                } else {
                    CatMaker::Default {
                        tail_hash_hash: asset_id.tree_hash(),
                    }
                };
                let cat_maker_puzzle = cat_maker.get_puzzle(ctx)?;

                ctx.curry(RewardDistributorCatUnlockingPuzzleArgs::new(
                    cat_maker_puzzle,
                    Self::my_p2_puzzle_hash(launcher_id),
                    Self::deposit_slot_1st_curry_hash(launcher_id),
                ))
            }
            RewardDistributorType::Managed { .. } => Err(DriverError::Custom(
                "Unstake action not available in this mode".to_string(),
            )),
        }
    }

    /// Creates the curried arguments of the action puzzle.
    ///
    /// # Errors
    ///
    /// Returns an error for a [`RewardDistributorType::Managed`] distributor, or if a puzzle
    /// can't be allocated.
    pub fn new_args(
        ctx: &mut SpendContext,
        launcher_id: Bytes32,
        max_second_offset: u64,
        precision: u64,
        distributor_type: RewardDistributorType,
    ) -> Result<RewardDistributorUnstakeActionArgs<NodePtr>, DriverError> {
        Ok(RewardDistributorUnstakeActionArgs {
            entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                RewardDistributorSlotNonce::ENTRY.to_u64(),
            )
            .into(),
            max_second_offset,
            precision,
            unlock_puzzle: Self::unlock_puzzle(ctx, launcher_id, distributor_type)?,
        })
    }

    /// Creates the curried arguments of the action puzzle with the unlock puzzle as a tree hash.
    ///
    /// For a [`RewardDistributorType::Managed`] distributor, the unlock puzzle hash is all zeros.
    pub fn new_args_treehash(
        launcher_id: Bytes32,
        max_second_offset: u64,
        precision: u64,
        distributor_type: RewardDistributorType,
    ) -> RewardDistributorUnstakeActionArgs<TreeHash> {
        RewardDistributorUnstakeActionArgs {
            entry_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                RewardDistributorSlotNonce::ENTRY.to_u64(),
            )
            .into(),
            max_second_offset,
            precision,
            unlock_puzzle: match distributor_type {
                RewardDistributorType::NftCollection { .. }
                | RewardDistributorType::CuratedNft { .. } => {
                    RewardDistributorNftsUnlockingPuzzleArgs::new(
                        Self::my_p2_puzzle_hash(launcher_id),
                        Self::deposit_slot_1st_curry_hash(launcher_id),
                    )
                    .curry_tree_hash()
                }
                RewardDistributorType::Cat {
                    asset_id,
                    hidden_puzzle_hash,
                } => RewardDistributorCatUnlockingPuzzleArgs::new(
                    match hidden_puzzle_hash {
                        Some(hidden_puzzle_hash) => CatMaker::Revocable {
                            tail_hash_hash: asset_id.tree_hash(),
                            hidden_puzzle_hash_hash: hidden_puzzle_hash.tree_hash(),
                        },
                        None => CatMaker::Default {
                            tail_hash_hash: asset_id.tree_hash(),
                        },
                    }
                    .curry_tree_hash(),
                    Self::my_p2_puzzle_hash(launcher_id),
                    Self::deposit_slot_1st_curry_hash(launcher_id),
                )
                .curry_tree_hash(),
                RewardDistributorType::Managed { .. } => TreeHash::new([0; 32]),
            },
        }
    }

    /// Computes the puzzle hash that locked assets are sent to: a
    /// [`P2DelegatedBySingletonLayer`] controlled by the distributor, with a nonce of 1.
    pub fn my_p2_puzzle_hash(launcher_id: Bytes32) -> Bytes32 {
        P2DelegatedBySingletonLayerArgs::curry_tree_hash(
            SingletonStruct::new(launcher_id).tree_hash().into(),
            1,
        )
        .into()
    }

    fn deposit_slot_1st_curry_hash(launcher_id: Bytes32) -> Bytes32 {
        Slot::<()>::first_curry_hash(launcher_id, RewardDistributorSlotNonce::DEPOSIT.to_u64())
            .into()
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let args = Self::new_args(
            ctx,
            self.launcher_id,
            self.max_second_offset,
            self.precision,
            self.distributor_type,
        )?;

        ctx.curry(args)
    }

    /// Parses an action solution into a [`RewardDistributorUnstakeActionLog`].
    ///
    /// The unlock puzzle is run to get the number of removed shares, so this needs the
    /// distributor's `launcher_id` and `distributor_type`, and the `ephemeral_state` before the
    /// action. `changes` is the distributor state before and after the action.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed or the unlock puzzle fails, or with
    /// [`DriverError::ArithmeticOverflow`] if the unlock puzzle removes more shares than the entry has or
    /// the slot counter overflows.
    pub fn get_log(
        ctx: &mut SpendContext,
        solution: NodePtr,
        changes: RewardDistributorStateTransition,
        launcher_id: Bytes32,
        distributor_type: RewardDistributorType,
        ephemeral_state: NodePtr,
    ) -> Result<RewardDistributorUnstakeActionLog, DriverError> {
        let (spent_entry_slot, (_entry_payout_info, unlock_puzzle_solution)) =
            ctx.extract::<(RewardDistributorEntrySlotValue, (NodePtr, NodePtr))>(solution)?;

        let removed_shares = Self::removed_shares(
            ctx,
            spent_entry_slot.payout_puzzle_hash,
            unlock_puzzle_solution,
            launcher_id,
            distributor_type,
            ephemeral_state,
        )?;

        let created_entry_slot = RewardDistributorEntrySlotValue {
            counter: checked_add(spent_entry_slot.counter, 1)?,
            payout_puzzle_hash: spent_entry_slot.payout_puzzle_hash,
            initial_cumulative_payout: spent_entry_slot.initial_cumulative_payout,
            shares: checked_sub(spent_entry_slot.shares, removed_shares)?,
        };

        let (cat_amount, nft_entries) =
            Self::unstake_cat_and_nft_from_solution(ctx, unlock_puzzle_solution, distributor_type)?;

        let spent_deposit_slots = Self::spent_deposit_slots(
            ctx,
            spent_entry_slot.payout_puzzle_hash,
            unlock_puzzle_solution,
            cat_amount,
            nft_entries.as_deref(),
        )?;

        Ok(RewardDistributorUnstakeActionLog {
            spent_entry_slot,
            created_entry_slot,
            spent_deposit_slots,
            cat_amount,
            nft_entries,
            changes,
        })
    }

    /// Returns the created entry slot, if it can be represented, and the spent deposit slots, for an
    /// action that can't be parsed by [`RewardDistributorUnstakeAction::get_log`].
    pub(crate) fn representable_slots(
        ctx: &mut SpendContext,
        solution: NodePtr,
        launcher_id: Bytes32,
        distributor_type: RewardDistributorType,
        ephemeral_state: NodePtr,
    ) -> Result<
        (
            Option<RewardDistributorEntrySlotValue>,
            Vec<RewardDistributorDepositSlotValue>,
        ),
        DriverError,
    > {
        let (entry_slot, (_entry_payout_info, unlock_puzzle_solution)) =
            ctx.extract::<(RawEntrySlot, (NodePtr, NodePtr))>(solution)?;
        let (counter, (custody, (initial_cumulative_payout, shares))) = entry_slot;

        let removed_shares = Self::removed_shares(
            ctx,
            custody,
            unlock_puzzle_solution,
            launcher_id,
            distributor_type,
            ephemeral_state,
        )?;
        let (cat_amount, nft_entries) =
            Self::unstake_cat_and_nft_from_solution(ctx, unlock_puzzle_solution, distributor_type)?;

        Ok((
            recreated_entry_slot(
                ctx,
                counter,
                custody,
                initial_cumulative_payout,
                checked_sub(shares, removed_shares)?,
            ),
            Self::spent_deposit_slots(
                ctx,
                custody,
                unlock_puzzle_solution,
                cat_amount,
                nft_entries.as_deref(),
            )?,
        ))
    }

    /// Runs the unlock puzzle to get the number of shares it removes.
    fn removed_shares(
        ctx: &mut SpendContext,
        custody_puzzle_hash: Bytes32,
        unlock_puzzle_solution: NodePtr,
        launcher_id: Bytes32,
        distributor_type: RewardDistributorType,
        ephemeral_state: NodePtr,
    ) -> Result<u64, DriverError> {
        let actual_unlock_solution = ctx.alloc(&clvm_tuple!(
            ephemeral_state,
            clvm_tuple!(custody_puzzle_hash, unlock_puzzle_solution)
        ))?;
        let unlock_puzzle = Self::unlock_puzzle(ctx, launcher_id, distributor_type)?;

        let unlock_puzzle_result = ctx.run(unlock_puzzle, actual_unlock_solution)?;
        Ok(ctx.extract::<(u64, NodePtr)>(unlock_puzzle_result)?.0)
    }

    fn spent_deposit_slots(
        ctx: &SpendContext,
        custody_puzzle_hash: Bytes32,
        unlock_puzzle_solution: NodePtr,
        cat_amount: Option<u64>,
        nft_entries: Option<&[RewardDistributorNftStakeEntry]>,
    ) -> Result<Vec<RewardDistributorDepositSlotValue>, DriverError> {
        if let Some(cat_amount) = cat_amount {
            let unlock_solution = ctx
                .extract::<RewardDistributorCatUnlockingPuzzleSolution<NodePtr>>(
                    unlock_puzzle_solution,
                )?;
            return Ok(vec![RewardDistributorDepositSlotValue::new(
                custody_puzzle_hash,
                unlock_solution.cat_shares,
                RewardDistributorDepositSlotAsset::CatAmount(cat_amount),
            )]);
        }

        Ok(nft_entries
            .unwrap_or_default()
            .iter()
            .map(|entry| {
                RewardDistributorDepositSlotValue::nft(
                    custody_puzzle_hash,
                    entry.shares,
                    entry.launcher_id,
                )
            })
            .collect())
    }

    /// Unstakes `locked_nfts` from the entry in `entry_slot`, in the pending spend of
    /// `distributor`.
    ///
    /// `locked_nft_shares` gives the shares of each NFT, in the same order; extra NFTs or shares
    /// are ignored. `deposit_slots` must contain the deposit slot of each NFT, in any order. Each
    /// NFT is sent back to the entry's payout puzzle hash.
    ///
    /// Returns the conditions that the entry's custody puzzle must output (a `SEND_MESSAGE`
    /// with mode 18 for each NFT and an `ASSERT_CONCURRENT_PUZZLE` for the entry slot), and the
    /// amount paid out for the removed shares.
    ///
    /// # Errors
    ///
    /// Returns an error if a deposit slot is missing, the total of `locked_nft_shares` or the
    /// payout doesn't fit in a `u64`, the entry has fewer shares than are removed, or the spends
    /// can't be created.
    pub fn spend_for_locked_nfts(
        self,
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        entry_slot: Slot<RewardDistributorEntrySlotValue>,
        locked_nfts: &[Nft],
        locked_nft_shares: &[u64],
        deposit_slots: &[Slot<RewardDistributorDepositSlotValue>],
    ) -> Result<(Conditions, u64), DriverError> {
        // u64 = last payment amount
        let my_state = distributor.pending_spend.latest_state.1;
        let entry_slot = distributor.actual_entry_slot_value(entry_slot);

        // compute messages that the custody puzzle needs to send
        let mut nfts_unlock_info = Vec::with_capacity(locked_nfts.len());
        let mut remove_entry_conditions = Conditions::new();
        let mut removed_shares = 0;

        let distributor_singleton_struct_hash: Bytes32 =
            SingletonStruct::new(self.launcher_id).tree_hash().into();
        let registry_inner_puzzle_hash = distributor.info.inner_puzzle_hash();

        for (locked_nft, locked_nft_share) in locked_nfts.iter().zip(locked_nft_shares.iter()) {
            remove_entry_conditions = remove_entry_conditions.send_message(
                18,
                RewardDistributorReceivedMessagePrefix::unstake_nft(locked_nft.info.launcher_id)
                    .into(),
                vec![ctx.alloc(&distributor.coin.puzzle_hash)?],
            );

            nfts_unlock_info.push(NftToUnlockInfo {
                nft_launcher_id: locked_nft.info.launcher_id,
                nft_parent_id: locked_nft.coin.parent_coin_info,
                nft_metadata_hash: locked_nft.info.metadata.tree_hash().into(),
                nft_metadata_updater_hash_hash: locked_nft
                    .info
                    .metadata_updater_puzzle_hash
                    .tree_hash()
                    .into(),
                nft_owner: locked_nft.info.current_owner,
                nft_transfer_porgram_hash: NftRoyaltyTransferPuzzleArgs::curry_tree_hash(
                    locked_nft.info.launcher_id,
                    locked_nft.info.royalty_puzzle_hash,
                    locked_nft.info.royalty_basis_points,
                )
                .into(),
                nft_shares: *locked_nft_share,
            });

            removed_shares = checked_add(removed_shares, *locked_nft_share)?;

            // spend locked NFT (inner puzzle is my_p2)
            let nft_p2 = P2DelegatedBySingletonLayer::new(distributor_singleton_struct_hash, 1);
            let nft_inner_puzzle = nft_p2.construct_puzzle(ctx)?;

            let deposit_value = RewardDistributorDepositSlotValue::nft(
                entry_slot.info.value.payout_puzzle_hash,
                *locked_nft_share,
                locked_nft.info.launcher_id,
            );
            let deposit_slot = deposit_slots
                .iter()
                .find(|slot| slot.info.value == deposit_value)
                .cloned()
                .ok_or_else(|| {
                    DriverError::Custom("matching deposit slot not provided for NFT".to_string())
                })?;
            distributor
                .actual_deposit_slot_value(deposit_slot)
                .spend(ctx, distributor.info.inner_puzzle_hash().into())?;

            let hint = ctx.hint(entry_slot.info.value.payout_puzzle_hash)?;
            let delegated_puzzle = ctx.alloc(&clvm_quote!(
                Conditions::new()
                    .create_coin(entry_slot.info.value.payout_puzzle_hash, 1, hint,)
                    .assert_height_relative(0)
            ))?;
            let nft_inner_solution = nft_p2.construct_solution(
                ctx,
                P2DelegatedBySingletonLayerSolution::<NodePtr, NodePtr> {
                    singleton_inner_puzzle_hash: registry_inner_puzzle_hash.into(),
                    delegated_puzzle,
                    delegated_solution: NodePtr::NIL,
                },
            )?;

            let _new_nft =
                locked_nft.spend(ctx, Spend::new(nft_inner_puzzle, nft_inner_solution))?;
        }

        remove_entry_conditions =
            remove_entry_conditions.assert_concurrent_puzzle(entry_slot.coin.puzzle_hash);

        // spend self
        let entry_payout_info = entry_payout(
            removed_shares,
            my_state.round_reward_info.cumulative_payout,
            entry_slot.info.value.initial_cumulative_payout,
            self.precision,
        )?;
        let entry_payout_amount = entry_payout_info.payout_amount;
        let action_solution = ctx.alloc(&RewardDistributorUnstakeActionSolution {
            unlock_puzzle_solution: nfts_unlock_info,
            entry_payout_info,
            entry_slot: entry_slot.info.value,
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        distributor.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        // spend entry slot
        entry_slot.spend(ctx, distributor.info.inner_puzzle_hash().into())?;

        Ok((remove_entry_conditions, entry_payout_amount))
    }

    /// Unstakes `locked_cat` from the entry in `entry_slot`, in the pending spend of
    /// `distributor`, spending its `deposit_slot`. The CAT is sent back to the entry's payout
    /// puzzle hash.
    ///
    /// Returns the conditions that the entry's custody puzzle must output (a `SEND_MESSAGE`
    /// with mode 18 and an `ASSERT_CONCURRENT_PUZZLE` for the entry slot), and the amount paid
    /// out for the removed shares.
    ///
    /// # Errors
    ///
    /// Returns an error if the payout doesn't fit in a `u64` or the spends can't be created, or
    /// with [`DriverError::ArithmeticOverflow`] if the entry's initial cumulative payout is after
    /// the distributor's or the precision is zero.
    pub fn spend_for_locked_cats(
        self,
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        entry_slot: Slot<RewardDistributorEntrySlotValue>,
        locked_cat: Cat,
        deposit_slot: Slot<RewardDistributorDepositSlotValue>,
    ) -> Result<(Conditions, u64), DriverError> {
        // u64 = last payment amount
        let my_state = distributor.pending_spend.latest_state.1;
        let entry_slot = distributor.actual_entry_slot_value(entry_slot);

        // compute messages that the custody puzzle needs to send
        let locked_cat_coin = locked_cat.coin;

        let remove_entry_conditions = Conditions::new()
            .send_message(
                18,
                RewardDistributorReceivedMessagePrefix::unstake_cat(
                    locked_cat_coin.parent_coin_info,
                )
                .into(),
                vec![ctx.alloc(&distributor.coin.puzzle_hash)?],
            )
            .assert_concurrent_puzzle(entry_slot.coin.puzzle_hash);

        let distributor_singleton_struct_hash: Bytes32 =
            SingletonStruct::new(self.launcher_id).tree_hash().into();
        let registry_inner_puzzle_hash = distributor.info.inner_puzzle_hash();

        // spend locked CAT (inner puzzle is my_p2)
        let cat_p2 = P2DelegatedBySingletonLayer::new(distributor_singleton_struct_hash, 1);
        let cat_inner_puzzle = cat_p2.construct_puzzle(ctx)?;

        distributor
            .actual_deposit_slot_value(deposit_slot)
            .spend(ctx, distributor.info.inner_puzzle_hash().into())?;

        let hint = ctx.hint(entry_slot.info.value.payout_puzzle_hash)?;
        let delegated_puzzle = ctx.alloc(&clvm_quote!(
            Conditions::new()
                .create_coin(
                    entry_slot.info.value.payout_puzzle_hash,
                    locked_cat_coin.amount,
                    hint,
                )
                .assert_height_relative(0)
        ))?;
        let cat_inner_solution = cat_p2.construct_solution(
            ctx,
            P2DelegatedBySingletonLayerSolution::<NodePtr, NodePtr> {
                singleton_inner_puzzle_hash: registry_inner_puzzle_hash.into(),
                delegated_puzzle,
                delegated_solution: NodePtr::NIL,
            },
        )?;

        let _new_cats = Cat::spend_all(
            ctx,
            &[CatSpend::new(
                locked_cat,
                Spend::new(cat_inner_puzzle, cat_inner_solution),
            )],
        )?;

        // spend self
        let entry_payout_info = entry_payout(
            locked_cat_coin.amount,
            my_state.round_reward_info.cumulative_payout,
            entry_slot.info.value.initial_cumulative_payout,
            self.precision,
        )?;
        let entry_payout_amount = entry_payout_info.payout_amount;
        let action_solution = ctx.alloc(&RewardDistributorUnstakeActionSolution {
            unlock_puzzle_solution: RewardDistributorCatUnlockingPuzzleSolution {
                cat_parent_id: locked_cat_coin.parent_coin_info,
                cat_amount: locked_cat_coin.amount,
                cat_shares: locked_cat_coin.amount,
                cat_maker_solution_rest: (),
            },
            entry_payout_info,
            entry_slot: entry_slot.info.value,
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        distributor.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        // spend entry slot
        entry_slot.spend(ctx, distributor.info.inner_puzzle_hash().into())?;

        Ok((remove_entry_conditions, entry_payout_amount))
    }
}
