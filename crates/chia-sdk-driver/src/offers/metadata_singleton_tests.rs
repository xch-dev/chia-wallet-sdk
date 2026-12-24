use std::{collections::HashSet, slice};

use anyhow::Result;
use chia_bls::PublicKey;
use chia_consensus::validation_error::ErrorCode;
use chia_protocol::{Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::{
    Memos,
    nft::{NftMetadata, NftOwnershipLayerArgs, NftStateLayerArgs},
    offer::{NotarizedPayment, Payment, SettlementPaymentsSolution},
    singleton::SingletonArgs,
};
use chia_puzzles::{
    NFT_METADATA_UPDATER_DEFAULT_HASH, NFT_OWNERSHIP_LAYER_HASH, NFT_STATE_LAYER_HASH,
    SETTLEMENT_PAYMENT_HASH,
};
use chia_sdk_test::{BlsPairWithCoin as BlsPair, Simulator, SimulatorError, sign_transaction};
use chia_sdk_types::conditions::{NewMetadataInfo, NewMetadataOutput};
use chia_sdk_types::{Conditions, puzzles::SettlementPayment};
use clvm_traits::FromClvm;
use indexmap::{IndexMap, indexmap};

use crate::{
    Action, AssetInfo, CatAssetInfo, DriverError, HashedPtr, Id, Launcher, Layer,
    MetadataSingleton, MetadataSingletonAssetInfo, MetadataSingletonInfo, MetadataUpdate, Offer,
    OfferCoins, Outputs, Relation, RequestedPayments, SpendContext, Spends, StandardLayer, UriKind,
};

/// The data layer wallet's metadata updater, which returns its solution as the new metadata.
const ACS_MU: u8 = 11;

fn keys(pair: &BlsPair) -> IndexMap<Bytes32, PublicKey> {
    indexmap! { pair.puzzle_hash => pair.pk }
}

fn nft0_metadata(ctx: &mut SpendContext, uri: &str) -> Result<HashedPtr> {
    let mut metadata = NftMetadata::default();
    metadata.data_uris.push(uri.to_string());
    Ok(ctx.alloc_hashed(&metadata)?)
}

/// Creates a metadata singleton owned by the puzzle hash, from a coin of its own.
fn create(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    owner_puzzle_hash: Bytes32,
    metadata: HashedPtr,
    metadata_updater_puzzle_hash: Bytes32,
) -> Result<MetadataSingleton> {
    create_with_amount(
        sim,
        ctx,
        owner_puzzle_hash,
        metadata,
        metadata_updater_puzzle_hash,
        1,
    )
}

fn create_with_amount(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    owner_puzzle_hash: Bytes32,
    metadata: HashedPtr,
    metadata_updater_puzzle_hash: Bytes32,
    amount: u64,
) -> Result<MetadataSingleton> {
    let minter = sim.bls(amount);
    let minter_p2 = StandardLayer::new(minter.pk);

    let (launch, eve) = Launcher::new(minter.coin.coin_id(), amount)
        .create_eve_metadata_singleton(
            ctx,
            metadata,
            metadata_updater_puzzle_hash,
            minter.puzzle_hash,
        )?;
    minter_p2.spend(ctx, minter.coin, launch)?;

    let singleton = eve.transfer(ctx, &minter_p2, owner_puzzle_hash, Conditions::new())?;
    sim.spend_coins(ctx.take(), &[minter.sk])?;

    Ok(singleton)
}

fn create_nft0(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    owner_puzzle_hash: Bytes32,
) -> Result<MetadataSingleton> {
    let metadata = nft0_metadata(ctx, "example.com")?;
    create(
        sim,
        ctx,
        owner_puzzle_hash,
        metadata,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
    )
}

fn asset_info(singleton: &MetadataSingleton) -> MetadataSingletonAssetInfo {
    MetadataSingletonAssetInfo::new(
        singleton.info.metadata,
        singleton.info.metadata_updater_puzzle_hash,
    )
}

/// Shares the offer the way a maker would, and parses it the way a taker would.
fn share(ctx: &mut SpendContext, offer: Offer) -> Result<Offer> {
    let spend_bundle = offer.to_spend_bundle(ctx)?;

    #[cfg(feature = "offer-compression")]
    let spend_bundle = crate::decode_offer(&crate::encode_offer(&spend_bundle)?)?;

    let parsed = Offer::from_spend_bundle(ctx, &spend_bundle)?;
    assert_eq!(parsed.clone().to_spend_bundle(ctx)?, spend_bundle);

    Ok(parsed)
}

/// Makes an offer from the maker's coins and actions, which assert the requested payments.
fn make_offer(
    ctx: &mut SpendContext,
    maker: &BlsPair,
    add: impl FnOnce(&mut Spends),
    actions: &[Action],
    requested_payments: RequestedPayments,
    asset_info: AssetInfo,
) -> Result<Offer> {
    let mut spends = Spends::new(maker.puzzle_hash);
    add(&mut spends);

    spends.conditions.required = spends
        .conditions
        .required
        .extend(requested_payments.assertions(ctx, &asset_info)?);

    let deltas = spends.apply(ctx, actions)?;
    let outputs =
        spends.finish_with_keys(ctx, &deltas, Relation::AssertConcurrent, &keys(maker))?;

    let coin_spends = ctx.take();
    let signature = sign_transaction(&coin_spends, slice::from_ref(&maker.sk))?;

    let offer = Offer::from_input_spend_bundle(
        ctx,
        SpendBundle::new(coin_spends, signature),
        requested_payments,
        asset_info,
    )?;

    // The maker's outputs are the offered coins
    assert_eq!(
        OfferCoins::from_outputs(&outputs).metadata_singletons,
        offer.offered_coins().metadata_singletons
    );

    share(ctx, offer)
}

/// Takes the offer with the taker's coins and actions, which should include the requested payments.
fn take_offer_with(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    offer: Offer,
    taker: &BlsPair,
    add: impl FnOnce(&mut Spends),
    actions: &[Action],
) -> Result<Outputs> {
    let mut spends = Spends::new(taker.puzzle_hash);
    spends.add(offer.offered_coins().clone());
    add(&mut spends);

    let deltas = spends.apply(ctx, actions)?;
    let outputs =
        spends.finish_with_keys(ctx, &deltas, Relation::AssertConcurrent, &keys(taker))?;

    let coin_spends = ctx.take();
    let signature = sign_transaction(&coin_spends, slice::from_ref(&taker.sk))?;
    let spend_bundle = offer.take(SpendBundle::new(coin_spends, signature));

    // Once taken, the singletons that were sent to the settlement puzzle are spent, so they're no
    // longer offered
    let parsed = Offer::from_spend_bundle(ctx, &spend_bundle)?;
    assert!(parsed.offered_coins().metadata_singletons.is_empty());

    sim.new_transaction(spend_bundle)?;

    Ok(outputs)
}

/// Takes the offer with the taker's coins, making the requested payments and paying the fee.
fn take_offer(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    offer: Offer,
    taker: &BlsPair,
    add: impl FnOnce(&mut Spends),
    fee: u64,
) -> Result<Outputs> {
    let mut actions = offer.requested_payments().actions();
    if fee > 0 {
        actions.push(Action::fee(fee));
    }
    take_offer_with(sim, ctx, offer, taker, add, &actions)
}

fn send_to_settlement(launcher_id: Bytes32) -> Action {
    Action::send(
        Id::Existing(launcher_id),
        SETTLEMENT_PAYMENT_HASH.into(),
        1,
        Memos::None,
    )
}

fn is_validation_error(error: &anyhow::Error, code: ErrorCode) -> bool {
    matches!(
        error.downcast_ref::<SimulatorError>(),
        Some(SimulatorError::Validation(actual)) if *actual == code
    )
}

fn coin_ids(coin_spends: &[CoinSpend]) -> HashSet<Bytes32> {
    coin_spends.iter().map(|cs| cs.coin.coin_id()).collect()
}

#[test]
fn test_offer_nft0_for_xch_with_fee() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(1);
    let bob = sim.bls(1000);
    let alice_hint = ctx.hint(alice.puzzle_hash)?;

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.xch.push(NotarizedPayment::new(
        Offer::nonce(vec![nft0.coin.coin_id(), alice.coin.coin_id()]),
        vec![Payment::new(alice.puzzle_hash, 700, alice_hint)],
    ));

    let offer = make_offer(
        ctx,
        &alice,
        |spends| {
            spends.add(nft0);
            spends.add(alice.coin);
        },
        &[send_to_settlement(launcher_id), Action::fee(1)],
        requested_payments,
        AssetInfo::new(),
    )?;

    let offered = offer.offered_coins().metadata_singletons[&launcher_id];
    assert_eq!(offered.info.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());
    assert_eq!(offered.info.metadata, nft0.info.metadata);
    assert_eq!(offer.offered_coins().fee, 1);
    assert_eq!(offer.offered_coins().flatten(), vec![offered.coin]);
    assert_eq!(
        offer.asset_info().metadata_singleton(launcher_id),
        Some(&asset_info(&nft0))
    );
    assert_eq!(
        coin_ids(&offer.cancellable_coin_spends()?),
        HashSet::from([nft0.coin.coin_id(), alice.coin.coin_id()])
    );

    // An NFT0 has no royalties
    assert!(offer.requested_royalties().is_empty());
    assert!(offer.offered_royalties()?.is_empty());

    let arbitrage = offer.arbitrage();
    assert_eq!(arbitrage.requested.metadata_singletons, vec![launcher_id]);
    assert_eq!(arbitrage.offered.xch, 700);
    assert!(arbitrage.offered.metadata_singletons.is_empty());

    let outputs = take_offer(
        &mut sim,
        ctx,
        offer,
        &bob,
        |spends| spends.add(bob.coin),
        10,
    )?;

    let received = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(received.info.p2_puzzle_hash, bob.puzzle_hash);
    assert!(sim.coin_state(received.coin.coin_id()).is_some());
    assert_eq!(sim.unspent_coins(alice.puzzle_hash, false)[0].amount, 700);
    assert_eq!(
        sim.unspent_coins(bob.puzzle_hash, false)
            .iter()
            .map(|coin| coin.amount)
            .sum::<u64>(),
        290
    );

    Ok(())
}

