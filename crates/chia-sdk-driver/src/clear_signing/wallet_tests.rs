use std::slice;

use chia_protocol::{Bytes32, Coin, CoinSpend};
use chia_puzzle_types::{
    Memos,
    nft::NftMetadata,
    offer::{NotarizedPayment, Payment, SettlementPaymentsSolution},
};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_signer::{AggSigConstants, RequiredSignature};
use chia_sdk_test::{BlsPairWithCoin, Simulator};
use chia_sdk_types::{
    Conditions, MAINNET_CONSTANTS, TESTNET11_CONSTANTS, announcement_id,
    tree_hash_notarized_payment,
};
use clvm_traits::clvm_quote;
use clvm_utils::ToTreeHash;
use clvmr::NodePtr;
use rstest::rstest;

use crate::{
    BURN_PUZZLE_HASH, Cat, CatSpend, ClearSigningAsset, ClearSigningLimits, DriverError, Launcher,
    Layer, NftMint, P2DelegatedConditionsLayer, ParsedAsset, Reveals, SettlementLayer, Spend,
    SpendContext, SpendWithConditions, StandardLayer, TransferType, WalletTransaction,
    parse_wallet_transaction,
};

fn parse(
    ctx: &mut SpendContext,
    spends: &[CoinSpend],
    alice: &BlsPairWithCoin,
    reveals: Reveals,
) -> Result<WalletTransaction, DriverError> {
    parse_wallet_transaction(
        ctx,
        spends,
        &AggSigConstants::from(&*TESTNET11_CONSTANTS),
        &[alice.pk],
        &[alice.puzzle_hash],
        reveals,
    )
}

#[test]
fn transfer_change_and_foreign_preview() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(100);
    let bob = sim.bls(50);
    let hint = ctx.hint(alice.puzzle_hash)?;
    StandardLayer::new(alice.pk).spend(
        ctx,
        alice.coin,
        Conditions::new()
            .create_coin(bob.puzzle_hash, 75, hint)
            .create_coin(alice.puzzle_hash, 15, Memos::None)
            .assert_concurrent_spend(bob.coin.coin_id())
            .assert_seconds_absolute(0)
            .assert_before_seconds_absolute(100)
            .reserve_fee(4),
    )?;
    StandardLayer::new(bob.pk).spend(
        ctx,
        bob.coin,
        Conditions::new()
            .create_coin(alice.puzzle_hash, 48, Memos::None)
            .assert_before_seconds_absolute(50)
            .reserve_fee(2),
    )?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(tx.committed_spends.len(), 1);
    assert_eq!(tx.preview_spends.len(), 1);
    assert_eq!(tx.preview_spends[0].asset.coin(), bob.coin);
    assert_eq!(tx.preview_spends[0].signing_message, None);
    let spend = &tx.committed_spends[0];
    assert_eq!(spend.asset.coin(), alice.coin);
    assert_eq!(spend.signing_key, Some(alice.pk));
    let signatures = RequiredSignature::from_coin_spends(ctx, &spends, &sim.agg_sig_constants())?;
    let RequiredSignature::Bls(required) = &signatures[0] else {
        panic!()
    };
    assert_eq!(spend.signing_message, Some(required.message().into()));
    let mainnet = parse_wallet_transaction(
        ctx,
        &spends,
        &AggSigConstants::from(&*MAINNET_CONSTANTS),
        &[alice.pk],
        &[],
        Reveals::default(),
    )?;
    assert_ne!(
        mainnet.committed_spends[0].signing_message,
        spend.signing_message
    );
    assert_eq!(
        tx.change_coin_ids,
        [spend.children[1].asset.coin().coin_id()]
    );
    assert_eq!(tx.earliest_time, Some(0));
    assert_eq!(tx.expiration_time, Some(100));
    assert_eq!(tx.reserved_fee, 4);
    assert_eq!(tx.bundle_fee, Some(12));
    assert_eq!(tx.asset_flows[0].input_amount, 100);
    assert_eq!(tx.asset_flows[0].output_amount, 90);
    assert_eq!(tx.asset_flows[0].unaccounted_amount, 6);
    let preview = parse_wallet_transaction(
        ctx,
        &spends,
        &sim.agg_sig_constants(),
        &[],
        &[alice.puzzle_hash],
        Reveals::default(),
    )?;
    assert_eq!(preview.preview_spends.len(), 2);
    assert!(preview.committed_spends.is_empty() && preview.asset_flows.is_empty());
    assert!(preview.change_coin_ids.is_empty());
    assert_eq!(preview.reserved_fee, 0);
    assert!(
        sim.spend_coins(spends.clone(), slice::from_ref(&bob.sk))
            .is_err()
    );
    sim.spend_coins(spends, &[alice.sk, bob.sk])?;
    for child in &spend.children {
        assert_eq!(
            sim.coin_state(child.asset.coin().coin_id()).unwrap().coin,
            child.asset.coin()
        );
    }
    Ok(())
}

#[test]
fn zero_fee_split_combine_and_burn() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(100);
    let p2 = StandardLayer::new(alice.pk);
    p2.spend(
        ctx,
        alice.coin,
        Conditions::new()
            .create_coin(alice.puzzle_hash, 60, Memos::None)
            .create_coin(alice.puzzle_hash, 40, Memos::None),
    )?;
    for amount in [60, 40] {
        let coin = Coin::new(alice.coin.coin_id(), alice.puzzle_hash, amount);
        p2.spend(
            ctx,
            coin,
            if amount == 60 {
                Conditions::new().create_coin(BURN_PUZZLE_HASH, 100, Memos::None)
            } else {
                Conditions::new()
            },
        )?;
    }
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(tx.bundle_fee, Some(0));
    assert_eq!(tx.asset_flows[0].input_amount, 100);
    assert_eq!(tx.asset_flows[0].output_amount, 100);
    assert!(tx.change_coin_ids.is_empty());
    assert_eq!(
        tx.committed_spends[1].children[0].transfer_type,
        TransferType::Burned
    );
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[rstest]
fn settlement_requires_a_signed_assertion(
    #[values(true, false)] bound: bool,
) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(12);
    let bob = sim.bls(0);
    let puzzle_hash = SETTLEMENT_PAYMENT_HASH.into();
    let nonce = if bound {
        alice.coin.coin_id()
    } else {
        Bytes32::default()
    };
    let payment = NotarizedPayment::new(
        nonce,
        vec![
            Payment::new(alice.puzzle_hash, 5, Memos::None),
            Payment::new(bob.puzzle_hash, 7, Memos::None),
        ],
    );
    let id = announcement_id(puzzle_hash, tree_hash_notarized_payment(ctx, &payment));
    StandardLayer::new(alice.pk).spend(
        ctx,
        alice.coin,
        Conditions::new()
            .create_coin(puzzle_hash, 12, Memos::None)
            .assert_puzzle_announcement(id)
            .assert_puzzle_announcement(id),
    )?;
    let settlement =
        SettlementLayer.construct_spend(ctx, SettlementPaymentsSolution::new(vec![payment]))?;
    ctx.spend(Coin::new(alice.coin.coin_id(), puzzle_hash, 12), settlement)?;
    let spends = ctx.take();
    let missing = parse(ctx, &spends[..1], &alice, Reveals::default())?;
    assert_eq!(missing.unmatched_assertions, [id]);
    assert!(missing.asserted_payments.is_empty());
    let mut offer = spends.clone();
    offer[1].coin = Coin::new(Bytes32::default(), puzzle_hash, 0);
    let terms = parse(ctx, &offer, &alice, Reveals::default())?;
    assert_eq!(terms.bundle_fee, None);
    assert!(terms.preview_spends.is_empty());
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(tx.bundle_fee, Some(0));
    assert_eq!(tx.preview_spends.len(), 1);
    assert!(tx.unmatched_assertions.is_empty());
    assert_eq!(tx.asserted_payments, terms.asserted_payments);
    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(tx.received_payments[0].nonce_bound, bound);
    assert_eq!(tx.received_payments[0].payment.amount, 5);
    assert_eq!(tx.external_payments[0].payment.amount, 7);
    assert_eq!(tx.asset_flows[0].unaccounted_amount, 5);
    let unasserted = parse(ctx, &spends[1..], &alice, Reveals::default())?;
    assert!(unasserted.asserted_payments.is_empty());
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[rstest]
fn cat_custody(#[values(false, true)] revocable: bool) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(100);
    let bob = sim.bls(0);
    let p2 = StandardLayer::new(alice.pk);
    let memo = ctx.hint(alice.puzzle_hash)?;
    let (issue, cats) = Cat::single_issuance(
        ctx,
        alice.coin.coin_id(),
        revocable.then_some(bob.puzzle_hash),
        100,
        Conditions::new().create_coin(alice.puzzle_hash, 100, memo),
    )?;
    p2.spend(ctx, alice.coin, issue)?;
    let issuance = ctx.take();
    let tx = parse(ctx, &issuance, &alice, Reveals::default())?;
    assert_eq!(tx.unsupported_coin_ids, [cats[0].coin.parent_coin_info]);
    assert!(tx.unsupported_signing_coin_ids.is_empty());
    sim.spend_coins(issuance, slice::from_ref(&alice.sk))?;
    let memo = ctx.hint(bob.puzzle_hash)?;
    let inner = p2.spend_with_conditions(
        ctx,
        Conditions::new().create_coin(bob.puzzle_hash, 100, memo),
    )?;
    let expected = Cat::spend_all(ctx, &[CatSpend::new(cats[0], inner)])?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    let parsed = if revocable {
        assert!(tx.committed_spends.is_empty() && tx.asset_flows.is_empty());
        assert_eq!(tx.unsupported_signing_coin_ids, [cats[0].coin.coin_id()]);
        &tx.preview_spends[0]
    } else {
        assert!(tx.unsupported_coin_ids.is_empty());
        assert_eq!(
            tx.asset_flows[0].asset,
            ClearSigningAsset::Cat {
                asset_id: cats[0].info.asset_id,
                hidden_puzzle_hash: None
            }
        );
        &tx.committed_spends[0]
    };
    assert_eq!(parsed.children[0].asset, ParsedAsset::Cat(expected[0]));
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[test]
fn nft_transfer_preserves_identity() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let bob = sim.bls(0);
    let p2 = StandardLayer::new(alice.pk);
    let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    let (mint, nft) = Launcher::new(alice.coin.coin_id(), 1)
        .mint_nft(ctx, &NftMint::new(metadata, alice.puzzle_hash, 300, None))?;
    p2.spend(ctx, alice.coin, mint)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;
    let next = nft.transfer(ctx, &p2, bob.puzzle_hash, Conditions::new())?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(
        tx.committed_spends[0].children[0].asset,
        ParsedAsset::Nft(next)
    );
    assert_eq!(tx.asset_flows.len(), 1);
    assert_eq!(tx.asset_flows[0].unaccounted_amount, 0);
    assert!(
        matches!(tx.asset_flows[0].asset, ClearSigningAsset::Nft { launcher_id, royalty_basis_points: 300, .. } if launcher_id == nft.info.launcher_id)
    );
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[test]
fn unsupported_signatures_are_never_wallet_commitments() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(15);
    let puzzle = ctx.alloc(&1)?;
    let unknown = sim.new_coin(ctx.tree_hash(puzzle).into(), 15);
    let solution = ctx.alloc(
        &Conditions::new()
            .agg_sig_parent(alice.pk, vec![1].into())
            .create_coin(alice.puzzle_hash, 12, Memos::None)
            .reserve_fee(3),
    )?;
    ctx.spend(unknown, Spend::new(puzzle, solution))?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(tx.unsupported_signing_coin_ids, [unknown.coin_id()]);
    assert_eq!(tx.unsupported_coin_ids, tx.unsupported_signing_coin_ids);
    assert!(tx.committed_spends.is_empty() && tx.preview_spends.is_empty());
    assert!(tx.change_coin_ids.is_empty() && tx.asset_flows.is_empty());
    assert_eq!(tx.bundle_fee, Some(3));
    assert_eq!(tx.reserved_fee, 0);
    sim.spend_coins(spends, slice::from_ref(&alice.sk))?;

    let dynamic = StandardLayer::new(alice.pk)
        .delegated_inner_spend(ctx, Spend::new(puzzle, NodePtr::NIL))?;
    ctx.spend(alice.coin, dynamic)?;
    let spends = ctx.take();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::InvalidDelegatedSpendFormat)
    ));
    let p2 = StandardLayer::new(alice.pk);
    p2.spend(
        ctx,
        alice.coin,
        Conditions::new().agg_sig_me(alice.pk, vec![0; 32].into()),
    )?;
    let spends = ctx.take();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::Custom(msg)) if msg.contains("one AGG_SIG_ME") && msg.contains(&format!("{:?}", alice.coin.coin_id()))
    ));

    let bob = sim.bls(42);
    StandardLayer::new(bob.pk).spend(
        ctx,
        bob.coin,
        Conditions::new().agg_sig_me(alice.pk, vec![0; 32].into()),
    )?;
    let spends = ctx.take();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::Custom(msg)) if msg.contains("authorization") && msg.contains(&format!("{:?}", bob.coin.coin_id()))
    ));
    Ok(())
}

