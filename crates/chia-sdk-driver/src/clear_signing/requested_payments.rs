use std::collections::{HashMap, HashSet};

use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    Memos,
    offer::{NotarizedPayment, Payment},
};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{announcement_id, tree_hash_notarized_payment};
use clvm_traits::clvm_list;
use clvm_utils::ToTreeHash;
use clvmr::{Allocator, NodePtr};

use super::revocable::is_revocable;
use super::vault_transaction::{asset_from_parsed, child_coin_ids};
use crate::offers::pays_singleton;
use crate::{
    CatInfo, DriverError, Facts, HashedPtr, Issuance, IssuanceKind, NftInfo, Offer, OptionInfo,
    ParsedAsset, Reveals, SingletonInfo, VerifiedSpend,
};

/// A revealed notarized payment of a settlement coin whose announcement is asserted, so the transaction is only
/// valid if some settlement coin of the asset makes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssertedNotarizedPayment {
    /// The asset being paid.
    pub asset: ClearSigningAsset,
    /// The nonce and payments.
    pub notarized_payment: NotarizedPayment,
}

/// A single payment of an [`AssertedNotarizedPayment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssertedPayment {
    /// The asset being paid.
    pub asset: ClearSigningAsset,
    /// The nonce of the notarized payment. For NFT royalties, this is the NFT's launcher id.
    pub nonce: Bytes32,
    /// The puzzle hash, amount, and memos of the payment.
    pub payment: Payment,
    /// The royalty of the NFT, if this is a royalty payment of an NFT that's part of the trade.
    ///
    /// It's set if the nonce is the launcher id of an NFT that the trade offers, or whose payment is asserted
    /// along with this one, the NFT has a nonzero royalty of at most 100%, the payment is of XCH or a CAT to its
    /// royalty puzzle hash, and the NFT's royalty payments in that asset add up to at most the royalty of the trade's
    /// value in it. The value is what the trade sends to the settlement puzzle in the asset plus the other non-royalty
    /// payments of it that are asserted along with this one. Since a royalty is a share of an NFT's trade price, which
    /// is at most this value, larger payments aren't a royalty. The NFT's royalty puzzle hash and basis points come
    /// from its verified spend or from the puzzle hash its payment asserts, so they can't be made up.
    ///
    /// This is a hint for showing the payment, which is reported either way.
    pub royalty_basis_points: Option<u16>,
    /// Whether the nonce ties the payment to this transaction, because it commits to a coin that only this
    /// transaction can spend.
    ///
    /// A settlement coin's announcement only commits to the nonce and the payments, so if two of the vault's
    /// transactions or linked offers assert the same nonce and payments, one payment can satisfy both. If the nonce
    /// is bound, they would both spend the same coin, so they can't both be confirmed. If it isn't, nothing stops a
    /// payment that the transaction receives from also being claimed by another transaction, so it should be shown
    /// with a warning.
    ///
    /// See [`TradeContext::new`] for which nonces are bound. A payment of a [`LinkedOffer`](crate::LinkedOffer) that
    /// the transaction also asserts isn't bound, since one payment can satisfy both if the pre-split coins are spent
    /// in the same bundle. A royalty payment's nonce is the NFT's launcher id, so it's only bound if the transaction
    /// spends the launcher, by minting the NFT.
    pub nonce_bound: bool,
}

/// What a transaction backs about the payments it asserts, which [`split_asserted_payments`] checks each payment
/// against.
#[derive(Debug, Default, Clone)]
pub struct TradeContext {
    bound_nonces: HashSet<Bytes32>,
    shared_payments: HashSet<SharedPaymentKey>,
    nft_royalties: HashMap<Bytes32, NftRoyalty>,
    settlement_amounts: HashMap<FungibleAsset, u128>,
}

/// Where an NFT's royalty is paid, and how much it is.
#[derive(Debug, Clone, Copy)]
struct NftRoyalty {
    puzzle_hash: Bytes32,
    basis_points: u16,
}

/// An asset that an NFT's trade price, and so its royalty, can be paid in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FungibleAsset {
    Xch,
    Cat {
        asset_id: Bytes32,
        hidden_puzzle_hash: Option<Bytes32>,
    },
}