#[test]
fn test_offer_xch_for_nft0() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(700);
    let bob = sim.bls(0);
    let alice_hint = ctx.hint(alice.puzzle_hash)?;

    let nft0 = create_nft0(&mut sim, ctx, bob.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.metadata_singletons.insert(
        launcher_id,
        vec![NotarizedPayment::new(
            Offer::nonce(vec![alice.coin.coin_id()]),
            vec![Payment::new(alice.puzzle_hash, 1, alice_hint)],
        )],
    );

    let mut requested_asset_info = AssetInfo::new();
    requested_asset_info.insert_metadata_singleton(launcher_id, asset_info(&nft0))?;

    let offer = make_offer(
        ctx,
        &alice,
        |spends| spends.add(alice.coin),
        &[Action::send(
            Id::Xch,
            SETTLEMENT_PAYMENT_HASH.into(),
            700,
            Memos::None,
        )],
        requested_payments,
        requested_asset_info,
    )?;

    assert_eq!(
        offer.requested_payments().metadata_singletons[&launcher_id][0].payments[0].puzzle_hash,
        alice.puzzle_hash
    );
    assert_eq!(
        offer.asset_info().metadata_singleton(launcher_id),
        Some(&asset_info(&nft0))
    );

    let arbitrage = offer.arbitrage();
    assert_eq!(arbitrage.offered.metadata_singletons, vec![launcher_id]);
    assert_eq!(arbitrage.requested.xch, 700);

    // Taking the XCH without paying the NFT0 to Alice fails, since her spend asserts the payment
    let error = take_offer_with(
        &mut sim,
        ctx,
        offer.clone(),
        &bob,
        |spends| spends.add(nft0),
        &[],
    )
    .unwrap_err();
    assert!(is_validation_error(
        &error,
        ErrorCode::AssertPuzzleAnnouncementFailed
    ));

    let outputs = take_offer(&mut sim, ctx, offer, &bob, |spends| spends.add(nft0), 0)?;

    let received = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(received.info.p2_puzzle_hash, alice.puzzle_hash);
    assert!(sim.coin_state(received.coin.coin_id()).is_some());
    assert_eq!(
        sim.unspent_coins(bob.puzzle_hash, false)
            .iter()
            .map(|coin| coin.amount)
            .sum::<u64>(),
        700
    );

    Ok(())
}

