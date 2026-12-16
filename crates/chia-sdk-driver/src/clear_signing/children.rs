use std::collections::VecDeque;

use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{Memos, singleton::SingletonArgs};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{Condition, conditions::CreateCoin};
use clvm_traits::{FromClvm, clvm_quote};
use clvm_utils::{ToTreeHash, tree_hash};
use clvmr::NodePtr;

#[cfg(feature = "chip-0052")]
use crate::PartialOfferInfo;
use crate::{
    BURN_PUZZLE_HASH, BagAsset, BagFormat, BagPayment, Cat, ClawbackV2, Did, DidInfo, DriverError,
    Nft, P2ConditionsOrSingleton, P2ConditionsOrSingletonVersion, ParsedAsset, ParsedMemos,
    RevealedCoinSpend, RevealedP2Puzzle, Reveals, SingletonInfo, SpendContext, parse_memos,
};

/// A coin created by a verified spend.
#[derive(Debug, Clone)]
pub struct ParsedChild {
    /// The coin and the asset it holds. CAT and singleton children inherit the parent's asset, and every other child
    /// (including even amount children of a singleton) is XCH. A bulletin coin that is created and spent in the same
    /// transaction by a verified spend is reported as [`ParsedAsset::Bulletin`].
    pub asset: ParsedAsset,
    /// The destination and memos of the coin.
    pub memos: ParsedMemos,
    /// What kind of transfer the coin represents.
    pub transfer_type: TransferType,
}

/// What kind of transfer a [`ParsedChild`] represents, based on its destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferType {
    /// Sent to [`ParsedMemos::p2_puzzle_hash`]. This could be the vault itself (for example, change), so compare
    /// it to [`VaultTransaction::p2_puzzle_hashes`](crate::VaultTransaction::p2_puzzle_hashes).
    Sent,
    /// Sent to [`BURN_PUZZLE_HASH`], so it can never be spent.
    Burned,
    /// Sent to the settlement payments puzzle, which anyone can spend. This is how value is offered, and it's only
    /// safe if the payments in return are asserted.
    Offered,
    /// Sent to a revealed [`P2ConditionsOrSingleton`](crate::P2ConditionsOrSingleton) with fixed conditions that
    /// were revealed in the memos, such as a coin set aside for an offer.
    OfferPreSplit(OfferPreSplitInfo),
    /// The coin is the root of a revealed bag, so its value is paid out to the bag's payments once it's unrolled.
    ///
    /// Since the payments are delayed until someone unrolls the bag, the root is treated as a single output that
    /// leaves the vault, even if some of the payments go back to it.
    SecureTheBag(SecureTheBagInfo),
    /// Sent to a revealed partial offer (see [`Reveals::reveal_partial_offer`]), which offers the coin's amount of the
    /// offered asset for the requested asset at the price, in any number of fills. These are the terms that the coin's
    /// puzzle hash commits to, and the maker is checked to be one of the vault's known p2 puzzle hashes
    /// ([`VaultTransaction::p2_puzzle_hashes`](crate::VaultTransaction::p2_puzzle_hashes)). The maker receives the
    /// requested asset, and can claw back whatever hasn't been filled at any time.
    ///
    /// The coin's value leaves the vault, since anyone can fill the offer. Filling all of it would pay the maker
    /// [`PartialOfferInfo::requested_amount`] of the coin's amount, if each fill meets the minimum requested amount.
    #[cfg(feature = "chip-0052")]
    PartialOffer(PartialOfferInfo),
}

/// A coin set aside for a future offer, which can be spent by anyone with its fixed conditions, or by the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferPreSplitInfo {
    /// The launcher id of the vault that can spend the coin.
    pub launcher_id: Bytes32,
    /// The nonce of the p2 puzzle.
    pub nonce: usize,
    /// The conditions that anyone can spend the coin with, such as the offer's payment assertions and fee.
    pub fixed_conditions: Vec<Condition>,
    /// The total amount of the settlement coins created by the fixed conditions, which is what the offer can be
    /// settled with. The fixed conditions can only create settlement coins, of at most the coin's amount (anything
    /// else is an error), but they don't have to use the whole coin. The rest, after any fee they reserve, goes to whoever builds the bundle the
    /// coin is spent in, for example to pay a royalty that the fixed conditions assert.
    pub settlement_amount: u64,
}

