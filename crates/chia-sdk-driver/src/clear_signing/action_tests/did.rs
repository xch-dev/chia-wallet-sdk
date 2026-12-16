use super::*;
use crate::{
    ClawbackInfo, ClawbackPath, ClawbackV2, DidInfo, Layer, P2ConditionsOrSingleton,
    P2ConditionsOrSingletonVersion, SettlementLayer, SingletonInfo, TestP2Puzzle,
};
use chia_puzzle_types::offer::{NotarizedPayment, Payment, SettlementPaymentsSolution};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{Condition, announcement_id, tree_hash_notarized_payment};
use clvm_traits::clvm_list;
use clvm_utils::ToTreeHash;

#[rstest::rstest]
fn did_clawback(
    #[values(true, false)] recover: bool,
    #[values(true, false)] hinted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let mut bob = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let lock = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, hinted);
    let hash = lock.tree_hash().into();
    let forged = ClawbackV2 {
        seconds: 999,
        ..lock
    };
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, forged.memo()))?;
    let bad = alice.partial_custom_spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, hash, 1, memos)],
        spends,
        Conditions::new(),
    )?;
    assert!(matches!(
        parse(&mut ctx, &alice, &bad),
        Err(DriverError::MissingChild)
    ));

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, lock.memo()))?;
    let actions = [Action::send(id, hash, 1, memos)];
    let send = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let tx = parse(&mut ctx, &alice, &send)?;
    assert!(!tx.spends[0].melts_did());
    let locked = send.outputs.dids[&id];
    let child = crate::iter_final_children(&tx.spends)
        .find(|c| c.asset.coin() == locked.coin)
        .unwrap();
    assert_eq!(child.memos.clawback, Some(lock));
    assert_eq!(child.memos.p2_puzzle_hash, bob.p2_puzzle_hash);
    let (owner, path, time) = if recover {
        (
            &mut alice,
            ClawbackPath::Sender,
            Conditions::new().assert_before_seconds_absolute(lock.seconds),
        )
    } else {
        sim.set_next_timestamp(2000)?;
        (
            &mut bob,
            ClawbackPath::Receiver,
            Conditions::new().assert_seconds_absolute(lock.seconds),
        )
    };
    owner
        .p2_puzzles
        .insert(lock.tree_hash(), TestP2Puzzle::Clawback(lock));
    let mut spends = Spends::new(owner.p2_puzzle_hash);
    spends.add(locked);
    let actions = [Action::send(
        id,
        owner.p2_puzzle_hash,
        1,
        ctx.hint(owner.p2_puzzle_hash)?,
    )];
    let untimed =
        owner.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &untimed.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(lock);
    assert!(matches!(
        parse_vault_transaction(
            reveals,
            &mut ctx,
            owner.info.launcher_id,
            untimed.delegated_spend
        ),
        Err(DriverError::UnguaranteedClawBack | DriverError::UnguaranteedClawbackExpiry)
    ));

    let mut spends = Spends::new(owner.p2_puzzle_hash);
    spends.add(locked);
    let result = owner.custom_spend(&mut sim, &mut ctx, &actions, spends, time)?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(forged);
    assert!(
        parse_vault_transaction(
            reveals.clone(),
            &mut ctx,
            owner.info.launcher_id,
            result.delegated_spend
        )
        .is_err()
    );
    reveals.reveal_clawback(lock);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        owner.info.launcher_id,
        result.delegated_spend,
    )?;
    assert_eq!(tx.spends[0].clawback, Some(ClawbackInfo::new(lock, path)));
    assert_eq!(final_did(&tx).info.p2_puzzle_hash, owner.p2_puzzle_hash);
    Ok(())
}