#[test]
fn test_offer_nft0_for_nft0() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(0);
    let bob = sim.bls(0);
    let alice_hint = ctx.hint(alice.puzzle_hash)?;

    let alice_nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let bob_metadata = nft0_metadata(ctx, "bob.com")?;
    let bob_nft0 = create(
        &mut sim,
        ctx,
        bob.puzzle_hash,
        bob_metadata,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
    )?;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.metadata_singletons.insert(
        bob_nft0.info.launcher_id,
        vec![NotarizedPayment::new(
            Offer::nonce(vec![alice_nft0.coin.coin_id()]),
            vec![Payment::new(alice.puzzle_hash, 1, alice_hint)],
        )],
    );

    let mut requested_asset_info = AssetInfo::new();
    requested_asset_info
        .insert_metadata_singleton(bob_nft0.info.launcher_id, asset_info(&bob_nft0))?;

    let offer = make_offer(
        ctx,
        &alice,
        |spends| spends.add(alice_nft0),
        &[send_to_settlement(alice_nft0.info.launcher_id)],
        requested_payments,
        requested_asset_info,
    )?;

    let arbitrage = offer.arbitrage();
    assert_eq!(
        arbitrage.offered.metadata_singletons,
        vec![bob_nft0.info.launcher_id]
    );
    assert_eq!(
        arbitrage.requested.metadata_singletons,
        vec![alice_nft0.info.launcher_id]
    );

    let outputs = take_offer(&mut sim, ctx, offer, &bob, |spends| spends.add(bob_nft0), 0)?;

    let to_bob = outputs.metadata_singletons[&Id::Existing(alice_nft0.info.launcher_id)];
    let to_alice = outputs.metadata_singletons[&Id::Existing(bob_nft0.info.launcher_id)];
    assert_eq!(to_bob.info.p2_puzzle_hash, bob.puzzle_hash);
    assert_eq!(to_alice.info.p2_puzzle_hash, alice.puzzle_hash);
    assert_eq!(to_alice.info.metadata, bob_metadata);
    assert!(sim.coin_state(to_bob.coin.coin_id()).is_some());
    assert!(sim.coin_state(to_alice.coin.coin_id()).is_some());

    Ok(())
}

#[test]
fn test_offer_nft0_and_xch_for_cat() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(100);
    let bob = sim.bls(50);
    let alice_hint = ctx.hint(alice.puzzle_hash)?;
    let bob_hint = ctx.hint(bob.puzzle_hash)?;

    // Bob issues the CAT that Alice requests
    let mut spends = Spends::new(bob.puzzle_hash);
    spends.add(bob.coin);
    let deltas = spends.apply(
        ctx,
        &[
            Action::single_issue_cat(None, 50),
            Action::send(Id::New(0), bob.puzzle_hash, 50, bob_hint),
        ],
    )?;
    let outputs = spends.finish_with_keys(ctx, &deltas, Relation::None, &keys(&bob))?;
    sim.spend_coins(ctx.take(), slice::from_ref(&bob.sk))?;
    let cat = outputs.cats[&Id::New(0)][0];
    let asset_id = cat.info.asset_id;

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.cats.insert(
        asset_id,
        vec![NotarizedPayment::new(
            Offer::nonce(vec![nft0.coin.coin_id(), alice.coin.coin_id()]),
            vec![Payment::new(alice.puzzle_hash, 50, alice_hint)],
        )],
    );

    let mut requested_asset_info = AssetInfo::new();
    requested_asset_info.insert_cat(asset_id, CatAssetInfo::new(None))?;

    let offer = make_offer(
        ctx,
        &alice,
        |spends| {
            spends.add(nft0);
            spends.add(alice.coin);
        },
        &[
            send_to_settlement(launcher_id),
            Action::send(Id::Xch, SETTLEMENT_PAYMENT_HASH.into(), 100, Memos::None),
        ],
        requested_payments,
        requested_asset_info,
    )?;

    let arbitrage = offer.arbitrage();
    assert_eq!(arbitrage.requested.metadata_singletons, vec![launcher_id]);
    assert_eq!(arbitrage.requested.xch, 100);
    assert_eq!(arbitrage.offered.cats[&asset_id], 50);

    let outputs = take_offer(&mut sim, ctx, offer, &bob, |spends| spends.add(cat), 0)?;

    let received = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(received.info.p2_puzzle_hash, bob.puzzle_hash);
    assert!(sim.coin_state(received.coin.coin_id()).is_some());
    assert_eq!(sim.unspent_coins(bob.puzzle_hash, false)[0].amount, 100);

    Ok(())
}