/// The payments of a revealed Secure the Bag, whose root coin is created by a verified spend.
///
/// The root coin's puzzle hash commits to every payment and its amount is the bag's total, so once the root exists,
/// anyone can unroll it into exactly these payments. Unrolling it takes further spends, which aren't part of this
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecureTheBagInfo {
    /// The format of the bag, which determines how its tree of nodes is built.
    pub format: BagFormat,
    /// The payments in the order of the bag, which add up to the amount of the root coin.
    pub payments: Vec<ParsedBagPayment>,
}

/// A payment that a bag pays out once it's unrolled.
///
/// The payment's puzzle hash is the recipient (the receiver for clawback payments), the same as
/// [`ParsedMemos::p2_puzzle_hash`] for a child coin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBagPayment {
    /// The recipient, amount, and clawback of the payment. A payment with a clawback can still be clawed back by its
    /// sender until the clawback expires.
    pub payment: BagPayment,
    /// This is either [`TransferType::Burned`] or [`TransferType::Sent`]. Bags aren't nested, their payments don't
    /// carry fixed conditions, and an offer can't settle a payment before the bag is unrolled, so a payment to the
    /// settlement payments puzzle can be spent by anyone and is [`TransferType::Sent`].
    pub transfer_type: TransferType,
}

/// Parses the coins created by the `CREATE_COIN` conditions of a verified spend, whose asset is `asset`.
///
/// CAT children are parsed from the spend, and each must have the same revocation layer as the parent, or
/// [`DriverError::RevocableChild`] is returned. A DID must melt or have one continuing child of the same amount.
/// Its state must be revealed by the child puzzle or reconstructible from the parent state and destination. Each
/// child's [`TransferType`] is calculated from its memos and the [`Reveals`] (such as revealed bags and
/// [`P2ConditionsOrSingleton`](crate::P2ConditionsOrSingleton) puzzles). The spend's other conditions aren't recorded
/// here.
pub fn parse_children(
    reveals: &mut Reveals,
    ctx: &mut SpendContext,
    asset: &ParsedAsset,
    spend: RevealedCoinSpend,
    conditions: &[Condition],
) -> Result<Vec<ParsedChild>, DriverError> {
    // Now, we should be able to assume that the conditions will be output if the transaction is valid.
    let mut children = Vec::new();

    // We should parse CAT children up front, so that we can hydrate their details when adding children later.
    let mut cats = if matches!(asset, ParsedAsset::Cat(_)) {
        if let Some(cats) = Cat::parse_children(ctx, spend.coin, spend.puzzle, spend.solution)? {
            VecDeque::from(cats)
        } else {
            return Err(DriverError::MissingChild);
        }
    } else {
        VecDeque::new()
    };

    let mut did_output = false;
    for condition in conditions {
        // The singleton interprets both encodings of -113 as a melt.
        if matches!(asset, ParsedAsset::Did(_))
            && matches!(
                condition,
                Condition::MeltSingleton(_) | Condition::RunCatTail(_)
            )
        {
            if did_output {
                return Err(DriverError::InvalidDelegatedSpendFormat);
            }
            did_output = true;
        }
        if let Condition::CreateCoin(condition) = condition {
            match &asset {
                ParsedAsset::Did(parent) if condition.amount % 2 == 1 => {
                    if did_output || condition.amount != parent.coin.amount {
                        return Err(DriverError::MissingChild);
                    }
                    children.push(did_child(reveals, ctx, parent, *condition)?);
                    did_output = true;
                }
                ParsedAsset::Nft(_) if condition.amount % 2 == 1 => {
                    let Some(nft) =
                        Nft::parse_child(ctx, spend.coin, spend.puzzle, spend.solution)?
                    else {
                        return Err(DriverError::MissingChild);
                    };

                    let memos = parse_memos(reveals, ctx, *condition, true);
                    let transfer_type =
                        calculate_transfer_type(reveals, &memos, None, condition.amount, None)?;

                    children.push(ParsedChild {
                        asset: ParsedAsset::Nft(nft),
                        memos,
                        transfer_type,
                    });
                }
                // Even singleton outputs, XCH and bulletin children are XCH.
                // However, ephemeral bulletin children are hydrated later based on the spend.
                ParsedAsset::Nft(_)
                | ParsedAsset::Did(_)
                | ParsedAsset::Xch(_)
                | ParsedAsset::Bulletin(_) => {
                    let memos = parse_memos(reveals, ctx, *condition, false);
                    let transfer_type = calculate_transfer_type(
                        reveals,
                        &memos,
                        Some(BagAsset::Xch),
                        condition.amount,
                        None,
                    )?;

                    children.push(ParsedChild {
                        asset: ParsedAsset::Xch(Coin::new(
                            spend.coin.coin_id(),
                            condition.puzzle_hash,
                            condition.amount,
                        )),
                        memos,
                        transfer_type,
                    });
                }
                // CATs never output anything other than CAT children.
                ParsedAsset::Cat(parent) => {
                    let cat = cats.pop_front().ok_or(DriverError::MissingChild)?;

                    // This prevents an attack where someone tricks you into spending a CAT, sending it
                    // back to you, and wrapping it in a revocation layer that they control.
                    if cat.info.hidden_puzzle_hash != parent.info.hidden_puzzle_hash {
                        return Err(DriverError::RevocableChild);
                    }

                    let memos = parse_memos(
                        reveals,
                        ctx,
                        CreateCoin::new(cat.info.p2_puzzle_hash, condition.amount, condition.memos),
                        true,
                    );

                    // The bag must be for the same CAT, including the revocation layer, so this is based on the
                    // child's info rather than what the bag was revealed with.
                    let bag_asset = match cat.info.hidden_puzzle_hash {
                        Some(hidden_puzzle_hash) => BagAsset::RevocableCat {
                            asset_id: cat.info.asset_id,
                            hidden_puzzle_hash,
                        },
                        None => BagAsset::Cat {
                            asset_id: cat.info.asset_id,
                        },
                    };

                    let transfer_type = calculate_transfer_type(
                        reveals,
                        &memos,
                        Some(bag_asset),
                        condition.amount,
                        None,
                    )?;

                    children.push(ParsedChild {
                        asset: ParsedAsset::Cat(cat),
                        memos,
                        transfer_type,
                    });
                }
            }
        }
    }

    if matches!(asset, ParsedAsset::Did(_)) && !did_output {
        return Err(DriverError::InvalidLinkedCustody);
    }
    if !cats.is_empty() {
        return Err(DriverError::MissingChild);
    }

    Ok(children)
}

