use chia_protocol::Bytes32;
use chia_puzzle_types::singleton::SingletonArgs;
use chia_puzzle_types::{nft::NftRoyaltyTransferPuzzleArgs, singleton::SingletonStruct};
use chia_sdk_types::{
    Conditions, MerkleProof, Mod, announcement_id,
    puzzles::{
        P2DelegatedBySingletonLayerArgs, P2DelegatedBySingletonLayerSolution, RefreshNftInfo,
        RewardDistributorDepositSlotValue, RewardDistributorDlInfo,
        RewardDistributorEntrySlotValue, RewardDistributorRefreshNftsFromDlActionArgs,
        RewardDistributorRefreshNftsFromDlActionSolution, RewardDistributorRefreshNftsTotals,
        RewardDistributorSlotNonce, SlotAndNfts,
    },
};
use clvm_traits::clvm_quote;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use super::{RawEntrySlot, checked_add, entry_payout, recreated_entry_slot};

use crate::{
    DriverError, Layer, Nft, P2DelegatedBySingletonLayer, RewardDistributor,
    RewardDistributorConstants, RewardDistributorCreatedAnnouncementPrefix,
    RewardDistributorNftStakeEntry, RewardDistributorRefreshNftsFromDlActionLog,
    RewardDistributorStateTransition, RewardDistributorType, SingletonAction, Slot, Spend,
    SpendContext, decode_integer,
};

/// The start of a [`RefreshNftInfo`]: the shares delta, new shares, parent id and launcher id. The rest
/// isn't decoded, since the puzzle accepts inclusion proofs with extra bits in the path.
type RefreshedNft = (NodePtr, (u64, (NodePtr, (Bytes32, NodePtr))));

/// A [`SlotAndNfts`]: the entry slot, payout info, total shares delta and NFTs.
type RefreshedSlot = (NodePtr, (NodePtr, (NodePtr, Vec<RefreshedNft>)));

/// The reward distributor action that updates the shares of staked NFTs from the curated
/// `DataLayer` store, in a refreshable [`RewardDistributorType::CuratedNft`] distributor.
///
/// For each refreshed entry, it pays out the rewards earned so far, applies the share changes
/// of its NFTs, and recreates the entry slot and the NFTs' deposit slots. The NFTs are spent and
/// recreated at the same locked puzzle hash.
///
/// [`ToTreeHash::tree_hash`] returns all zeros if the distributor isn't a refreshable curated
/// NFT distributor, since the action isn't available.
///
/// Use [`SingletonAction::from_constants`] to create it from a distributor's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RewardDistributorRefreshAction {
    /// The launcher id of the reward distributor.
    pub launcher_id: Bytes32,
    /// See [`RewardDistributorConstants::max_seconds_offset`](crate::RewardDistributorConstants::max_seconds_offset).
    pub max_second_offset: u64,
    /// The type of the distributor, which must be a refreshable
    /// [`RewardDistributorType::CuratedNft`].
    pub distributor_type: RewardDistributorType,
    /// See [`RewardDistributorConstants::precision`](crate::RewardDistributorConstants::precision).
    pub precision: u64,
}

impl ToTreeHash for RewardDistributorRefreshAction {
    fn tree_hash(&self) -> TreeHash {
        if let Ok(args) = Self::new_args(
            self.launcher_id,
            self.max_second_offset,
            self.distributor_type,
            self.precision,
        ) {
            args.curry_tree_hash()
        } else {
            TreeHash::new([0; 32])
        }
    }
}

impl SingletonAction<RewardDistributor> for RewardDistributorRefreshAction {
    fn from_constants(constants: &RewardDistributorConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            max_second_offset: constants.max_seconds_offset,
            distributor_type: constants.reward_distributor_type,
            precision: constants.precision,
        }
    }
}