#[test]
fn delegated_conditions_key_is_checked() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(0);
    let p2 = P2DelegatedConditionsLayer::new(alice.pk);
    let coin = sim.new_coin(p2.tree_hash().into(), 15);
    let spend = p2.construct_spend(
        ctx,
        chia_sdk_types::puzzles::P2DelegatedConditionsSolution::new(vec![
            chia_sdk_types::Condition::create_coin(alice.puzzle_hash, 15, Memos::None),
        ]),
    )?;
    ctx.spend(coin, spend)?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(tx.committed_spends[0].asset.coin(), coin);
    assert_eq!(tx.change_coin_ids.len(), 1);
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[test]
fn limits_and_validation_are_hard_failures() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(9);
    let p2 = StandardLayer::new(alice.pk);
    for coin in [alice.coin, sim.new_coin(alice.puzzle_hash, 10)] {
        p2.spend(
            ctx,
            coin,
            Conditions::new().create_coin(alice.puzzle_hash, coin.amount, Memos::None),
        )?;
    }
    let mut spends = ctx.take();
    let limits =
        |cost, count, bytes| Reveals::with_limits(ClearSigningLimits::new(cost, count, bytes));
    assert!(matches!(
        parse(ctx, &spends, &alice, limits(0, 2, 10000)),
        Err(DriverError::CostBudgetExceeded)
    ));
    assert!(matches!(
        parse(ctx, &spends, &alice, limits(u64::MAX, 1, 10000)),
        Err(DriverError::TooManyReveals)
    ));
    assert!(matches!(
        parse(ctx, &spends, &alice, limits(u64::MAX, 2, 2)),
        Err(DriverError::RevealsTooLarge)
    ));
    let shared = limits(2_000_000, 2, 10000);
    parse(ctx, &spends[..1], &alice, shared.clone())?;
    assert!(matches!(
        parse(ctx, &spends, &alice, shared),
        Err(DriverError::CostBudgetExceeded)
    ));
    let preloaded = Reveals::from_coin_spends(ctx, &spends)?;
    assert!(parse(ctx, &[], &alice, preloaded).is_err());
    spends[1] = spends[0].clone();
    assert!(parse(ctx, &spends, &alice, Reveals::default()).is_err());
    spends[1].coin.puzzle_hash = Bytes32::default();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::WrongPuzzleHash)
    ));
    let malformed = ctx.alloc(&clvm_quote!([(51, ())]))?;
    let coin = sim.new_coin(ctx.tree_hash(malformed).into(), 1);
    ctx.spend(coin, Spend::new(malformed, NodePtr::NIL))?;
    let spends = ctx.take();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::Custom(msg)) if msg.contains("puzzle output") && msg.contains(&format!("{:?}", coin.coin_id()))
    ));
    Ok(())
}

