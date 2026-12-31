use std::num::NonZeroU64;

use anyhow::Result;
use chia_protocol::{Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::Memos;
use chia_sdk_test::Simulator;
use chia_sdk_types::Conditions;
use clvm_traits::clvm_quote;
use clvm_utils::ToTreeHash;
use rstest::rstest;

use super::tests::{
    AssetKind, IssuedAsset, P2ConditionsOrSingletonReveal, asset_flow, issue_asset,
};
use crate::{
    ClawbackV2, ClearSigningAsset, ClearSigningOptions, CustodyInfo, Deltas, DriverError, Id,
    Layer, P2ConditionsOrSingleton, P2ConditionsOrSingletonVersion, P2OneOfManyLayer, PartialOffer,
    PartialOfferAsset, PartialOfferBundle, PartialOfferInfo, RevealedCoinSpend, Reveals, Spend,
    SpendContext, Spends, TestP2Puzzle, TestVault, TransferType, VaultTransaction,
    iter_final_children, parse_spend, parse_vault_transaction,
    parse_vault_transaction_with_options,
};

fn nz(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn partial_offer_asset(asset_id: Option<Bytes32>, hidden: Option<Bytes32>) -> PartialOfferAsset {
    match asset_id {
        Some(asset_id) => PartialOfferAsset::Cat {
            asset_id,
            hidden_puzzle_hash: hidden,
        },
        None => PartialOfferAsset::Xch,
    }
}

fn clear_signing_asset(asset: PartialOfferAsset) -> ClearSigningAsset {
    match asset {
        PartialOfferAsset::Xch => ClearSigningAsset::Xch,
        PartialOfferAsset::Cat {
            asset_id,
            hidden_puzzle_hash,
        } => ClearSigningAsset::Cat {
            asset_id,
            hidden_puzzle_hash,
        },
    }
}

/// A partial offer that Alice's vault created on chain, and Bob's vault, which holds the requested asset.
struct Setup {
    sim: Simulator,
    ctx: SpendContext,
    alice: TestVault,
    bob: TestVault,
    offered_id: Id,
    info: PartialOfferInfo,
    partial_offer: PartialOffer,
}

const OFFERED: u64 = 1000;
const REQUESTED: u64 = 400;

/// The partial offer's terms, with every optional term set.
fn terms(
    offered_asset: PartialOfferAsset,
    requested_asset: PartialOfferAsset,
    maker_puzzle_hash: Bytes32,
) -> PartialOfferInfo {
    PartialOfferInfo::from_amounts(
        offered_asset,
        requested_asset,
        maker_puzzle_hash,
        nz(OFFERED),
        nz(REQUESTED),
    )
    .with_min_requested_amount(nz(20))
    .with_required_fee(5)
    .with_expiration(u64::MAX)
}

/// Alice's vault issues the offered asset, and Bob's vault the requested asset. If neither is XCH, Bob's is a CAT.
fn setup(offered: AssetKind, requested: AssetKind) -> Result<(Setup, VaultTransaction, Reveals)> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 10_000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 2000)?;

    let IssuedAsset {
        id: offered_id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, offered, OFFERED)?;
    let offered_asset = partial_offer_asset(asset_id, hidden_puzzle_hash);

    let IssuedAsset {
        asset_id,
        hidden_puzzle_hash,
        ..
    } = issue_asset(&mut sim, &mut ctx, &bob, requested, 1000)?;
    let requested_asset = partial_offer_asset(asset_id, hidden_puzzle_hash);

    let info = terms(offered_asset, requested_asset, alice.p2_puzzle_hash);

    let memos = info.creation_memos(&mut ctx)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[crate::Action::send(
            offered_id,
            info.p2_puzzle_hash(),
            OFFERED,
            memos,
        )],
    )?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_partial_offer(info);
    let unparsed = reveals.clone();
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // The maker's spend bundle is a valid partial offer, with the memos that let it be found.
    let bundle = PartialOfferBundle::from_maker_spend_bundle(&mut ctx, result.spend_bundle, info)?;
    let partial_offer = *bundle.partial_offer();

    Ok((
        Setup {
            sim,
            ctx,
            alice,
            bob,
            offered_id,
            info,
            partial_offer,
        },
        tx,
        unparsed,
    ))
}