#[test]
fn test_offer_nft0_with_metadata_update() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(0);
    let bob = sim.bls(700);
    let alice_hint = ctx.hint(alice.puzzle_hash)?;
    let alice_p2 = StandardLayer::new(alice.pk);

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.xch.push(NotarizedPayment::new(
        Offer::nonce(vec![nft0.coin.coin_id()]),
        vec![Payment::new(alice.puzzle_hash, 700, alice_hint)],
    ));

    // Alice adds a URI while she sends the NFT0 to the settlement puzzle
    let update = MetadataUpdate {
        kind: UriKind::Data,
        uri: "updated.com".to_string(),
    }
    .spend(ctx)?;
    let assertions = requested_payments.assertions(ctx, &AssetInfo::new())?;
    let settlement = nft0.transfer_with_metadata(
        ctx,
        &alice_p2,
        SETTLEMENT_PAYMENT_HASH.into(),
        update,
        Conditions::new().extend(assertions),
    )?;

    let coin_spends = ctx.take();
    let signature = sign_transaction(&coin_spends, slice::from_ref(&alice.sk))?;
    let offer = Offer::from_input_spend_bundle(
        ctx,
        SpendBundle::new(coin_spends, signature),
        requested_payments,
        AssetInfo::new(),
    )?;
    let offer = share(ctx, offer)?;

    // The offered singleton has the updated metadata
    let offered = offer.offered_coins().metadata_singletons[&launcher_id];
    assert_eq!(offered, settlement);
    let metadata = NftMetadata::from_clvm(&**ctx, offered.info.metadata.ptr())?;
    assert_eq!(metadata.data_uris, ["updated.com", "example.com"]);
    assert_eq!(
        offer.asset_info().metadata_singleton(launcher_id),
        Some(&asset_info(&settlement))
    );

    let outputs = take_offer(&mut sim, ctx, offer, &bob, |spends| spends.add(bob.coin), 0)?;

    let received = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(received.info.p2_puzzle_hash, bob.puzzle_hash);
    assert_eq!(received.info.metadata, settlement.info.metadata);
    assert!(sim.coin_state(received.coin.coin_id()).is_some());

    Ok(())
}

/// The reference wallet's data layer offers update the maker's store, and request the taker's store
/// with a placeholder payment that's never made, since the maker's spend asserts the taker's new
/// root instead.
fn datalayer_offer(
    ctx: &mut SpendContext,
    maker: &BlsPair,
    store: &MetadataSingleton,
    requested: &MetadataSingleton,
    new_root: Bytes32,
) -> Result<(Offer, MetadataSingleton)> {
    let maker_p2 = StandardLayer::new(maker.pk);

    let acs_mu = ctx.alloc(&ACS_MU)?;
    let update_solution = ctx.alloc(&NewMetadataOutput {
        metadata_info: NewMetadataInfo {
            new_metadata: (new_root, ()),
            new_updater_puzzle_hash: store.info.metadata_updater_puzzle_hash,
        },
        conditions: (),
    })?;
    let updated = store.transfer_with_metadata(
        ctx,
        &maker_p2,
        maker.puzzle_hash,
        crate::Spend::new(acs_mu, update_solution),
        Conditions::new(),
    )?;

    let coin_spends = ctx.take();
    let signature = sign_transaction(&coin_spends, slice::from_ref(&maker.sk))?;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.metadata_singletons.insert(
        requested.info.launcher_id,
        vec![NotarizedPayment::new(
            Bytes32::default(),
            vec![Payment::new(Bytes32::default(), 1, Memos::None)],
        )],
    );

    let mut requested_asset_info = AssetInfo::new();
    requested_asset_info
        .insert_metadata_singleton(requested.info.launcher_id, asset_info(requested))?;

    let offer = Offer::from_input_spend_bundle(
        ctx,
        SpendBundle::new(coin_spends, signature),
        requested_payments,
        requested_asset_info,
    )?;

    Ok((share(ctx, offer)?, updated))
}

