/// The default [`ClearSigningLimits::max_cost`], which is a tenth of the maximum cost of a block.
///
/// Vault clear signing only runs the inner puzzles of the spends it verifies (and of bulletins), so
/// it needs far less than consensus does. Combining 100 CAT coins, the most that Cloud Wallet combines at once, uses
/// about 5 million. Burning all of it takes about 400 milliseconds in a release build on a recent laptop.
/// [`crate::parse_wallet_transaction`] also runs each full puzzle to check the required signatures and
/// the actual outputs, so it uses more of the same budget.
pub const CLEAR_SIGNING_DEFAULT_MAX_COST: u64 = 1_000_000_000;

/// The default [`ClearSigningLimits::max_reveals`], which is ten times the most coins that Cloud Wallet spends at once.
pub const CLEAR_SIGNING_DEFAULT_MAX_REVEALS: usize = 5_000;

/// The default [`ClearSigningLimits::max_reveal_bytes`], which is 2 MiB. Combining 100 CAT coins reveals about 290 KB,
/// and a block can hold less than 1 MB of spends.
///
/// Hashing what's revealed isn't charged to [`ClearSigningLimits::max_cost`], so this limit is what bounds it. Hashing
/// 2 MiB once takes about as long as using up the default cost budget, but parsing can hash a revealed puzzle again
/// for each layer it's wrapped in, so all of it can take a few times as long.
pub const CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES: usize = 2 * 1024 * 1024;

/// Limits on how much work parsing an untrusted transaction for clear signing can do, which are set on the
/// [`Reveals`](crate::Reveals) with [`Reveals::with_limits`](crate::Reveals::with_limits).
///
/// Everything that's revealed comes from whoever built the transaction, so without limits a transaction could make
/// parsing run for as long as it likes, for example by revealing many spends whose puzzles each run up to the cost
/// limit of a block. With them, parsing fails with a specific error instead:
///
/// - [`DriverError::TooManyReveals`](crate::DriverError::TooManyReveals) once more than
///   [`max_reveals`](Self::max_reveals) coin spends and controlled vaults are revealed.
/// - [`DriverError::RevealsTooLarge`](crate::DriverError::RevealsTooLarge) once the revealed coin spends are larger than
///   [`max_reveal_bytes`](Self::max_reveal_bytes). This is checked before they're deserialized.
/// - [`DriverError::CostBudgetExceeded`](crate::DriverError::CostBudgetExceeded) once parsing has used up
///   [`max_cost`](Self::max_cost), or
///   [`DriverError::FailedPuzzleUsedUpCostBudget`](crate::DriverError::FailedPuzzleUsedUpCostBudget) if a puzzle that
///   failed used it up.
///
/// The defaults leave plenty of room for the largest transactions that Cloud Wallet builds. Clawbacks, p2 puzzles,
/// bags and vault nonces aren't counted as reveals, since they don't contain CLVM to run. The work they cause is in
/// proportion to their own size, or charged to [`max_cost`](Self::max_cost) where the transaction can repeat it (such
/// as copying a bag's payments for each child that pays the bag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearSigningLimits {
    /// The total CLVM cost that parsing can use, shared by every puzzle that's run (such as the inner puzzle of a CAT,
    /// an NFT's p2 puzzle and metadata updater, or a bulletin's inner puzzle) and by walking values that can stand for
    /// much larger trees (the delegated spends, and the output of every puzzle). A puzzle that fails uses up whatever
    /// is left, since its cost isn't known.
    ///
    /// Steps that aren't CLVM but that the revealed spends can multiply are charged too, such as parsing each
    /// condition (an `AGG_SIG_*` condition is charged what consensus charges for it, since parsing it checks a BLS
    /// public key), parsing each child coin (which hashes its puzzle, and a clawback's if its memos describe one), revisiting coins that aren't
    /// asserted yet, scanning for push-throughs again, copying a revealed bag's payments for each child that
    /// pays it, and matching requested NFT payments against each revealed owner of the NFT.
    ///
    /// The default is [`CLEAR_SIGNING_DEFAULT_MAX_COST`]. The puzzles that clear signing runs cost no more than they do
    /// on chain, but walking their outputs is charged too, which consensus doesn't do. So a transaction whose outputs
    /// share nodes (and stand for a much larger tree) can exceed any limit, even if it's valid on chain.
    pub max_cost: u64,

    /// The number of coin spends (including settlement payments) and controlled vaults that can be revealed.
    ///
    /// The default is [`CLEAR_SIGNING_DEFAULT_MAX_REVEALS`].
    pub max_reveals: usize,

    /// The total size in bytes of the puzzle reveals and solutions of the coin spends that can be revealed.
    ///
    /// The default is [`CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES`].
    pub max_reveal_bytes: usize,
}

impl ClearSigningLimits {
    /// Creates the limits.
    pub fn new(max_cost: u64, max_reveals: usize, max_reveal_bytes: usize) -> Self {
        Self {
            max_cost,
            max_reveals,
            max_reveal_bytes,
        }
    }
}

impl Default for ClearSigningLimits {
    fn default() -> Self {
        Self::new(
            CLEAR_SIGNING_DEFAULT_MAX_COST,
            CLEAR_SIGNING_DEFAULT_MAX_REVEALS,
            CLEAR_SIGNING_DEFAULT_MAX_REVEAL_BYTES,
        )
    }
}

#[cfg(test)]
mod tests {
    use chia_sdk_types::MAINNET_CONSTANTS;

    use super::*;

    #[test]
    fn test_default_max_cost_is_below_block_cost() {
        assert!(CLEAR_SIGNING_DEFAULT_MAX_COST <= MAINNET_CONSTANTS.max_block_cost_clvm);
    }
}