impl FungibleAsset {
    fn from_asset(asset: ClearSigningAsset) -> Option<Self> {
        match asset {
            ClearSigningAsset::Xch => Some(Self::Xch),
            ClearSigningAsset::Cat {
                asset_id,
                hidden_puzzle_hash,
            } => Some(Self::Cat {
                asset_id,
                hidden_puzzle_hash,
            }),
            #[cfg(feature = "wallet-clear-signing")]
            ClearSigningAsset::Did { .. } | ClearSigningAsset::Option { .. } => None,
            ClearSigningAsset::Nft { .. } => None,
        }
    }
}

impl TradeContext {
    /// Creates the context of the payments asserted by a transaction with the verified spends.
    ///
    /// A nonce is bound if it commits to coins that only this transaction can spend: the coins of the verified spends
    /// that receive a message from the vault, and of the spends of their descendants that can only be spent one way.
    /// Another transaction can't send the same coin a message without making the bundle invalid, and a descendant
    /// can't exist without it. The conditions the vault commits to can't receive another message
    /// ([`DriverError::UnexpectedReceiveMessage`]), which would let the coin's one spend also take another vault
    /// transaction's message to the coin.
    ///
    /// A coin that can be spent another way isn't included. That's a revocable CAT (by its hidden puzzle, or by its p2
    /// puzzle if it's revoked), a [`P2ConditionsOrSingleton`](crate::P2ConditionsOrSingleton) spend that isn't bound
    /// to the vault's message (by its fixed path, see [`CustodyInfo::is_unbound`](crate::CustodyInfo::is_unbound)),
    /// a CAT spend that runs a TAIL that isn't recognized (whose conditions could receive a
    /// message), and a clawback that doesn't receive a message from the vault (by its other paths). For a spend that
    /// receives a message, this is needed: the other spend could receive the messages of any number of vault
    /// transactions. A descendant can only exist once whichever way it's spent, so leaving these out of the
    /// descendants is extra caution, which reports their payments as unbound. A spend that's only verified because the
    /// transaction asserts it isn't included unless it's a descendant, since any number of transactions confirmed
    /// together can assert the same spend.
    ///
    /// The nonce can commit to one of these coins, or to all of them that aren't created by another verified spend,
    /// which are the coins an offer made by the transaction offers. It commits to a set of coins if it's
    /// [`Offer::nonce`] of their ids, or the tree hash of the coins sorted by id, each as a
    /// `(parent_coin_info puzzle_hash amount)` list, which is how chia-blockchain and Cloud Wallet notarize an offer's
    /// requested payments. A single coin's id is also a bound nonce.
    ///
    /// The context has no offered coins yet. Add what the trade offers with [`Self::add_offered`].
    pub fn new(spends: &[VerifiedSpend], issuances: &[Issuance]) -> Self {
        Self::from_exclusive_coins(
            exclusive_spends(spends, issuances)
                .into_iter()
                .map(|spend| spend.asset.coin()),
            &child_coin_ids(spends),
        )
    }

    pub(super) fn from_exclusive_coins(
        coins: impl Iterator<Item = Coin>,
        child_coin_ids: &HashSet<Bytes32>,
    ) -> Self {
        let mut input_coins = Vec::new();
        let mut bound_nonces = HashSet::new();

        for coin in coins {
            if !child_coin_ids.contains(&coin.coin_id()) {
                input_coins.push(coin);
            }

            bound_nonces.insert(coin.coin_id());
            bound_nonces.insert(Offer::nonce(vec![coin.coin_id()]));
            bound_nonces.insert(coin_list_nonce(vec![coin]));
        }

        if !input_coins.is_empty() {
            bound_nonces.insert(Offer::nonce(
                input_coins.iter().map(Coin::coin_id).collect(),
            ));
            bound_nonces.insert(coin_list_nonce(input_coins));
        }

        Self {
            bound_nonces,
            shared_payments: HashSet::new(),
            nft_royalties: HashMap::new(),
            settlement_amounts: HashMap::new(),
        }
    }