#[cfg(feature = "chip-0052")]
#[test]
fn partial_offer_terms_fill_and_cancellation() -> anyhow::Result<()> {
    use crate::{PartialOffer, PartialOfferAsset, PartialOfferInfo, Relation, Spends};
    use chia_protocol::SpendBundle;
    use chia_sdk_test::sign_transaction;
    use indexmap::indexmap;
    use std::num::NonZeroU64;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(20);
    let p2 = StandardLayer::new(alice.pk);
    let bob = sim.bls(10);
    let bob_p2 = StandardLayer::new(bob.pk);
    let memo = ctx.hint(bob.puzzle_hash)?;
    let (issue, cats) = Cat::single_issuance(
        ctx,
        bob.coin.coin_id(),
        None,
        10,
        Conditions::new().create_coin(bob.puzzle_hash, 10, memo),
    )?;
    bob_p2.spend(ctx, bob.coin, issue)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&bob.sk))?;

    let info = PartialOfferInfo::from_amounts(
        PartialOfferAsset::Xch,
        PartialOfferAsset::Cat {
            asset_id: cats[0].info.asset_id,
            hidden_puzzle_hash: None,
        },
        alice.puzzle_hash,
        NonZeroU64::new(20).unwrap(),
        NonZeroU64::new(10).unwrap(),
    )
    .with_required_fee(1);
    let mut reveals = Reveals::default();
    reveals.reveal_partial_offer(info);
    let memos = info.creation_memos(ctx)?;
    p2.spend(
        ctx,
        alice.coin,
        Conditions::new().create_coin(info.p2_puzzle_hash(), 20, memos),
    )?;
    let spends = ctx.take();
    let missing = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(
        missing.committed_spends[0].children[0].transfer_type,
        TransferType::Sent
    );
    assert!(matches!(
        parse_wallet_transaction(
            ctx,
            &spends,
            &sim.agg_sig_constants(),
            &[alice.pk],
            &[],
            reveals.clone()
        ),
        Err(DriverError::Custom(message)) if message.contains("trusted wallet destinations")
    ));
    let tx = parse(ctx, &spends, &alice, reveals.clone())?;
    let child = &tx.committed_spends[0].children[0];
    assert_eq!(child.transfer_type, TransferType::PartialOffer(info));
    assert!(tx.received_payments.is_empty());
    sim.spend_coins(spends, slice::from_ref(&alice.sk))?;

    let offer = PartialOffer::new(child.asset.coin(), None, info);
    // Take the smallest fill, paying one CAT for two XCH. The fill reserves one
    // mojo itself. Its fee must not become a fee reserved by Bob's keys.
    let fill = offer.fill(ctx, 1)?;
    let mut inputs = Spends::new(bob.puzzle_hash);
    inputs.add(cats[0]);
    inputs.add(sim.new_coin(bob.puzzle_hash, 3));
    inputs.add(fill.offer.offered_coins().clone());
    let deltas = inputs.apply(ctx, &fill.actions())?;
    inputs.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! { bob.puzzle_hash => bob.pk },
    )?;
    let spends = ctx.take();
    let signature = sign_transaction(&spends, slice::from_ref(&bob.sk))?;
    let bundle = fill.offer.take(SpendBundle::new(spends, signature));
    let tx = parse(ctx, &bundle.coin_spends, &bob, reveals.clone())?;
    assert!(tx.unsupported_signing_coin_ids.is_empty());
    assert_eq!(tx.reserved_fee, 0);
    assert_eq!(tx.bundle_fee, Some(1));
    assert_eq!(tx.received_payments.len(), 1);
    let receipt = &tx.received_payments[0];
    assert_eq!(receipt.asset, ClearSigningAsset::Xch);
    assert_eq!(receipt.payment.amount, 2);
    assert_eq!(receipt.payment.puzzle_hash, bob.puzzle_hash);
    assert!(!receipt.nonce_bound);
    let xch = tx
        .asset_flows
        .iter()
        .find(|f| f.asset == ClearSigningAsset::Xch)
        .unwrap();
    assert_eq!(xch.received_amount, 2);
    assert_eq!(xch.unaccounted_amount, 1);
    assert!(tx.unmatched_assertions.is_empty());
    assert_eq!(tx.external_payments.len(), 1);
    let paid = &tx.external_payments[0];
    assert_eq!(paid.payment.amount, 1);
    assert_eq!(paid.payment.puzzle_hash, alice.puzzle_hash);
    assert_eq!(
        paid.asset,
        ClearSigningAsset::Cat {
            asset_id: cats[0].info.asset_id,
            hidden_puzzle_hash: None
        }
    );
    assert_eq!(
        tx.asset_flows
            .iter()
            .find(|flow| flow.asset == paid.asset)
            .unwrap()
            .paid_amount,
        1
    );
    let preview = tx
        .preview_spends
        .iter()
        .find(|s| s.asset.coin() == offer.coin)
        .unwrap();
    assert_eq!(preview.fill_requested_amount, Some(1));
    let offer = fill.child.unwrap();
    assert_eq!(offer.coin.amount, 18);
    assert!(
        preview
            .children
            .iter()
            .any(|c| c.asset.coin() == offer.coin)
    );
    sim.new_transaction(bundle)?;

    let cancel = p2.spend_with_conditions(
        ctx,
        Conditions::new().create_coin(alice.puzzle_hash, offer.coin.amount, Memos::None),
    )?;
    offer.claw_back(ctx, cancel)?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, reveals)?;
    assert_eq!(tx.committed_spends[0].partial_offer, Some(info));
    assert_eq!(tx.committed_spends[0].fill_requested_amount, None);
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[test]
fn clawback_recipient_is_not_change_and_recovery_is_conditional() -> anyhow::Result<()> {
    use crate::{ClawbackInfo, ClawbackPath, ClawbackV2};
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(10);
    let p2 = StandardLayer::new(alice.pk);
    let clawback = ClawbackV2::new(alice.puzzle_hash, alice.puzzle_hash, 100, 10, false);
    let memos = ctx.memos(&clvm_traits::clvm_list!(alice.puzzle_hash, clawback.memo()))?;
    p2.spend(
        ctx,
        alice.coin,
        Conditions::new().create_coin(clawback.tree_hash().into(), 10, memos),
    )?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    let child = &tx.committed_spends[0].children[0];
    assert_eq!(child.memos.clawback, Some(clawback));
    assert!(tx.change_coin_ids.is_empty());
    sim.spend_coins(spends, slice::from_ref(&alice.sk))?;
    let coin = child.asset.coin();
    clawback.recover_coin_spend(ctx, coin, &p2, Conditions::new())?;
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    assert_eq!(tx.unsupported_signing_coin_ids, [coin.coin_id()]);
    assert!(tx.preview_spends.is_empty());
    let mut reveals = Reveals::default();
    reveals.reveal_clawback(clawback);
    let mut wrong_amount = spends.clone();
    wrong_amount[0].coin.amount += 1;
    assert!(matches!(
        parse(ctx, &wrong_amount, &alice, reveals.clone()),
        Err(DriverError::Custom(message)) if message.contains("clawback amount")
    ));
    let tx = parse(ctx, &spends, &alice, reveals)?;
    assert!(tx.committed_spends.is_empty());
    assert_eq!(tx.unsupported_signing_coin_ids, [coin.coin_id()]);
    assert_eq!(
        tx.preview_spends[0].clawback,
        Some(ClawbackInfo::new(clawback, ClawbackPath::Sender))
    );
    sim.spend_coins(spends, &[alice.sk])?;
    Ok(())
}

#[test]
fn unsupported_outgoing_authorization_is_a_hard_error() -> anyhow::Result<()> {
    use chia_sdk_types::{MessageFlags, MessageSide};

    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let recipient = ctx.alloc(&Bytes32::new([3; 32]))?;
    StandardLayer::new(alice.pk).spend(
        ctx,
        alice.coin,
        Conditions::new().send_message(mode, vec![1].into(), vec![recipient]),
    )?;
    let spends = ctx.take();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::Custom(message)) if message.contains("SEND_MESSAGE")
    ));
    let bob = sim.bls(2);
    let preview = parse(ctx, &spends, &bob, Reveals::default())?;
    assert_eq!(preview.preview_spends.len(), 1);
    assert!(preview.committed_spends.is_empty());
    Ok(())
}

#[test]
fn wide_totals_and_fee_overflow() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(u64::MAX);
    let p2 = StandardLayer::new(alice.pk);
    let coins = [alice.coin, sim.new_coin(alice.puzzle_hash, 1)];
    for coin in coins {
        p2.spend(ctx, coin, Conditions::new())?;
    }
    let spends = ctx.take();
    let tx = parse(ctx, &spends, &alice, Reveals::default())?;
    let total = u128::from(u64::MAX) + 1;
    assert_eq!(tx.bundle_fee, Some(total));
    assert_eq!(tx.asset_flows[0].unaccounted_amount, total);
    for coin in coins {
        p2.spend(ctx, coin, Conditions::new().reserve_fee(coin.amount))?;
    }
    let spends = ctx.take();
    assert!(matches!(
        parse(ctx, &spends, &alice, Reveals::default()),
        Err(DriverError::TryFromInt(_))
    ));
    Ok(())
}

