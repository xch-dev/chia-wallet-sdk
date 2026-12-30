pub(super) mod launch;
mod options;
pub use options::OptionBacking;

use std::collections::{HashMap, HashSet};

use chia_bls::PublicKey;
use chia_protocol::{Bytes, Bytes32, CoinSpend};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_signer::{AggSigConstants, RequiredBlsSignature, SignerError};
use chia_sdk_types::{Condition, conditions::AggSigKind, tree_hash_ptr};
use clvm_traits::{FromClvm, match_quote};
use clvm_utils::ToTreeHash;
use clvmr::NodePtr;
use indexmap::IndexMap;

use super::{
    delegated_spend::parse_conditions,
    requested_payments::match_requested_payments,
    revocable::is_revocable,
    vault_transaction::{asset_from_parsed, finish_flows, typed_asset_flow_mut as asset_flow_mut},
};
use crate::{
    AssertedNotarizedPayment, AssertedPayment, AssetFlow, Cat, ClawbackInfo, DriverError, Layer,
    Nft, P2DelegatedConditionsLayer, P2OneOfManyLayer, ParsedAsset, ParsedChild, RevealedCoinSpend,
    RevealedP2Puzzle, Reveals, SingletonInfo, SpendContext, StandardLayer, TradeContext,
    TransferType, parse_children, split_asserted_payments,
};

#[cfg(feature = "chip-0052")]
use crate::{PartialOffer, PartialOfferAsset, PartialOfferInfo};

/// The signed DID that created and approved this NFT's launcher. The NFT child's
/// current owner is an assignment. Its p2 puzzle determines custody independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DidNftMint {
    /// Launcher ID of the issuing DID.
    pub did_launcher_id: Bytes32,
    /// Consumed launcher ID of the new NFT.
    pub nft_launcher_id: Bytes32,
}

/// An ordinary wallet's view of the exact spends supplied to [`parse_wallet_transaction`].
///
/// Only the committed spends contribute to assertions, change, reserved fee and flows. Never
/// present these as a complete account if a wallet signature is unsupported. Previews (including
/// actual settlement spends) overlap asserted payments and must not be added to them.
#[derive(Debug, Clone, Default)]
pub struct WalletTransaction {
    /// Fixed spends, in input order, conditional on the transaction using all the wallet signatures.
    pub committed_spends: Vec<WalletSpend>,
    /// Recognized but replaceable spends, including those signed by other wallets.
    pub preview_spends: Vec<WalletSpend>,
    /// Unknown or unsupported spends. Shared custody can also have a preview.
    pub unsupported_coin_ids: Vec<Bytes32>,
    /// Subset of unsupported spends requesting a wallet BLS signature. Their value and any
    /// other authority granted are unknown and excluded from the totals. **Block signing**
    /// whenever this list is nonempty.
    pub unsupported_signing_coin_ids: Vec<Bytes32>,
    /// Unsigned singleton launchers spent under an exact solution commitment. Exclude these
    /// alongside committed input IDs when selecting final outputs from the direct children.
    pub did_launcher_ids: Vec<Bytes32>,
    /// Verified issuer links. Exclude these NFT launchers from final outputs as well.
    pub did_nft_mints: Vec<DidNftMint>,
    /// Checked backing for minted, spent or requested options. Only minted
    /// entries have a consumed launcher to exclude from final outputs.
    pub option_backings: Vec<OptionBacking>,
    /// Final direct outputs at trusted wallet destinations. Excludes clawbacks and outputs
    /// spent again in the supplied bundle. A self-payment is indistinguishable from change.
    pub change_coin_ids: Vec<Bytes32>,
    /// Committed puzzle announcement assertions without a matching settlement reveal. These
    /// can also be unrelated to settlement. Do not infer missing payments from hints.
    pub unmatched_assertions: Vec<Bytes32>,
    /// Deduplicated settlement groups required by committed spends.
    pub asserted_payments: Vec<AssertedNotarizedPayment>,
    /// Asserted payments to trusted destinations. Warn when [`AssertedPayment::nonce_bound`] is false.
    pub received_payments: Vec<AssertedPayment>,
    /// Other required payments. The payer is unknown.
    pub external_payments: Vec<AssertedPayment>,
    /// Committed flows by full asset identity. As for vaults, settlement outputs are excluded,
    /// payments to others and the minimum fee reduce unexplained value, and previews never do.
    pub asset_flows: Vec<AssetFlow>,
    /// Latest absolute lower time bound from committed spends, in seconds.
    pub earliest_time: Option<u64>,
    /// Earliest absolute expiration from committed spends, in seconds.
    pub expiration_time: Option<u64>,
    /// Minimum fee required by the committed spends, whoever funds it.
    pub reserved_fee: u64,
    /// Preview of total removals less additions, including external spends. Absent for an
    /// offer with placeholders, an empty slice, or a deficit. Never a signature guarantee.
    pub bundle_fee: Option<u128>,
}