#[rstest]
#[case::xch_for_cat(AssetKind::Xch, AssetKind::Cat)]
#[case::xch_for_revocable_cat(AssetKind::Xch, AssetKind::RevocableCat)]
#[case::cat_for_xch(AssetKind::Cat, AssetKind::Xch)]
#[case::revocable_cat_for_xch(AssetKind::RevocableCat, AssetKind::Xch)]
fn test_clear_signing_create_partial_offer(
    #[case] offered: AssetKind,
    #[case] requested: AssetKind,
) -> Result<()> {
    let (setup, tx, _) = setup(offered, requested)?;
    let info = setup.info;

    let children: Vec<_> = tx
        .spends
        .iter()
        .flat_map(|spend| &spend.children)
        .filter(|child| child.transfer_type != TransferType::Sent)
        .collect();
    assert_eq!(children.len(), 1);

    let child = children[0];
    assert_eq!(child.transfer_type, TransferType::PartialOffer(info));
    assert_eq!(child.asset.coin(), setup.partial_offer.coin);
    assert_eq!(child.memos.p2_puzzle_hash, info.p2_puzzle_hash());

    // The terms are all there, including the hidden puzzle hash of a revocable requested asset.
    let TransferType::PartialOffer(terms) = &child.transfer_type else {
        unreachable!();
    };
    assert_eq!(terms.maker_puzzle_hash, setup.alice.p2_puzzle_hash);
    assert_eq!(terms.min_requested_amount.get(), 20);
    assert_eq!(terms.required_fee, Some(5));
    assert_eq!(terms.expiration, Some(u64::MAX));
    assert_eq!(terms.requested_amount(OFFERED), Some(REQUESTED));
    assert_eq!(
        matches!(
            terms.requested_asset,
            PartialOfferAsset::Cat {
                hidden_puzzle_hash: Some(_),
                ..
            }
        ),
        requested == AssetKind::RevocableCat
    );

    // The offered amount leaves the vault as an output (along with any change), so nothing is unaccounted for.
    let flow = asset_flow(&tx.asset_flows, clear_signing_asset(info.offered_asset)).unwrap();
    assert!(flow.input_amount >= u128::from(OFFERED));
    if cfg!(feature = "clear-signing-core") && offered == AssetKind::RevocableCat {
        assert_eq!(flow.output_amount, 0);
        assert_eq!(flow.unaccounted_amount, flow.input_amount);
    } else {
        assert_eq!(flow.output_amount, flow.input_amount);
        assert_eq!(flow.unaccounted_amount, 0);
    }

    Ok(())
}

/// Without the reveal, the partial offer is a send to an unknown puzzle hash.
#[test]
fn test_clear_signing_create_unrevealed_partial_offer() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 10_000)?;
    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Cat {
            asset_id: Bytes32::new([1; 32]),
            hidden_puzzle_hash: None,
        },
        alice.p2_puzzle_hash,
    );

    let memos = info.creation_memos(&mut ctx)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[crate::Action::send(
            Id::Xch,
            info.p2_puzzle_hash(),
            OFFERED,
            memos,
        )],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let child = tx.spends[0]
        .children
        .iter()
        .find(|child| child.memos.p2_puzzle_hash == info.p2_puzzle_hash())
        .unwrap();
    assert_eq!(child.transfer_type, TransferType::Sent);

    Ok(())
}

/// Sends the asset to the p2 puzzle hash of the partial offer from Alice's vault, revealing the terms (which may not
/// be the partial offer's), and parses the transaction.
fn create_with_reveal(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &TestVault,
    id: Id,
    p2_puzzle_hash: Bytes32,
    revealed: PartialOfferInfo,
) -> Result<std::result::Result<VaultTransaction, DriverError>> {
    let memos = revealed.creation_memos(ctx)?;
    let result = alice.spend(
        sim,
        ctx,
        &[crate::Action::send(id, p2_puzzle_hash, OFFERED, memos)],
    )?;

    let mut reveals = Reveals::from_coin_spends(ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_partial_offer(revealed);

    Ok(parse_vault_transaction(
        reveals,
        ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    ))
}

/// A partial offer whose requested asset is paid to someone else can't be shown as the vault's offer.
#[test]
fn test_clear_signing_create_partial_offer_wrong_maker() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 5000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Cat {
            asset_id: Bytes32::new([1; 32]),
            hidden_puzzle_hash: None,
        },
        bob.p2_puzzle_hash,
    );

    let result = create_with_reveal(
        &mut sim,
        &mut ctx,
        &alice,
        Id::Xch,
        info.p2_puzzle_hash(),
        info,
    )?;
    assert!(matches!(
        result.unwrap_err(),
        DriverError::WrongPartialOfferMaker
    ));

    // A maker at another nonce of the vault is accepted once the nonce is revealed.
    let maker = crate::P2Singleton::new(alice.info.launcher_id, 3)
        .tree_hash()
        .into();
    let info = PartialOfferInfo {
        maker_puzzle_hash: maker,
        ..info
    };
    let memos = info.creation_memos(&mut ctx)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[crate::Action::send(
            Id::Xch,
            info.p2_puzzle_hash(),
            OFFERED,
            memos,
        )],
    )?;

    for reveal_nonce in [false, true] {
        let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
        reveals.reveal_partial_offer(info);
        if reveal_nonce {
            reveals.reveal_vault_nonce(3);
        }
        let parsed = parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
        );

        if reveal_nonce {
            assert!(parsed.is_ok());
        } else {
            assert!(matches!(
                parsed.unwrap_err(),
                DriverError::WrongPartialOfferMaker
            ));
        }
    }

    Ok(())
}