    /// Adds a coin that the trade offers (sends to the settlement puzzle, or to a pre-split coin of a linked offer),
    /// with the amount it settles. An amount of XCH or a CAT is part of the trade's value that royalties are checked
    /// against. An NFT isn't part of the value, but it's part of the trade, so its royalty can be paid.
    ///
    /// The transaction and its linked offer are separate trades, so each only has the coins it offers itself.
    pub fn add_offered(&mut self, asset: &ParsedAsset, amount: u64) {
        if let ParsedAsset::Nft(nft) = asset {
            self.nft_royalties.insert(
                nft.info.launcher_id,
                NftRoyalty {
                    puzzle_hash: nft.info.royalty_puzzle_hash,
                    basis_points: nft.info.royalty_basis_points,
                },
            );
        } else if let Some(asset) = FungibleAsset::from_asset(asset_from_parsed(asset)) {
            *self.settlement_amounts.entry(asset).or_default() += u128::from(amount);
        }
    }

    /// Records a payment that's also asserted somewhere else, so that a payment could satisfy both. Its payments
    /// aren't bound, whatever their nonce.
    pub fn add_shared_payment(&mut self, payment: &AssertedNotarizedPayment) {
        self.shared_payments.insert(SharedPaymentKey::new(payment));
    }

    fn is_bound(&self, payment: &AssertedNotarizedPayment) -> bool {
        self.bound_nonces.contains(&payment.notarized_payment.nonce)
            && !self
                .shared_payments
                .contains(&SharedPaymentKey::new(payment))
    }
}

/// A hashable stand-in for an [`AssertedNotarizedPayment`], equal exactly when the payments are, so that checking
/// whether a payment is shared doesn't compare it against every shared payment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SharedPaymentKey {
    asset: ClearSigningAsset,
    nonce: Bytes32,
    payments: Vec<(Bytes32, u64, Option<NodePtr>)>,
}

impl SharedPaymentKey {
    fn new(payment: &AssertedNotarizedPayment) -> Self {
        Self {
            asset: payment.asset,
            nonce: payment.notarized_payment.nonce,
            payments: payment
                .notarized_payment
                .payments
                .iter()
                .map(|payment| {
                    let memos = match payment.memos {
                        Memos::Some(memos) => Some(memos),
                        Memos::None => None,
                    };
                    (payment.puzzle_hash, payment.amount, memos)
                })
                .collect(),
        }
    }
}

/// The verified spends that only this transaction can spend, in no particular order. These are the spends that receive
/// a message from the vault, and the spends of their descendants that can only happen the way they're shown.
fn exclusive_spends<'a>(
    spends: &'a [VerifiedSpend],
    issuances: &[Issuance],
) -> Vec<&'a VerifiedSpend> {
    let unknown_tail_coin_ids: HashSet<Bytes32> = issuances
        .iter()
        .filter(|issuance| matches!(issuance.kind, IssuanceKind::Unknown))
        .map(|issuance| issuance.coin_id)
        .collect();
    let has_one_path = |spend: &VerifiedSpend| {
        (spend.custody.receives_message() || spend.clawback.is_none())
            && !spend.custody.is_unbound()
            && !is_revocable(&spend.asset)
            && !unknown_tail_coin_ids.contains(&spend.asset.coin().coin_id())
    };

    let spends_by_coin_id: HashMap<Bytes32, &VerifiedSpend> = spends
        .iter()
        .map(|spend| (spend.asset.coin().coin_id(), spend))
        .collect();

    let mut exclusive_coin_ids = HashSet::new();
    let mut exclusive_spends = Vec::new();
    let mut stack: Vec<&VerifiedSpend> = spends
        .iter()
        .filter(|spend| spend.custody.receives_message() && has_one_path(spend))
        .collect();

    while let Some(spend) = stack.pop() {
        if !exclusive_coin_ids.insert(spend.asset.coin().coin_id()) {
            continue;
        }

        exclusive_spends.push(spend);

        for child in &spend.children {
            if let Some(&child_spend) = spends_by_coin_id.get(&child.asset.coin().coin_id())
                && has_one_path(child_spend)
            {
                stack.push(child_spend);
            }
        }
    }

    exclusive_spends
}