#[test]
fn test_datalayer_offers() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(0);
    let bob = sim.bls(0);

    let acs_mu = ctx.alloc(&ACS_MU)?;
    let acs_mu_hash: Bytes32 = ctx.tree_hash(acs_mu).into();

    let alice_root = ctx.alloc_hashed(&(Bytes32::new([1; 32]), ()))?;
    let bob_root = ctx.alloc_hashed(&(Bytes32::new([2; 32]), ()))?;
    let alice_store = create(&mut sim, ctx, alice.puzzle_hash, alice_root, acs_mu_hash)?;
    let bob_store = create(&mut sim, ctx, bob.puzzle_hash, bob_root, acs_mu_hash)?;

    let (alice_offer, alice_updated) =
        datalayer_offer(ctx, &alice, &alice_store, &bob_store, Bytes32::new([3; 32]))?;
    let (bob_offer, bob_updated) =
        datalayer_offer(ctx, &bob, &bob_store, &alice_store, Bytes32::new([4; 32]))?;

    // The store being updated isn't offered, since it doesn't go to the settlement puzzle
    assert!(alice_offer.offered_coins().metadata_singletons.is_empty());
    assert_eq!(
        alice_offer.requested_payments().metadata_singletons[&bob_store.info.launcher_id],
        vec![NotarizedPayment::new(
            Bytes32::default(),
            vec![Payment::new(Bytes32::default(), 1, Memos::None)],
        )]
    );
    assert_eq!(
        alice_offer
            .asset_info()
            .metadata_singleton(bob_store.info.launcher_id),
        Some(&MetadataSingletonAssetInfo::new(bob_root, acs_mu_hash))
    );
    assert_eq!(
        alice_offer.arbitrage().offered.metadata_singletons,
        vec![bob_store.info.launcher_id]
    );

    // Combining the offers requests both stores
    let mut combined = alice_offer;
    combined.extend(bob_offer)?;
    let combined = share(ctx, combined)?;

    let arbitrage = combined.arbitrage();
    assert_eq!(
        arbitrage.offered.metadata_singletons,
        vec![bob_store.info.launcher_id, alice_store.info.launcher_id]
    );
    assert!(arbitrage.requested.metadata_singletons.is_empty());

    // The combined offer updates both stores on chain
    sim.new_transaction(combined.take(SpendBundle::new(vec![], chia_bls::Signature::default())))?;

    for (updated, root) in [
        (alice_updated, Bytes32::new([3; 32])),
        (bob_updated, Bytes32::new([4; 32])),
    ] {
        assert!(sim.coin_state(updated.coin.coin_id()).is_some());
        assert_eq!(
            <(Bytes32, ())>::from_clvm(&**ctx, updated.info.metadata.ptr())?,
            (root, ())
        );
    }

    Ok(())
}

#[test]
fn test_cancel_nft0_offer() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(2);
    let bob = sim.bls(700);
    let alice_hint = ctx.hint(alice.puzzle_hash)?;

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let mut requested_payments = RequestedPayments::new();
    requested_payments.xch.push(NotarizedPayment::new(
        Offer::nonce(vec![nft0.coin.coin_id(), alice.coin.coin_id()]),
        vec![Payment::new(alice.puzzle_hash, 700, alice_hint)],
    ));

    let offer = make_offer(
        ctx,
        &alice,
        |spends| {
            spends.add(nft0);
            spends.add(alice.coin);
        },
        &[send_to_settlement(launcher_id), Action::fee(1)],
        requested_payments,
        AssetInfo::new(),
    )?;

    // Alice cancels by spending the offer's inputs back to herself, paying a fee
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(nft0);
    spends.add(alice.coin);
    let deltas = spends.apply(ctx, &[Action::fee(1)])?;
    let outputs = spends.finish_with_keys(ctx, &deltas, Relation::None, &keys(&alice))?;
    let cancellation = ctx.take();
    assert_eq!(
        coin_ids(&offer.cancellable_coin_spends()?),
        coin_ids(&cancellation)
    );
    sim.spend_coins(cancellation, slice::from_ref(&alice.sk))?;

    let kept = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(kept.info.p2_puzzle_hash, alice.puzzle_hash);
    assert!(sim.coin_state(kept.coin.coin_id()).is_some());

    // The offer can no longer be taken
    let error =
        take_offer(&mut sim, ctx, offer, &bob, |spends| spends.add(bob.coin), 0).unwrap_err();
    assert!(is_validation_error(&error, ErrorCode::DoubleSpend));

    Ok(())
}

/// A spend with neither an odd child nor a melt condition is invalid.
#[test]
fn test_metadata_singleton_spent_without_a_child_is_invalid() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(1);
    let alice_p2 = StandardLayer::new(alice.pk);

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;

    let result = nft0.spend_with(
        ctx,
        &alice_p2,
        Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 0, Memos::None),
    );
    assert!(matches!(result, Err(DriverError::MissingChild)));

    assert!(ctx.take().is_empty());

    // Build the malformed spend directly so the offer parser also sees it.
    let inner = crate::SpendWithConditions::spend_with_conditions(
        &alice_p2,
        ctx,
        Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 0, Memos::None),
    )?;
    let spend = nft0.info.into_layers(inner.puzzle).construct_spend(
        ctx,
        chia_puzzle_types::singleton::SingletonSolution {
            lineage_proof: nft0.proof,
            amount: nft0.coin.amount,
            inner_solution: chia_puzzle_types::nft::NftStateLayerSolution {
                inner_solution: inner.solution,
            },
        },
    )?;
    ctx.spend(nft0.coin, spend)?;

    alice_p2.spend(
        ctx,
        alice.coin,
        Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1, Memos::None),
    )?;

    let coin_spends = ctx.take();
    assert!(matches!(
        Offer::from_spend_bundle(
            ctx,
            &SpendBundle::new(coin_spends.clone(), chia_bls::Signature::default()),
        ),
        Err(DriverError::MissingChild)
    ));
    assert!(
        sim.spend_coins(coin_spends, slice::from_ref(&alice.sk))
            .is_err()
    );

    Ok(())
}

#[test]
fn test_combining_offers_of_the_same_metadata_singleton() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(0);

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let offer = make_offer(
        ctx,
        &alice,
        |spends| spends.add(nft0),
        &[send_to_settlement(launcher_id)],
        RequestedPayments::new(),
        AssetInfo::new(),
    )?;

    let mut combined = offer.clone();
    assert!(matches!(
        combined.extend(offer),
        Err(DriverError::ConflictingOfferInputs)
    ));

    // Different metadata for the same launcher id is a different puzzle
    let other_metadata = nft0_metadata(ctx, "other.com")?;
    let mut asset_info = AssetInfo::new();
    asset_info.insert_metadata_singleton(launcher_id, self::asset_info(&nft0))?;

    let mut other = AssetInfo::new();
    other.insert_metadata_singleton(
        launcher_id,
        MetadataSingletonAssetInfo::new(other_metadata, NFT_METADATA_UPDATER_DEFAULT_HASH.into()),
    )?;

    assert!(matches!(
        asset_info.extend(other),
        Err(DriverError::IncompatibleAssetInfo)
    ));

    Ok(())
}