/// Terms whose offered asset doesn't produce the coin's puzzle hash are rejected, even though the p2 puzzle hash
/// matches. Terms that differ in anything else don't match the p2 puzzle hash, so the coin is a plain send.
#[rstest]
#[case::xch_terms_for_cat(AssetKind::Cat, PartialOfferAsset::Xch)]
#[case::cat_terms_for_xch(AssetKind::Xch, PartialOfferAsset::Cat { asset_id: Bytes32::new([9; 32]), hidden_puzzle_hash: None })]
#[case::non_revocable_terms_for_revocable_cat(AssetKind::RevocableCat, PartialOfferAsset::Cat { asset_id: Bytes32::default(), hidden_puzzle_hash: None })]
fn test_clear_signing_create_partial_offer_wrong_asset(
    #[case] kind: AssetKind,
    #[case] revealed_asset: PartialOfferAsset,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 5000)?;
    let IssuedAsset { id, asset_id, .. } =
        issue_asset(&mut sim, &mut ctx, &alice, kind, 2 * OFFERED)?;

    // The issued revocable CAT's asset id isn't known up front, so it's filled in here.
    let revealed_asset = match (revealed_asset, asset_id) {
        (
            PartialOfferAsset::Cat {
                hidden_puzzle_hash, ..
            },
            Some(asset_id),
        ) if kind == AssetKind::RevocableCat => PartialOfferAsset::Cat {
            asset_id,
            hidden_puzzle_hash,
        },
        (asset, _) => asset,
    };

    let info = terms(revealed_asset, PartialOfferAsset::Xch, alice.p2_puzzle_hash);

    let result = create_with_reveal(&mut sim, &mut ctx, &alice, id, info.p2_puzzle_hash(), info)?;
    assert!(matches!(
        result.unwrap_err(),
        DriverError::WrongPartialOfferPuzzleHash
    ));

    // Different terms with the same offered asset don't match the coin at all.
    let other = PartialOfferInfo {
        min_requested_amount: nz(21),
        ..info
    };
    let tx = create_with_reveal(&mut sim, &mut ctx, &alice, id, info.p2_puzzle_hash(), other)??;
    assert!(
        tx.spends
            .iter()
            .flat_map(|spend| &spend.children)
            .all(|child| child.transfer_type == TransferType::Sent)
    );

    Ok(())
}

/// Alice's vault claws back the partial offer with its maker path, sending it back to itself.
fn claw_back(
    setup: &mut Setup,
    coin_spends: impl FnOnce(Vec<CoinSpend>) -> Vec<CoinSpend>,
    reveal: bool,
) -> Result<(
    std::result::Result<VaultTransaction, DriverError>,
    SpendBundle,
    Spend,
)> {
    let Setup {
        sim,
        ctx,
        alice,
        offered_id,
        info,
        partial_offer,
        ..
    } = setup;

    alice.p2_puzzles.insert(
        info.p2_puzzle_hash().into(),
        TestP2Puzzle::PartialOffer(*info),
    );

    let amount = partial_offer.coin.amount;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    match partial_offer.cat() {
        Some(cat) => spends.add(cat),
        None => spends.add(partial_offer.coin),
    }

    let actions = [crate::Action::send(
        *offered_id,
        alice.p2_puzzle_hash,
        amount,
        Memos::None,
    )];
    let result = alice.partial_custom_spend(sim, ctx, &actions, spends, Conditions::new())?;

    let mut reveals =
        Reveals::from_coin_spends(ctx, &coin_spends(result.spend_bundle.coin_spends.clone()))?;
    if reveal {
        reveals.reveal_partial_offer(*info);
    }

    let tx = parse_vault_transaction(reveals, ctx, alice.info.launcher_id, result.delegated_spend);

    Ok((tx, result.spend_bundle, result.delegated_spend))
}

#[rstest]
#[case::xch(AssetKind::Xch)]
#[case::cat(AssetKind::Cat)]
#[case::revocable_cat(AssetKind::RevocableCat)]
fn test_clear_signing_cancel_partial_offer(#[case] offered: AssetKind) -> Result<()> {
    let (mut setup, ..) = setup(offered, AssetKind::Xch)?;
    let info = setup.info;

    // Without the reveal, the vault authorizes the spend of a coin whose p2 puzzle isn't recognized.
    let (tx, ..) = claw_back(&mut setup, |coin_spends| coin_spends, false)?;
    assert!(matches!(tx.unwrap_err(), DriverError::InvalidLinkedCustody));

    let (tx, spend_bundle, _) = claw_back(&mut setup, |coin_spends| coin_spends, true)?;
    let tx = tx?;
    setup.sim.new_transaction(spend_bundle)?;

    let spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == setup.partial_offer.coin)
        .unwrap();
    assert_eq!(spend.partial_offer, Some(info));
    assert!(matches!(spend.custody, CustodyInfo::P2Singleton(_)));
    assert_eq!(spend.children.len(), 1);

    // The value goes back to the vault.
    let child = &spend.children[0];
    assert_eq!(child.transfer_type, TransferType::Sent);
    assert_eq!(child.memos.p2_puzzle_hash, setup.alice.p2_puzzle_hash);
    assert_eq!(child.asset.coin().amount, OFFERED);
    assert!(tx.p2_puzzle_hashes.contains(&child.memos.p2_puzzle_hash));

    let flow = asset_flow(&tx.asset_flows, clear_signing_asset(info.offered_asset)).unwrap();
    assert_eq!(flow.input_amount, u128::from(OFFERED));
    if cfg!(feature = "clear-signing-core") && offered == AssetKind::RevocableCat {
        assert_eq!(flow.output_amount, 0);
        assert_eq!(flow.unaccounted_amount, flow.input_amount);
    } else {
        assert_eq!(flow.output_amount, flow.input_amount);
        assert_eq!(flow.unaccounted_amount, 0);
    }

    Ok(())
}