// Sage #890. The same NFT settles both the ask and bid in one bundle.
#[test]
fn pass_through_nft_keeps_both_royalties_and_taker_net_separate() -> anyhow::Result<()> {
    use crate::RoyaltyInfo;
    use chia_sdk_types::conditions::{TradePrice, TransferNft};

    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let seller = sim.bls(1);
    let bidder = sim.bls(1030);
    let taker = sim.bls(10);
    let creator = sim.bls(0);
    let owner = StandardLayer::new(seller.pk);
    let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    let mut mint = NftMint::new(metadata, seller.puzzle_hash, 300, None);
    mint.royalty_puzzle_hash = creator.puzzle_hash;
    let (conditions, nft) = Launcher::new(seller.coin.coin_id(), 1).mint_nft(ctx, &mint)?;
    owner.spend(ctx, seller.coin, conditions)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&seller.sk))?;

    let settlement = SETTLEMENT_PAYMENT_HASH.into();
    let royalties = RoyaltyInfo::new(nft.info.launcher_id, creator.puzzle_hash, 300);
    let prepaid = royalties.payment(ctx, 30)?;
    let owed = royalties.payment(ctx, 15)?;
    let ask = NotarizedPayment::new(
        nft.coin.coin_id(),
        vec![Payment::new(seller.puzzle_hash, 500, Memos::None)],
    );
    let ask_id = announcement_id(settlement, tree_hash_notarized_payment(ctx, &ask));
    let (_, offered) = nft.assign_owner(
        ctx,
        &owner,
        settlement,
        TransferNft::new(None, vec![TradePrice::new(500, settlement)], None),
        Conditions::new().assert_puzzle_announcement(ask_id),
    )?;
    let bid = NotarizedPayment::new(
        bidder.coin.coin_id(),
        vec![Payment::new(
            bidder.puzzle_hash,
            1,
            ctx.hint(bidder.puzzle_hash)?,
        )],
    );
    let bid_id = announcement_id(
        offered.coin.puzzle_hash,
        tree_hash_notarized_payment(ctx, &bid),
    );
    let prepaid_id = announcement_id(settlement, tree_hash_notarized_payment(ctx, &prepaid));
    StandardLayer::new(bidder.pk).spend(
        ctx,
        bidder.coin,
        Conditions::new()
            .create_coin(settlement, 1000, Memos::None)
            .create_coin(settlement, 30, Memos::None)
            .assert_puzzle_announcement(bid_id)
            .assert_puzzle_announcement(prepaid_id),
    )?;
    let spend = SettlementLayer.construct_spend(ctx, SettlementPaymentsSolution::new(vec![bid]))?;
    let delivered = offered.spend(ctx, spend)?;
    for (amount, payments) in [(1000, vec![ask, owed]), (30, vec![prepaid])] {
        let spend =
            SettlementLayer.construct_spend(ctx, SettlementPaymentsSolution::new(payments))?;
        ctx.spend(Coin::new(bidder.coin.coin_id(), settlement, amount), spend)?;
    }
    StandardLayer::new(taker.pk).spend(
        ctx,
        taker.coin,
        Conditions::new()
            .assert_concurrent_spend(nft.coin.coin_id())
            .assert_concurrent_spend(bidder.coin.coin_id())
            .create_coin(taker.puzzle_hash, 495, Memos::None),
    )?;
    let spends = ctx.take();
    let buyer = parse(ctx, &spends, &bidder, Reveals::default())?;
    assert_eq!(buyer.received_payments.len(), 1);
    assert!(matches!(buyer.received_payments[0].asset,
        ClearSigningAsset::Nft { launcher_id, .. } if launcher_id == nft.info.launcher_id));
    assert_eq!(buyer.external_payments.len(), 1);
    assert_eq!(buyer.external_payments[0].payment.amount, 30);
    assert_eq!(buyer.external_payments[0].royalty_basis_points, Some(300));
    assert_eq!(
        buyer.committed_spends[0].children[0].asset.coin().amount,
        1000
    );
    let sale = parse(ctx, &spends, &seller, Reveals::default())?;
    assert_eq!(sale.received_payments[0].payment.amount, 500);
    assert_eq!(sale.external_payments.len(), 1);
    assert_eq!(sale.external_payments[0].payment.amount, 15);
    assert_eq!(sale.external_payments[0].royalty_basis_points, Some(300));

    // The gross legs above belong to the makers' authorizations. Concurrent
    // assertions do not let the taker claim those payments or the NFT.
    let tx = parse(ctx, &spends, &taker, Reveals::default())?;
    assert_eq!(tx.bundle_fee, Some(0));
    assert_eq!(tx.reserved_fee, 0);
    assert!(tx.asserted_payments.is_empty());
    assert_eq!(tx.committed_spends.len(), 1);
    assert_eq!(tx.asset_flows.len(), 1);
    let flow = &tx.asset_flows[0];
    assert_eq!(flow.asset, ClearSigningAsset::Xch);
    assert_eq!(flow.output_amount - flow.input_amount, 485);
    assert!(
        tx.preview_spends
            .iter()
            .any(|s| s.asset.coin() == offered.coin)
    );
    sim.spend_coins(spends, &[seller.sk, bidder.sk, taker.sk])?;
    assert_eq!(delivered.info.p2_puzzle_hash, bidder.puzzle_hash);
    assert!(sim.coin_state(delivered.coin.coin_id()).is_some());
    let balance = |hash| {
        sim.unspent_coins(hash, false)
            .iter()
            .map(|c| c.amount)
            .sum::<u64>()
    };
    assert_eq!(balance(creator.puzzle_hash), 45);
    assert_eq!(balance(seller.puzzle_hash), 500);
    assert_eq!(balance(taker.puzzle_hash), 495);
    Ok(())
}

#[test]
fn unsupported_foreign_input_does_not_request_a_wallet_signature() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(20);
    let bob = sim.bls(0);
    StandardLayer::new(alice.pk).spend(ctx, alice.coin, Conditions::new().reserve_fee(1))?;
    let puzzle = ctx.alloc(&1)?;
    let foreign = sim.new_coin(ctx.tree_hash(puzzle).into(), 15);
    let conditions = ctx.alloc(&Conditions::new().agg_sig_parent(bob.pk, vec![1].into()))?;
    ctx.spend(foreign, Spend::new(puzzle, conditions))?;
    let spends = ctx.take();
    for sign_both in [false, true] {
        let keys = if sign_both {
            vec![alice.pk, bob.pk]
        } else {
            vec![alice.pk]
        };
        let tx = parse_wallet_transaction(
            ctx,
            &spends,
            &sim.agg_sig_constants(),
            &keys,
            &[],
            Reveals::default(),
        )?;
        assert_eq!(tx.unsupported_coin_ids, [foreign.coin_id()]);
        assert_eq!(
            tx.unsupported_signing_coin_ids,
            if sign_both {
                vec![foreign.coin_id()]
            } else {
                vec![]
            }
        );
        assert_eq!(tx.committed_spends.len(), 1);
        assert_eq!(tx.committed_spends[0].asset.coin(), alice.coin);
        assert_eq!(tx.reserved_fee, 1);
    }
    sim.spend_coins(spends, &[alice.sk, bob.sk])?;
    Ok(())
}

fn cat_payment(
    ctx: &mut SpendContext,
    cat: crate::CatInfo,
    payment: NotarizedPayment,
) -> anyhow::Result<(Bytes32, CoinSpend)> {
    let id = announcement_id(
        cat.puzzle_hash().into(),
        tree_hash_notarized_payment(ctx, &payment),
    );
    let settlement =
        SettlementLayer.construct_spend(ctx, SettlementPaymentsSolution::new(vec![payment]))?;
    let puzzle = cat.construct_puzzle(ctx, settlement.puzzle)?;
    Ok((
        id,
        CoinSpend::new(
            Coin::new(Bytes32::default(), cat.puzzle_hash().into(), 0),
            ctx.serialize(&puzzle)?,
            ctx.serialize(&settlement.solution)?,
        ),
    ))
}

#[rstest]
fn revocable_settlement_cannot_prove_receipt(
    #[values(false, true)] revocable: bool,
) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(10);
    let cat = crate::CatInfo::new(
        Bytes32::new([42; 32]),
        revocable.then_some(Bytes32::new([3; 32])),
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let payment = NotarizedPayment::new(
        alice.coin.coin_id(),
        vec![Payment::new(alice.puzzle_hash, 10, Memos::None)],
    );
    let (id, placeholder) = cat_payment(ctx, cat, payment)?;
    StandardLayer::new(alice.pk).spend(
        ctx,
        alice.coin,
        Conditions::new().assert_puzzle_announcement(id),
    )?;
    let mut spends = ctx.take();
    spends.push(placeholder);
    let tx = parse(ctx, &spends, &alice, Reveals::default());
    if revocable {
        assert!(matches!(tx, Err(DriverError::Custom(msg)) if msg.contains("revocable CAT")));
    } else {
        assert_eq!(tx?.received_payments[0].payment.amount, 10);
    }
    Ok(())
}

#[cfg(feature = "chip-0052")]
#[test]
fn partial_offer_creation_checks_shared_payments_and_revocable_terms() -> anyhow::Result<()> {
    use crate::{PartialOffer, PartialOfferAsset, PartialOfferInfo};
    use std::num::NonZeroU64;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(60);
    let p2 = StandardLayer::new(alice.pk);
    let asset_id = Bytes32::new([7; 32]);
    let terms = |hidden_puzzle_hash| {
        PartialOfferInfo::from_amounts(
            PartialOfferAsset::Xch,
            PartialOfferAsset::Cat {
                asset_id,
                hidden_puzzle_hash,
            },
            alice.puzzle_hash,
            NonZeroU64::new(20).unwrap(),
            NonZeroU64::new(10).unwrap(),
        )
    };
    let info = terms(None);
    let mut reveals = Reveals::default();
    reveals.reveal_partial_offer(info);
    let memo = info.creation_memos(ctx)?;
    for (other, other_memo) in [(info, Memos::None), (info.with_required_fee(1), memo)] {
        p2.spend(
            ctx,
            alice.coin,
            Conditions::new()
                .create_coin(info.p2_puzzle_hash(), 20, memo)
                .create_coin(other.p2_puzzle_hash(), 40, other_memo),
        )?;
        let spends = ctx.take();
        let error = parse(ctx, &spends, &alice, reveals.clone()).unwrap_err();
        if other == info {
            assert!(matches!(error, DriverError::PartialOfferSiblings));
        } else {
            assert!(matches!(error, DriverError::Custom(msg) if msg.contains("sibling output")));
        }
    }

    let coin = Coin::new(alice.coin.coin_id(), info.puzzle_hash(), 60);
    let payment = PartialOffer::new(coin, None, info).notarized_payment(ctx, 10)?;
    let cat = crate::CatInfo::new(asset_id, None, SETTLEMENT_PAYMENT_HASH.into());
    let (id, placeholder) = cat_payment(ctx, cat, payment)?;
    p2.spend(
        ctx,
        alice.coin,
        Conditions::new()
            .create_coin(info.p2_puzzle_hash(), 60, memo)
            .assert_puzzle_announcement(id),
    )?;
    let mut spends = ctx.take();
    spends.push(placeholder);
    for context in [reveals.clone(), Reveals::default()] {
        let tx = parse(ctx, &spends, &alice, context)?;
        assert!(!tx.received_payments[0].nonce_bound);
    }

    let revocable = terms(Some(Bytes32::new([1; 32])));
    reveals.reveal_partial_offer(revocable);
    let memo = revocable.creation_memos(ctx)?;
    p2.spend(
        ctx,
        alice.coin,
        Conditions::new().create_coin(revocable.p2_puzzle_hash(), 60, memo),
    )?;
    let spends = ctx.take();
    assert!(
        matches!(parse(ctx, &spends, &alice, reveals), Err(DriverError::Custom(msg)) if msg.contains("revocable CAT"))
    );
    Ok(())
}