/// One recognized ordinary wallet spend and the children of the supplied solution.
#[derive(Debug, Clone)]
pub struct WalletSpend {
    /// The input coin and asset.
    pub asset: ParsedAsset,
    /// All direct children, including ephemeral coins.
    pub children: Vec<ParsedChild>,
    /// The signing key for a committed spend, absent for a preview.
    pub signing_key: Option<PublicKey>,
    /// The exact network-specific `AGG_SIG_ME` message, absent for a preview.
    pub signing_message: Option<Bytes>,
    /// A revealed clawback and its selected path. Always a preview.
    pub clawback: Option<ClawbackInfo>,
    /// Revealed terms of a partial offer being filled or cancelled.
    #[cfg(feature = "chip-0052")]
    pub partial_offer: Option<PartialOfferInfo>,
    /// Requested amount in a conditional fill. Absent for maker cancellation.
    #[cfg(feature = "chip-0052")]
    pub fill_requested_amount: Option<u64>,
}

/// Summarizes ordinary BLS wallet spends before signing. Never use this to verify a vault.
///
/// Supply the exact spends to sign, including any zero-parent offer placeholders, the network's
/// signature constants, the trusted public keys whose signatures the wallet will contribute
/// (synthetic keys for standard puzzles), and independently known wallet destination hashes.
/// Use fresh [`Reveals`] with the desired [`crate::ClearSigningLimits`] and optional bags,
/// p2 reveals or partial offers. Supply spends only through `coin_spends`.
///
/// A commitment assumes a valid transaction using **all** the wallet's requested signatures
/// together. Check the returned keys and messages against the actual signing requests. Callers
/// must enforce this assumption, including checking for previously issued or separately
/// available signatures, and verify coin provenance and chain state. This does not authorize
/// signing, check inclusion, or prove that all asserted payments accrue exclusively to you.
/// Block signing on any unsupported wallet request, including any unmatched key or message.
/// Only BLS requests are classified here. Callers must check for other authorizations (such as
/// secp requests) separately and block if those cannot be verified.
///
/// Standard quoted and p2 delegated conditions spends of XCH, ordinary CATs and standard NFTs
/// are supported. With CHIP-0052, revealed maker cancellations use the same custody checks and
/// fills are previews. Sage-style launches support an empty one-mojo DID and single issuance
/// with the genesis-by-coin-ID CAT TAIL. Each requires the full, concurrently linked signed
/// transaction, trusted funding and change, and a single trusted output per eve. The DID
/// launcher must be supplied. New assets have an issued amount and consume XCH.
/// An existing empty DID can transfer unchanged or issue one NFT assigned to that DID.
/// A mint requires the launcher, signed NFT eve, matching approval and trusted DID return.
/// For existing option transfers and payments supply [`Reveals::reveal_option_backing`].
/// Minting an option requires its launcher and signed backing output. The caller must
/// check expiry and current coin state. A revocable underlying can still be taken away.
/// Revocable custody, other clawback paths, DID configuration updates, exercise, other issuance,
/// custom programs and other mint provenance require independent review. See [`WalletTransaction::unsupported_coin_ids`].
/// Missing output context leaves an ordinary send to a hash, never inferred ownership.
///
/// # Errors
///
/// A puzzle mismatch, malformed spend, ambiguous wallet authorization, failed execution or
/// exhausted limit is a hard error. Never retry as a preview or silently drop a failing spend.
pub fn parse_wallet_transaction(
    ctx: &mut SpendContext,
    coin_spends: &[CoinSpend],
    constants: &AggSigConstants,
    signing_keys: &[PublicKey],
    p2_puzzle_hashes: &[Bytes32],
    mut reveals: Reveals,
) -> Result<WalletTransaction, DriverError> {
    if reveals.has_revealed_spends() {
        return Err(DriverError::Custom(
            "use fresh Reveals without preloaded spends and pass all spends in the coin spends argument".into(),
        ));
    }
    let keys: HashSet<_> = signing_keys.iter().copied().collect();
    let destinations: HashSet<_> = p2_puzzle_hashes.iter().copied().collect();
    let mut spent = HashSet::new();
    let mut placeholders = false;
    for cs in coin_spends {
        reveals.reveal_coin_spend(ctx, cs)?;
        if cs.coin.parent_coin_info == Bytes32::default() {
            placeholders = true;
        } else if !spent.insert(cs.coin.coin_id()) {
            return Err(DriverError::Custom(
                "duplicate wallet transaction input".into(),
            ));
        }
    }

    let mut tx = WalletTransaction::default();
    let mut graph = super::core::SpendGraph::new(crate::Facts::default());
    let mut links = launch::Links::default();
    let mut shared = HashSet::new();
    let mut removals = 0_u128;
    let mut additions = 0_u128;
    for spend in reveals.coin_spends().copied().collect::<Vec<_>>() {
        let coin = spend.coin;
        let output = reveals
            .budget_mut()
            .run(ctx, spend.puzzle.ptr(), spend.solution)?;
        let invalid_output = || {
            DriverError::Custom(format!(
                "invalid conditions in puzzle output for coin {:?}",
                coin.coin_id()
            ))
        };
        reveals.budget_mut().charge_conditions(ctx, output)?;
        let conditions = parse_conditions(ctx, output).ok_or_else(invalid_output)?;
        let mut signatures = Vec::new();
        let mut outputs = HashSet::new();
        removals += u128::from(coin.amount);
        for condition in &conditions {
            if let Condition::CreateCoin(c) = condition {
                if !outputs.insert((c.puzzle_hash, c.amount)) {
                    return Err(DriverError::Custom(
                        "duplicate wallet transaction output".into(),
                    ));
                }
                additions += u128::from(c.amount);
            } else if let Some(sig) = condition.clone().into_agg_sig() {
                if sig.public_key.is_inf() {
                    return Err(SignerError::InfinityPublicKey.into());
                }
                let kind = sig.kind;
                let required = RequiredBlsSignature::try_from_condition(&coin, sig, constants)?;
                if keys.contains(&required.public_key) {
                    signatures.push((kind, required));
                }
            } else if matches!(
                condition,
                Condition::MeltSingleton(_) | Condition::RunCatTail(_)
            ) {
                return Err(invalid_output());
            }
        }

        let parsed = parse_wallet_spend(ctx, &mut reveals, spend, &signatures, &mut links)?;
        if parsed
            .as_ref()
            .is_none_or(|s| s.signing_key.is_none() && !signatures.is_empty())
        {
            tx.unsupported_coin_ids.push(coin.coin_id());
            if !signatures.is_empty() {
                tx.unsupported_signing_coin_ids.push(coin.coin_id());
            }
        }
        // Even an unrecognized spend or a distant descendant can use the
        // same announcement. Only weaken the nonce guarantee on overlap:
        // previews never establish a payment or contribute to totals.
        if parsed.as_ref().is_none_or(|s| s.signing_key.is_none()) {
            collect_assertions(&conditions, &mut shared);
        }
        let Some(parsed) = parsed else { continue };
        #[cfg(feature = "chip-0052")]
        check_offer_outputs(&parsed, &destinations)?;
        // Reject any discrepancy between the asset parser and the actual outer puzzle.
        for child in &parsed.children {
            let output = child.asset.coin();
            if !outputs.remove(&(output.puzzle_hash, output.amount)) {
                return Err(DriverError::MissingChild);
            }
        }
        if !outputs.is_empty() {
            return Err(DriverError::MissingChild);
        }
        if parsed.signing_key.is_none() {
            tx.preview_spends.push(parsed);
            continue;
        }

        links.record(coin.coin_id(), &conditions);
        graph.signed(coin.coin_id(), &conditions, &parsed.children)?;
        for child in &parsed.children {
            let id = child.asset.coin().coin_id();
            if matches!(child.transfer_type, TransferType::Sent)
                && child.memos.clawback.is_none()
                && destinations.contains(&child.memos.p2_puzzle_hash)
                && !spent.contains(&id)
            {
                tx.change_coin_ids.push(id);
            }
        }
        tx.committed_spends.push(parsed);
    }
    if !placeholders && !spent.is_empty() {
        tx.bundle_fee = removals.checked_sub(additions);
    }
    let checked = graph.verify(&mut reveals)?;
    if checked.order.len() != tx.committed_spends.len() {
        return Err(DriverError::Custom(
            "incomplete wallet authorization proof".into(),
        ));
    }
    tx.earliest_time = checked.facts.actual_earliest_time();
    tx.expiration_time = checked.facts.actual_expiration_time();
    tx.reserved_fee = checked.reserved_fee;
    let mut assertions = checked.facts.asserted_puzzle_announcements;
    links.verify(
        ctx,
        &mut reveals,
        &mut tx,
        &destinations,
        &spent,
        &mut assertions,
    )?;
    // Also check disclosed fixed paths, even if the spend is withheld.
    for spend in tx.committed_spends.iter().chain(&tx.preview_spends) {
        for child in &spend.children {
            if let TransferType::OfferPreSplit(info) = &child.transfer_type {
                collect_assertions(&info.fixed_conditions, &mut shared);
            }
        }
    }
    shared.retain(|id| assertions.contains(id));
    let mut shared_payments = Vec::new();
    if !shared.is_empty() {
        reveals.charge_requested_payments()?;
        shared_payments = match_requested_payments(&reveals, ctx, true, |id| shared.contains(&id))?;
    }
    reveals.charge_requested_payments()?;
    tx.asserted_payments =
        match_requested_payments(&reveals, ctx, true, |id| assertions.swap_remove(&id))?;
    // A hidden puzzle can make the same announcement without running settlement.
    if tx.asserted_payments.iter().any(|p| {
        matches!(
            p.asset,
            crate::ClearSigningAsset::Cat {
                hidden_puzzle_hash: Some(_),
                ..
            }
        )
    }) {
        return Err(DriverError::Custom(
            "a revocable CAT announcement cannot prove a settlement payment".into(),
        ));
    }
    tx.unmatched_assertions = assertions.into_iter().collect();
    tx.check_options(&reveals, &spent, &destinations)?;
    tx.check_nft_details()?;
    tx.account(&destinations, &shared_payments)?;
    // Launch inputs are fully linked and have no external funders. A CAT
    // surplus must not pay for an XCH deficit, or vice versa.
    if tx.option_backings.iter().any(|backing| backing.minted)
        && tx
            .asset_flows
            .iter()
            .any(|flow| flow.unaccounted_amount != 0)
    {
        return Err(DriverError::Custom(
            "unbalanced option funding or change".into(),
        ));
    }
    Ok(tx)
}