/// After a partial fill, the remainder is a partial offer coin with the same terms, which the maker cancels the same
/// way.
#[rstest]
#[case::xch(AssetKind::Xch)]
#[case::cat(AssetKind::Cat)]
#[case::revocable_cat(AssetKind::RevocableCat)]
fn test_clear_signing_cancel_partial_offer_remainder(#[case] offered: AssetKind) -> Result<()> {
    let requested = if offered == AssetKind::Xch {
        AssetKind::Cat
    } else {
        AssetKind::Xch
    };
    let (mut setup, ..) = setup(offered, requested)?;
    let info = setup.info;

    let (_, spend_bundle, offered_amount, _) = take(&mut setup, 100, false, |cs| cs)?;
    setup.sim.new_transaction(spend_bundle)?;
    let remainder = setup.partial_offer.child(100).unwrap();
    assert_eq!(remainder.coin.amount, OFFERED - offered_amount);
    setup.partial_offer = remainder;

    let (tx, spend_bundle, _) = claw_back(&mut setup, |coin_spends| coin_spends, true)?;
    let tx = tx?;
    setup.sim.new_transaction(spend_bundle)?;

    let spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == remainder.coin)
        .unwrap();
    assert_eq!(spend.partial_offer, Some(info));
    assert_eq!(spend.children.len(), 1);
    assert_eq!(spend.children[0].transfer_type, TransferType::Sent);
    assert_eq!(
        spend.children[0].memos.p2_puzzle_hash,
        setup.alice.p2_puzzle_hash
    );

    let flow = asset_flow(&tx.asset_flows, clear_signing_asset(info.offered_asset)).unwrap();
    assert_eq!(flow.input_amount, u128::from(remainder.coin.amount));
    if cfg!(feature = "clear-signing-core") && offered == AssetKind::RevocableCat {
        assert_eq!(flow.output_amount, 0);
        assert_eq!(flow.unaccounted_amount, flow.input_amount);
    } else {
        assert_eq!(flow.output_amount, flow.input_amount);
        assert_eq!(flow.unaccounted_amount, 0);
    }

    Ok(())
}

/// The vault's message to a partial offer coin can't be received by its fill path, so revealing a fill instead of the
/// clawback is rejected rather than shown as the vault's spend.
#[test]
fn test_clear_signing_cancel_partial_offer_revealed_as_fill() -> Result<()> {
    let (mut setup, ..) = setup(AssetKind::Xch, AssetKind::Cat)?;
    let partial_offer = setup.partial_offer;

    let fill = partial_offer.fill_spend(&mut setup.ctx, REQUESTED)?;
    let fill = CoinSpend::new(
        partial_offer.coin,
        setup.ctx.serialize(&fill.puzzle)?,
        setup.ctx.serialize(&fill.solution)?,
    );

    let (tx, ..) = claw_back(
        &mut setup,
        |coin_spends| {
            coin_spends
                .into_iter()
                .map(|coin_spend| {
                    if coin_spend.coin == partial_offer.coin {
                        fill.clone()
                    } else {
                        coin_spend
                    }
                })
                .collect()
        },
        true,
    )?;
    assert!(matches!(tx.unwrap_err(), DriverError::InvalidLinkedCustody));

    Ok(())
}

/// Terms that produce the coin's p2 puzzle hash but not its full puzzle hash are rejected when the vault spends it.
#[test]
fn test_clear_signing_cancel_partial_offer_wrong_asset() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 10_000)?;
    let IssuedAsset { id, asset_id, .. } =
        issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, OFFERED)?;

    // The CAT is locked in a partial offer whose terms say that it offers XCH.
    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        alice.p2_puzzle_hash,
    );
    let memos = info.creation_memos(&mut ctx)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[crate::Action::send(
            id,
            info.p2_puzzle_hash(),
            OFFERED,
            memos,
        )],
    )?;
    let cat = result.outputs.cats[&id]
        .iter()
        .find(|cat| cat.info.p2_puzzle_hash == info.p2_puzzle_hash())
        .copied()
        .unwrap();
    assert_eq!(asset_id, Some(cat.info.asset_id));

    alice.p2_puzzles.insert(
        info.p2_puzzle_hash().into(),
        TestP2Puzzle::PartialOffer(info),
    );

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(cat);
    let actions = [crate::Action::send(
        id,
        alice.p2_puzzle_hash,
        OFFERED,
        Memos::None,
    )];
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_partial_offer(info);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );
    assert!(matches!(
        tx.unwrap_err(),
        DriverError::WrongPartialOfferPuzzleHash
    ));

    Ok(())
}

/// A maker path that anyone can spend (a quoted list of conditions) isn't trusted, since the fill path could be
/// spent instead to satisfy the same `ASSERT_CONCURRENT_SPEND`. Neither path is parsed with custody.
#[test]
fn test_clear_signing_partial_offer_maker_path_without_message() -> Result<()> {
    let mut ctx = SpendContext::new();

    let maker_conditions = Conditions::new().create_coin(Bytes32::new([2; 32]), 1, Memos::None);
    let maker_puzzle = ctx.alloc(&clvm_quote!(maker_conditions))?;
    let maker_puzzle_hash: Bytes32 = ctx.tree_hash(maker_puzzle).into();

    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        maker_puzzle_hash,
    );
    let coin = Coin::new(Bytes32::new([3; 32]), info.puzzle_hash(), OFFERED);
    let partial_offer = PartialOffer::new(coin, None, info);

    let mut reveals = Reveals::default();
    reveals.reveal_partial_offer(info);

    let maker_spend =
        partial_offer.claw_back_spend(&mut ctx, Spend::new(maker_puzzle, clvmr::NodePtr::NIL))?;
    let fill_spend = partial_offer.fill_spend(&mut ctx, 20)?;

    for spend in [maker_spend, fill_spend] {
        let puzzle = crate::Puzzle::parse(&ctx, spend.puzzle);
        let parsed = parse_spend(
            &mut reveals,
            &mut ctx,
            &RevealedCoinSpend {
                coin,
                puzzle,
                solution: spend.solution,
            },
        )?;
        assert!(parsed.custody.is_none());
        assert_eq!(parsed.partial_offer, None);
    }

    Ok(())
}