#[rstest::rstest]
fn did_offer(
    #[values(true, false)] bound: bool,
    #[values(true, false)] forged: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let send = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            id,
            SETTLEMENT_PAYMENT_HASH.into(),
            1,
            Memos::None,
        )],
        spends,
        Conditions::new(),
    )?;
    let tx = parse(&mut ctx, &alice, &send)?;
    assert!(!tx.spends[0].melts_did());
    let offered = send.outputs.dids[&id];
    assert!(
        crate::iter_final_children(&tx.spends)
            .any(|c| c.asset.coin() == offered.coin && c.transfer_type == TransferType::Offered)
    );
    let actions = [Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None)];
    let mut spends = Spends::new(bob.p2_puzzle_hash);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let nonce = if bound {
        spends.xch.items[0].asset.coin_id()
    } else {
        Bytes32::default()
    };
    let destination = DidInfo {
        p2_puzzle_hash: if forged {
            alice.p2_puzzle_hash
        } else {
            bob.p2_puzzle_hash
        },
        ..did.info
    };
    let payment = NotarizedPayment::new(
        nonce,
        vec![Payment::new(
            destination.inner_puzzle_hash().into(),
            1,
            ctx.hint(bob.p2_puzzle_hash)?,
        )],
    );
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            offered.coin.puzzle_hash,
            tree_hash_notarized_payment(&ctx, &payment),
        )));
    let solution = SettlementPaymentsSolution::new(vec![payment]);
    let settlement = SettlementLayer.construct_spend(&mut ctx, solution.clone())?;
    offered.spend(&mut ctx, settlement)?;
    let result = bob.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let puzzle = reveals.coin_spend(offered.coin.coin_id()).unwrap().puzzle;
    let raw = ctx.alloc(&solution)?;
    // A maker's dummy reveal alongside the real settlement must not double count.
    // Also exercise discovery from the settlement spend alone.
    if bound {
        reveals.reveal_settlement_payment(&mut ctx, puzzle, raw)?;
    }
    let parsed = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    );
    if forged {
        assert!(matches!(parsed, Err(DriverError::WrongPuzzleHash)));
        return Ok(());
    }
    let tx = parsed?;
    assert_eq!(tx.received_payments.len(), 1);
    let received = &tx.received_payments[0];
    assert_eq!(received.nonce_bound, bound);
    assert_eq!(
        received.asset,
        ClearSigningAsset::Did {
            launcher_id: did.info.launcher_id
        }
    );
    assert_eq!(received.payment.puzzle_hash, bob.p2_puzzle_hash);
    Ok(())
}

#[rstest::rstest]
#[case::valid(true, Some(3))]
#[case::bare(false, Some(3))]
#[case::missing(true, None)]
#[case::smaller(true, Some(1))]
fn did_pre_split(#[case] wrapped: bool, #[case] amount: Option<u64>) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let did = alice
        .spend(
            &mut sim,
            &mut ctx,
            &[Action::create_did(None, 0, crate::HashedPtr::NIL, 3)],
        )?
        .outputs
        .dids[&Id::New(0)];
    let id = Id::Existing(did.info.launcher_id);
    let settlement = DidInfo {
        p2_puzzle_hash: SETTLEMENT_PAYMENT_HASH.into(),
        ..did.info
    };
    let hash = if wrapped {
        settlement.inner_puzzle_hash().into()
    } else {
        SETTLEMENT_PAYMENT_HASH.into()
    };
    let mut conditions = Conditions::new().reserve_fee(0);
    if let Some(amount) = amount {
        conditions = conditions.create_coin(hash, amount, Memos::None);
    }
    let quoted = ctx.delegated_spend(conditions.clone())?;
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        ctx.tree_hash(quoted.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &conditions))?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let result = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, p2.tree_hash().into(), 3, memos)],
        spends,
        Conditions::new(),
    )?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(p2);
    let parsed = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );
    if wrapped && amount == Some(3) {
        let tx = parsed?;
        assert!(matches!(
            tx.spends[0].children[0].transfer_type,
            TransferType::OfferPreSplit(_)
        ));
    } else {
        assert!(matches!(
            parsed,
            Err(DriverError::InvalidOfferPreSplitConditions)
        ));
    }
    Ok(())
}

#[test]
fn did_push_through_cannot_prove_a_did_destination() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let receiver = sim.bls(0).puzzle_hash;
    let lock = ClawbackV2::new(alice.p2_puzzle_hash, receiver, 1000, 1, true);
    let hash = lock.tree_hash().into();
    let locked = did.child(hash, did.info.metadata, 1);
    sim.set_next_timestamp(2000)?;
    let push = lock.push_through_spend(&mut ctx)?;
    locked.spend(&mut ctx, push)?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let memos = ctx.memos(&clvm_list!(receiver, lock.memo()))?;
    let result = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            Id::Existing(did.info.launcher_id),
            hash,
            1,
            memos,
        )],
        spends,
        Conditions::new()
            .assert_concurrent_spend(locked.coin.coin_id())
            .assert_seconds_absolute(lock.seconds),
    )?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(lock);
    assert!(matches!(
        parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend
        ),
        Err(DriverError::InvalidLinkedCustody)
    ));
    Ok(())
}