// Unlike the NFT layer, the DID p2 emits a complete DID inner hash. An intermediate
// spend can reveal its preimage even if its solution isn't trusted. Only the vault
// message verification of that spend can establish its own outputs.
fn did_child(
    reveals: &Reveals,
    ctx: &clvmr::Allocator,
    parent: &Did,
    condition: CreateCoin<NodePtr>,
) -> Result<ParsedChild, DriverError> {
    let launcher_id = parent.info.launcher_id;
    let puzzle_hash = SingletonArgs::curry_tree_hash(launcher_id, condition.puzzle_hash.into());
    let coin = Coin::new(parent.coin.coin_id(), puzzle_hash.into(), condition.amount);
    let info = if let Some(reveal) = reveals.coin_spend(coin.coin_id()) {
        DidInfo::parse(ctx, reveal.puzzle)?
            .ok_or(DriverError::MissingChild)?
            .0
    } else {
        did_destination(reveals, ctx, parent.info, condition)?
    };
    let child = parent.child_with(info, condition.amount);
    if info.launcher_id != launcher_id || child.coin != coin {
        return Err(DriverError::MissingChild);
    }
    let p2_condition = CreateCoin::new(info.p2_puzzle_hash, condition.amount, condition.memos);
    let mut memos = parse_memos(reveals, ctx, p2_condition, true);
    // Sage wallets may use either push-through hint flag. Both versions must
    // reproduce the actual clawback hash before the receiver can be displayed.
    if memos.clawback.is_none() && memos.fixed_conditions.is_none() {
        let unhinted = parse_memos(reveals, ctx, p2_condition, false);
        if unhinted.clawback.is_some() {
            memos = unhinted;
        }
    }
    let transfer_type =
        calculate_transfer_type(reveals, &memos, None, condition.amount, Some(info))?;
    Ok(ParsedChild {
        asset: ParsedAsset::Did(child),
        memos,
        transfer_type,
    })
}

