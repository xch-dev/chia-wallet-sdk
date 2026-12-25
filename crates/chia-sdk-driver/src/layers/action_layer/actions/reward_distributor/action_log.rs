use chia_protocol::Bytes32;
use chia_sdk_types::puzzles::{
    RewardDistributorCommitmentSlotValue, RewardDistributorDepositSlotValue,
    RewardDistributorEntrySlotValue, RewardDistributorRewardSlotValue,
};

use crate::RewardDistributorState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// An NFT staked in, unstaked from, or refreshed in a reward distributor.
pub struct RewardDistributorNftStakeEntry {
    /// The launcher id of the NFT.
    pub launcher_id: Bytes32,
    /// The shares of the NFT. For a refresh, this is the NFT's new number of shares.
    pub shares: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// The state of a reward distributor before and after an action.
pub struct RewardDistributorStateTransition {
    /// The state before the action.
    pub old_state: RewardDistributorState,
    /// The state after the action.
    pub new_state: RewardDistributorState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorAddEntryAction`](crate::RewardDistributorAddEntryAction) spend did.
pub struct RewardDistributorAddEntryActionLog {
    /// The new entry slot.
    pub created_entry_slot: RewardDistributorEntrySlotValue,
    /// The inner puzzle hash of the manager singleton that approved the action.
    pub manager_singleton_inner_puzzle_hash: Bytes32,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorRemoveEntryAction`](crate::RewardDistributorRemoveEntryAction) spend
/// did.
pub struct RewardDistributorRemoveEntryActionLog {
    /// The removed entry slot.
    pub spent_entry_slot: RewardDistributorEntrySlotValue,
    /// The inner puzzle hash of the manager singleton that approved the action.
    pub manager_singleton_inner_puzzle_hash: Bytes32,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorAddIncentivesAction`](crate::RewardDistributorAddIncentivesAction)
/// spend did.
pub struct RewardDistributorAddIncentivesActionLog {
    /// The amount of incentives added.
    pub amount: u64,
    /// The fee charged on [`amount`](Self::amount), which is `amount * fee_bps / 10_000`.
    pub manager_fee: u64,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorCommitIncentivesAction`](crate::RewardDistributorCommitIncentivesAction)
/// spend did.
pub struct RewardDistributorCommitIncentivesActionLog {
    /// The reward slot that was spent.
    pub spent_reward_slot: RewardDistributorRewardSlotValue,
    /// The new commitment slot, which records who committed the rewards so they can be
    /// withdrawn later.
    ///
    /// It's [`None`] if the clawback puzzle hash isn't 32 bytes, so it can't be represented.
    pub created_commitment_slot: Option<RewardDistributorCommitmentSlotValue>,
    /// The created reward slots.
    ///
    /// If the rewards are for the epoch of the spent slot, this is that slot with the rewards
    /// added. Otherwise, it's the spent slot marked as having a next epoch, a slot for the
    /// committed epoch, and empty slots for the epochs in between.
    pub created_reward_slots: Vec<RewardDistributorRewardSlotValue>,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorInitiatePayoutAction`](crate::RewardDistributorInitiatePayoutAction)
/// spend did.
pub struct RewardDistributorInitiatePayoutActionLog {
    /// The entry slot before the payout.
    pub spent_entry_slot: RewardDistributorEntrySlotValue,
    /// The entry slot after the payout, whose initial cumulative payout is the current one.
    pub created_entry_slot: RewardDistributorEntrySlotValue,
    /// The amount paid to the entry's payout puzzle hash.
    pub entry_payout_amount: u64,
    /// The remainder lost when dividing the payout by the distributor's precision.
    pub payout_rounding_error: u128,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorNewEpochAction`](crate::RewardDistributorNewEpochAction) spend did.
pub struct RewardDistributorNewEpochActionLog {
    /// The reward slot that was spent to get the new epoch's rewards.
    pub spent_reward_slot: RewardDistributorRewardSlotValue,
    /// The recreated reward slot, which only has its counter incremented.
    pub created_reward_slot: RewardDistributorRewardSlotValue,
    /// The total rewards of the new epoch, before the fee. It's 0 if the spent slot isn't for
    /// the new epoch.
    pub epoch_total_rewards: u64,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorSyncAction`](crate::RewardDistributorSyncAction) spend did.
pub struct RewardDistributorSyncActionLog {
    /// The timestamp the distributor was synced to.
    pub update_time: u64,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorWithdrawIncentivesAction`](crate::RewardDistributorWithdrawIncentivesAction)
/// spend did.
pub struct RewardDistributorWithdrawIncentivesActionLog {
    /// The reward slot of the epoch the rewards were committed to, before the withdrawal.
    pub spent_reward_slot: RewardDistributorRewardSlotValue,
    /// The commitment slot that was withdrawn from.
    pub spent_commitment_slot: RewardDistributorCommitmentSlotValue,
    /// The reward slot after the withdrawal, with the withdrawn share of the rewards removed.
    pub created_reward_slot: RewardDistributorRewardSlotValue,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorRefreshAction`](crate::RewardDistributorRefreshAction) spend did.
pub struct RewardDistributorRefreshNftsFromDlActionLog {
    /// The entry slots that were spent, one per refreshed entry.
    ///
    /// A slot that has a negative counter can't be represented, so it's left out here and in
    /// [`created_entry_slots`](Self::created_entry_slots). The NFTs of such an entry are still in the
    /// other fields.
    pub spent_entry_slots: Vec<RewardDistributorEntrySlotValue>,
    /// The recreated entry slots, with updated shares and the current cumulative payout.
    ///
    /// This can include a slot whose spent slot is left out, because its counter was -1 and is now 0.
    pub created_entry_slots: Vec<RewardDistributorEntrySlotValue>,
    /// The deposit slots of the refreshed NFTs, with their old shares.
    #[serde(default)]
    pub spent_deposit_slots: Vec<RewardDistributorDepositSlotValue>,
    /// The recreated deposit slots of the refreshed NFTs, with their new shares.
    #[serde(default)]
    pub created_deposit_slots: Vec<RewardDistributorDepositSlotValue>,
    /// The refreshed NFTs and their new shares.
    #[serde(default)]
    pub nft_entries: Vec<RewardDistributorNftStakeEntry>,
    /// The root hash of the curated `DataLayer` store that lists the NFT shares.
    pub dl_root_hash: Bytes32,
    /// The inner puzzle hash of the `DataLayer` store singleton.
    pub dl_inner_puzzle_hash: Bytes32,
    /// The full puzzle hash of the `DataLayer` store singleton.
    pub dl_full_puzzle_hash: Bytes32,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorStakeAction`](crate::RewardDistributorStakeAction) spend did.
pub struct RewardDistributorStakeActionLog {
    /// The existing entry slot of the custody puzzle hash, or `None` if a new entry was
    /// created.
    pub spent_entry_slot: Option<RewardDistributorEntrySlotValue>,
    /// The entry slot after the stake, with the new shares added.
    ///
    /// It's [`None`] if it can't be represented, because the custody puzzle hash isn't 32 bytes or the
    /// counter is negative.
    pub created_entry_slot: Option<RewardDistributorEntrySlotValue>,
    /// The new deposit slots, one per staked NFT or one for the staked CAT.
    ///
    /// It's empty if the entry's custody puzzle hash isn't 32 bytes.
    #[serde(default)]
    pub created_deposit_slots: Vec<RewardDistributorDepositSlotValue>,
    /// The staked CAT amount, for a [`RewardDistributorType::Cat`](crate::RewardDistributorType::Cat)
    /// distributor.
    pub cat_amount: Option<u64>,
    /// The staked NFTs, for an NFT distributor.
    pub nft_entries: Option<Vec<RewardDistributorNftStakeEntry>>,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
/// What a [`RewardDistributorUnstakeAction`](crate::RewardDistributorUnstakeAction) spend did.
pub struct RewardDistributorUnstakeActionLog {
    /// The entry slot before the unstake.
    pub spent_entry_slot: RewardDistributorEntrySlotValue,
    /// The entry slot after the unstake, with the unstaked shares removed.
    pub created_entry_slot: RewardDistributorEntrySlotValue,
    /// The deposit slots of the unstaked NFTs or CAT.
    #[serde(default)]
    pub spent_deposit_slots: Vec<RewardDistributorDepositSlotValue>,
    /// The unstaked CAT amount, for a [`RewardDistributorType::Cat`](crate::RewardDistributorType::Cat)
    /// distributor.
    pub cat_amount: Option<u64>,
    /// The unstaked NFTs, for an NFT distributor.
    pub nft_entries: Option<Vec<RewardDistributorNftStakeEntry>>,
    /// The distributor state before and after the action.
    pub changes: RewardDistributorStateTransition,
}

/// A reward distributor action that was valid, but whose values can't be represented by the types that
/// the SDK uses.
///
/// For example, the puzzles don't limit the counter of an entry to the range of a [`u64`], and the reserves
/// can be negative until a later action of the same spend adds to them.
///
/// The slots that can be represented are still reported, and so are the rest of the spend and the
/// distributor's state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RewardDistributorUnparsedActionLog {
    /// The puzzle hash of the action.
    pub action_puzzle_hash: Bytes32,
    /// Why the action couldn't be parsed.
    pub error: String,
    /// The reward slots that were spent, except for those that can't be represented.
    pub spent_reward_slots: Vec<RewardDistributorRewardSlotValue>,
    /// The commitment slots that were spent, except for those that can't be represented.
    pub spent_commitment_slots: Vec<RewardDistributorCommitmentSlotValue>,
    /// The entry slots that were spent, except for those that can't be represented.
    pub spent_entry_slots: Vec<RewardDistributorEntrySlotValue>,
    /// The deposit slots that were spent, except for those that can't be represented.
    pub spent_deposit_slots: Vec<RewardDistributorDepositSlotValue>,
    /// The reward slots that were created, except for those that can't be represented.
    pub created_reward_slots: Vec<RewardDistributorRewardSlotValue>,
    /// The commitment slots that were created, except for those that can't be represented.
    pub created_commitment_slots: Vec<RewardDistributorCommitmentSlotValue>,
    /// The entry slots that were created, except for those that can't be represented.
    pub created_entry_slots: Vec<RewardDistributorEntrySlotValue>,
    /// The deposit slots that were created, except for those that can't be represented.
    pub created_deposit_slots: Vec<RewardDistributorDepositSlotValue>,
    /// The distributor state before and after the action, or [`None`] if one of them can't be
    /// represented.
    pub changes: Option<RewardDistributorStateTransition>,
}

impl RewardDistributorUnparsedActionLog {
    /// Creates a log without any slots.
    pub(crate) fn new(
        action_puzzle_hash: Bytes32,
        error: String,
        changes: Option<RewardDistributorStateTransition>,
    ) -> Self {
        Self {
            action_puzzle_hash,
            error,
            spent_reward_slots: vec![],
            spent_commitment_slots: vec![],
            spent_entry_slots: vec![],
            spent_deposit_slots: vec![],
            created_reward_slots: vec![],
            created_commitment_slots: vec![],
            created_entry_slots: vec![],
            created_deposit_slots: vec![],
            changes,
        }
    }