fn collect_assertions(conditions: &[Condition], ids: &mut HashSet<Bytes32>) {
    for condition in conditions {
        if let Condition::AssertPuzzleAnnouncement(c) = condition {
            ids.insert(c.announcement_id);
        }
    }
}

fn read_conditions(
    ctx: &SpendContext,
    reveals: &mut Reveals,
    ptr: NodePtr,
) -> Result<Vec<Condition>, DriverError> {
    reveals.budget_mut().charge_conditions(ctx, ptr)?;
    parse_conditions(ctx, ptr).ok_or(DriverError::InvalidDelegatedSpendFormat)
}

fn parse_wallet_spend(
    ctx: &mut SpendContext,
    reveals: &mut Reveals,
    spend: RevealedCoinSpend,
    signatures: &[(AggSigKind, RequiredBlsSignature)],
    links: &mut launch::Links,
) -> Result<Option<WalletSpend>, DriverError> {
    let RevealedCoinSpend {
        coin,
        puzzle,
        solution,
    } = spend;
    let (asset, p2, p2_solution) = if let Some(parsed) = Cat::parse(ctx, coin, puzzle, solution)? {
        if parsed.cat.info.puzzle_hash() != coin.puzzle_hash.into() {
            return Err(DriverError::WrongPuzzleHash);
        }
        if parsed.revoked {
            return Ok(None);
        }
        (
            ParsedAsset::Cat(parsed.cat),
            parsed.p2_puzzle,
            parsed.p2_solution,
        )
    } else if let Some((nft, p2, solution)) = Nft::parse(ctx, coin, puzzle, solution)? {
        if nft.info.puzzle_hash() != coin.puzzle_hash.into() {
            return Err(DriverError::WrongPuzzleHash);
        }
        (ParsedAsset::Nft(nft), p2, solution)
    } else if let Some((option, p2, inner)) =
        crate::OptionContract::parse(ctx, coin, puzzle, solution)?
    {
        if !launch::check_singleton(
            ctx,
            option.coin,
            option.info.launcher_id,
            option.proof,
            solution,
        )? || option.info.puzzle_hash() != coin.puzzle_hash.into()
        {
            return Err(DriverError::Custom(
                "invalid option singleton proof, amount or puzzle".into(),
            ));
        }
        (ParsedAsset::Option(option), p2, inner)
    } else if let Some((did, inner)) = crate::Did::parse(ctx, coin, puzzle, solution)? {
        let Some((p2, p2_solution)) = inner else {
            return Ok(None);
        };
        if signatures.is_empty() || !launch::check_did(ctx, &did, solution)? {
            return Ok(None);
        }
        (ParsedAsset::Did(did), p2, p2_solution)
    } else {
        (ParsedAsset::Xch(coin), puzzle, solution)
    };

    if (launch::is_eve(&asset) || matches!(asset, ParsedAsset::Did(_)))
        && StandardLayer::parse_puzzle(ctx, p2)?.is_none()
    {
        return Ok(None);
    }
    let mut result = WalletSpend {
        asset,
        children: Vec::new(),
        signing_key: None,
        signing_message: None,
        clawback: None,
        #[cfg(feature = "chip-0052")]
        partial_offer: None,
        #[cfg(feature = "chip-0052")]
        fill_requested_amount: None,
    };
    #[cfg(feature = "chip-0052")]
    let (p2, p2_solution) = if let Some(&RevealedP2Puzzle::PartialOffer(info)) =
        reveals.p2_puzzle(p2.curried_puzzle_hash())
    {
        if info.puzzle_hash() != coin.puzzle_hash {
            return Err(DriverError::WrongPartialOfferPuzzleHash);
        }
        let path = P2OneOfManyLayer::parse_solution(ctx, p2_solution)?;
        let leaf = super::inner_spend::spent_leaf(ctx, &info.merkle_tree(), &path)?;
        result.partial_offer = Some(info);
        if leaf == info.maker_puzzle_hash {
            (crate::Puzzle::parse(ctx, path.puzzle), path.solution)
        } else {
            let Some((offer, amount)) =
                PartialOffer::parse(ctx, coin, puzzle, solution, Some(info.requested_asset))?
            else {
                return Err(DriverError::InvalidPartialOffer);
            };
            offer.offered_amount(amount)?;
            result.fill_requested_amount = Some(amount);
            (p2, p2_solution)
        }
    } else {
        (p2, p2_solution)
    };

    let mut authorization = None;
    let conditions = if let Some(standard) = StandardLayer::parse_puzzle(ctx, p2)? {
        let sol = StandardLayer::parse_solution(ctx, p2_solution)?;
        if standard.tree_hash() != p2.curried_puzzle_hash() {
            return Err(DriverError::WrongPuzzleHash);
        }
        if sol.original_public_key.is_some() {
            return Ok(None);
        }
        let Ok((_, list)) = <match_quote!(NodePtr)>::from_clvm(&**ctx, sol.delegated_puzzle) else {
            if signatures.is_empty() {
                return Ok(None);
            }
            return Err(DriverError::InvalidDelegatedSpendFormat);
        };
        authorization = Some((standard.synthetic_key, sol.delegated_puzzle));
        read_conditions(ctx, reveals, list)?
    } else if let Some(layer) = P2DelegatedConditionsLayer::parse_puzzle(ctx, p2)? {
        if layer.tree_hash() != p2.curried_puzzle_hash() {
            return Err(DriverError::WrongPuzzleHash);
        }
        let [list] = <[NodePtr; 1]>::from_clvm(&**ctx, p2_solution)?;
        authorization = Some((layer.public_key, list));
        read_conditions(ctx, reveals, list)?
    } else if let Ok((_, list)) = <match_quote!(NodePtr)>::from_clvm(&**ctx, p2.ptr()) {
        read_conditions(ctx, reveals, list)?
    } else {
        let settlement = p2.curried_puzzle_hash() == SETTLEMENT_PAYMENT_HASH.into();
        #[cfg(feature = "chip-0052")]
        let fill = result.fill_requested_amount.is_some();
        #[cfg(not(feature = "chip-0052"))]
        let fill = false;
        if settlement {
            reveals.record_settlement_payment(ctx, puzzle, p2_solution)?;
        } else if let Some(&RevealedP2Puzzle::Clawback(clawback)) =
            reveals.p2_puzzle(p2.curried_puzzle_hash())
        {
            if clawback.amount != coin.amount {
                return Err(DriverError::Custom(
                    "revealed clawback amount does not match the input coin".into(),
                ));
            }
            let solution = P2OneOfManyLayer::parse_solution(ctx, p2_solution)?;
            let path = super::inner_spend::clawback_path(ctx, clawback, &solution)?;
            result.clawback = Some(ClawbackInfo::new(clawback, path));
        } else if !fill {
            return Ok(None);
        }
        let list = reveals.budget_mut().run(ctx, p2.ptr(), p2_solution)?;
        read_conditions(ctx, reveals, list)?
    };
    if let Some((key, signed)) = authorization
        && !signatures.is_empty()
    {
        let [(AggSigKind::Me, sig)] = signatures else {
            return Err(DriverError::Custom(format!(
                "expected exactly one AGG_SIG_ME wallet signature for coin {:?}",
                coin.coin_id()
            )));
        };
        if sig.public_key != key || sig.raw_message.as_ref() != tree_hash_ptr(ctx, signed).as_ref()
        {
            return Err(DriverError::Custom(format!(
                "AGG_SIG_ME wallet key or message does not match the authorization for coin {:?}",
                coin.coin_id()
            )));
        }
        if !is_revocable(&result.asset) {
            result.signing_key = Some(key);
            result.signing_message = Some(sig.message().into());
        }
    }
    // A delegated announcement can authorize an additional coin, such as a
    // P2Singleton deposit, even if its spend was withheld. Inspect the inner
    // conditions so the NFT layer's own transfer announcement is unaffected.
    if result.signing_key.is_some()
        && !matches!(&result.asset, ParsedAsset::Did(_))
        && conditions
            .iter()
            .any(|c| matches!(c, Condition::CreatePuzzleAnnouncement(_)))
    {
        return Ok(None);
    }
    if launch::is_eve(&result.asset) {
        // A revocation path can change the wrapping of the output even if
        // the wallet owns both keys. Disclose the revoker in a preview only.
        if result.signing_key.is_none() && !is_revocable(&result.asset) {
            return Ok(None);
        }
        let supported = match &result.asset {
            ParsedAsset::Cat(cat) => launch::check_cat(ctx, reveals, cat, solution, &conditions)?,
            ParsedAsset::Did(_) | ParsedAsset::Option(_) => conditions.iter().all(|c| {
                matches!(
                    c,
                    Condition::CreateCoin(_) | Condition::AssertConcurrentSpend(_)
                )
            }),
            _ => false,
        };
        if !supported {
            return Ok(None);
        }
    } else if conditions.iter().any(|c| {
        matches!(
            c,
            Condition::RunCatTail(_)
                | Condition::MeltSingleton(_)
                | Condition::UpdateNftMetadata(_)
                | Condition::Other(_)
                | Condition::Softfork(_)
        )
    }) {
        return Ok(None);
    }
    if result.signing_key.is_some()
        && matches!(result.asset, ParsedAsset::Option(_))
        && (StandardLayer::parse_puzzle(ctx, p2)?.is_none()
            || !conditions.iter().all(|condition| {
                matches!(
                    condition,
                    Condition::CreateCoin(_)
                        | Condition::AssertConcurrentSpend(_)
                        | Condition::AssertPuzzleAnnouncement(_)
                        | Condition::ReserveFee(_)
                        | Condition::Remark(_)
                        | Condition::AssertBeforeSecondsAbsolute(_)
                )
            }))
    {
        return Ok(None);
    }
    result.children = parse_children(reveals, ctx, &result.asset, spend, &conditions)?;
    if result.signing_key.is_some() {
        links.record_delegated(&result.asset, conditions);
    }
    Ok(Some(result))
}