// Terminal outputs have no puzzle reveal. Only accept a candidate that recreates
// the full committed DID inner hash, including metadata and recovery settings.
fn did_destination(
    reveals: &Reveals,
    ctx: &clvmr::Allocator,
    info: DidInfo,
    output: CreateCoin<NodePtr>,
) -> Result<DidInfo, DriverError> {
    let candidate = |p2_puzzle_hash| {
        let next = DidInfo {
            p2_puzzle_hash,
            ..info
        };
        (next.inner_puzzle_hash() == output.puzzle_hash.into()).then_some(next)
    };
    if let Some(next) = candidate(SETTLEMENT_PAYMENT_HASH.into()) {
        return Ok(next);
    }
    let Memos::Some(memos) = output.memos else {
        return candidate(info.p2_puzzle_hash).ok_or(DriverError::MissingChild);
    };
    let Ok((hint, rest)) = <(Bytes32, NodePtr)>::from_clvm(ctx, memos) else {
        return candidate(info.p2_puzzle_hash).ok_or(DriverError::MissingChild);
    };
    if let Some(next) = candidate(hint) {
        return Ok(next);
    }
    if let Ok((memo, _)) = <(NodePtr, NodePtr)>::from_clvm(ctx, rest) {
        if let Ok((sender, (seconds, ()))) = <(Bytes32, (u64, ()))>::from_clvm(ctx, memo) {
            for hinted in [true, false] {
                let clawback = ClawbackV2::new(sender, hint, seconds, output.amount, hinted);
                if let Some(next) = candidate(clawback.tree_hash().into()) {
                    return Ok(next);
                }
            }
        }
        if !reveals.fixed_by_hint.is_empty() {
            let quoted = clvm_quote!(tree_hash(ctx, memo)).tree_hash().into();
            for version in [
                P2ConditionsOrSingletonVersion::FixedPuzzleMember,
                P2ConditionsOrSingletonVersion::Legacy,
            ] {
                let fixed =
                    P2ConditionsOrSingleton::calculate_fixed_conditions_hash(quoted, version);
                if let Some(&hash) = reveals.fixed_by_hint.get(&(hint, fixed))
                    && let Some(next) = candidate(hash)
                {
                    return Ok(next);
                }
            }
        }
    }
    Err(DriverError::MissingChild)
}

/// The bag asset is the asset of the child coin, or [`None`] for singleton children.
fn calculate_transfer_type(
    reveals: &Reveals,
    memos: &ParsedMemos,
    bag_asset: Option<BagAsset>,
    input_amount: u64,
    did: Option<DidInfo>,
) -> Result<TransferType, DriverError> {
    let singleton = bag_asset.is_none();

    // The p2 puzzle hash of a clawback is the receiver's, but the coin can also be clawed back by
    // the sender, so it can't be treated as anything other than a regular send.
    if memos.clawback.is_some() {
        return Ok(TransferType::Sent);
    }

    // The root hash commits to every payment and to the total amount, so anyone can unroll a coin with the root hash
    // and that amount to the payments. As with any revocable CAT, the issuer can still revoke the root or its nodes
    // before then. If the amount is less, the root can't be spent. If it's more, the rest is lost to fees, which isn't
    // something we want to show as a bag.
    if let Some(bag_asset) = bag_asset
        && let Some(bag) = reveals.bag(memos.p2_puzzle_hash, bag_asset)
        && bag.total_amount() == input_amount
    {
        // An offer in this transaction can't settle a payment that's only created once the bag is unrolled, so a
        // payment to the settlement puzzle is anyone can spend, rather than offered.
        let payments = bag
            .payments()
            .iter()
            .map(|payment| ParsedBagPayment {
                payment: *payment,
                transfer_type: if payment.puzzle_hash == BURN_PUZZLE_HASH {
                    TransferType::Burned
                } else {
                    TransferType::Sent
                },
            })
            .collect();

        return Ok(TransferType::SecureTheBag(SecureTheBagInfo {
            format: bag.format(),
            payments,
        }));
    }

    Ok(if memos.p2_puzzle_hash == BURN_PUZZLE_HASH {
        TransferType::Burned
    } else if memos.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into() {
        TransferType::Offered
    } else if let Some(RevealedP2Puzzle::P2ConditionsOrSingleton { p2: reveal, .. }) =
        reveals.p2_puzzle(memos.p2_puzzle_hash.into())
        && let Some(fixed_conditions) = &memos.fixed_conditions
    {
        TransferType::OfferPreSplit(OfferPreSplitInfo {
            launcher_id: reveal.launcher_id,
            nonce: reveal.nonce,
            settlement_amount: offer_pre_split_settlement_amount(
                fixed_conditions,
                singleton,
                input_amount,
                did,
            )?,
            fixed_conditions: fixed_conditions.clone(),
        })
    } else if let Some(partial_offer) = partial_offer_transfer(reveals, memos) {
        partial_offer
    } else {
        TransferType::Sent
    })
}