    /// Adds the slots of a log of the same action.
    pub(crate) fn add_slots(&mut self, log: &RewardDistributorActionLog) {
        log.extend_spent_slots(
            &mut self.spent_reward_slots,
            &mut self.spent_commitment_slots,
            &mut self.spent_entry_slots,
            &mut self.spent_deposit_slots,
        );
        log.extend_created_slots(
            &mut self.created_reward_slots,
            &mut self.created_commitment_slots,
            &mut self.created_entry_slots,
            &mut self.created_deposit_slots,
        );
    }
}

/// A parsed action from a reward distributor spend.
///
/// It's serialized with serde as a stable `{"type": "Variant", "payload": {...}}` object.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum RewardDistributorActionLog {
    /// A [`RewardDistributorAddEntryAction`](crate::RewardDistributorAddEntryAction).
    AddEntry(RewardDistributorAddEntryActionLog),
    /// A [`RewardDistributorRemoveEntryAction`](crate::RewardDistributorRemoveEntryAction).
    RemoveEntry(RewardDistributorRemoveEntryActionLog),
    /// A [`RewardDistributorAddIncentivesAction`](crate::RewardDistributorAddIncentivesAction).
    AddIncentives(RewardDistributorAddIncentivesActionLog),
    /// A [`RewardDistributorCommitIncentivesAction`](crate::RewardDistributorCommitIncentivesAction).
    CommitIncentives(RewardDistributorCommitIncentivesActionLog),
    /// A [`RewardDistributorInitiatePayoutAction`](crate::RewardDistributorInitiatePayoutAction).
    InitiatePayout(RewardDistributorInitiatePayoutActionLog),
    /// A [`RewardDistributorNewEpochAction`](crate::RewardDistributorNewEpochAction).
    NewEpoch(RewardDistributorNewEpochActionLog),
    /// A [`RewardDistributorSyncAction`](crate::RewardDistributorSyncAction).
    Sync(RewardDistributorSyncActionLog),
    /// A [`RewardDistributorWithdrawIncentivesAction`](crate::RewardDistributorWithdrawIncentivesAction).
    WithdrawIncentives(RewardDistributorWithdrawIncentivesActionLog),
    /// A [`RewardDistributorRefreshAction`](crate::RewardDistributorRefreshAction).
    RefreshNftsFromDl(RewardDistributorRefreshNftsFromDlActionLog),
    /// A [`RewardDistributorStakeAction`](crate::RewardDistributorStakeAction).
    Stake(RewardDistributorStakeActionLog),
    /// A [`RewardDistributorUnstakeAction`](crate::RewardDistributorUnstakeAction).
    Unstake(RewardDistributorUnstakeActionLog),
    /// A valid action that couldn't be parsed.
    Unparsed(RewardDistributorUnparsedActionLog),
}