#[test]
fn test_send_metadata_singleton_with_actions() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(0);
    let bob = sim.bls(0);
    let bob_hint = ctx.hint(bob.puzzle_hash)?;

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;
    let launcher_id = nft0.info.launcher_id;

    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(nft0);
    let deltas = spends.apply(
        ctx,
        &[Action::send(
            Id::Existing(launcher_id),
            bob.puzzle_hash,
            1,
            bob_hint,
        )],
    )?;
    let outputs = spends.finish_with_keys(ctx, &deltas, Relation::None, &keys(&alice))?;
    sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

    let sent = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(sent.info.p2_puzzle_hash, bob.puzzle_hash);
    assert!(sim.coin_state(sent.coin.coin_id()).is_some());

    // Without an action, the singleton is sent back as change
    let mut spends = Spends::new(bob.puzzle_hash);
    spends.add(sent);
    let deltas = spends.apply(ctx, &[])?;
    let outputs = spends.finish_with_keys(ctx, &deltas, Relation::None, &keys(&bob))?;
    sim.spend_coins(ctx.take(), slice::from_ref(&bob.sk))?;

    let change = outputs.metadata_singletons[&Id::Existing(launcher_id)];
    assert_eq!(change.info.p2_puzzle_hash, bob.puzzle_hash);
    assert!(sim.coin_state(change.coin.coin_id()).is_some());

    // The amount of a singleton can't change
    let mut spends = Spends::new(bob.puzzle_hash);
    spends.add(change);
    assert!(matches!(
        spends.apply(
            ctx,
            &[Action::send(
                Id::Existing(launcher_id),
                alice.puzzle_hash,
                3,
                Memos::None,
            )],
        ),
        Err(DriverError::SingletonAmountMismatch)
    ));

    Ok(())
}

/// An NFT whose ownership layer has a transfer program other than the royalty transfer program
/// isn't supported, and isn't mistaken for a metadata singleton with the ownership layer as its p2
/// puzzle.
#[test]
fn test_requested_nft_with_unknown_transfer_program_is_rejected() -> Result<()> {
    let mut ctx = SpendContext::new();

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let transfer_program = ctx.alloc(&1)?;
    let metadata = nft0_metadata(&mut ctx, "example.com")?;

    let ownership = ctx.curry(NftOwnershipLayerArgs {
        mod_hash: NFT_OWNERSHIP_LAYER_HASH.into(),
        current_owner: None::<Bytes32>,
        transfer_program,
        inner_puzzle: settlement,
    })?;
    let state = ctx.curry(NftStateLayerArgs {
        mod_hash: NFT_STATE_LAYER_HASH.into(),
        metadata,
        metadata_updater_puzzle_hash: NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        inner_puzzle: ownership,
    })?;
    let puzzle = ctx.curry(SingletonArgs::new(Bytes32::new([1; 32]), state))?;

    let coin_spend = CoinSpend::new(
        Coin::new(Bytes32::default(), ctx.tree_hash(puzzle).into(), 0),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&SettlementPaymentsSolution::new(vec![]))?,
    );

    let result = Offer::from_spend_bundle(
        &mut ctx,
        &SpendBundle::new(vec![coin_spend], chia_bls::Signature::default()),
    );
    assert!(matches!(result, Err(DriverError::NonStandardLayer)));

    // A metadata singleton with the settlement puzzle inside is supported
    let puzzle = MetadataSingletonInfo::new(
        Bytes32::new([1; 32]),
        metadata,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        SETTLEMENT_PAYMENT_HASH.into(),
    )
    .into_layers(settlement)
    .construct_puzzle(&mut ctx)?;

    let payment = NotarizedPayment::new(
        Bytes32::default(),
        vec![Payment::new(Bytes32::new([2; 32]), 1, Memos::None)],
    );
    let coin_spend = CoinSpend::new(
        Coin::new(Bytes32::default(), ctx.tree_hash(puzzle).into(), 0),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&SettlementPaymentsSolution::new(vec![payment]))?,
    );

    let offer = Offer::from_spend_bundle(
        &mut ctx,
        &SpendBundle::new(vec![coin_spend], chia_bls::Signature::default()),
    )?;
    assert!(
        offer
            .requested_payments()
            .metadata_singletons
            .contains_key(&Bytes32::new([1; 32]))
    );

    Ok(())
}

#[test]
fn test_missing_metadata_singleton_asset_info() {
    let mut ctx = SpendContext::new();

    let mut requested_payments = RequestedPayments::new();
    requested_payments
        .metadata_singletons
        .insert(Bytes32::new([1; 32]), vec![]);

    assert!(matches!(
        requested_payments.assertions(&mut ctx, &AssetInfo::new()),
        Err(DriverError::MissingAssetInfo)
    ));

    let offer = Offer::new(
        SpendBundle::new(vec![], chia_bls::Signature::default()),
        crate::OfferCoins::new(),
        requested_payments,
        AssetInfo::new(),
    );

    assert!(matches!(
        offer.to_spend_bundle(&mut ctx),
        Err(DriverError::MissingAssetInfo)
    ));
}