/// The nonce that chia-blockchain and Cloud Wallet notarize an offer's requested payments with: the tree hash of the
/// offered coins sorted by id, each as a `(parent_coin_info puzzle_hash amount)` list. Unlike [`Offer::nonce`], it
/// hashes the coins rather than their ids, but it commits to the same coins.
fn coin_list_nonce(mut coins: Vec<Coin>) -> Bytes32 {
    coins.sort_by_key(Coin::coin_id);

    coins
        .iter()
        .map(|coin| clvm_list!(coin.parent_coin_info, coin.puzzle_hash, coin.amount))
        .collect::<Vec<_>>()
        .tree_hash()
        .into()
}

/// Asserted payments, split by whether they're paid to the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitAssertedPayments {
    /// Payments to one of the vault's known p2 puzzle hashes.
    pub received_payments: Vec<AssertedPayment>,
    /// Payments to any other puzzle hash.
    pub external_payments: Vec<AssertedPayment>,
}

/// An asset, as identified for clear signing. Unlike an asset id alone, this includes every detail that affects
/// the asset's puzzle hash, so two assets with the same id but different details are different.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClearSigningAsset {
    /// XCH.
    Xch,
    /// A CAT.
    Cat {
        /// The asset id, which is the tree hash of the TAIL.
        asset_id: Bytes32,
        /// The hidden puzzle hash of the revocation layer, or `None` if the CAT isn't revocable. A revocable CAT
        /// can be taken back by its issuer.
        hidden_puzzle_hash: Option<Bytes32>,
    },
    #[cfg(feature = "wallet-clear-signing")]
    /// A DID, identified by its launcher.
    Did {
        /// The singleton launcher coin id.
        launcher_id: Bytes32,
    },
    #[cfg(feature = "wallet-clear-signing")]
    /// An option contract. The settlement puzzle commits to both backing hashes.
    Option {
        /// The singleton launcher coin id.
        launcher_id: Bytes32,
        /// The underlying coin the holder can claim.
        underlying_coin_id: Bytes32,
        /// The delegated exercise puzzle committing to the option terms.
        underlying_delegated_puzzle_hash: Bytes32,
    },
    /// An NFT. Its current owner isn't included, since it doesn't control the NFT.
    Nft {
        /// The launcher id.
        launcher_id: Bytes32,
        /// The metadata.
        metadata: HashedPtr,
        /// The puzzle hash of the metadata updater.
        metadata_updater_puzzle_hash: Bytes32,
        /// The puzzle hash that royalties are paid to.
        royalty_puzzle_hash: Bytes32,
        /// The royalty percentage, where 100 basis points is 1%.
        royalty_basis_points: u16,
    },
}