#[cfg(feature = "chip-0052")]
fn check_offer_outputs(
    spend: &WalletSpend,
    destinations: &HashSet<Bytes32>,
) -> Result<(), DriverError> {
    let mut offers = HashSet::new();
    let mut unknown_sibling = false;
    for child in &spend.children {
        let TransferType::PartialOffer(info) = &child.transfer_type else {
            // An opaque sibling could be another partial offer even with no hint.
            // Only accept ordinary wallet change alongside a signed creation.
            if child.transfer_type != TransferType::Sent
                || child.memos.clawback.is_some()
                || !destinations.contains(&child.memos.p2_puzzle_hash)
            {
                unknown_sibling = true;
            }
            continue;
        };
        if info.puzzle_hash() != child.asset.coin().puzzle_hash {
            return Err(DriverError::WrongPartialOfferPuzzleHash);
        }
        if spend.signing_key.is_none() {
            continue;
        }
        if !destinations.contains(&info.maker_puzzle_hash) {
            return Err(DriverError::Custom(
                "partial offer maker is missing from the trusted wallet destinations".into(),
            ));
        }
        if matches!(
            info.requested_asset,
            PartialOfferAsset::Cat {
                hidden_puzzle_hash: Some(_),
                ..
            }
        ) {
            return Err(DriverError::Custom(
                "cannot verify a partial offer requesting a revocable CAT".into(),
            ));
        }
        // The parent coin ID is the fill nonce. One payment must not fill two offers.
        let settlement = info
            .requested_asset
            .puzzle_hash(SETTLEMENT_PAYMENT_HASH.into());
        if !offers.insert((info.maker_puzzle_hash, settlement)) {
            return Err(DriverError::PartialOfferSiblings);
        }
    }
    if !offers.is_empty() && unknown_sibling {
        return Err(DriverError::Custom(
            "partial offer has an unverified sibling output that could share its payment".into(),
        ));
    }
    Ok(())
}