/// A maker path that is a revealed `P2ConditionsOrSingleton`, spent with its singleton path, receives the vault's
/// message, so the cancel is parsed with its custody. Whether that custody is bound to the message is decided by the
/// `P2ConditionsOrSingleton`'s own reveal, as for any other coin, since the partial offer's fill path can't receive it.
#[rstest]
fn test_clear_signing_partial_offer_p2_conditions_or_singleton_maker(
    #[values(false, true)] reveal_fixed_path: bool,
) -> Result<()> {
    let mut ctx = SpendContext::new();

    let launcher_id = Bytes32::new([1; 32]);
    let conditions_hash = Bytes32::new([2; 32]);
    let quoted_conditions_hash = clvm_quote!(clvm_utils::TreeHash::from(conditions_hash))
        .tree_hash()
        .into();
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        launcher_id,
        0,
        quoted_conditions_hash,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        p2.tree_hash().into(),
    );
    let coin = Coin::new(Bytes32::new([3; 32]), info.puzzle_hash(), OFFERED);

    let mut reveals = Reveals::default();
    reveals.reveal_partial_offer(info);
    if reveal_fixed_path {
        reveals.reveal_p2_conditions_or_singleton_fixed_path(p2, conditions_hash)?;
    } else {
        reveals.reveal_p2_conditions_or_singleton(p2);
    }

    let conditions = Conditions::new().create_coin(Bytes32::new([4; 32]), OFFERED, Memos::None);
    let delegated_spend = ctx.delegated_spend(conditions)?;
    let maker_spend = p2.p2_singleton_spend(&mut ctx, Bytes32::new([5; 32]), 1, delegated_spend)?;
    let spend = PartialOffer::new(coin, None, info).claw_back_spend(&mut ctx, maker_spend)?;

    let puzzle = crate::Puzzle::parse(&ctx, spend.puzzle);
    let parsed = parse_spend(
        &mut reveals,
        &mut ctx,
        &RevealedCoinSpend {
            coin,
            puzzle,
            solution: spend.solution,
        },
    )?;
    let Some(CustodyInfo::P2ConditionsOrSingleton(custody)) = parsed.custody else {
        panic!("expected the maker's custody, got {:?}", parsed.custody);
    };
    assert_eq!(custody.launcher_id, launcher_id);
    assert_eq!(custody.p2_puzzle_hash, p2.tree_hash().into());
    assert_eq!(custody.is_message_bound(), reveal_fixed_path);
    assert_eq!(parsed.partial_offer, Some(info));

    Ok(())
}

/// The vault cancels a partial offer whose maker is one of its `P2ConditionsOrSingleton` puzzles. The partial offer
/// doesn't change how the maker's spend is trusted: unless its fixed path is revealed as a fixed puzzle member, the
/// fixed path could receive the vault's message instead, so the cancel is rejected, or (if allowed) its children and
/// conditions aren't relied on.
#[rstest]
fn test_clear_signing_cancel_partial_offer_p2_conditions_or_singleton_maker(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
    #[values(false, true)] allow_unbound: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 2000)?;

    let fixed_conditions =
        Conditions::new().create_coin(alice.p2_puzzle_hash, OFFERED, Memos::None);
    let fixed_spend = ctx.delegated_spend(fixed_conditions.clone())?;
    let quoted_conditions_hash = ctx.tree_hash(fixed_spend.puzzle).into();
    let fixed_conditions = ctx.alloc(&fixed_conditions)?;
    let conditions_hash = ctx.tree_hash(fixed_conditions).into();
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        quoted_conditions_hash,
        version,
    );

    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        p2.tree_hash().into(),
    );
    let memos = info.creation_memos(&mut ctx)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[crate::Action::send(
            Id::Xch,
            info.p2_puzzle_hash(),
            OFFERED,
            memos,
        )],
    )?;
    let coin = result
        .outputs
        .xch
        .iter()
        .copied()
        .find(|coin| coin.puzzle_hash == info.puzzle_hash())
        .unwrap();

    alice
        .p2_puzzles
        .insert(p2.tree_hash(), TestP2Puzzle::P2ConditionsOrSingleton(p2));
    alice.p2_puzzles.insert(
        info.p2_puzzle_hash().into(),
        TestP2Puzzle::PartialOffer(info),
    );

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(coin);
    spends
        .conditions
        .required
        .push(chia_sdk_types::Condition::assert_my_coin_id(coin.coin_id()));
    let actions = [crate::Action::send(
        Id::Xch,
        alice.p2_puzzle_hash,
        OFFERED,
        Memos::None,
    )];
    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_partial_offer(info);
    reveal.reveal(&mut reveals, p2, conditions_hash)?;

    let tx = parse_vault_transaction_with_options(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
        ClearSigningOptions {
            allow_unbound_p2_conditions_or_singleton_spends: allow_unbound,
        },
    );

    let is_message_bound = reveal.is_message_bound(version);

    if !is_message_bound && !allow_unbound {
        assert!(matches!(
            tx.unwrap_err(),
            DriverError::UnboundP2ConditionsOrSingletonSpend
        ));
        return Ok(());
    }

    let tx = tx?;
    sim.new_transaction(result.spend_bundle)?;

    let spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == coin)
        .unwrap();
    assert_eq!(spend.partial_offer, Some(info));
    assert_eq!(spend.custody.is_message_bound(), is_message_bound);
    assert_eq!(spend.children.len(), 1);

    // The value only goes back to the vault if the spend is bound to the vault's message.
    let flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).unwrap();
    let (output_amount, unaccounted_amount) = if is_message_bound {
        (OFFERED, 0)
    } else {
        (0, OFFERED)
    };
    assert_eq!(flow.output_amount, u128::from(output_amount));
    assert_eq!(flow.unaccounted_amount, u128::from(unaccounted_amount));
    assert_eq!(
        iter_final_children(&tx.spends).count(),
        usize::from(is_message_bound)
    );

    Ok(())
}