#[test]
fn signed_nft_announcement_can_authorize_an_unrevealed_deposit() -> anyhow::Result<()> {
    use crate::{P2SingletonLayer, SingletonInfo};
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let p2 = StandardLayer::new(alice.pk);
    let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    let (mint, nft) = Launcher::new(alice.coin.coin_id(), 1)
        .mint_nft(ctx, &NftMint::new(metadata, alice.puzzle_hash, 300, None))?;
    p2.spend(ctx, alice.coin, mint)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;
    let deposit = P2SingletonLayer::new(nft.info.launcher_id);
    let coin = sim.new_coin(deposit.tree_hash().into(), 99);
    let child = nft.transfer(
        ctx,
        &p2,
        alice.puzzle_hash,
        Conditions::new().create_puzzle_announcement(coin.coin_id().into()),
    )?;
    deposit.spend_coin(ctx, coin, nft.info.inner_puzzle_hash().into())?;
    let spends = ctx.take();
    for slice in [&spends[..1], &spends[..]] {
        let tx = parse(ctx, slice, &alice, Reveals::default())?;
        assert!(tx.committed_spends.is_empty());
        assert_eq!(tx.unsupported_signing_coin_ids, [nft.coin.coin_id()]);
    }
    sim.spend_coins(spends, &[alice.sk])?;
    assert!(sim.coin_state(child.coin.coin_id()).is_some());
    Ok(())
}

#[rstest]
fn nft_receipt_must_match_the_signed_asset(
    #[values(false, true)] changed: bool,
) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let p2 = StandardLayer::new(alice.pk);
    let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    let (mint, nft) = Launcher::new(alice.coin.coin_id(), 1)
        .mint_nft(ctx, &NftMint::new(metadata, alice.puzzle_hash, 300, None))?;
    p2.spend(ctx, alice.coin, mint)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

    let mut receipt = nft.info;
    receipt.p2_puzzle_hash = SETTLEMENT_PAYMENT_HASH.into();
    if changed {
        receipt.metadata = crate::HashedPtr::NIL;
    }
    let payment = NotarizedPayment::new(
        nft.coin.coin_id(),
        vec![Payment::new(
            alice.puzzle_hash,
            1,
            ctx.hint(alice.puzzle_hash)?,
        )],
    );
    let puzzle = receipt.into_layers(SettlementLayer).construct_puzzle(ctx)?;
    let hash = ctx.tree_hash(puzzle).into();
    let id = announcement_id(hash, tree_hash_notarized_payment(ctx, &payment));
    let solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![payment]))?;
    let placeholder = CoinSpend::new(
        Coin::new(Bytes32::default(), hash, 0),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&solution)?,
    );
    let _offered = nft.transfer(
        ctx,
        &p2,
        SETTLEMENT_PAYMENT_HASH.into(),
        Conditions::new().assert_puzzle_announcement(id),
    )?;
    let mut spends = ctx.take();
    spends.push(placeholder);
    let result = parse(ctx, &spends, &alice, Reveals::default());
    if changed {
        assert!(matches!(result, Err(DriverError::Custom(msg)) if msg.contains("NFT details")));
    } else {
        let tx = result?;
        assert_eq!(tx.received_payments.len(), 1);
        assert_eq!(tx.asset_flows.len(), 1);
        assert_eq!(tx.asset_flows[0].asset, tx.received_payments[0].asset);
        assert_eq!(tx.asset_flows[0].received_amount, 1);
    }
    Ok(())
}

#[rstest]
#[case::did(crate::Action::create_empty_did())]
#[case::cat(crate::Action::single_issue_cat(None, 100))]
fn signed_launch_verifies_the_exact_eve(
    #[case] action: crate::Action,
    #[values(0, 10)] fee: u64,
) -> anyhow::Result<()> {
    use crate::{Action, Id, Relation, Spends};
    use indexmap::indexmap;

    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1000);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(alice.coin);
    // Sage spends the eve with the same standard key as the funding coin.
    let deltas = spends.apply(ctx, &[Action::fee(fee), action])?;
    let outputs = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! { alice.puzzle_hash => alice.pk },
    )?;
    let id = Id::New(1);
    let eve = if let Some(did) = outputs.dids.get(&id) {
        did.coin.parent_coin_info
    } else {
        outputs.cats[&id][0].coin.parent_coin_info
    };
    let bundle = ctx.take();
    let requests = RequiredSignature::from_coin_spends(ctx, &bundle, &sim.agg_sig_constants())?;
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .any(|r| matches!(r, RequiredSignature::Bls(sig)
        if sig.public_key == alice.pk && sig.appended_info.as_slice() == eve.as_ref()))
    );
    for supplied in [bundle.clone(), bundle.iter().rev().cloned().collect()] {
        let tx = parse(ctx, &supplied, &alice, Reveals::default())?;
        assert_eq!(tx.committed_spends.len(), 2);
        assert!(tx.unsupported_coin_ids.is_empty());
        assert!(tx.unsupported_signing_coin_ids.is_empty());
        assert_eq!(tx.reserved_fee, fee);
        assert_eq!(tx.bundle_fee, Some(u128::from(fee)));
        let signed = tx
            .committed_spends
            .iter()
            .find(|s| s.asset.coin().coin_id() == eve)
            .unwrap();
        let amount = if let Some(did) = outputs.dids.get(&id) {
            assert_eq!(tx.did_launcher_ids, [did.info.launcher_id]);
            assert_eq!(signed.children[0].asset, ParsedAsset::Did(*did));
            1
        } else {
            assert!(tx.did_launcher_ids.is_empty());
            assert_eq!(
                signed.children[0].asset,
                ParsedAsset::Cat(outputs.cats[&id][0])
            );
            100
        };
        for s in &tx.committed_spends {
            assert!(requests.iter().any(|r|matches!(r, RequiredSignature::Bls(sig)
                if sig.appended_info.as_slice() == s.asset.coin().coin_id().as_ref() && Some(sig.public_key)==s.signing_key && s.signing_message.as_deref()==Some(sig.message().as_slice()))));
        }
        assert_eq!(tx.change_coin_ids.len(), 2);
        assert!(
            tx.change_coin_ids
                .contains(&signed.children[0].asset.coin().coin_id())
        );
        assert_eq!(tx.asset_flows.len(), 2);
        for flow in &tx.asset_flows {
            assert_eq!(flow.unaccounted_amount, 0);
            if flow.asset == ClearSigningAsset::Xch {
                assert_eq!(
                    (flow.input_amount, flow.output_amount, flow.melted_amount),
                    (1000, 1000 - amount - u128::from(fee), amount)
                );
            } else {
                assert_eq!(
                    (flow.input_amount, flow.output_amount, flow.issued_amount),
                    (0, amount, amount)
                );
            }
        }
        assert!(
            parse_wallet_transaction(
                ctx,
                &supplied,
                &sim.agg_sig_constants(),
                &[alice.pk],
                &[],
                Reveals::default()
            )
            .is_err()
        );
    }
    for missing in 0..bundle.len() {
        let mut partial = bundle.clone();
        partial.remove(missing);
        assert!(parse(ctx, &partial, &alice, Reveals::default()).is_err());
    }
    // The outer solution is unsigned. A different launcher solution or a
    // purported different CAT ring must never make it into the summary.
    let mut changed = bundle.clone();
    if let Some(did) = outputs.dids.get(&id) {
        let launcher = changed
            .iter_mut()
            .find(|s| s.coin.coin_id() == did.info.launcher_id)
            .unwrap();
        let ptr = ctx.alloc(&launcher.solution)?;
        let mut solution: chia_puzzle_types::singleton::LauncherSolution<NodePtr> =
            ctx.extract(ptr)?;
        solution.key_value_list = ctx.alloc(&42)?;
        launcher.solution = ctx.serialize(&solution)?;
        assert!(parse(ctx, &changed, &alice, Reveals::default()).is_err());
    } else {
        let cat = changed
            .iter_mut()
            .find(|s| s.coin.coin_id() == eve)
            .unwrap();
        let ptr = ctx.alloc(&cat.solution)?;
        let mut solution: chia_puzzle_types::cat::CatSolution<NodePtr> = ctx.extract(ptr)?;
        solution.prev_subtotal = 1;
        cat.solution = ctx.serialize(&solution)?;
        let tx = parse(ctx, &changed, &alice, Reveals::default())?;
        assert_eq!(tx.unsupported_signing_coin_ids, [eve]);
    }
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

