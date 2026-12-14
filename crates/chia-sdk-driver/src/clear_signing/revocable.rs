use chia_protocol::{Bytes32, Coin};
use chia_puzzles::CAT_PUZZLE_HASH;

use crate::{ClawbackInfo, CustodyInfo, P2SingletonInfo, ParsedAsset, Reveals};

/// Whether the coin is a revocable CAT, which can be spent with either its p2 puzzle or the issuer's hidden puzzle.
/// Both paths can receive the vault's message (which is sent to the coin, not a path) and satisfy an
/// `ASSERT_CONCURRENT_SPEND`, so whichever path is revealed, the other could be spent instead with other conditions,
/// unless [`is_vault_bound_revocable`].
fn is_revocable(asset: &ParsedAsset) -> bool {
    matches!(asset, ParsedAsset::Cat(cat) if cat.info.hidden_puzzle_hash.is_some())
}

/// Whether the coin is a revocable CAT whose other path could be spent instead of the revealed one, with other
/// conditions. Nothing its conditions assert or reserve can be trusted then.
pub(crate) fn is_replaceable_revocable(
    asset: &ParsedAsset,
    clawback: Option<ClawbackInfo>,
    custody: &CustodyInfo,
    p2_puzzle_hashes: &[Bytes32],
) -> bool {
    is_revocable(asset) && !is_vault_bound_revocable(asset, clawback, custody, p2_puzzle_hashes)
}

/// Whether the coin is a revocable CAT whose p2 puzzle and hidden puzzle are both a
/// [`P2Singleton`](crate::P2Singleton) of the vault, and which is spent with one of them directly (not in a clawback).
///
/// The revealed path is a [`P2Singleton`](crate::P2Singleton) of the vault, since [`P2SingletonInfo::launcher_id`] is
/// checked against the vault before the spend is verified, and its puzzle hash is one of the two (or the coin can't be
/// spent). The other path must be a [`P2Singleton`](crate::P2Singleton) of the vault too: the same puzzle hash, or one
/// of the vault's `p2_puzzle_hashes`, which are derived from its launcher id and the revealed nonces.
///
/// Then either path only runs a delegated puzzle whose tree hash the vault sends the coin in a message. Every message
/// the vault sends the coin must match the commitment to the revealed conditions, or the extra delta of a TAIL (which
/// is too short to be a tree hash), so whichever path is spent outputs exactly the revealed conditions. Only the
/// revocation layer's wrapping of `CREATE_COIN` differs between the paths (the p2 puzzle's are wrapped, the hidden
/// puzzle's aren't), so the children can still differ, but the spend can be trusted like any other spend of the vault.
fn is_vault_bound_revocable(
    asset: &ParsedAsset,
    clawback: Option<ClawbackInfo>,
    custody: &CustodyInfo,
    p2_puzzle_hashes: &[Bytes32],
) -> bool {
    let ParsedAsset::Cat(cat) = asset else {
        return false;
    };

    let Some(hidden_puzzle_hash) = cat.info.hidden_puzzle_hash else {
        return false;
    };

    let (
        None,
        CustodyInfo::P2Singleton(P2SingletonInfo {
            p2_puzzle_hash: revealed_puzzle_hash,
            ..
        }),
    ) = (clawback, custody)
    else {
        return false;
    };

    [cat.info.p2_puzzle_hash, hidden_puzzle_hash]
        .iter()
        .all(|puzzle_hash| {
            puzzle_hash == revealed_puzzle_hash || p2_puzzle_hashes.contains(puzzle_hash)
        })
}

/// Whether the CAT coin's parent is revealed and isn't a CAT, so the coin has no CAT lineage to prove, and the CAT
/// puzzle requires every spend of it to run the TAIL. This is the case for the eve coin of an issuance.
///
/// The revealed parent's puzzle hashes to its coin's puzzle hash, and its coin id is the coin's parent coin id, so it's
/// the actual parent. A CAT parent's puzzle hash is a curried CAT puzzle, so a parent whose puzzle isn't curried into
/// the CAT puzzle can't prove the lineage.
pub(crate) fn must_run_tail(reveals: &Reveals, coin: Coin) -> bool {
    reveals
        .coin_spend(coin.parent_coin_info)
        .is_some_and(|parent| {
            parent
                .puzzle
                .as_curried()
                .is_none_or(|curried| curried.mod_hash != CAT_PUZZLE_HASH.into())
        })
}