/// A requested metadata singleton paid to the old settlement payments puzzle gets its own error, so
/// that wallets can explain why the offer can't be taken.
#[cfg(feature = "offer-compression")]
#[test]
fn test_requested_metadata_singleton_with_old_settlement() -> Result<()> {
    let mut ctx = SpendContext::new();

    let old_settlement =
        clvmr::serde::node_from_bytes(&mut ctx, &super::compress::SETTLEMENT_PAYMENT_V1)?;
    assert_eq!(
        ctx.tree_hash(old_settlement),
        crate::OLD_SETTLEMENT_PAYMENT_HASH.into()
    );

    let metadata = nft0_metadata(&mut ctx, "example.com")?;
    let puzzle = MetadataSingletonInfo::new(
        Bytes32::new([1; 32]),
        metadata,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        crate::OLD_SETTLEMENT_PAYMENT_HASH.into(),
    )
    .into_layers(old_settlement)
    .construct_puzzle(&mut ctx)?;

    let coin_spend = CoinSpend::new(
        Coin::new(Bytes32::default(), ctx.tree_hash(puzzle).into(), 0),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&SettlementPaymentsSolution::new(vec![]))?,
    );

    assert!(matches!(
        Offer::from_spend_bundle(
            &mut ctx,
            &SpendBundle::new(vec![coin_spend], chia_bls::Signature::default()),
        ),
        Err(DriverError::OldSettlementPayment)
    ));

    Ok(())
}

/// The NFT state layer treats the melt condition's amount of -113 as odd, so a metadata singleton
/// can be melted. A melted singleton isn't offered, and doesn't stop the offer from parsing.
#[rstest::rstest]
fn test_melted_metadata_singleton_is_not_offered(#[values(0, 1, 2, 3)] encoding: u8) -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let alice = sim.bls(1);
    let alice_p2 = StandardLayer::new(alice.pk);

    let nft0 = create_nft0(&mut sim, ctx, alice.puzzle_hash)?;

    let conditions = match encoding {
        0 => Conditions::new().melt_singleton(None),
        1 => Conditions::new().with(chia_sdk_types::Condition::Other(
            ctx.alloc(&clvm_traits::clvm_list!(51, (), -113, ()))?,
        )),
        2 => Conditions::new().run_cat_tail(None, clvmr::NodePtr::NIL, clvmr::NodePtr::NIL),
        _ => Conditions::new().with(chia_sdk_types::Condition::Other(
            ctx.alloc(&clvm_traits::clvm_list!(51, 1, -113))?,
        )),
    };
    let child = nft0.spend_with(ctx, &alice_p2, conditions)?;
    assert!(child.is_none());

    // The melted value is offered as XCH, along with Alice's coin
    alice_p2.spend(
        ctx,
        alice.coin,
        Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 2, Memos::None),
    )?;

    let coin_spends = ctx.take();
    let signature = sign_transaction(&coin_spends, slice::from_ref(&alice.sk))?;
    let spend_bundle = SpendBundle::new(coin_spends, signature);

    let offer = Offer::from_spend_bundle(ctx, &spend_bundle)?;
    assert!(offer.offered_coins().metadata_singletons.is_empty());
    assert_eq!(offer.offered_coins().xch.len(), 1);

    // The melt is valid on chain
    sim.new_transaction(spend_bundle)?;
    assert!(
        sim.coin_state(nft0.coin.coin_id())
            .unwrap()
            .spent_height
            .is_some()
    );

    Ok(())
}

#[test]
fn test_metadata_singleton_settlement_amounts() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let singleton = create_with_amount(
        &mut sim,
        ctx,
        SETTLEMENT_PAYMENT_HASH.into(),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        3,
    )?;
    let id = Id::Existing(singleton.info.launcher_id);
    let settle = |ctx: &mut SpendContext, groups: &[&[u64]]| {
        let mut spends = Spends::new(alice.puzzle_hash);
        spends.add(singleton);
        spends.add(alice.coin);
        let actions = groups
            .iter()
            .zip(0_u8..)
            .map(|(amounts, nonce)| {
                let payments = amounts
                    .iter()
                    .map(|&amount| Payment::new(alice.puzzle_hash, amount, Memos::None))
                    .collect();
                Action::settle(
                    id,
                    NotarizedPayment::new(Bytes32::new([nonce; 32]), payments),
                )
            })
            .collect::<Vec<_>>();
        let deltas = spends.apply(ctx, &actions)?;
        Ok::<_, DriverError>((spends, deltas))
    };
    let prepare = |ctx: &mut SpendContext, groups: &[&[u64]]| {
        let (spends, deltas) = settle(ctx, groups)?;
        spends.prepare(ctx, &deltas, Relation::None)
    };
    for amounts in [&[1][..], &[5], &[1, 1, 1], &[2]] {
        assert!(
            matches!(
                prepare(ctx, &[amounts]),
                Err(DriverError::SingletonAmountMismatch)
            ),
            "{amounts:?}"
        );
    }
    assert!(settle(ctx, &[&[3, 0]]).is_err());
    assert!(settle(ctx, &[&[1, 2, 2]]).is_err());
    assert!(settle(ctx, &[&[2], &[2, 1]]).is_err());
    assert!(settle(ctx, &[&[1], &[1]]).is_err());
    let _ = prepare(ctx, &[&[2], &[1]])?;
    let _ = prepare(ctx, &[&[1, 2]])?;
    let (spends, deltas) = settle(ctx, &[&[1], &[2]])?;
    let outputs = spends.finish_with_keys(ctx, &deltas, Relation::None, &keys(&alice))?;
    sim.spend_coins(ctx.take(), &[alice.sk])?;
    let child = outputs.metadata_singletons[&id];
    assert_eq!(child.coin.amount, 1);
    assert!(sim.coin_state(child.coin.coin_id()).is_some());
    let even = Coin::new(singleton.coin.coin_id(), alice.puzzle_hash, 2);
    assert!(outputs.xch.contains(&even));
    assert!(sim.coin_state(even.coin_id()).is_some());
    let parent = sim.coin_spend(singleton.coin.coin_id()).unwrap();
    let puzzle = ctx.alloc(&parent.puzzle_reveal)?;
    let solution = ctx.alloc(&parent.solution)?;
    let puzzle = crate::Puzzle::parse(ctx, puzzle);
    assert_eq!(
        MetadataSingleton::parse_child(ctx, singleton.coin, puzzle, solution)?,
        Some(child)
    );
    Ok(())
}