/// A clawback or another partial offer inside a partial offer's maker path isn't supported.
#[rstest]
fn test_clear_signing_nested_partial_offer(
    #[values(false, true)] nested_offer: bool,
) -> Result<()> {
    let mut ctx = SpendContext::new();

    let clawback = ClawbackV2::new(Bytes32::new([1; 32]), Bytes32::new([2; 32]), 1000, 1, false);
    let inner = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        Bytes32::new([4; 32]),
    );

    let mut reveals = Reveals::default();

    // The inner solution doesn't matter, since nesting is checked before the maker's puzzle is parsed.
    let (maker_puzzle_hash, maker_puzzle) = if nested_offer {
        reveals.reveal_partial_offer(inner);
        let puzzle =
            P2OneOfManyLayer::new(inner.merkle_tree().root()).construct_puzzle(&mut ctx)?;
        (inner.p2_puzzle_hash(), puzzle)
    } else {
        reveals.reveal_clawback(clawback);
        let puzzle = clawback.into_1_of_n().construct_puzzle(&mut ctx)?;
        (clawback.tree_hash().into(), puzzle)
    };

    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        maker_puzzle_hash,
    );
    let coin = Coin::new(Bytes32::new([3; 32]), info.puzzle_hash(), OFFERED);
    reveals.reveal_partial_offer(info);

    let spend = PartialOffer::new(coin, None, info)
        .claw_back_spend(&mut ctx, Spend::new(maker_puzzle, clvmr::NodePtr::NIL))?;

    let puzzle = crate::Puzzle::parse(&ctx, spend.puzzle);
    let parsed = parse_spend(
        &mut reveals,
        &mut ctx,
        &RevealedCoinSpend {
            coin,
            puzzle,
            solution: spend.solution,
        },
    );
    assert!(matches!(
        parsed.unwrap_err(),
        DriverError::NestedPartialOffer
    ));

    Ok(())
}

/// Bob's vault fills part of the partial offer.
fn take(
    setup: &mut Setup,
    requested_amount: u64,
    reveal_fill: bool,
    order: impl Fn(Vec<CoinSpend>) -> Vec<CoinSpend>,
) -> Result<(VaultTransaction, SpendBundle, u64, Spend)> {
    let Setup {
        sim,
        ctx,
        bob,
        info,
        partial_offer,
        ..
    } = setup;

    let fill = PartialOfferBundle::from_coin(*partial_offer).fill(ctx, requested_amount)?;
    let offered_amount = fill.offered_amount;
    let actions = fill.actions();

    let mut spends = Spends::new(bob.p2_puzzle_hash);
    spends.add(fill.offer.offered_coins().clone());
    bob.select_coins(sim, &mut spends, &Deltas::from_actions(&actions))?;

    let result = bob.partial_custom_spend(sim, ctx, &actions, spends, Conditions::new())?;
    let spend_bundle = fill.offer.take(result.spend_bundle.clone());

    // The taker's own spends are what's normally revealed, but revealing the fill and the partial offer too doesn't
    // change anything.
    let coin_spends = if reveal_fill {
        spend_bundle.coin_spends.clone()
    } else {
        result.spend_bundle.coin_spends
    };

    let mut reveals = Reveals::default();
    if reveal_fill {
        reveals.reveal_partial_offer(*info);
    }
    for coin_spend in order(coin_spends) {
        reveals.reveal_coin_spend(ctx, &coin_spend)?;
    }

    let tx = parse_vault_transaction(reveals, ctx, bob.info.launcher_id, result.delegated_spend)?;

    Ok((tx, spend_bundle, offered_amount, result.delegated_spend))
}