impl WalletTransaction {
    // The shared ledger balances NFTs by launcher. Wallet metadata updates
    // are unsupported, so do not let one set of details stand in for another.
    fn check_nft_details(&self) -> Result<(), DriverError> {
        let mut details = HashMap::new();
        let assets = self.committed_spends.iter().flat_map(|spend| {
            std::iter::once(asset_from_parsed(&spend.asset))
                .chain(spend.children.iter().map(|c| asset_from_parsed(&c.asset)))
        });
        for asset in assets.chain(self.asserted_payments.iter().map(|p| p.asset)) {
            if let crate::ClearSigningAsset::Nft { launcher_id, .. } = asset
                && details
                    .insert(launcher_id, asset)
                    .is_some_and(|previous| previous != asset)
            {
                return Err(DriverError::Custom(format!(
                    "inconsistent NFT details for launcher {launcher_id:?}"
                )));
            }
        }
        Ok(())
    }

    fn account(
        &mut self,
        destinations: &HashSet<Bytes32>,
        shared_payments: &[AssertedNotarizedPayment],
    ) -> Result<(), DriverError> {
        let minted: HashSet<_> = self
            .did_nft_mints
            .iter()
            .map(|m| m.nft_launcher_id)
            .collect();
        let issued = |asset: &ParsedAsset| {
            launch::is_eve(asset)
                || matches!(asset, ParsedAsset::Nft(nft) if minted.contains(&nft.info.launcher_id))
        };
        let mut children: HashSet<_> = self
            .committed_spends
            .iter()
            .flat_map(|s| &s.children)
            .map(|c| c.asset.coin().coin_id())
            .collect();
        children.extend(
            self.committed_spends
                .iter()
                .filter(|s| issued(&s.asset))
                .map(|s| s.asset.coin().coin_id()),
        );
        let coins = self.committed_spends.iter().map(|s| s.asset.coin());
        let inputs: HashSet<_> = coins
            .clone()
            .map(|coin| coin.coin_id())
            .chain(self.did_launcher_ids.iter().copied())
            .chain(
                self.option_backings
                    .iter()
                    .filter(|b| b.minted)
                    .map(|b| b.terms.launcher_id),
            )
            .chain(minted.iter().copied())
            .collect();
        let mut trade = TradeContext::from_exclusive_coins(coins, &children);
        let mut flows = IndexMap::new();
        for spend in &self.committed_spends {
            if issued(&spend.asset) {
                let amount = u128::from(spend.asset.coin().amount);
                asset_flow_mut(&mut flows, crate::ClearSigningAsset::Xch).melted_amount += amount;
                asset_flow_mut(&mut flows, asset_from_parsed(&spend.asset)).issued_amount += amount;
            } else if !children.contains(&spend.asset.coin().coin_id()) {
                let asset = asset_from_parsed(&spend.asset);
                asset_flow_mut(&mut flows, asset).input_amount +=
                    u128::from(spend.asset.coin().amount);
            }
            for child in &spend.children {
                let coin = child.asset.coin();
                if child.transfer_type == TransferType::Offered {
                    trade.add_offered(&child.asset, coin.amount);
                } else if !inputs.contains(&coin.coin_id()) {
                    let asset = asset_from_parsed(&child.asset);
                    asset_flow_mut(&mut flows, asset).output_amount += u128::from(coin.amount);
                }
            }
        }
        // A new offer can be filled against this same assertion. An opaque
        // destination could hide an offer too, even without CHIP-0052 enabled.
        {
            let fill_nonces: HashSet<_> = self
                .committed_spends
                .iter()
                .filter(|s| {
                    s.children.iter().any(|c| match &c.transfer_type {
                        #[cfg(feature = "chip-0052")]
                        TransferType::PartialOffer(_) => true,
                        TransferType::Sent => {
                            c.memos.clawback.is_none()
                                && !destinations.contains(&c.memos.p2_puzzle_hash)
                        }
                        _ => false,
                    })
                })
                .map(|s| s.asset.coin().coin_id())
                .collect();
            for payment in &self.asserted_payments {
                if fill_nonces.contains(&payment.notarized_payment.nonce) {
                    trade.add_shared_payment(payment);
                }
            }
        }
        for payment in shared_payments {
            trade.add_shared_payment(payment);
        }
        let payments = split_asserted_payments(&self.asserted_payments, destinations, &trade);
        self.received_payments = payments.received_payments;
        self.external_payments = payments.external_payments;
        for payment in &self.received_payments {
            asset_flow_mut(&mut flows, payment.asset).received_amount +=
                u128::from(payment.payment.amount);
        }
        for payment in &self.external_payments {
            asset_flow_mut(&mut flows, payment.asset).paid_amount +=
                u128::from(payment.payment.amount);
        }
        self.asset_flows = finish_flows(flows.into_values(), self.reserved_fee);
        super::core::check_flows_with_mints(&self.asset_flows, self.reserved_fee, minted)
    }
}