/// The transfer type of a coin sent to a revealed partial offer. Its full puzzle hash and maker are checked once the
/// transaction's verified spends are known.
#[cfg(feature = "chip-0052")]
fn partial_offer_transfer(reveals: &Reveals, memos: &ParsedMemos) -> Option<TransferType> {
    let Some(RevealedP2Puzzle::PartialOffer(info)) = reveals.p2_puzzle(memos.p2_puzzle_hash.into())
    else {
        return None;
    };

    Some(TransferType::PartialOffer(*info))
}

#[cfg(not(feature = "chip-0052"))]
fn partial_offer_transfer(_reveals: &Reveals, _memos: &ParsedMemos) -> Option<TransferType> {
    None
}

/// The total amount of the settlement coins created by the fixed conditions of an offer pre-split coin, which is
/// the amount the offer can be settled with.
///
/// Anyone can spend the coin with its fixed conditions, so they may only send its value to the settlement payments
/// puzzle, where it can only be taken by making the payments that the offer asserts. Each `CREATE_COIN` must be to the
/// settlement payments puzzle. The fixed conditions of a singleton may only recreate it, since its even
/// outputs are XCH that the singleton doesn't hold. Melting the coin or running a TAIL (both are outputs with the amount
/// `-113`) isn't allowed either. Other conditions, such as assertions, `RESERVE_FEE`, `AGG_SIG_ME` and the NFT transfer
/// condition, don't create outputs and are allowed. The settlement coins can't add up to more than the coin's `amount`,
/// since the offer would then show more than the coin can settle, with the rest left for the bundle to add.
///
/// Whatever is left of the coin's amount after the settlement coins and the reserved fee goes to whoever builds the
/// bundle it's spent in, the same as the settlement coins themselves. Cloud Wallet uses this to fund the royalty
/// payments that the fixed conditions assert. A coin with no settlement coins has a settlement amount of zero, such
/// as the coin Cloud Wallet sets aside for the fee when it offers a CAT or NFT, whose fixed conditions only assert
/// the payments and reserve the fee.
///
/// Returns [`DriverError::InvalidOfferPreSplitConditions`] if the fixed conditions don't follow these rules.
fn offer_pre_split_settlement_amount(
    fixed_conditions: &[Condition],
    singleton: bool,
    amount: u64,
    did: Option<DidInfo>,
) -> Result<u64, DriverError> {
    let mut settlement_amount = 0_u128;
    let settlement = did.map_or(SETTLEMENT_PAYMENT_HASH.into(), |info| {
        DidInfo {
            p2_puzzle_hash: SETTLEMENT_PAYMENT_HASH.into(),
            ..info
        }
        .inner_puzzle_hash()
        .into()
    });

    for condition in fixed_conditions {
        match condition {
            Condition::CreateCoin(condition) => {
                if condition.puzzle_hash != settlement
                    || (singleton && condition.amount % 2 == 0)
                    || (did.is_some() && (condition.amount != amount || settlement_amount != 0))
                {
                    return Err(DriverError::InvalidOfferPreSplitConditions);
                }

                settlement_amount += u128::from(condition.amount);
            }
            Condition::MeltSingleton(_) | Condition::RunCatTail(_) => {
                return Err(DriverError::InvalidOfferPreSplitConditions);
            }
            _ => {}
        }
    }

    if settlement_amount > u128::from(amount) || (did.is_some() && settlement_amount == 0) {
        return Err(DriverError::InvalidOfferPreSplitConditions);
    }

    Ok(settlement_amount.try_into()?)
}