#[rstest]
fn pre_split_reveal_does_not_make_a_shared_payment_exclusive(
    #[values(false, true)] share_second: bool,
    #[values(false, true)] intermediary: bool,
) -> anyhow::Result<()> {
    use crate::{P2ConditionsOrSingleton, P2ConditionsOrSingletonVersion};
    use clvm_traits::clvm_list;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(12);
    let settlement = SETTLEMENT_PAYMENT_HASH.into();
    let payment = NotarizedPayment::new(
        alice.coin.coin_id(),
        vec![Payment::new(alice.puzzle_hash, 7, Memos::None)],
    );
    let id = announcement_id(settlement, tree_hash_notarized_payment(ctx, &payment));
    let separate = NotarizedPayment::new(
        crate::Offer::nonce(vec![alice.coin.coin_id()]),
        vec![Payment::new(alice.puzzle_hash, 5, Memos::None)],
    );
    let separate_id = announcement_id(settlement, tree_hash_notarized_payment(ctx, &separate));
    let fixed = Conditions::new()
        .create_coin(settlement, 12, Memos::None)
        .assert_puzzle_announcement(id);
    let fixed = if share_second {
        fixed.assert_puzzle_announcement(separate_id)
    } else {
        fixed
    };
    let delegated = ctx.delegated_spend(fixed.clone())?;
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        Bytes32::new([42; 32]),
        0,
        ctx.tree_hash(delegated.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.puzzle_hash, &fixed))?;
    let (child, destination, memos) = if intermediary {
        let quoted =
            ctx.delegated_spend(Conditions::new().create_coin(p2.tree_hash().into(), 12, memos))?;
        let coin = Coin::new(
            alice.coin.coin_id(),
            ctx.tree_hash(quoted.puzzle).into(),
            12,
        );
        ctx.spend(coin, quoted)?;
        (
            Coin::new(coin.coin_id(), p2.tree_hash().into(), 12),
            coin.puzzle_hash,
            Memos::None,
        )
    } else {
        (
            Coin::new(alice.coin.coin_id(), p2.tree_hash().into(), 12),
            p2.tree_hash().into(),
            memos,
        )
    };
    StandardLayer::new(alice.pk).spend(
        ctx,
        alice.coin,
        Conditions::new()
            .create_coin(destination, 12, memos)
            .assert_puzzle_announcement(id)
            .assert_puzzle_announcement(separate_id),
    )?;
    let spend = p2.fixed_spend(ctx, delegated)?;
    ctx.spend(child, spend)?;
    let spend = SettlementLayer.construct_spend(
        ctx,
        SettlementPaymentsSolution::new(vec![payment, separate]),
    )?;
    ctx.spend(Coin::new(child.coin_id(), settlement, 12), spend)?;
    let bundle = ctx.take();
    sim.spend_coins(bundle.clone(), slice::from_ref(&alice.sk))?;
    let mut reveals = Reveals::default();
    reveals.reveal_p2_conditions_or_singleton(p2);
    // Omit the child spend too: the disclosed fixed path alone is enough
    // to warn, but never enough to add a payment to the parent's totals.
    let without_child: Vec<_> = bundle.iter().filter(|s| s.coin != child).cloned().collect();
    for (spends, revealed, context) in [
        (&bundle, false, Reveals::default()),
        (&bundle, true, reveals.clone()),
        (&without_child, true, reveals),
    ] {
        let tx = parse(ctx, spends, &alice, context)?;
        let source = if intermediary {
            tx.preview_spends
                .iter()
                .find(|s| s.asset.coin().coin_id() == child.parent_coin_info)
                .unwrap()
        } else {
            &tx.committed_spends[0]
        };
        let transfer = &source.children[0].transfer_type;
        if revealed {
            assert!(matches!(transfer, TransferType::OfferPreSplit(_)));
        } else {
            assert_eq!(transfer, &TransferType::Sent);
        }
        assert_eq!(tx.received_payments.len(), 2);
        assert_eq!(tx.received_payments[0].payment.amount, 7);
        assert_eq!(tx.received_payments[1].nonce_bound, !share_second);
        assert!(!tx.received_payments[0].nonce_bound);
    }
    Ok(())
}

#[rstest]
#[case::revocable_cat(0)]
#[case::signature_tail(1)]
#[case::recovery_did(2)]
#[case::larger_did(3)]
fn unsupported_launch_authorizations_stay_blocked(#[case] kind: u8) -> anyhow::Result<()> {
    use crate::{Action, HashedPtr, Id, Relation, Spends};
    use chia_puzzle_types::cat::EverythingWithSignatureTailArgs;
    use indexmap::indexmap;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1000);
    let bob = sim.bls(0);
    let action = match kind {
        0 => Action::single_issue_cat(Some(bob.puzzle_hash), 100),
        1 => {
            let tail = ctx.curry(EverythingWithSignatureTailArgs::new(bob.pk))?;
            Action::issue_cat(Spend::new(tail, NodePtr::NIL), None, 100)
        }
        2 => Action::create_did(Some(bob.puzzle_hash), 1, HashedPtr::NIL, 1),
        _ => Action::create_did(None, 1, HashedPtr::NIL, 3),
    };
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(alice.coin);
    let deltas = spends.apply(ctx, &[Action::fee(1), action])?;
    let outputs = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! { alice.puzzle_hash => alice.pk },
    )?;
    let id = Id::New(1);
    let eve = if let Some(did) = outputs.dids.get(&id) {
        did.coin.parent_coin_info
    } else {
        outputs.cats[&id][0].coin.parent_coin_info
    };
    let bundle = ctx.take();
    let tx = parse(ctx, &bundle, &alice, Reveals::default())?;
    assert_eq!(tx.unsupported_signing_coin_ids, [eve]);
    assert_eq!(tx.committed_spends.len(), 1);
    assert!(tx.did_launcher_ids.is_empty());
    assert!(tx.asset_flows.iter().all(|f| f.issued_amount == 0));
    sim.spend_coins(bundle, &[alice.sk, bob.sk])?;
    Ok(())
}

#[rstest]
#[case::did(crate::Action::create_empty_did())]
#[case::cat(crate::Action::single_issue_cat(None, 100))]
fn launch_with_multiple_funding_inputs(
    #[case] action: crate::Action,
    #[values(0, 7)] fee: u64,
) -> anyhow::Result<()> {
    use crate::{Action, Relation, Spends};
    use indexmap::indexmap;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(60);
    let bob = sim.bls(50);
    let mut spends = Spends::new(bob.puzzle_hash);
    spends.add(alice.coin);
    spends.add(bob.coin);
    let deltas = spends.apply(ctx, &[Action::fee(fee), action])?;
    spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! { alice.puzzle_hash => alice.pk, bob.puzzle_hash => bob.pk },
    )?;
    let bundle = ctx.take();
    let tx = parse_wallet_transaction(
        ctx,
        &bundle,
        &sim.agg_sig_constants(),
        &[alice.pk, bob.pk],
        &[alice.puzzle_hash, bob.puzzle_hash],
        Reveals::default(),
    )?;
    assert_eq!(tx.committed_spends.len(), 3);
    assert!(tx.unsupported_signing_coin_ids.is_empty());
    assert_eq!(tx.change_coin_ids.len(), 2);
    assert_eq!(tx.bundle_fee, Some(u128::from(fee)));
    assert_eq!(tx.reserved_fee, fee);
    let xch = tx
        .asset_flows
        .iter()
        .find(|f| f.asset == ClearSigningAsset::Xch)
        .unwrap();
    assert_eq!(xch.input_amount, 110);
    assert_eq!(xch.output_amount + xch.melted_amount + u128::from(fee), 110);
    assert!(tx.asset_flows.iter().all(|f| f.unaccounted_amount == 0));
    sim.spend_coins(bundle, &[alice.sk, bob.sk])?;
    Ok(())
}

#[rstest]
fn revocable_launch_discloses_revoker_without_authorizing(
    #[values(false, true)] same_key: bool,
) -> anyhow::Result<()> {
    use crate::{Action, Relation, Spends};
    use indexmap::indexmap;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1000);
    let change = sim.bls(0);
    let revoker = if same_key {
        alice.puzzle_hash
    } else {
        change.puzzle_hash
    };
    let mut spends = Spends::new(revoker);
    spends.add(alice.coin);
    let deltas = spends.apply(
        ctx,
        &[Action::fee(7), Action::single_issue_cat(Some(revoker), 100)],
    )?;
    spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! { alice.puzzle_hash => alice.pk, change.puzzle_hash => change.pk },
    )?;
    let bundle = ctx.take();
    let tx = parse_wallet_transaction(
        ctx,
        &bundle,
        &sim.agg_sig_constants(),
        &[alice.pk, change.pk],
        &[alice.puzzle_hash, change.puzzle_hash],
        Reveals::default(),
    )?;
    assert_eq!(tx.committed_spends.len(), 1);
    assert_eq!(tx.preview_spends.len(), 1);
    let preview = &tx.preview_spends[0];
    let ParsedAsset::Cat(cat) = &preview.asset else {
        panic!("expected a CAT")
    };
    assert_eq!(cat.info.hidden_puzzle_hash, Some(revoker));
    assert!(preview.signing_message.is_none());
    assert_eq!(tx.unsupported_signing_coin_ids, [cat.coin.coin_id()]);
    assert!(tx.asset_flows.iter().all(|f| f.issued_amount == 0));
    sim.spend_coins(bundle, &[alice.sk, change.sk])?;
    Ok(())
}