#[rstest]
#[case::xch_for_cat(AssetKind::Xch, AssetKind::Cat)]
#[case::xch_for_revocable_cat(AssetKind::Xch, AssetKind::RevocableCat)]
#[case::cat_for_xch(AssetKind::Cat, AssetKind::Xch)]
#[case::revocable_cat_for_xch(AssetKind::RevocableCat, AssetKind::Xch)]
fn test_clear_signing_take_partial_offer(
    #[case] offered: AssetKind,
    #[case] requested: AssetKind,
    #[values(false, true)] reveal_fill: bool,
) -> Result<()> {
    let (mut setup, ..) = setup(offered, requested)?;
    let info = setup.info;

    let (tx, spend_bundle, offered_amount, _) = take(&mut setup, 100, reveal_fill, |cs| cs)?;
    setup.sim.new_transaction(spend_bundle)?;
    assert_eq!(offered_amount, 250);

    // Nothing about the partial offer coin is verified, since the vault doesn't authorize its spend.
    assert!(tx.spends.iter().all(
        |spend| spend.asset.coin() != setup.partial_offer.coin && spend.partial_offer.is_none()
    ));

    // The vault receives the offered amount, and pays the requested amount to the maker.
    let offered_asset = clear_signing_asset(info.offered_asset);
    let requested_asset = clear_signing_asset(info.requested_asset);

    let received: u128 = tx
        .received_payments
        .iter()
        .filter(|payment| payment.asset == offered_asset)
        .map(|payment| u128::from(payment.payment.amount))
        .sum();
    assert_eq!(received, 250);

    // The action system claims the payout with the settlement coin's id as the nonce, which the partial offer coin's
    // fill creates rather than the vault, so any transaction can assert the same payout and it isn't bound.
    assert!(
        tx.received_payments
            .iter()
            .all(|payment| !payment.nonce_bound)
    );

    let paid: Vec<_> = tx
        .external_payments
        .iter()
        .filter(|payment| payment.asset == requested_asset)
        .collect();
    assert_eq!(paid.len(), 1);
    assert_eq!(paid[0].payment.puzzle_hash, info.maker_puzzle_hash);
    assert_eq!(paid[0].payment.amount, 100);

    let flow = asset_flow(&tx.asset_flows, requested_asset).unwrap();
    assert_eq!(flow.paid_amount, 100);

    let flow = asset_flow(&tx.asset_flows, offered_asset).unwrap();
    assert_eq!(flow.received_amount, 250);

    // The fill's required fee is left over by the vault without being reserved, since the fill path reserves it. Anyone
    // can replace the fill path, so its reserved fee isn't trusted, and the fee shows as unaccounted XCH.
    assert_eq!(tx.reserved_fee, 0);
    for flow in &tx.asset_flows {
        let expected = if cfg!(feature = "clear-signing-core")
            && requested == AssetKind::RevocableCat
            && flow.asset == requested_asset
        {
            flow.input_amount - 100
        } else if flow.asset == ClearSigningAsset::Xch {
            u128::from(info.required_fee.unwrap())
        } else {
            0
        };
        assert_eq!(flow.unaccounted_amount, expected);
    }

    Ok(())
}

/// Removes the allocator positions of `NodePtr`s (such as unparsed memos) from a debug string, since the same value is
/// allocated at a different position each time the transaction is parsed.
fn without_node_ptrs(debug: &str) -> String {
    let mut result = String::new();
    let mut rest = debug;

    while let Some(start) = rest.find("NodePtr(") {
        result.push_str(&rest[..start]);
        result.push_str("NodePtr");
        let end = rest[start..].find(')').expect("unterminated NodePtr");
        rest = &rest[start + end + 1..];
    }

    result.push_str(rest);
    result
}

/// The parts of a transaction that are compared across orders: everything but the order of lists.
fn summary(tx: &VaultTransaction) -> Vec<String> {
    let mut summary: Vec<String> = tx
        .spends
        .iter()
        .map(|spend| format!("{spend:?}"))
        .chain(tx.asset_flows.iter().map(|flow| format!("{flow:?}")))
        .chain(
            tx.asserted_payments
                .iter()
                .map(|payment| format!("{payment:?}")),
        )
        .chain(
            tx.received_payments
                .iter()
                .map(|payment| format!("received {payment:?}")),
        )
        .chain(
            tx.external_payments
                .iter()
                .map(|payment| format!("external {payment:?}")),
        )
        .chain(tx.issuances.iter().map(|issuance| format!("{issuance:?}")))
        .collect();
    summary.push(format!(
        "{:?} {:?} {} {:?}",
        tx.vault_child, tx.drop_coins, tx.reserved_fee, tx.linked_offer
    ));
    let mut summary: Vec<String> = summary.iter().map(|line| without_node_ptrs(line)).collect();
    summary.sort();
    summary
}

/// Every rotation of the coin spends, forwards and backwards.
fn orders(count: usize) -> Vec<Vec<usize>> {
    let mut orders = Vec::new();

    for rotation in 0..count {
        let order: Vec<usize> = (0..count).map(|index| (index + rotation) % count).collect();
        orders.push(order.iter().rev().copied().collect());
        orders.push(order);
    }

    orders
}

fn reorder(coin_spends: &[CoinSpend], order: &[usize]) -> Vec<CoinSpend> {
    order
        .iter()
        .map(|&index| coin_spends[index].clone())
        .collect()
}