/// Splits each payment of the asserted notarized payments into received payments (to one of the `p2_puzzle_hashes`)
/// and external payments (to anything else), checking them against the [`TradeContext`] of the transaction.
pub fn split_asserted_payments(
    asserted_payments: &[AssertedNotarizedPayment],
    p2_puzzle_hashes: &HashSet<Bytes32>,
    trade: &TradeContext,
) -> SplitAssertedPayments {
    // An NFT whose payment is asserted is also part of the trade. The settlement coin's puzzle hash commits to its
    // royalty, so the payment can only be made by the NFT with that royalty.
    let mut nft_royalties = trade.nft_royalties.clone();

    for asserted_notarized_payment in asserted_payments {
        if let ClearSigningAsset::Nft {
            launcher_id,
            royalty_puzzle_hash,
            royalty_basis_points,
            ..
        } = asserted_notarized_payment.asset
        {
            nft_royalties.entry(launcher_id).or_insert(NftRoyalty {
                puzzle_hash: royalty_puzzle_hash,
                basis_points: royalty_basis_points,
            });
        }
    }

    // The basis points of the royalty, if the payment could be one, before its amount is checked. A royalty is a
    // share of the trade price, so it can't be more than all of it.
    let royalty_candidate =
        |asserted_notarized_payment: &AssertedNotarizedPayment, payment: &Payment| -> Option<u16> {
            let royalty = nft_royalties.get(&asserted_notarized_payment.notarized_payment.nonce)?;

            (FungibleAsset::from_asset(asserted_notarized_payment.asset).is_some()
                && (1..=10_000).contains(&royalty.basis_points)
                && payment.puzzle_hash == royalty.puzzle_hash)
                .then_some(royalty.basis_points)
        };

    // The value of the trade in each asset, which is what royalties are a share of, and the total of each NFT's
    // royalty payments in each asset. An NFT's royalty is checked as a whole, so that splitting it into several
    // payments doesn't let each of them be as large as the whole royalty.
    let mut trade_values = trade.settlement_amounts.clone();
    let mut royalty_totals: HashMap<(Bytes32, FungibleAsset), u128> = HashMap::new();

    for asserted_notarized_payment in asserted_payments {
        let Some(asset) = FungibleAsset::from_asset(asserted_notarized_payment.asset) else {
            continue;
        };

        for payment in &asserted_notarized_payment.notarized_payment.payments {
            let amount = u128::from(payment.amount);

            if royalty_candidate(asserted_notarized_payment, payment).is_some() {
                *royalty_totals
                    .entry((asserted_notarized_payment.notarized_payment.nonce, asset))
                    .or_default() += amount;
            } else {
                *trade_values.entry(asset).or_default() += amount;
            }
        }
    }

    let mut received_payments = Vec::new();
    let mut external_payments = Vec::new();

    for asserted_notarized_payment in asserted_payments {
        let nonce_bound = trade.is_bound(asserted_notarized_payment);
        let asset = FungibleAsset::from_asset(asserted_notarized_payment.asset);
        let trade_value = asset
            .and_then(|asset| trade_values.get(&asset))
            .copied()
            .unwrap_or_default();
        let royalty_total = asset
            .and_then(|asset| {
                royalty_totals.get(&(asserted_notarized_payment.notarized_payment.nonce, asset))
            })
            .copied()
            .unwrap_or_default();

        for payment in &asserted_notarized_payment.notarized_payment.payments {
            let royalty_basis_points = royalty_candidate(asserted_notarized_payment, payment)
                .filter(|&basis_points| {
                    royalty_total <= trade_value * u128::from(basis_points) / 10_000
                });

            let asserted_payment = AssertedPayment {
                asset: asserted_notarized_payment.asset,
                nonce: asserted_notarized_payment.notarized_payment.nonce,
                payment: payment.clone(),
                royalty_basis_points,
                nonce_bound,
            };

            if p2_puzzle_hashes.contains(&asserted_payment.payment.puzzle_hash) {
                received_payments.push(asserted_payment);
            } else {
                external_payments.push(asserted_payment);
            }
        }
    }

    SplitAssertedPayments {
        received_payments,
        external_payments,
    }
}

/// The revealed requested payments whose puzzle announcements are asserted in the [`Facts`], deduplicated by
/// announcement id (and for NFTs, by payment, since only one coin of an NFT can exist).
///
/// Requested payments are revealed by settlement spends in the [`Reveals`]. A payment is only included if the
/// announcement of a settlement coin of its asset (XCH, or a CAT or NFT whose details were revealed) is asserted,
/// which means the transaction requires the payment to be made. An NFT payment is matched for each current owner that
/// a settlement spend of the NFT was revealed with, since the settlement coin's puzzle hash commits to it (the owner
/// isn't part of the [`ClearSigningAsset`]).
///
/// # Errors
///
/// Returns [`DriverError::UnsupportedAssertedOptionPayment`] if a payment of an option contract is asserted, since this
/// path does not verify option backing.
/// Likewise, returns [`DriverError::UnsupportedAssertedMetadataSingletonPayment`] for an asserted payment of a
/// [`MetadataSingleton`](crate::MetadataSingleton).
///
/// Returns [`DriverError::UnsupportedSingletonPayment`] if an asserted notarized payment of an NFT isn't a
/// single payment with an odd amount. The NFT's settlement coin would pay even amounts in XCH.
pub fn parse_asserted_requested_payments(
    reveals: &Reveals,
    facts: &Facts,
    allocator: &Allocator,
) -> Result<Vec<AssertedNotarizedPayment>, DriverError> {
    match_requested_payments(reveals, allocator, false, |id| {
        facts.is_puzzle_announcement_asserted(id)
    })
}