#[rstest]
#[case::foreign_asset("unverified launch output")]
#[case::foreign_change("unverified XCH change")]
#[case::unlinked("concurrent wallet spend link")]
#[case::extra_signature("disconnected wallet inputs")]
#[case::unreserved("reserved fee")]
fn launch_rejects_incomplete_guarantees(
    #[case] expected: &str,
    #[values(false, true)] did: bool,
) -> anyhow::Result<()> {
    use crate::{Action, FeeAction, Id, Relation, Spends};
    use indexmap::indexmap;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1000);
    let bob = sim.bls(0);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(alice.coin);
    let mut actions = vec![if did {
        Action::create_empty_did()
    } else {
        Action::single_issue_cat(None, 100)
    }];
    let mut relation = Relation::AssertConcurrent;
    match expected {
        "unverified launch output" => actions.push(Action::send(
            Id::New(0),
            bob.puzzle_hash,
            if did { 1 } else { 100 },
            ctx.hint(bob.puzzle_hash)?,
        )),
        "unverified XCH change" => {
            actions.push(Action::send(Id::Xch, bob.puzzle_hash, 20, Memos::None));
        }
        "concurrent wallet spend link" => relation = Relation::None,
        "disconnected wallet inputs" => {
            let other = sim.new_coin(alice.puzzle_hash, 2);
            StandardLayer::new(alice.pk).spend(
                ctx,
                other,
                Conditions::new().create_coin(alice.puzzle_hash, 2, Memos::None),
            )?;
        }
        "reserved fee" => actions.push(Action::Fee(FeeAction {
            amount: 7,
            reserved: false,
        })),
        _ => unreachable!(),
    }
    let deltas = spends.apply(ctx, &actions)?;
    spends.finish_with_keys(
        ctx,
        &deltas,
        relation,
        &indexmap! { alice.puzzle_hash => alice.pk },
    )?;
    let bundle = ctx.take();
    let error = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
    assert!(error.to_string().contains(expected), "{error}");
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

#[test]
fn did_launch_requires_the_funding_announcement() -> anyhow::Result<()> {
    use crate::{Action, Id, Relation, Spends};
    use indexmap::indexmap;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(alice.coin);
    let deltas = spends.apply(ctx, &[Action::create_empty_did()])?;
    let outputs = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! { alice.puzzle_hash => alice.pk },
    )?;
    let did = outputs.dids[&Id::New(0)];
    let mut bundle = ctx.take();
    let tx = parse(ctx, &bundle, &alice, Reveals::default())?;
    assert_eq!(tx.did_launcher_ids, [did.info.launcher_id]);

    // A placeholder prevents measuring a fee. There is no observed mismatch.
    let payment = NotarizedPayment::new(
        alice.coin.coin_id(),
        vec![Payment::new(alice.puzzle_hash, 1, Memos::None)],
    );
    let placeholder =
        SettlementLayer.construct_spend(ctx, SettlementPaymentsSolution::new(vec![payment]))?;
    bundle.push(CoinSpend::new(
        Coin::new(Bytes32::default(), SETTLEMENT_PAYMENT_HASH.into(), 0),
        ctx.serialize(&placeholder.puzzle)?,
        ctx.serialize(&placeholder.solution)?,
    ));
    assert!(matches!(parse(ctx,&bundle,&alice,Reveals::default()),
        Err(DriverError::Custom(msg)) if msg.contains("cannot measure")));
    bundle.pop();

    // Keep the canonical launcher solution and both concurrent assertions.
    // Only the funding signature's assertion of the launcher announcement is absent.
    bundle.retain(|s| s.coin != alice.coin);
    StandardLayer::new(alice.pk).spend(
        ctx,
        alice.coin,
        Conditions::new()
            .create_coin(chia_puzzles::SINGLETON_LAUNCHER_HASH.into(), 0, Memos::None)
            .assert_concurrent_spend(did.coin.parent_coin_info),
    )?;
    bundle.extend(ctx.take());
    assert!(matches!(parse(ctx,&bundle,&alice,Reveals::default()),
        Err(DriverError::Custom(msg)) if msg.contains("launcher announcement")));
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

fn existing_did(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &BlsPairWithCoin,
) -> anyhow::Result<crate::Did> {
    let layer = StandardLayer::new(alice.pk);
    let (conditions, did) = Launcher::new(alice.coin.coin_id(), 0)
        .with_singleton_amount(1)
        .create_simple_did(ctx, &layer)?;
    layer.spend(ctx, alice.coin, conditions)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;
    Ok(did)
}