/// Parses the transaction with the coin spends revealed in the order, and the partial offer revealed first or last.
fn parse_in_order(
    ctx: &mut SpendContext,
    coin_spends: &[CoinSpend],
    order: &[usize],
    info: PartialOfferInfo,
    reveal_first: bool,
    launcher_id: Bytes32,
    delegated_spend: Spend,
) -> Result<VaultTransaction> {
    let mut reveals = Reveals::default();

    if reveal_first {
        reveals.reveal_partial_offer(info);
    }

    for coin_spend in reorder(coin_spends, order) {
        reveals.reveal_coin_spend(ctx, &coin_spend)?;
    }

    if !reveal_first {
        reveals.reveal_partial_offer(info);
    }

    Ok(parse_vault_transaction(
        reveals,
        ctx,
        launcher_id,
        delegated_spend,
    )?)
}

/// The summaries of a create, cancel and take don't depend on the order of the coin spends or of the reveals.
#[rstest]
fn test_clear_signing_partial_offer_order(
    #[values(AssetKind::Xch, AssetKind::Cat)] offered: AssetKind,
) -> Result<()> {
    let requested = if offered == AssetKind::Xch {
        AssetKind::Cat
    } else {
        AssetKind::Xch
    };

    // Each transaction is the coin spends to reveal, the vault that's parsed, and its delegated spend.
    let mut transactions = Vec::new();

    // The create.
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 5000)?;
    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, offered, OFFERED)?;
    let info = terms(
        partial_offer_asset(asset_id, hidden_puzzle_hash),
        PartialOfferAsset::Xch,
        alice.p2_puzzle_hash,
    );
    let memos = info.creation_memos(&mut ctx)?;
    // Some XCH is sent as well, so that more than one coin is spent.
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            crate::Action::send(id, info.p2_puzzle_hash(), OFFERED, memos),
            crate::Action::send(Id::Xch, Bytes32::new([5; 32]), 10, Memos::None),
            crate::Action::fee(1),
        ],
    )?;
    transactions.push((
        ctx,
        result.spend_bundle.coin_spends,
        info,
        alice.info.launcher_id,
        result.delegated_spend,
    ));

    // The cancel and take, from the same partial offer.
    for cancel in [true, false] {
        let (mut setup, ..) = setup(offered, requested)?;

        let (coin_spends, launcher_id, delegated_spend) = if cancel {
            let (tx, spend_bundle, delegated_spend) =
                claw_back(&mut setup, |coin_spends| coin_spends, true)?;
            tx?;
            (
                spend_bundle.coin_spends,
                setup.alice.info.launcher_id,
                delegated_spend,
            )
        } else {
            let (_, spend_bundle, _, delegated_spend) =
                take(&mut setup, 100, true, |coin_spends| coin_spends)?;
            (
                spend_bundle.coin_spends,
                setup.bob.info.launcher_id,
                delegated_spend,
            )
        };

        transactions.push((
            setup.ctx,
            coin_spends,
            setup.info,
            launcher_id,
            delegated_spend,
        ));
    }

    for (mut ctx, coin_spends, info, launcher_id, delegated_spend) in transactions {
        let expected = summary(&parse_in_order(
            &mut ctx,
            &coin_spends,
            &(0..coin_spends.len()).collect::<Vec<_>>(),
            info,
            true,
            launcher_id,
            delegated_spend,
        )?);

        for order in orders(coin_spends.len()) {
            for reveal_first in [true, false] {
                let tx = parse_in_order(
                    &mut ctx,
                    &coin_spends,
                    &order,
                    info,
                    reveal_first,
                    launcher_id,
                    delegated_spend,
                )?;
                assert_eq!(summary(&tx), expected);
            }
        }
    }

    Ok(())
}

/// The maker path's custody is parsed like any other, so its conditions are charged to the budget before they're
/// parsed.
#[test]
fn test_clear_signing_partial_offer_maker_path_is_charged() -> Result<()> {
    const AGG_SIGS: u64 = 10;

    let mut ctx = SpendContext::new();

    let public_key = chia_bls::SecretKey::from_seed(&[1; 32]).public_key();
    let maker_conditions = (0..AGG_SIGS).fold(Conditions::new(), |conditions, _| {
        conditions.agg_sig_unsafe(public_key, b"message".to_vec().into())
    });
    let maker_puzzle = ctx.alloc(&clvm_quote!(maker_conditions))?;
    let maker_puzzle_hash: Bytes32 = ctx.tree_hash(maker_puzzle).into();

    let info = terms(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Xch,
        maker_puzzle_hash,
    );
    let coin = Coin::new(Bytes32::new([3; 32]), info.puzzle_hash(), OFFERED);
    let spend = PartialOffer::new(coin, None, info)
        .claw_back_spend(&mut ctx, Spend::new(maker_puzzle, clvmr::NodePtr::NIL))?;

    let mut reveals = Reveals::default();
    reveals.reveal_partial_offer(info);

    let before = reveals.budget_mut().remaining();
    let puzzle = crate::Puzzle::parse(&ctx, spend.puzzle);
    parse_spend(
        &mut reveals,
        &mut ctx,
        &RevealedCoinSpend {
            coin,
            puzzle,
            solution: spend.solution,
        },
    )?;
    let charged = before - reveals.budget_mut().remaining();
    assert!(charged >= AGG_SIGS * chia_consensus::opcodes::AGG_SIG_COST);

    Ok(())
}