impl RewardDistributorRefreshAction {
    /// Creates the curried arguments of the action puzzle.
    ///
    /// # Errors
    ///
    /// Returns an error unless `distributor_type` is a refreshable
    /// [`RewardDistributorType::CuratedNft`].
    pub fn new_args(
        launcher_id: Bytes32,
        max_second_offset: u64,
        distributor_type: RewardDistributorType,
        precision: u64,
    ) -> Result<RewardDistributorRefreshNftsFromDlActionArgs, DriverError> {
        match distributor_type {
            RewardDistributorType::CuratedNft {
                store_launcher_id,
                refreshable,
            } => {
                if !refreshable {
                    return Err(DriverError::Custom(
                        "Refresh action is only available in *refreshable* curated NFT mode"
                            .to_string(),
                    ));
                }

                Ok(RewardDistributorRefreshNftsFromDlActionArgs::new(
                    store_launcher_id,
                    Self::my_p2_puzzle_hash(launcher_id),
                    Slot::<()>::first_curry_hash(
                        launcher_id,
                        RewardDistributorSlotNonce::DEPOSIT.to_u64(),
                    )
                    .into(),
                    Slot::<()>::first_curry_hash(
                        launcher_id,
                        RewardDistributorSlotNonce::ENTRY.to_u64(),
                    )
                    .into(),
                    max_second_offset,
                    precision,
                ))
            }
            _ => Err(DriverError::Custom(
                "Refresh action is only available in curated NFT mode".to_string(),
            )),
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

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let args = Self::new_args(
            self.launcher_id,
            self.max_second_offset,
            self.distributor_type,
            self.precision,
        )?;

        ctx.curry(args)
    }

    #[allow(clippy::cast_sign_loss)]
    /// Parses an action solution into a [`RewardDistributorRefreshNftsFromDlActionLog`].
    ///
    /// `changes` is the distributor state before and after the action, and `store_launcher_id`
    /// is the launcher id of the curated `DataLayer` store.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed, a share count is out of range, or a slot
    /// counter overflows.
    pub fn get_log(
        ctx: &mut SpendContext,
        solution: NodePtr,
        changes: RewardDistributorStateTransition,
        store_launcher_id: Bytes32,
    ) -> Result<RewardDistributorRefreshNftsFromDlActionLog, DriverError> {
        let (dl_root_hash, (dl_info, (_totals, slots_and_nfts))) = ctx.extract::<(
            Bytes32,
            (RewardDistributorDlInfo, (NodePtr, Vec<RefreshedSlot>)),
        )>(solution)?;

        let mut spent_entry_slots = Vec::new();
        let mut created_entry_slots = Vec::new();
        let mut spent_deposit_slots = Vec::new();
        let mut created_deposit_slots = Vec::new();
        let mut nft_entries = Vec::new();

        for (slot, (_payout_info, (total_shares_delta, nfts))) in slots_and_nfts {
            let (counter, (custody, (_, old_shares))) = ctx.extract::<RawEntrySlot>(slot)?;
            let shares_delta = decode_integer::<i128>(ctx, total_shares_delta)?;
            let shares = i128::from(old_shares)
                .checked_add(shares_delta)
                .ok_or(DriverError::ArithmeticOverflow)?;

            // The other entries are still reported if the slot of one can't be represented
            if let Ok(slot) = ctx.extract::<RewardDistributorEntrySlotValue>(slot) {
                checked_add(slot.counter, 1)?;
                spent_entry_slots.push(slot);
            }
            created_entry_slots.extend(recreated_entry_slot(
                ctx,
                counter,
                custody,
                changes.old_state.round_reward_info.cumulative_payout,
                u64::try_from(shares)?,
            ));

            for (shares_delta, (new_shares, (_parent_id, (launcher_id, _)))) in nfts {
                let old_shares = i128::from(new_shares)
                    .checked_sub(decode_integer::<i128>(ctx, shares_delta)?)
                    .ok_or(DriverError::ArithmeticOverflow)?;
                spent_deposit_slots.push(RewardDistributorDepositSlotValue::nft(
                    custody,
                    u64::try_from(old_shares)?,
                    launcher_id,
                ));
                created_deposit_slots.push(RewardDistributorDepositSlotValue::nft(
                    custody,
                    new_shares,
                    launcher_id,
                ));
                nft_entries.push(RewardDistributorNftStakeEntry {
                    launcher_id,
                    shares: new_shares,
                });
            }
        }

        Ok(RewardDistributorRefreshNftsFromDlActionLog {
            spent_entry_slots,
            created_entry_slots,
            spent_deposit_slots,
            created_deposit_slots,
            nft_entries,
            dl_root_hash,
            dl_inner_puzzle_hash: dl_info.dl_inner_puzzle_hash,
            dl_full_puzzle_hash: SingletonArgs::curry_tree_hash(
                store_launcher_id,
                dl_info.dl_inner_puzzle_hash.into(),
            )
            .into(),
            changes,
        })
    }

    /// Refreshes the entries in `slots`, in the pending spend of `distributor`.
    ///
    /// `nfts[i]`, `nft_shares_delta[i]`, `nft_new_shares[i]`, and `nft_inclusion_proofs[i]`
    /// describe the NFTs of `slots[i]`: the locked NFTs, the change in their shares, their new
    /// shares, and their merkle proofs in the store. `deposit_slots` must contain the current
    /// deposit slot of each NFT, in any order. The `dl_*` arguments describe the store's current
    /// root hash and puzzle.
    ///
    /// Returns the conditions that assert the distributor's refresh announcement for each NFT,
    /// and the recreated NFTs.
    ///
    /// # Errors
    ///
    /// Returns an error if `nfts`, `nft_shares_delta`, `nft_new_shares`, or
    /// `nft_inclusion_proofs` doesn't have an entry for each slot, or an entry of the latter three
    /// doesn't have an item for each NFT; if a deposit slot is missing; if a share count or payout
    /// is out of range; or if the spends can't be created.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::cast_sign_loss)]
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        distributor: &mut RewardDistributor,
        slots: Vec<Slot<RewardDistributorEntrySlotValue>>,
        nfts: &[&[Nft]],
        nft_shares_delta: &[&[i64]],
        nft_new_shares: &[&[u64]],
        nft_inclusion_proofs: &[&[MerkleProof]],
        deposit_slots: &[Slot<RewardDistributorDepositSlotValue>],
        dl_root_hash: Bytes32,
        dl_metadata_rest_hash: Option<Bytes32>,
        dl_metadata_updater_hash_hash: Bytes32,
        dl_inner_puzzle_hash: Bytes32,
    ) -> Result<(Conditions, Vec<Nft>), DriverError> {
        DriverError::check_length("nfts", slots.len(), nfts.len())?;
        DriverError::check_length("nft_shares_delta", slots.len(), nft_shares_delta.len())?;
        DriverError::check_length("nft_new_shares", slots.len(), nft_new_shares.len())?;
        DriverError::check_length(
            "nft_inclusion_proofs",
            slots.len(),
            nft_inclusion_proofs.len(),
        )?;
        for (((nfts, shares_delta), new_shares), inclusion_proofs) in nfts
            .iter()
            .zip(nft_shares_delta)
            .zip(nft_new_shares)
            .zip(nft_inclusion_proofs)
        {
            DriverError::check_length("nft_shares_delta entry", nfts.len(), shares_delta.len())?;
            DriverError::check_length("nft_new_shares entry", nfts.len(), new_shares.len())?;
            DriverError::check_length(
                "nft_inclusion_proofs entry",
                nfts.len(),
                inclusion_proofs.len(),
            )?;
        }

        // spend existing slots, build security conds, compute NFT children
        let mut security_conditions = Conditions::new();
        let mut slots_and_nfts = Vec::<SlotAndNfts>::new();
        let mut created_nfts = Vec::<Nft>::new();

        let my_inner_puzzle_hash: Bytes32 = distributor.info.inner_puzzle_hash().into();
        let my_p2_puzzle_hash = Self::my_p2_puzzle_hash(self.launcher_id);
        let my_singleton_struct_hash = SingletonStruct::new(self.launcher_id).tree_hash().into();

        for (i, slot) in slots.into_iter().enumerate() {
            let slot = distributor.actual_entry_slot_value(slot);
            let mut nft_infos = Vec::<RefreshNftInfo>::new();
            for (j, nft) in nfts[i].iter().enumerate() {
                // add NFT data to solution
                nft_infos.push(RefreshNftInfo {
                    nft_shares_delta: nft_shares_delta[i][j],
                    new_nft_shares: nft_new_shares[i][j],
                    nft_parent_id: nft.coin.parent_coin_info,
                    nft_launcher_id: nft.info.launcher_id,
                    nft_metadata_hash: nft.info.metadata.tree_hash().into(),
                    nft_metadata_updater_hash_hash: nft
                        .info
                        .metadata_updater_puzzle_hash
                        .tree_hash()
                        .into(),
                    nft_transfer_porgram_hash: NftRoyaltyTransferPuzzleArgs::curry_tree_hash(
                        nft.info.launcher_id,
                        nft.info.royalty_puzzle_hash,
                        nft.info.royalty_basis_points,
                    )
                    .into(),
                    nft_owner: nft.info.current_owner,
                    nft_inclusion_proof: nft_inclusion_proofs[i][j].clone(),
                });

                // spend NFT (inner puzzle is my_p2 both before and after refresh)
                let nft_p2 = P2DelegatedBySingletonLayer::new(my_singleton_struct_hash, 1);
                let nft_inner_puzzle = nft_p2.construct_puzzle(ctx)?;
                let old_nft_shares = u64::try_from(
                    i128::from(nft_new_shares[i][j]) - i128::from(nft_shares_delta[i][j]),
                )?;
                let deposit_value = RewardDistributorDepositSlotValue::nft(
                    slot.info.value.payout_puzzle_hash,
                    old_nft_shares,
                    nft.info.launcher_id,
                );
                let deposit_slot = deposit_slots
                    .iter()
                    .find(|s| s.info.value == deposit_value)
                    .cloned()
                    .ok_or_else(|| {
                        DriverError::Custom(
                            "matching deposit slot not provided for refresh".to_string(),
                        )
                    })?;
                distributor
                    .actual_deposit_slot_value(deposit_slot)
                    .spend(ctx, my_inner_puzzle_hash)?;

                let hint = ctx.hint(
                    (slot.info.value.payout_puzzle_hash, my_p2_puzzle_hash)
                        .tree_hash()
                        .into(),
                )?;
                let delegated_puzzle = ctx.alloc(&clvm_quote!(Conditions::new().create_coin(
                    my_p2_puzzle_hash,
                    1,
                    hint,
                )))?;
                let nft_inner_solution = nft_p2.construct_solution(
                    ctx,
                    P2DelegatedBySingletonLayerSolution::<NodePtr, NodePtr> {
                        singleton_inner_puzzle_hash: my_inner_puzzle_hash,
                        delegated_puzzle,
                        delegated_solution: NodePtr::NIL,
                    },
                )?;

                created_nfts
                    .push(nft.spend(ctx, Spend::new(nft_inner_puzzle, nft_inner_solution))?);

                // compute security condition for this NFT
                security_conditions =
                    security_conditions.assert_puzzle_announcement(announcement_id(
                        distributor.coin.puzzle_hash,
                        RewardDistributorCreatedAnnouncementPrefix::refresh(nft.info.launcher_id),
                    ));
            }

            let entry_payout_info = entry_payout(
                slot.info.value.shares,
                distributor
                    .pending_spend
                    .latest_state
                    .1
                    .round_reward_info
                    .cumulative_payout,
                slot.info.value.initial_cumulative_payout,
                self.precision,
            )?;
            slots_and_nfts.push(SlotAndNfts {
                existing_slot_value: slot.info.value,
                entry_payout_info,
                nfts_total_shares_delta: nft_infos.iter().try_fold(0i64, |total, e| {
                    total
                        .checked_add(e.nft_shares_delta)
                        .ok_or(DriverError::ArithmeticOverflow)
                })?,
                nfts: nft_infos,
            });
            slot.spend(ctx, my_inner_puzzle_hash)?;
        }

        // spend self
        let action_solution = ctx.alloc(&RewardDistributorRefreshNftsFromDlActionSolution {
            dl_root_hash,
            dl_info: RewardDistributorDlInfo {
                dl_metadata_rest_hash,
                dl_metadata_updater_hash_hash,
                dl_inner_puzzle_hash,
            },
            totals: RewardDistributorRefreshNftsTotals {
                total_entry_payout_amount: slots_and_nfts.iter().try_fold(0, |total, e| {
                    checked_add(total, e.entry_payout_info.payout_amount)
                })?,
                total_shares_delta: slots_and_nfts.iter().try_fold(0i128, |total, e| {
                    total
                        .checked_add(i128::from(e.nfts_total_shares_delta))
                        .ok_or(DriverError::ArithmeticOverflow)
                })?,
                total_payout_rounding_error: slots_and_nfts.iter().try_fold(
                    0u128,
                    |total, e| {
                        total
                            .checked_add(e.entry_payout_info.payout_rounding_error)
                            .ok_or(DriverError::ArithmeticOverflow)
                    },
                )?,
            },
            slots_and_nfts,
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        distributor.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        Ok((security_conditions, created_nfts))
    }
}

#[cfg(test)]
mod tests {
    use chia_sdk_types::puzzles::{
        RewardDistributorDlInfo, RewardDistributorEntryPayoutInfo,
        RewardDistributorRefreshNftsFromDlActionSolution, RewardDistributorRefreshNftsTotals,
    };

    use super::*;
    use crate::{
        RewardDistributorState, RewardDistributorStateTransition, RoundRewardInfo, RoundTimeInfo,
    };

    fn id(byte: u8) -> Bytes32 {
        Bytes32::new([byte; 32])
    }

    fn nft(launcher_id: Bytes32, shares_delta: i64, new_shares: u64) -> RefreshNftInfo {
        RefreshNftInfo {
            nft_shares_delta: shares_delta,
            new_nft_shares: new_shares,
            nft_parent_id: Bytes32::default(),
            nft_launcher_id: launcher_id,
            nft_metadata_hash: Bytes32::default(),
            nft_metadata_updater_hash_hash: Bytes32::default(),
            nft_transfer_porgram_hash: Bytes32::default(),
            nft_owner: None,
            nft_inclusion_proof: MerkleProof::new(0, vec![]),
        }
    }

    fn slot(shares: u64, shares_delta: i64, nfts: Vec<RefreshNftInfo>) -> SlotAndNfts {
        SlotAndNfts {
            existing_slot_value: RewardDistributorEntrySlotValue {
                counter: 0,
                payout_puzzle_hash: Bytes32::default(),
                initial_cumulative_payout: 0,
                shares,
            },
            entry_payout_info: RewardDistributorEntryPayoutInfo {
                payout_amount: 0,
                payout_rounding_error: 0,
            },
            nfts_total_shares_delta: shares_delta,
            nfts,
        }
    }

    #[test]
    fn refresh_log_maps_each_nft_to_its_new_shares_across_slot_groups() {
        let first = id(1);
        let second = id(2);
        let third = id(3);
        let mut ctx = SpendContext::new();
        let solution = ctx
            .alloc(&RewardDistributorRefreshNftsFromDlActionSolution {
                dl_root_hash: id(4),
                dl_info: RewardDistributorDlInfo {
                    dl_metadata_rest_hash: None,
                    dl_metadata_updater_hash_hash: id(5),
                    dl_inner_puzzle_hash: id(6),
                },
                totals: RewardDistributorRefreshNftsTotals {
                    total_entry_payout_amount: 0,
                    total_shares_delta: 1,
                    total_payout_rounding_error: 0,
                },
                slots_and_nfts: vec![
                    slot(12, -2, vec![nft(first, -4, 0), nft(second, 2, 2)]),
                    slot(7, 3, vec![nft(third, 3, 10)]),
                ],
            })
            .unwrap();
        let state = RewardDistributorState {
            total_reserves: 0,
            active_shares: 19,
            round_reward_info: RoundRewardInfo {
                cumulative_payout: 100,
                remaining_rewards: 0,
            },
            round_time_info: RoundTimeInfo {
                last_update: 0,
                epoch_end: 0,
            },
        };

        let log = RewardDistributorRefreshAction::get_log(
            &mut ctx,
            solution,
            RewardDistributorStateTransition {
                old_state: state,
                new_state: RewardDistributorState {
                    active_shares: 20,
                    ..state
                },
            },
            id(9),
        )
        .unwrap();

        assert_eq!(
            log.nft_entries,
            vec![
                RewardDistributorNftStakeEntry {
                    launcher_id: first,
                    shares: 0,
                },
                RewardDistributorNftStakeEntry {
                    launcher_id: second,
                    shares: 2,
                },
                RewardDistributorNftStakeEntry {
                    launcher_id: third,
                    shares: 10,
                },
            ]
        );
    }
}