#[rstest]
fn did_transfer_verifies_destination_and_lineage(#[values(0, 7)] fee: u64) -> anyhow::Result<()> {
    use crate::{Action, Id, Relation, Spends};
    use chia_puzzle_types::{Proof, singleton::SingletonSolution};
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let did = existing_did(&mut sim, ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let destination = Bytes32::new([7; 32]);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(did);
    if fee > 0 {
        spends.add(sim.new_coin(alice.puzzle_hash, 100));
    }
    let hint = ctx.hint(destination)?;
    let deltas = spends.apply(
        ctx,
        &[Action::fee(fee), Action::send(id, destination, 1, hint)],
    )?;
    let outputs = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap::indexmap! {alice.puzzle_hash=>alice.pk},
    )?;
    let bundle = ctx.take();
    let tx = parse(ctx, &bundle, &alice, Reveals::default())?;
    assert!(tx.unsupported_coin_ids.is_empty());
    assert!(tx.did_nft_mints.is_empty() && tx.did_launcher_ids.is_empty());
    assert_eq!(tx.reserved_fee, fee);
    assert_eq!(tx.bundle_fee, Some(fee.into()));
    assert_eq!(tx.change_coin_ids.len(), usize::from(fee != 0));
    let child = outputs.dids[&id];
    assert_eq!(child.info.p2_puzzle_hash, destination);
    assert!(!tx.change_coin_ids.contains(&child.coin.coin_id()));
    assert!(tx.committed_spends.iter().any(
        |s| s.asset == ParsedAsset::Did(did) && s.children[0].asset == ParsedAsset::Did(child)
    ));
    let flow=tx.asset_flows.iter().find(|f| matches!(f.asset,ClearSigningAsset::Did{launcher_id} if launcher_id==did.info.launcher_id)).unwrap();
    assert_eq!(
        (flow.input_amount, flow.output_amount, flow.issued_amount),
        (1, 1, 0)
    );
    assert!(tx.asset_flows.iter().all(|f| f.unaccounted_amount == 0));
    let mut altered = bundle.clone();
    let input = altered.iter_mut().find(|s| s.coin == did.coin).unwrap();
    let ptr = ctx.alloc(&input.solution)?;
    let mut solution: SingletonSolution<NodePtr> = ctx.extract(ptr)?;
    let Proof::Lineage(ref mut proof) = solution.lineage_proof else {
        unreachable!()
    };
    proof.parent_inner_puzzle_hash = Bytes32::default();
    input.solution = ctx.serialize(&solution)?;
    assert!(
        !parse(ctx, &altered, &alice, Reveals::default())
            .is_ok_and(|tx| tx.unsupported_signing_coin_ids.is_empty())
    );
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

#[rstest]
fn did_mint_checks_issuer_owner_and_custody(
    #[values(false, true)] external: bool,
    #[values(0, 7)] fee: u64,
) -> anyhow::Result<()> {
    use crate::{Action, Id, Relation, Spends, TransferNftById};
    use chia_puzzle_types::{Proof, singleton::SingletonSolution};
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let did = existing_did(&mut sim, ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(did);
    spends.add(sim.new_coin(alice.puzzle_hash, 100));
    let recipient = if external {
        Bytes32::new([7; 32])
    } else {
        alice.puzzle_hash
    };
    let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    let updater: Bytes32 = if external {
        chia_puzzles::NFT_METADATA_UPDATER_DEFAULT_HASH.into()
    } else {
        #[cfg(feature = "action-layer")]
        let hash = chia_sdk_types::puzzles::ANY_METADATA_UPDATER_HASH.into();
        #[cfg(not(feature = "action-layer"))]
        let hash = Bytes32::new([5; 32]);
        hash
    };
    let royalty = Bytes32::new([8; 32]);
    let mut actions = vec![
        Action::fee(fee),
        Action::mint_nft_from_did(id, metadata, updater, royalty, 250, 1),
        Action::update_nft(
            Id::New(1),
            vec![],
            Some(TransferNftById::new(Some(id), vec![])),
        ),
    ];
    if external {
        actions.push(Action::send(Id::New(1), recipient, 1, ctx.hint(recipient)?));
    }
    if !external && fee == 7 {
        // A valid mint and approval cannot also transfer the signing DID.
        let mut redirected = spends.clone();
        let mut changed_actions = actions.clone();
        let bob = Bytes32::new([9; 32]);
        changed_actions.push(Action::send(id, bob, 1, ctx.hint(bob)?));
        let delta = redirected.apply(ctx, &changed_actions)?;
        let _ = redirected.finish_with_keys(
            ctx,
            &delta,
            Relation::AssertConcurrent,
            &indexmap::indexmap! {alice.puzzle_hash=>alice.pk},
        )?;
        let changed = ctx.take();
        assert!(
            matches!(parse(ctx,&changed,&alice,Reveals::default()),Err(DriverError::Custom(msg)) if msg.contains("issuing DID"))
        );
        sim.clone()
            .spend_coins(changed, slice::from_ref(&alice.sk))?;
    }
    let deltas = spends.apply(ctx, &actions)?;
    let outputs = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap::indexmap! {alice.puzzle_hash=>alice.pk},
    )?;
    let bundle = ctx.take();
    let tx = parse(ctx, &bundle, &alice, Reveals::default())?;
    let nft = outputs.nfts[&Id::New(1)];
    assert_eq!(nft.info.current_owner, Some(did.info.launcher_id));
    assert_eq!(nft.info.p2_puzzle_hash, recipient);
    assert!(tx.unsupported_coin_ids.is_empty() && tx.unmatched_assertions.is_empty());
    assert_eq!(
        tx.did_nft_mints,
        [crate::DidNftMint {
            did_launcher_id: did.info.launcher_id,
            nft_launcher_id: nft.info.launcher_id
        }]
    );
    assert_eq!(tx.committed_spends.len(), 3);
    assert_eq!(tx.bundle_fee, Some(fee.into()));
    assert_eq!(tx.reserved_fee, fee);
    assert_eq!(tx.change_coin_ids.len(), if external { 2 } else { 3 });
    assert_eq!(tx.change_coin_ids.contains(&nft.coin.coin_id()), !external);
    assert!(!tx.change_coin_ids.contains(&nft.info.launcher_id));
    assert!(
        tx.committed_spends
            .iter()
            .flat_map(|s| &s.children)
            .any(|c| c.asset == ParsedAsset::Nft(nft))
    );
    assert_eq!(tx.asset_flows.len(), 3);
    for f in &tx.asset_flows {
        assert_eq!(f.unaccounted_amount, 0);
        let amounts = match f.asset {
            ClearSigningAsset::Xch => (100, 99 - u128::from(fee), 0, 1),
            ClearSigningAsset::Did { launcher_id } if launcher_id == did.info.launcher_id => {
                (1, 1, 0, 0)
            }
            ClearSigningAsset::Nft {
                launcher_id,
                metadata: m,
                metadata_updater_puzzle_hash,
                royalty_puzzle_hash,
                royalty_basis_points: 250,
            } if launcher_id == nft.info.launcher_id
                && m == metadata
                && metadata_updater_puzzle_hash == updater
                && royalty_puzzle_hash == royalty =>
            {
                (0, 1, 1, 0)
            }
            _ => panic!("unexpected flow {f:?}"),
        };
        assert_eq!(
            (
                f.input_amount,
                f.output_amount,
                f.issued_amount,
                f.melted_amount
            ),
            amounts
        );
    }
    for i in 0..bundle.len() {
        let mut incomplete = bundle.clone();
        incomplete.remove(i);
        assert!(parse(ctx, &incomplete, &alice, Reveals::default()).is_err());
    }
    let mut altered = bundle.clone();
    let eve = altered
        .iter_mut()
        .find(|s| s.coin.parent_coin_info == nft.info.launcher_id)
        .unwrap();
    let ptr = ctx.alloc(&eve.solution)?;
    let mut solution: SingletonSolution<NodePtr> = ctx.extract(ptr)?;
    let Proof::Eve(ref mut proof) = solution.lineage_proof else {
        unreachable!()
    };
    proof.parent_parent_coin_info = Bytes32::default();
    eve.solution = ctx.serialize(&solution)?;
    assert!(parse(ctx, &altered, &alice, Reveals::default()).is_err());
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

#[test]
fn did_transfer_blocks_unexplained_authority() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let did = existing_did(&mut sim, ctx, &alice)?;
    for (extra, expected) in [
        (
            Conditions::new().create_puzzle_announcement(vec![1; 32].into()),
            "unsupported delegated condition",
        ),
        (
            Conditions::new().create_coin(Bytes32::new([8; 32]), 0, Memos::None),
            "even DID output",
        ),
        (
            Conditions::new().create_coin(
                chia_puzzles::SINGLETON_LAUNCHER_HASH.into(),
                0,
                Memos::None,
            ),
            "DID transfer or NFT mint",
        ),
    ] {
        let _ = did.transfer(ctx, &StandardLayer::new(alice.pk), alice.puzzle_hash, extra)?;
        let bundle = ctx.take();
        let error = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    Ok(())
}

#[rstest]
#[case::missing_approval(0, "DID approval")]
#[case::missing_assignment(1, "DID approval")]
#[case::missing_solution_commitment(2, "launcher announcement")]
#[case::extra_announcement(3, "DID approval")]
#[case::extra_coin_assertion(4, "unexpected coin announcement")]
fn did_mint_rejects_incomplete_authorizations(
    #[case] change: u8,
    #[case] expected: &str,
) -> anyhow::Result<()> {
    use crate::{Action, Id, Relation, SpendKind, Spends, TransferNftById};
    use chia_sdk_types::Condition;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let did = existing_did(&mut sim, ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(did);
    spends.add(sim.new_coin(alice.puzzle_hash, 1));
    let deltas = spends.apply(
        ctx,
        &[
            Action::mint_empty_nft_from_did(id),
            Action::update_nft(
                Id::New(0),
                vec![],
                Some(TransferNftById::new(Some(id), vec![])),
            ),
        ],
    )?;
    let issuer = spends.dids.get_mut(&id).unwrap().last_mut()?;
    let SpendKind::Conditions(c) = &mut issuer.kind else {
        unreachable!()
    };
    let original = std::mem::take(c).finish();
    let mut conditions = Conditions::new().extend(original.into_iter().filter(|c| {
        !matches!(
            (change, c),
            (0, Condition::CreatePuzzleAnnouncement(_))
                | (1, Condition::AssertPuzzleAnnouncement(_))
                | (2, Condition::AssertCoinAnnouncement(_))
        )
    }));
    if change == 3 {
        conditions = conditions.create_puzzle_announcement(vec![1; 32].into());
    }
    if change == 4 {
        conditions = conditions.assert_coin_announcement(Bytes32::new([1; 32]));
    }
    c.add_conditions(conditions);
    let _ = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap::indexmap! {alice.puzzle_hash=>alice.pk},
    )?;
    let bundle = ctx.take();
    let error = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
    assert!(error.to_string().contains(expected), "{error}");
    Ok(())
}

#[test]
fn did_transfer_needs_a_destination_hint_even_for_a_valid_child() -> anyhow::Result<()> {
    use crate::SingletonInfo;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let did = existing_did(&mut sim, ctx, &alice)?;
    let malformed = ctx.alloc(&vec![1_u8, 2])?;
    for (memos, expected) in [
        (Memos::None, "32-byte destination hint"),
        (Memos::Some(malformed), "32-byte destination hint"),
        (ctx.hint(Bytes32::new([7; 32]))?, "DID child puzzle"),
    ] {
        let _ = did.spend_with(
            ctx,
            &StandardLayer::new(alice.pk),
            Conditions::new().create_coin(did.info.inner_puzzle_hash().into(), 1, memos),
        )?;
        let bundle = ctx.take();
        let err = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
        sim.clone()
            .spend_coins(bundle, slice::from_ref(&alice.sk))?;
    }
    Ok(())
}

#[test]
fn first_did_spend_cannot_create_an_nft_launcher() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let layer = StandardLayer::new(alice.pk);
    let (funding, eve) = Launcher::new(alice.coin.coin_id(), 0)
        .with_singleton_amount(1)
        .create_eve_did(ctx, alice.puzzle_hash, None, 1, crate::HashedPtr::NIL)?;
    layer.spend(
        ctx,
        alice.coin,
        funding.assert_concurrent_spend(eve.coin.coin_id()),
    )?;
    let _ = eve.update(
        ctx,
        &layer,
        Conditions::new()
            .create_coin(chia_puzzles::SINGLETON_LAUNCHER_HASH.into(), 0, Memos::None)
            .assert_concurrent_spend(alice.coin.coin_id()),
    )?;
    let bundle = ctx.take();
    let error = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
    assert!(
        error.to_string().contains("only an existing DID"),
        "{error}"
    );
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

#[test]
fn did_amount_mismatch_precedes_destination_checks() -> anyhow::Result<()> {
    use crate::SingletonInfo;
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1);
    let did = existing_did(&mut sim, ctx, &alice)?;
    let _ = did.spend_with(
        ctx,
        &StandardLayer::new(alice.pk),
        Conditions::new().create_coin(did.info.inner_puzzle_hash().into(), 3, Memos::None),
    )?;
    let bundle = ctx.take();
    let error = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
    assert!(
        error.to_string().contains("continuing DID amount"),
        "{error}"
    );
    Ok(())
}

mod options;
