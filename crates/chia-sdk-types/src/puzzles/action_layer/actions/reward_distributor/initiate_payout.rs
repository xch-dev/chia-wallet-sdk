use std::borrow::Cow;

use chia_protocol::Bytes32;
use clvm_traits::{FromClvm, ToClvm};
use clvm_utils::TreeHash;
use hex_literal::hex;
use num_bigint::BigInt;

use crate::Mod;

/// Serialized reward distributor initiate payout action that anyone can trigger.
///
/// Pays an entry its pending reward from the reserve, if it is at least the payout
/// threshold. The entry slot is re-created with the current cumulative payout, and the
/// payout's rounding error goes back to the remaining rewards. The action announces `"p"`
/// followed by the tree hash of `(payout_puzzle_hash . payout_amount)`.
pub const REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE: [u8; 751] = hex!(
    // Rue
    "
    ff02ffff01ff02ffff03ffff22ffff22ffff22ffff09ffff12ffff11ff8204ef
    ff8207ff80ff8205ff80ffff10ffff12ff81bfff1780ff8202ff8080ffff15ff
    8202ffffff0181ff8080ffff15ff17ff8202ff8080ffff20ffff15ff0bff81bf
    808080ffff01ff04ffff04ff4fffff04ffff11ff81afff81bf80ffff04ff8201
    6fffff04ffff04ff8204efffff10ff8206efff8202ff8080ff8203ef80808080
    ffff04ffff04ffff0142ffff04ffff0112ffff04ff80ffff04ffff02ff04ffff
    04ff0affff04ff05ffff04ffff0bffff0101ffff02ff0effff04ffff04ff5fff
    82017f80ffff04ff8207ffff8205ff80808080ff8080808080ff8080808080ff
    ff04ffff04ffff0133ffff04ffff02ff04ffff04ff0affff04ff05ffff04ffff
    0bffff0101ffff02ff0effff04ffff04ffff10ff5fffff010180ff82017f80ff
    ff04ff8204efff8205ff80808080ff8080808080ffff04ff80ffff04ffff04ff
    82017fff8080ff8080808080ffff04ffff04ffff013effff04ffff0effff0170
    ffff0bffff0102ffff0bffff0101ff82017f80ffff0bffff0101ff81bf808080
    ff808080ffff04ffff04ffff0181d6ffff04ffff0133ffff04ff82017fffff04
    ff81bfffff04ffff04ff82017fff8080ff808080808080ff808080808080ffff
    01ff088080ff0180ffff04ffff04ffff01ff0bffff0102ffff0bffff01820102
    80ffff0bffff0102ffff0bffff0102ffff0bffff0182010180ff0580ffff0bff
    ff0102ffff02ff02ffff04ff02ff078080ffff0bffff010180808080ffff04ff
    ff01ff02ffff03ff03ffff01ff0bffff0102ffff0bffff0182010480ffff0bff
    ff0102ffff0bffff0102ffff0bffff0182010180ff0580ffff0bffff0102ffff
    02ff02ffff04ff02ff078080ffff0bffff010180808080ffff01ff0bffff0182
    01018080ff0180ffff01ff0bffff0102ffff0bffff0101ff0480ffff0bffff01
    02ffff0bffff0101ff0680ffff0bffff0102ffff0bffff0101ff0580ffff0bff
    ff0101ff07808080808080ff018080
    "
);

/// Tree hash of [`REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE`].
pub const REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE_HASH: TreeHash =
    TreeHash::new(hex!(
        "
    3ac00fa8db24e15d425af0624502a9ff7c588eeb2726bd5d7f83b39897484b66
    "
    ));