#[test]
fn did_melt_requires_exactly_one_marker_and_no_continuation() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let result = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &[
            Action::melt_singleton(Id::Existing(did.info.launcher_id), 1),
            Action::fee(1),
        ],
        spends,
        Conditions::new(),
    )?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let spend = *reveals.coin_spend(did.coin.coin_id()).unwrap();
    let melt = Condition::MeltSingleton(chia_sdk_types::conditions::MeltSingleton::default());
    let continuation = Condition::create_coin(did.info.inner_puzzle_hash().into(), 1, Memos::None);
    for outputs in [
        vec![],
        vec![melt.clone(), melt.clone()],
        vec![melt.clone(), continuation.clone()],
        vec![continuation, melt],
    ] {
        assert!(
            crate::parse_children(
                &mut reveals,
                &mut ctx,
                &ParsedAsset::Did(did),
                spend,
                &outputs
            )
            .is_err()
        );
    }
    Ok(())
}

#[rstest::rstest]
#[case::absent(None, 0, false, false)]
#[case::empty(Some(clvm_utils::tree_hash_atom(&[]).into()),0,false,false)]
#[case::seller_recovery(Some(Bytes32::new([7;32])),1,true,false)]
#[case::zero_threshold(Some(Bytes32::new([7;32])),0,true,false)]
#[case::even_only(Some(Bytes32::new([7;32])),1,true,true)]
fn did_request_without_settlement_spend(
    #[values(false, true)] asserted: bool,
    #[case] recovery_list_hash: Option<Bytes32>,
    #[case] num_verifications_required: u64,
    #[case] configured: bool,
    #[case] even_only: bool,
) -> Result<()> {
    use chia_protocol::{Coin, CoinSpend};
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let did = alice
        .spend(
            &mut sim,
            &mut ctx,
            &[Action::create_did(
                recovery_list_hash,
                num_verifications_required,
                crate::HashedPtr::NIL,
                1,
            )],
        )?
        .outputs
        .dids[&Id::New(0)];
    let settlement = DidInfo {
        p2_puzzle_hash: SETTLEMENT_PAYMENT_HASH.into(),
        ..did.info
    };
    let destination = DidInfo {
        p2_puzzle_hash: bob.p2_puzzle_hash,
        ..did.info
    };
    let actions = [Action::send(
        Id::Xch,
        SETTLEMENT_PAYMENT_HASH.into(),
        3,
        Memos::None,
    )];
    let mut spends = Spends::new(bob.p2_puzzle_hash);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut payment = NotarizedPayment::new(
        spends.xch.items[0].asset.coin_id(),
        vec![
            Payment::new(
                destination.inner_puzzle_hash().into(),
                1,
                ctx.hint(bob.p2_puzzle_hash)?,
            ),
            Payment::new(bob.p2_puzzle_hash, 2, Memos::None),
        ],
    );
    if even_only {
        payment.payments.remove(0);
    }
    if asserted {
        spends
            .conditions
            .required
            .push(Condition::assert_puzzle_announcement(announcement_id(
                settlement.puzzle_hash().into(),
                tree_hash_notarized_payment(&ctx, &payment),
            )));
    }
    let mut result =
        bob.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let puzzle = settlement
        .into_layers(SettlementLayer)
        .construct_puzzle(&mut ctx)?;
    result.spend_bundle.coin_spends.push(CoinSpend::new(
        Coin::new(Bytes32::default(), settlement.puzzle_hash().into(), 0),
        ctx.serialize(&puzzle)?,
        ctx.serialize(&SettlementPaymentsSolution::new(vec![payment]))?,
    ));
    let parsed = parse(&mut ctx, &bob, &result);
    if asserted && configured {
        assert!(matches!(
            parsed,
            Err(DriverError::UnsupportedRequestedAsset)
        ));
        return Ok(());
    }
    let tx = parsed?;
    if !asserted {
        assert!(tx.asserted_payments.is_empty());
        assert!(tx.received_payments.is_empty());
        return Ok(());
    }
    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(tx.received_payments.len(), 2);
    for (payment, (asset, amount)) in tx.received_payments.iter().zip([
        (
            ClearSigningAsset::Did {
                launcher_id: did.info.launcher_id,
            },
            1,
        ),
        (ClearSigningAsset::Xch, 2),
    ]) {
        assert_eq!(payment.asset, asset);
        assert_eq!(payment.payment.puzzle_hash, bob.p2_puzzle_hash);
        assert_eq!(payment.payment.amount, amount);
        assert!(payment.nonce_bound);
        assert_eq!(
            tx.asset_flows
                .iter()
                .find(|f| f.asset == asset)
                .unwrap()
                .received_amount,
            u128::from(amount)
        );
    }
    Ok(())
}