impl RewardDistributorActionLog {
    /// Appends the slots spent by this action to the vector for each slot type.
    pub fn extend_spent_slots(
        &self,
        spent_reward_slots: &mut Vec<RewardDistributorRewardSlotValue>,
        spent_commitment_slots: &mut Vec<RewardDistributorCommitmentSlotValue>,
        spent_entry_slots: &mut Vec<RewardDistributorEntrySlotValue>,
        spent_deposit_slots: &mut Vec<RewardDistributorDepositSlotValue>,
    ) {
        match self {
            Self::AddEntry(_) | Self::AddIncentives(_) | Self::Sync(_) => {}
            Self::Unparsed(log) => {
                spent_reward_slots.extend(&log.spent_reward_slots);
                spent_commitment_slots.extend(&log.spent_commitment_slots);
                spent_entry_slots.extend(&log.spent_entry_slots);
                spent_deposit_slots.extend(&log.spent_deposit_slots);
            }
            Self::RemoveEntry(log) => spent_entry_slots.push(log.spent_entry_slot),
            Self::CommitIncentives(log) => spent_reward_slots.push(log.spent_reward_slot),
            Self::InitiatePayout(log) => spent_entry_slots.push(log.spent_entry_slot),
            Self::NewEpoch(log) => spent_reward_slots.push(log.spent_reward_slot),
            Self::WithdrawIncentives(log) => {
                spent_reward_slots.push(log.spent_reward_slot);
                spent_commitment_slots.push(log.spent_commitment_slot);
            }
            Self::RefreshNftsFromDl(log) => {
                spent_entry_slots.extend(log.spent_entry_slots.iter().copied());
                spent_deposit_slots.extend(log.spent_deposit_slots.iter().copied());
            }
            Self::Stake(log) => {
                if let Some(spent_entry_slot) = log.spent_entry_slot {
                    spent_entry_slots.push(spent_entry_slot);
                }
            }
            Self::Unstake(log) => {
                spent_entry_slots.push(log.spent_entry_slot);
                spent_deposit_slots.extend(log.spent_deposit_slots.iter().copied());
            }
        }
    }