/// Serialized reward distributor initiate payout action that requires the entry's
/// approval.
///
/// Same as [`REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE`], but the entry's
/// payout puzzle hash must also send a puzzle-to-puzzle message of `"p"` followed by the
/// tree hash of `(payout_amount . payout_rounding_error)`.
pub const REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITH_APPROVAL_PUZZLE: [u8; 824] = hex!(
    // Rue
    "
    ff02ffff01ff02ffff03ffff22ffff22ffff22ffff09ffff12ffff11ff8204ef
    ff8207ff80ff8205ff80ffff10ffff12ff81bfff1780ff8202ff8080ffff15ff
    8202ffffff0181ff8080ffff15ff17ff8202ff8080ffff20ffff15ff0bff81bf
    808080ffff01ff04ffff04ff4fffff04ffff11ff81afff81bf80ffff04ff8201
    6fffff04ffff04ff8204efffff10ff8206efff8202ff8080ff8203ef80808080
    ffff04ffff04ffff0142ffff04ffff0112ffff04ff80ffff04ffff02ff04ffff
    04ff0affff04ff05ffff04ffff0bffff0101ffff02ff0effff04ffff04ff5fff
    82017f80ffff04ff8207ffff8205ff80808080ff8080808080ff8080808080ff
    ff04ffff04ffff0133ffff04ffff02ff04ffff04ff0affff04ff05ffff04ffff
    0bffff0101ffff02ff0effff04ffff04ffff10ff5fffff010180ff82017f80ff
    ff04ff8204efff8205ff80808080ff8080808080ffff04ff80ffff04ffff04ff
    82017fff8080ff8080808080ffff04ffff04ffff013effff04ffff0effff0170
    ffff0bffff0102ffff0bffff0101ff82017f80ffff0bffff0101ff81bf808080
    ff808080ffff04ffff04ffff0181d6ffff04ffff0133ffff04ff82017fffff04
    ff81bfffff04ffff04ff82017fff8080ff808080808080ffff04ffff04ffff01
    43ffff04ffff0112ffff04ffff0effff0170ffff0bffff0102ffff0bffff0101
    ff81bf80ffff0bffff0101ff8202ff808080ffff04ff82017fff8080808080ff
    80808080808080ffff01ff088080ff0180ffff04ffff04ffff01ff0bffff0102
    ffff0bffff0182010280ffff0bffff0102ffff0bffff0102ffff0bffff018201
    0180ff0580ffff0bffff0102ffff02ff02ffff04ff02ff078080ffff0bffff01
    0180808080ffff04ffff01ff02ffff03ff03ffff01ff0bffff0102ffff0bffff
    0182010480ffff0bffff0102ffff0bffff0102ffff0bffff0182010180ff0580
    ffff0bffff0102ffff02ff02ffff04ff02ff078080ffff0bffff010180808080
    ffff01ff0bffff018201018080ff0180ffff01ff0bffff0102ffff0bffff0101
    ff0480ffff0bffff0102ffff0bffff0101ff0680ffff0bffff0102ffff0bffff
    0101ff0580ffff0bffff0101ff07808080808080ff018080
    "
);

/// Tree hash of [`REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITH_APPROVAL_PUZZLE`].
pub const REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITH_APPROVAL_PUZZLE_HASH: TreeHash =
    TreeHash::new(hex!(
        "
        af5655ab9e43acce002073b7efc9a9a4ce6a5c3aabd215d594d9ec999d6c0492
        "
    ));

/// Curried arguments of [`REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE`].
/// The solution is [`RewardDistributorInitiatePayoutActionSolution`].
#[derive(ToClvm, FromClvm, Debug, Clone, Copy, PartialEq, Eq)]
#[clvm(curry)]
pub struct RewardDistributorInitiatePayoutWithoutApprovalActionArgs {
    /// Hash of the slot puzzle after its first curry for entry slots
    /// ([`RewardDistributorSlotNonce::ENTRY`](crate::puzzles::RewardDistributorSlotNonce::ENTRY)).
    pub entry_slot_1st_curry_hash: Bytes32,
    /// Minimum payout amount, which keeps entries from being spammed with tiny payouts.
    pub payout_threshold: u64,
    /// Fixed-point precision of the distributor's cumulative payout and remaining rewards.
    pub precision: u64,
}

impl Mod for RewardDistributorInitiatePayoutWithoutApprovalActionArgs {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE)
    }

    fn mod_hash() -> TreeHash {
        REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITHOUT_APPROVAL_PUZZLE_HASH
    }
}

/// Curried arguments of [`REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITH_APPROVAL_PUZZLE`].
/// The solution is [`RewardDistributorInitiatePayoutActionSolution`].
#[derive(ToClvm, FromClvm, Debug, Clone, Copy, PartialEq, Eq)]
#[clvm(curry)]
pub struct RewardDistributorInitiatePayoutWithApprovalActionArgs {
    /// Hash of the slot puzzle after its first curry for entry slots
    /// ([`RewardDistributorSlotNonce::ENTRY`](crate::puzzles::RewardDistributorSlotNonce::ENTRY)).
    pub entry_slot_1st_curry_hash: Bytes32,
    /// Minimum payout amount.
    pub payout_threshold: u64,
    /// Fixed-point precision of the distributor's cumulative payout and remaining rewards.
    pub precision: u64,
}

impl Mod for RewardDistributorInitiatePayoutWithApprovalActionArgs {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITH_APPROVAL_PUZZLE)
    }

    fn mod_hash() -> TreeHash {
        REWARD_DISTRIBUTOR_INITIATE_PAYOUT_WITH_APPROVAL_PUZZLE_HASH
    }
}

/// Solution to both initiate payout actions. The `entry_*` fields are the current value
/// of the entry's slot.
#[derive(FromClvm, ToClvm, Debug, Clone, PartialEq, Eq)]
#[clvm(list)]
pub struct RewardDistributorInitiatePayoutActionSolution {
    /// Counter of the entry's slot.
    pub slot_counter: BigInt,
    /// Amount paid: `shares * (cumulative_payout - initial_cumulative_payout) / precision`.
    pub entry_payout_amount: u64,
    /// Puzzle hash that receives the payout.
    pub entry_payout_puzzle_hash: Bytes32,
    /// Remainder of the division by the precision, which must be less than the precision.
    pub payout_rounding_error: u128,
    /// Shares of the entry.
    pub entry_shares: u64,
    /// Cumulative payout recorded in the entry's slot.
    #[clvm(rest)]
    pub entry_initial_cumulative_payout: u128,
}