// The wallet parser also tracks which assertions had no matching payment reveal.
pub(super) fn match_requested_payments(
    reveals: &Reveals,
    allocator: &Allocator,
    wallet_options: bool,
    mut asserted: impl FnMut(Bytes32) -> bool,
) -> Result<Vec<AssertedNotarizedPayment>, DriverError> {
    let mut payments = Vec::new();
    let mut seen_announcements = HashSet::new();

    let requested_payments = reveals.requested_payments();
    let asset_info = reveals.asset_info();

    for notarized_payment in &requested_payments.xch {
        let hash = tree_hash_notarized_payment(allocator, notarized_payment);
        let announcement_id = announcement_id(SETTLEMENT_PAYMENT_HASH.into(), hash);

        if asserted(announcement_id) && seen_announcements.insert(announcement_id) {
            payments.push(AssertedNotarizedPayment {
                asset: ClearSigningAsset::Xch,
                notarized_payment: notarized_payment.clone(),
            });
        }
    }

    for (&asset_id, notarized_payments) in &requested_payments.cats {
        let Some(info) = asset_info.cat(asset_id) else {
            continue;
        };

        let puzzle_hash = CatInfo::new(
            asset_id,
            info.hidden_puzzle_hash,
            SETTLEMENT_PAYMENT_HASH.into(),
        )
        .puzzle_hash();

        for notarized_payment in notarized_payments {
            let hash = tree_hash_notarized_payment(allocator, notarized_payment);
            let announcement_id = announcement_id(puzzle_hash.into(), hash);

            if asserted(announcement_id) && seen_announcements.insert(announcement_id) {
                payments.push(AssertedNotarizedPayment {
                    asset: ClearSigningAsset::Cat {
                        asset_id,
                        hidden_puzzle_hash: info.hidden_puzzle_hash,
                    },
                    notarized_payment: notarized_payment.clone(),
                });
            }
        }
    }

    for (&launcher_id, notarized_payments) in &requested_payments.nfts {
        let Some(info) = asset_info.nft(launcher_id) else {
            continue;
        };

        // The settlement coin's puzzle hash commits to the NFT's current owner, which is whatever the requested
        // payments were revealed with. Each owner is a different settlement coin, whose announcement is checked
        // separately.
        let settlement_puzzle_hashes: Vec<Bytes32> = reveals
            .nft_owners(launcher_id)
            .map(|current_owner| {
                NftInfo::new(
                    launcher_id,
                    info.metadata,
                    info.metadata_updater_puzzle_hash,
                    current_owner,
                    info.royalty_puzzle_hash,
                    info.royalty_basis_points,
                    SETTLEMENT_PAYMENT_HASH.into(),
                )
                .puzzle_hash()
                .into()
            })
            .collect();

        // Only one coin of the NFT can exist, so the same payment can't be made by more than one of its settlement
        // coins, and it's only reported once.
        let mut seen_payments = HashSet::new();

        for notarized_payment in notarized_payments {
            let hash = tree_hash_notarized_payment(allocator, notarized_payment);

            let is_asserted = settlement_puzzle_hashes.iter().any(|&puzzle_hash| {
                let announcement_id = announcement_id(puzzle_hash, hash);
                asserted(announcement_id)
            });

            if is_asserted && seen_payments.insert(hash) {
                // An even amount would be paid in XCH rather than being the NFT, which has an odd amount. Requesting
                // an NFT doesn't need this, so it's refused rather than being reported as a payment of either asset.
                if !pays_singleton(notarized_payment) {
                    return Err(DriverError::UnsupportedSingletonPayment);
                }

                payments.push(AssertedNotarizedPayment {
                    asset: ClearSigningAsset::Nft {
                        launcher_id,
                        metadata: info.metadata,
                        metadata_updater_puzzle_hash: info.metadata_updater_puzzle_hash,
                        royalty_puzzle_hash: info.royalty_puzzle_hash,
                        royalty_basis_points: info.royalty_basis_points,
                    },
                    notarized_payment: notarized_payment.clone(),
                });
            }
        }
    }

    // Only the ordinary wallet verifier checks the backing of matched options.
    // Other callers must still reject an asserted option payment.
    for (&launcher_id, notarized_payments) in &requested_payments.options {
        let Some(info) = asset_info.option(launcher_id) else {
            continue;
        };

        let puzzle_hash = OptionInfo::new(
            launcher_id,
            info.underlying_coin_id,
            info.underlying_delegated_puzzle_hash,
            SETTLEMENT_PAYMENT_HASH.into(),
        )
        .puzzle_hash();

        for notarized_payment in notarized_payments {
            let hash = tree_hash_notarized_payment(allocator, notarized_payment);
            let announcement_id = announcement_id(puzzle_hash.into(), hash);

            if asserted(announcement_id) && seen_announcements.insert(announcement_id) {
                if !wallet_options || !cfg!(feature = "wallet-clear-signing") {
                    return Err(DriverError::UnsupportedAssertedOptionPayment);
                }
                #[cfg(feature = "wallet-clear-signing")]
                payments.push(AssertedNotarizedPayment {
                    asset: ClearSigningAsset::Option {
                        launcher_id,
                        underlying_coin_id: info.underlying_coin_id,
                        underlying_delegated_puzzle_hash: info.underlying_delegated_puzzle_hash,
                    },
                    notarized_payment: notarized_payment.clone(),
                });
            }
        }
    }

    for &id in &reveals.metadata_singleton_announcements {
        if asserted(id) {
            return Err(DriverError::UnsupportedAssertedMetadataSingletonPayment);
        }
    }

    Ok(payments)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_royalty_is_checked_against_the_same_cat(
        #[values(false, true)] price_is_revocable: bool,
    ) {
        let asset_id = Bytes32::new([1; 32]);
        let launcher_id = Bytes32::new([2; 32]);
        let royalty_puzzle_hash = Bytes32::new([3; 32]);
        let nonce = Bytes32::new([4; 32]);

        let cat = ClearSigningAsset::Cat {
            asset_id,
            hidden_puzzle_hash: None,
        };
        let revocable_cat = ClearSigningAsset::Cat {
            asset_id,
            hidden_puzzle_hash: Some(Bytes32::new([5; 32])),
        };

        let payment = |asset, nonce, puzzle_hash, amount| AssertedNotarizedPayment {
            asset,
            notarized_payment: NotarizedPayment::new(
                nonce,
                vec![Payment::new(puzzle_hash, amount, Memos::None)],
            ),
        };

        // The vault receives an NFT with a 50% royalty, and pays the price and the royalty in a CAT. A revocable CAT
        // with the same asset id is a different asset, so a price paid in it isn't the value the royalty is a share of.
        let asserted_payments = [
            payment(
                ClearSigningAsset::Nft {
                    launcher_id,
                    metadata: HashedPtr::NIL,
                    metadata_updater_puzzle_hash: Bytes32::default(),
                    royalty_puzzle_hash,
                    royalty_basis_points: 5000,
                },
                nonce,
                Bytes32::new([6; 32]),
                1,
            ),
            payment(
                if price_is_revocable {
                    revocable_cat
                } else {
                    cat
                },
                nonce,
                Bytes32::new([7; 32]),
                1000,
            ),
            payment(cat, launcher_id, royalty_puzzle_hash, 500),
        ];

        let split = split_asserted_payments(
            &asserted_payments,
            &HashSet::new(),
            &TradeContext::default(),
        );

        let royalty = split
            .external_payments
            .iter()
            .find(|payment| payment.nonce == launcher_id)
            .unwrap();
        assert_eq!(
            royalty.royalty_basis_points,
            (!price_is_revocable).then_some(5000)
        );
    }

    #[test]
    fn test_nft_payment_is_never_a_royalty() {
        let launcher_id = Bytes32::new([1; 32]);
        let royalty_puzzle_hash = Bytes32::new([2; 32]);

        // A payment of the NFT itself, with the NFT's launcher id as the nonce and to its royalty puzzle hash
        let asserted_payments = [AssertedNotarizedPayment {
            asset: ClearSigningAsset::Nft {
                launcher_id,
                metadata: HashedPtr::NIL,
                metadata_updater_puzzle_hash: Bytes32::default(),
                royalty_puzzle_hash,
                royalty_basis_points: 5000,
            },
            notarized_payment: NotarizedPayment::new(
                launcher_id,
                vec![Payment::new(royalty_puzzle_hash, 1, Memos::None)],
            ),
        }];

        let split = split_asserted_payments(
            &asserted_payments,
            &HashSet::new(),
            &TradeContext::default(),
        );

        assert_eq!(split.external_payments.len(), 1);
        assert_eq!(split.external_payments[0].royalty_basis_points, None);
    }

    #[test]
    fn test_shared_payment_key_is_equal_exactly_when_the_payment_is() {
        let mut allocator = Allocator::new();
        let memos = allocator.new_atom(&[1; 32]).unwrap();
        let same_memos = allocator.new_atom(&[1; 32]).unwrap();

        let cat = |hidden_puzzle_hash| ClearSigningAsset::Cat {
            asset_id: Bytes32::new([1; 32]),
            hidden_puzzle_hash,
        };
        let payment = |asset, nonce, puzzle_hash, amount, memos| AssertedNotarizedPayment {
            asset,
            notarized_payment: NotarizedPayment::new(
                Bytes32::new([nonce; 32]),
                vec![Payment::new(Bytes32::new([puzzle_hash; 32]), amount, memos)],
            ),
        };

        let original = payment(cat(None), 2, 3, 4, Memos::Some(memos));
        let variants = [
            original.clone(),
            payment(cat(Some(Bytes32::default())), 2, 3, 4, Memos::Some(memos)),
            payment(ClearSigningAsset::Xch, 2, 3, 4, Memos::Some(memos)),
            payment(cat(None), 5, 3, 4, Memos::Some(memos)),
            payment(cat(None), 2, 5, 4, Memos::Some(memos)),
            payment(cat(None), 2, 3, 5, Memos::Some(memos)),
            payment(cat(None), 2, 3, 4, Memos::Some(same_memos)),
            payment(cat(None), 2, 3, 4, Memos::None),
            payment(cat(None), 2, 3, 4, Memos::Some(NodePtr::NIL)),
            AssertedNotarizedPayment {
                asset: cat(None),
                notarized_payment: NotarizedPayment::new(Bytes32::new([2; 32]), Vec::new()),
            },
            AssertedNotarizedPayment {
                asset: cat(None),
                notarized_payment: NotarizedPayment::new(
                    Bytes32::new([2; 32]),
                    [original.notarized_payment.payments.as_slice(); 2].concat(),
                ),
            },
        ];

        // NFT metadata is compared by tree hash, so equal metadata at a different pointer is the same asset.
        let nft = |metadata| ClearSigningAsset::Nft {
            launcher_id: Bytes32::new([1; 32]),
            metadata,
            metadata_updater_puzzle_hash: Bytes32::default(),
            royalty_puzzle_hash: Bytes32::default(),
            royalty_basis_points: 0,
        };
        let nft_payment = payment(
            nft(HashedPtr::from_ptr(&allocator, memos)),
            2,
            3,
            4,
            Memos::None,
        );
        let same_nft_payment = payment(
            nft(HashedPtr::from_ptr(&allocator, same_memos)),
            2,
            3,
            4,
            Memos::None,
        );
        assert_ne!(memos, same_memos);
        assert_eq!(nft_payment, same_nft_payment);
        assert!(
            HashSet::from([SharedPaymentKey::new(&nft_payment)])
                .contains(&SharedPaymentKey::new(&same_nft_payment))
        );

        for variant in &variants {
            assert_eq!(
                SharedPaymentKey::new(variant) == SharedPaymentKey::new(&original),
                *variant == original,
                "{variant:?}"
            );
        }
    }

    #[test]
    fn test_shared_payments_are_looked_up_without_comparing_each() {
        let nonce = Bytes32::new([1; 32]);
        let count: u64 = 100_000;

        let payment = |amount| AssertedNotarizedPayment {
            asset: ClearSigningAsset::Xch,
            notarized_payment: NotarizedPayment::new(
                nonce,
                vec![Payment::new(Bytes32::default(), amount, Memos::None)],
            ),
        };

        let mut trade = TradeContext::default();
        trade.bound_nonces.insert(nonce);

        for amount in 0..count {
            trade.add_shared_payment(&payment(amount));
        }

        // Comparing each payment against each shared payment would take 10^10 comparisons. The time is checked as
        // it goes, so that a regression fails within the limit rather than after running them all.
        let start = Instant::now();

        for amount in 0..count {
            assert!(!trade.is_bound(&payment(amount)));
            assert!(trade.is_bound(&payment(count + amount)));
            assert!(start.elapsed() < Duration::from_secs(10));
        }
    }
}