    /// Appends the slots created by this action to the vector for each slot type.
    pub fn extend_created_slots(
        &self,
        created_reward_slots: &mut Vec<RewardDistributorRewardSlotValue>,
        created_commitment_slots: &mut Vec<RewardDistributorCommitmentSlotValue>,
        created_entry_slots: &mut Vec<RewardDistributorEntrySlotValue>,
        created_deposit_slots: &mut Vec<RewardDistributorDepositSlotValue>,
    ) {
        match self {
            Self::AddEntry(log) => created_entry_slots.push(log.created_entry_slot),
            Self::RemoveEntry(_) | Self::AddIncentives(_) | Self::Sync(_) => {}
            Self::Unparsed(log) => {
                created_reward_slots.extend(&log.created_reward_slots);
                created_commitment_slots.extend(&log.created_commitment_slots);
                created_entry_slots.extend(&log.created_entry_slots);
                created_deposit_slots.extend(&log.created_deposit_slots);
            }
            Self::CommitIncentives(log) => {
                created_commitment_slots.extend(log.created_commitment_slot);
                created_reward_slots.extend(log.created_reward_slots.iter().copied());
            }
            Self::InitiatePayout(log) => created_entry_slots.push(log.created_entry_slot),
            Self::NewEpoch(log) => created_reward_slots.push(log.created_reward_slot),
            Self::WithdrawIncentives(log) => created_reward_slots.push(log.created_reward_slot),
            Self::RefreshNftsFromDl(log) => {
                created_entry_slots.extend(log.created_entry_slots.iter().copied());
                created_deposit_slots.extend(log.created_deposit_slots.iter().copied());
            }
            Self::Stake(log) => {
                created_entry_slots.extend(log.created_entry_slot);
                created_deposit_slots.extend(log.created_deposit_slots.iter().copied());
            }
            Self::Unstake(log) => created_entry_slots.push(log.created_entry_slot),
        }
    }