#[test]
fn test_metadata_singleton_eve_amount() -> Result<()> {
    let ctx = &mut SpendContext::new();
    let launch = |ctx: &mut SpendContext, amount| {
        Launcher::new(Bytes32::default(), 2)
            .with_singleton_amount(amount)
            .create_eve_metadata_singleton(
                ctx,
                HashedPtr::NIL,
                NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
                Bytes32::default(),
            )
    };
    for amount in [0, 2] {
        assert!(launch(ctx, amount).is_err());
        assert!(ctx.take().is_empty());
    }
    assert_eq!(launch(ctx, 1)?.1.coin.amount, 1);
    Ok(())
}

#[test]
fn test_metadata_singleton_conflicting_destinations() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    for owner in [alice.puzzle_hash, SETTLEMENT_PAYMENT_HASH.into()] {
        let coin = create_nft0(&mut sim, ctx, owner)?;
        let id = Id::Existing(coin.info.launcher_id);
        let send = Action::send(id, alice.puzzle_hash, 1, Memos::None);
        for other in [
            Action::send(id, Bytes32::default(), 1, Memos::None),
            Action::settle(
                id,
                NotarizedPayment::new(
                    Bytes32::default(),
                    vec![Payment::new(Bytes32::default(), 1, Memos::None)],
                ),
            ),
        ] {
            let mut spends = Spends::new(owner);
            spends.add(coin);
            assert!(spends.apply(ctx, &[send.clone(), other]).is_err());
        }
    }
    Ok(())
}

#[test]
fn test_metadata_singleton_unlock_settlement() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let singleton = create_nft0(&mut sim, ctx, SETTLEMENT_PAYMENT_HASH.into())?;
    let recipient = sim.bls(0).puzzle_hash;
    let payment = |amount| {
        NotarizedPayment::new(
            Bytes32::default(),
            vec![Payment::new(recipient, amount, Memos::None)],
        )
    };
    assert!(matches!(
        singleton.unlock_settlement(ctx, vec![payment(2)]),
        Err(DriverError::MissingChild)
    ));
    let child = singleton.unlock_settlement(ctx, vec![payment(1)])?;
    sim.spend_coins(ctx.take(), &[])?;
    assert_eq!(child.info.p2_puzzle_hash, recipient);
    assert!(sim.coin_state(child.coin.coin_id()).is_some());
    let parent = sim.coin_spend(singleton.coin.coin_id()).unwrap();
    let puzzle = ctx.alloc(&parent.puzzle_reveal)?;
    let solution = ctx.alloc(&parent.solution)?;
    let puzzle = crate::Puzzle::parse(ctx, puzzle);
    assert_eq!(
        MetadataSingleton::parse_child(ctx, singleton.coin, puzzle, solution)?,
        Some(child)
    );
    Ok(())
}

#[test]
fn test_metadata_singleton_action_returns_updated_settlement_child() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let updater = ctx.alloc(&ACS_MU)?;
    let updater_hash = ctx.tree_hash(updater).into();
    let root = ctx.alloc_hashed(&(Bytes32::new([1; 32]), ()))?;
    let store = create(&mut sim, ctx, alice.puzzle_hash, root, updater_hash)?;
    let id = store.info.launcher_id;
    let new_root = (Bytes32::new([2; 32]), ());
    let solution = ctx.alloc(&NewMetadataOutput {
        metadata_info: NewMetadataInfo {
            new_metadata: new_root,
            new_updater_puzzle_hash: updater_hash,
        },
        conditions: (),
    })?;
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(store);
    spends.conditions.required = Conditions::new().update_nft_metadata(updater, solution);
    let deltas = spends.apply(ctx, &[send_to_settlement(id)])?;
    let outputs = spends.finish_with_keys(ctx, &deltas, Relation::None, &keys(&alice))?;
    sim.spend_coins(ctx.take(), &[alice.sk])?;
    let offered = OfferCoins::from_outputs(&outputs).metadata_singletons[&id];
    assert!(sim.coin_state(offered.coin.coin_id()).is_some());
    assert_eq!(
        offered.info.metadata.tree_hash(),
        ctx.alloc_hashed(&new_root)?.tree_hash()
    );
    let parent = sim.coin_spend(store.coin.coin_id()).unwrap();
    let puzzle = ctx.alloc(&parent.puzzle_reveal)?;
    let solution = ctx.alloc(&parent.solution)?;
    let puzzle = crate::Puzzle::parse(ctx, puzzle);
    assert_eq!(
        MetadataSingleton::parse_child(ctx, store.coin, puzzle, solution)?,
        Some(offered)
    );
    Ok(())
}
