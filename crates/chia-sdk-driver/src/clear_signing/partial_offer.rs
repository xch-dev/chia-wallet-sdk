//! Clear signing of CHIP-0052 partial offers.
//!
//! A partial offer coin is locked in a 1-of-2 ([`P2OneOfManyLayer`](crate::P2OneOfManyLayer)) of the partial offer
//! puzzle (the fill path, which anyone can spend) and the maker's puzzle hash (the maker path). Its p2 puzzle hash
//! commits to every term of the offer, so a [`PartialOfferInfo`] revealed with
//! [`Reveals::reveal_partial_offer`](crate::Reveals::reveal_partial_offer) can only match coins with exactly those
//! terms.
//!
//! - **Create.** A coin created with the partial offer's p2 puzzle hash is reported as
//!   [`TransferType::PartialOffer`](crate::TransferType::PartialOffer). Its full puzzle hash must be the one the terms
//!   produce for the offered asset, and its maker must be one of the vault's known p2 puzzle hashes.
//! - **Cancel.** A spend of the coin with the maker path is parsed as the maker's own custody, and reported with
//!   [`VerifiedSpend::partial_offer`](crate::VerifiedSpend::partial_offer). The fill path outputs fixed conditions that
//!   never receive a message, so the vault's message to the coin can only be consumed by the maker path. The spend is
//!   therefore as trusted as the maker's custody on its own.
//! - **Take.** The fill path is never verified, since anyone can spend it. A vault that fills a partial offer only
//!   relies on the payments that it asserts, which are reported like those of any other offer: the requested asset
//!   paid to the maker as an external payment, and the offered asset as a received payment. Nothing else needs to be
//!   revealed, and revealing the fill and the partial offer doesn't change the summary. The offer's required fee is
//!   reserved by the fill path, so the vault leaves it over without reserving it again (`RESERVE_FEE` conditions add
//!   up). The maker path could replace the fill path, so its reserved fee isn't trusted, and the fee shows as
//!   unaccounted XCH in the vault's asset flow.
//!
//! This is kept separate from the rest of clear signing, so that it can be moved onto a recognizer later.

use std::collections::HashSet;

use chia_protocol::{Bytes32, Coin};
use clvmr::{Allocator, NodePtr};

use crate::{
    CostBudget, CustodyInfo, DriverError, InnerSpend, Layer, P2OneOfManyLayer, PartialOfferInfo,
    Puzzle, RevealedP2Puzzle, Reveals, TransferType, VerifiedSpend,
};

use super::inner_spend::{parse_inner_spend_with_budget, spent_leaf};

/// Parses the spend of a coin locked in a revealed partial offer.
///
/// The maker path is parsed as the maker's custody, but only if that custody receives a message from the vault, which
/// the fill path can't consume. Otherwise (for example if the maker's puzzle is a quoted list of conditions), the fill
/// path could be spent instead and satisfy the same `ASSERT_CONCURRENT_SPEND`, so the spend has no custody. The fill
/// path also has no custody, since anyone can spend it. A clawback or partial offer inside the maker path isn't
/// supported, and returns [`DriverError::NestedPartialOffer`].
pub(super) fn parse_partial_offer_spend(
    reveals: &Reveals,
    allocator: &Allocator,
    info: &PartialOfferInfo,
    solution: NodePtr,
    budget: &mut CostBudget,
) -> Result<InnerSpend, DriverError> {
    let solution = P2OneOfManyLayer::parse_solution(allocator, solution)?;
    let leaf = spent_leaf(allocator, &info.merkle_tree(), &solution)?;

    if leaf != info.maker_puzzle_hash {
        return Ok(InnerSpend {
            clawback: None,
            custody: None,
        });
    }

    if matches!(
        reveals.p2_puzzle(info.maker_puzzle_hash.into()),
        Some(RevealedP2Puzzle::Clawback(_) | RevealedP2Puzzle::PartialOffer(_))
    ) {
        return Err(DriverError::NestedPartialOffer);
    }

    let inner_spend = parse_inner_spend_with_budget(
        reveals,
        allocator,
        Puzzle::parse(allocator, solution.puzzle),
        solution.solution,
        budget,
    )?;

    // The fill path can't receive the vault's message, so a maker custody that receives it keeps it. Whether that
    // custody is bound to the message (see `CustodyInfo::is_message_bound`) is checked later, as for any other coin.
    // A maker that doesn't receive a message (such as quoted conditions) has no custody, since the fill path could be
    // spent in its place.
    Ok(InnerSpend {
        clawback: None,
        custody: inner_spend.custody.filter(CustodyInfo::receives_message),
    })
}

/// The revealed partial offer that the coin's p2 puzzle is, if any, which is returned if the coin is spent with the
/// maker path and parsed with custody (see [`parse_partial_offer_spend`]).
///
/// The terms must produce the coin's full puzzle hash, including the offered asset's CAT layers, or
/// [`DriverError::WrongPartialOfferPuzzleHash`] is returned.
pub(super) fn parsed_partial_offer(
    reveals: &Reveals,
    coin: Coin,
    p2_puzzle: Puzzle,
    inner_spend: &InnerSpend,
) -> Result<Option<PartialOfferInfo>, DriverError> {
    let Some(RevealedP2Puzzle::PartialOffer(info)) =
        reveals.p2_puzzle(p2_puzzle.curried_puzzle_hash())
    else {
        return Ok(None);
    };

    if info.puzzle_hash() != coin.puzzle_hash {
        return Err(DriverError::WrongPartialOfferPuzzleHash);
    }

    Ok(inner_spend.custody.is_some().then_some(*info))
}

/// Checks the partial offers created by the verified spends.
///
/// Each must have the full puzzle hash that its terms produce for the offered asset, so that the coin is actually a
/// partial offer of the asset it's reported as, or [`DriverError::WrongPartialOfferPuzzleHash`] is returned. Its maker
/// must also be one of the vault's known p2 puzzle hashes, which is where the requested asset is paid and who can claw
/// it back. Otherwise, [`DriverError::WrongPartialOfferMaker`] is returned, rather than reporting value that leaves the
/// vault as an offer of its own.
pub(super) fn check_created_partial_offers(
    spends: &[VerifiedSpend],
    p2_puzzle_hashes: &HashSet<Bytes32>,
) -> Result<(), DriverError> {
    for child in spends.iter().flat_map(|spend| &spend.children) {
        let TransferType::PartialOffer(info) = &child.transfer_type else {
            continue;
        };

        if info.puzzle_hash() != child.asset.coin().puzzle_hash {
            return Err(DriverError::WrongPartialOfferPuzzleHash);
        }

        if !p2_puzzle_hashes.contains(&info.maker_puzzle_hash) {
            return Err(DriverError::WrongPartialOfferMaker);
        }
    }

    Ok(())
}