    /// Returns the entry slots that this action spent and created again, with the slots that replaced
    /// them.
    pub(crate) fn recreated_entry_slots(
        &self,
    ) -> Vec<(
        RewardDistributorEntrySlotValue,
        RewardDistributorEntrySlotValue,
    )> {
        match self {
            Self::InitiatePayout(log) => vec![(log.spent_entry_slot, log.created_entry_slot)],
            Self::Unstake(log) => vec![(log.spent_entry_slot, log.created_entry_slot)],
            Self::Stake(log) => log
                .spent_entry_slot
                .zip(log.created_entry_slot)
                .into_iter()
                .collect(),
            Self::RefreshNftsFromDl(log) => {
                pair_entry_slots(&log.spent_entry_slots, &log.created_entry_slots)
            }
            Self::Unparsed(log) => {
                pair_entry_slots(&log.spent_entry_slots, &log.created_entry_slots)
            }
            Self::AddEntry(_)
            | Self::RemoveEntry(_)
            | Self::AddIncentives(_)
            | Self::CommitIncentives(_)
            | Self::NewEpoch(_)
            | Self::Sync(_)
            | Self::WithdrawIncentives(_) => vec![],
        }
    }

    /// Returns the deposit slots that this action spent and created again, with the slots that
    /// replaced them.
    pub(crate) fn recreated_deposit_slots(
        &self,
    ) -> Vec<(
        RewardDistributorDepositSlotValue,
        RewardDistributorDepositSlotValue,
    )> {
        let (spent, created) = match self {
            Self::RefreshNftsFromDl(log) => (&log.spent_deposit_slots, &log.created_deposit_slots),
            Self::Unparsed(log) => (&log.spent_deposit_slots, &log.created_deposit_slots),
            Self::AddEntry(_)
            | Self::RemoveEntry(_)
            | Self::AddIncentives(_)
            | Self::CommitIncentives(_)
            | Self::InitiatePayout(_)
            | Self::NewEpoch(_)
            | Self::Sync(_)
            | Self::WithdrawIncentives(_)
            | Self::Stake(_)
            | Self::Unstake(_) => return vec![],
        };

        spent.iter().copied().zip(created.iter().copied()).collect()
    }
}

/// Pairs the entry slots that an action spent with the ones that replaced them.
///
/// If the counter of a created slot is zero, it's new, or the spent slot had a counter of -1. Then the
/// spent slot isn't in the log.
fn pair_entry_slots(
    spent: &[RewardDistributorEntrySlotValue],
    created: &[RewardDistributorEntrySlotValue],
) -> Vec<(
    RewardDistributorEntrySlotValue,
    RewardDistributorEntrySlotValue,
)> {
    let created = created.iter().copied().filter(|slot| slot.counter > 0);
    spent.iter().copied().zip(created).collect()
}
