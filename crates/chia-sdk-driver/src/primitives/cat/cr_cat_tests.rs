//! On-chain tests of credential-restricted CATs (CR-CATs), ported from the CR-CAT section of
//! `test_vc_lifecycle` in chia-blockchain's `chia/_tests/wallet/vc_wallet/test_vc_lifecycle.py`.

use anyhow::Result;
use chia_consensus::validation_error::ErrorCode;
use chia_protocol::{Bytes, Bytes32};
use chia_sdk_test::{BlsPairWithCoin, Simulator};
use chia_sdk_types::{Conditions, announcement_id};
use clvmr::NodePtr;
use rstest::rstest;

use crate::{
    Cat, CatInfo, CatSpend, CrCatSpend, CredentialRestriction, ProofsChecker, Puzzle, SpendContext,
    SpendWithConditions, StandardLayer, VcAuthorization, VcProofs,
    cr_create_coin_announcement_message, vc_authorization_message,
    vc_test_support::{launch_vc_with_proofs, submit_unsigned, validation_error},
};

/// Issues CR-CATs with the given amounts to a new key, in a single issuance so that they can be
/// spent together.
fn issue_cr_cats(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    restriction: CredentialRestriction,
    amounts: &[u64],
) -> Result<(BlsPairWithCoin, Vec<Cat>)> {
    let total = amounts.iter().sum();
    let owner = sim.bls(total);
    let owner_p2 = StandardLayer::new(owner.pk);
    let memos = ctx.hint(owner.puzzle_hash)?;

    let cr_puzzle_hash: Bytes32 = restriction.puzzle_hash(owner.puzzle_hash.into()).into();

    let mut conditions = Conditions::new();
    for &amount in amounts {
        conditions = conditions.create_coin(cr_puzzle_hash, amount, memos);
    }

    let (issue_cat, eve_children) =
        Cat::single_issuance(ctx, owner.coin.coin_id(), None, total, conditions)?;
    owner_p2.spend(ctx, owner.coin, issue_cat)?;
    sim.spend_coins(ctx.take(), std::slice::from_ref(&owner.sk))?;

    // The issuance doesn't know about the credential restriction layer, so add it to the children
    let cats = eve_children
        .into_iter()
        .map(|cat| {
            let info = CatInfo::new(cat.info.asset_id, None, owner.puzzle_hash)
                .with_credential_restriction(Some(restriction));
            assert_eq!(cat.coin.puzzle_hash, info.puzzle_hash().into());
            Cat::new(cat.coin, cat.lineage_proof, info)
        })
        .collect();

    Ok((owner, cats))
}

/// Parses the children of a spent CAT from the simulator.
fn parse_children(sim: &Simulator, ctx: &mut SpendContext, cat: Cat) -> Result<Vec<Cat>> {
    let coin_spend = sim
        .coin_spend(cat.coin.coin_id())
        .expect("the CAT was spent");
    let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    let solution = ctx.alloc(&coin_spend.solution)?;
    Ok(Cat::parse_children(ctx, coin_spend.coin, puzzle, solution)?.expect("the parent is a CAT"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Error {
    /// The VC isn't spent, so it doesn't make the announcements.
    ForgetVc,
    /// The p2 puzzle makes a coin announcement in the credential restriction layer's namespace.
    MakeBannedAnnouncement,
    /// The CR-CATs require a flag the VC doesn't have, so the revealed proofs don't match the VC.
    UseMaliciousCats,
    /// The VC authorizes the malicious CR-CATs, while the honest CR-CATs are spent.
    AttemptHonestCatPiggyback,
}

#[rstest]
fn test_cr_cat_lifecycle(
    #[values(
        Some(Error::ForgetVc),
        Some(Error::MakeBannedAnnouncement),
        Some(Error::UseMaliciousCats),
        Some(Error::AttemptHonestCatPiggyback),
        None
    )]
    error: Option<Error>,
    #[values(true, false)] test_syncing: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    // Launch a VC whose provider DID sets its proofs
    let proofs = VcProofs::from_flags(["test".to_string(), "test2".to_string()]);
    let launched = launch_vc_with_proofs(&mut sim, ctx, proofs.tree_hash()?.into())?;
    let provider_id = launched.did.info.launcher_id;
    let vc = launched.vc;
    let owner_p2 = launched.owner_p2();

    // Issue honest CR-CATs, which require the VC's flags, and malicious ones, which require a flag
    // the VC doesn't have
    let honest_checker = ProofsChecker::new(vec!["test".to_string(), "test2".to_string()]);
    let honest_restriction =
        CredentialRestriction::from_flags(ctx, &[provider_id], &honest_checker)?;
    let (alice, honest_cats) = issue_cr_cats(&mut sim, ctx, honest_restriction, &[100, 200])?;
    let alice_p2 = StandardLayer::new(alice.pk);

    let malicious_checker = ProofsChecker::new(vec!["malicious".to_string()]);
    let malicious_restriction =
        CredentialRestriction::from_flags(ctx, &[provider_id], &malicious_checker)?;
    let (bob, malicious_cats) = issue_cr_cats(&mut sim, ctx, malicious_restriction, &[300, 400])?;
    let bob_p2 = StandardLayer::new(bob.pk);

    // The honest proofs reveal the VC's flags, and the malicious proofs claim the malicious flag
    let honest_proofs = proofs.prove_keys(ctx, honest_checker.flags())?;
    let malicious_proofs = VcProofs::from_flags(["malicious".to_string()]).construct(ctx)?;

    let use_malicious = error == Some(Error::UseMaliciousCats);
    let (cats, p2, owner, proof_of_inclusions) = if use_malicious {
        (&malicious_cats, &bob_p2, &bob, malicious_proofs)
    } else {
        (&honest_cats, &alice_p2, &alice, honest_proofs)
    };

    let authorization = VcAuthorization::new(
        proof_of_inclusions,
        NodePtr::NIL,
        provider_id,
        vc.launcher_id(),
        vc.credential_inner_puzzle_hash(),
    );

    let memos = ctx.hint(owner.puzzle_hash)?;
    let mut cat_spends = Vec::new();

    for cat in cats {
        let mut conditions =
            Conditions::new().create_coin(owner.puzzle_hash, cat.coin.amount, memos);

        if error == Some(Error::MakeBannedAnnouncement) {
            let mut message = vec![0xcd];
            message.extend_from_slice(&[0; 32]);
            conditions = conditions.create_coin_announcement(Bytes::from(message));
        }

        let spend = p2.spend_with_conditions(ctx, conditions)?;
        cat_spends.push(CatSpend::new(*cat, spend).with_vc_authorization(authorization));
    }

    let children = Cat::spend_all(ctx, &cat_spends)?;

    // The VC announces to each CR-CAT it authorizes, and asserts the coins they create
    let authorized_cats = if matches!(
        error,
        Some(Error::UseMaliciousCats | Error::AttemptHonestCatPiggyback)
    ) {
        &malicious_cats
    } else {
        &honest_cats
    };

    let mut vc_conditions = Conditions::new();

    for cat in authorized_cats {
        vc_conditions = vc_conditions
            .create_puzzle_announcement(vc_authorization_message(cat.coin.coin_id()).into());
    }

    for cat in cats {
        vc_conditions = vc_conditions.assert_coin_announcement(announcement_id(
            cat.coin.coin_id(),
            cr_create_coin_announcement_message(owner.puzzle_hash, cat.coin.amount),
        ));
    }

    let mut new_vc = None;

    if error != Some(Error::ForgetVc) {
        new_vc = Some(vc.transfer(ctx, &owner_p2, launched.owner.puzzle_hash, vc_conditions)?);
    }

    match error {
        Some(Error::MakeBannedAnnouncement) => {
            // The credential restriction layer raises, so the spend can't be signed
            assert_eq!(
                validation_error(submit_unsigned(&mut sim, ctx)),
                ErrorCode::GeneratorRuntimeError
            );
            return Ok(());
        }
        Some(Error::ForgetVc | Error::UseMaliciousCats | Error::AttemptHonestCatPiggyback) => {
            let result =
                sim.spend_coins(ctx.take(), &[owner.sk.clone(), launched.owner.sk.clone()]);
            assert_eq!(
                validation_error(result),
                ErrorCode::AssertPuzzleAnnouncementFailed
            );
            return Ok(());
        }
        None => {}
    }

    sim.spend_coins(ctx.take(), &[owner.sk.clone(), launched.owner.sk.clone()])?;

    let new_vc = new_vc.expect("the VC was spent");
    assert!(sim.coin_state(new_vc.coin.coin_id()).is_some());

    // The children keep the credential restriction layer, and can be synced from the spends
    let children = if test_syncing {
        let mut synced = Vec::new();

        for cat in &honest_cats {
            let coin_spend = sim
                .coin_spend(cat.coin.coin_id())
                .expect("the CAT was spent");
            let parsed = CrCatSpend::parse_coin_spend(ctx, &coin_spend)?
                .expect("the spend is a CR-CAT spend");
            assert!(parsed.is_authorized());
            assert_eq!(parsed.solution.vc_launcher_id, Some(vc.launcher_id()));

            synced.extend(parse_children(&sim, ctx, *cat)?);
        }

        assert_eq!(synced, children);
        synced
    } else {
        children
    };

    for child in &children {
        assert!(sim.coin_state(child.coin.coin_id()).is_some());
        assert_eq!(child.info.credential_restriction, Some(honest_restriction));
        assert_eq!(child.info.p2_puzzle_hash, alice.puzzle_hash);
    }

    // The children can be spent again with the new VC
    let mut cat_spends = Vec::new();
    let mut vc_conditions = Conditions::new();

    for &child in &children {
        let spend = alice_p2.spend_with_conditions(
            ctx,
            Conditions::new().create_coin(alice.puzzle_hash, child.coin.amount, memos),
        )?;
        let authorization = VcAuthorization::new(
            proofs.prove_keys(ctx, honest_checker.flags())?,
            NodePtr::NIL,
            provider_id,
            new_vc.launcher_id(),
            new_vc.credential_inner_puzzle_hash(),
        );
        cat_spends.push(CatSpend::new(child, spend).with_vc_authorization(authorization));
        vc_conditions = vc_conditions
            .create_puzzle_announcement(vc_authorization_message(child.coin.coin_id()).into());
    }

    let grandchildren = Cat::spend_all(ctx, &cat_spends)?;
    let _ = new_vc.transfer(ctx, &owner_p2, launched.owner.puzzle_hash, vc_conditions)?;
    sim.spend_coins(ctx.take(), &[alice.sk.clone(), launched.owner.sk.clone()])?;

    for grandchild in grandchildren {
        assert!(sim.coin_state(grandchild.coin.coin_id()).is_some());
    }

    Ok(())
}

/// A CR-CAT spend that isn't authorized by a VC (like one in an offer) can still be run, but
/// can't be pushed until it's authorized.
#[test]
fn test_unauthorized_cr_cat_spend() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let proofs = VcProofs::from_flags(["flag".to_string()]);
    let launched = launch_vc_with_proofs(&mut sim, ctx, proofs.tree_hash()?.into())?;
    let provider_id = launched.did.info.launcher_id;

    let checker = ProofsChecker::new(vec!["flag".to_string()]);
    let restriction = CredentialRestriction::from_flags(ctx, &[provider_id], &checker)?;
    let (alice, cats) = issue_cr_cats(&mut sim, ctx, restriction, &[1000])?;
    let alice_p2 = StandardLayer::new(alice.pk);

    let memos = ctx.hint(alice.puzzle_hash)?;
    let spend = alice_p2.spend_with_conditions(
        ctx,
        Conditions::new().create_coin(alice.puzzle_hash, 1000, memos),
    )?;
    Cat::spend_all(ctx, &[CatSpend::new(cats[0], spend)])?;
    let coin_spends = ctx.take();

    // It's not authorized, so the VC's announcement isn't asserted from the right puzzle hash
    let mut allocator = clvmr::Allocator::new();
    let parsed = CrCatSpend::parse_coin_spend(&mut allocator, &coin_spends[0])?
        .expect("the spend is a CR-CAT spend");
    assert!(!parsed.is_authorized());
    assert_eq!(parsed.solution.provider_id, Some(provider_id));

    for coin_spend in &coin_spends {
        ctx.insert(coin_spend.clone());
    }
    let vc_conditions = Conditions::new()
        .create_puzzle_announcement(vc_authorization_message(cats[0].coin.coin_id()).into());
    let _ = launched.vc.transfer(
        ctx,
        &launched.owner_p2(),
        launched.owner.puzzle_hash,
        vc_conditions.clone(),
    )?;
    let result = sim.spend_coins(ctx.take(), &[alice.sk.clone(), launched.owner.sk.clone()]);
    assert_eq!(
        validation_error(result),
        ErrorCode::AssertPuzzleAnnouncementFailed
    );

    // Authorizing the spend afterwards (as the taker of an offer would) makes it valid, without
    // invalidating the owner's signature
    let authorization = VcAuthorization::new(
        proofs.prove_keys(ctx, checker.flags())?,
        NodePtr::NIL,
        provider_id,
        launched.vc.launcher_id(),
        launched.vc.credential_inner_puzzle_hash(),
    );
    let authorized = CrCatSpend::authorize(ctx, &coin_spends[0], authorization)?;
    ctx.insert(authorized);
    let _ = launched.vc.transfer(
        ctx,
        &launched.owner_p2(),
        launched.owner.puzzle_hash,
        vc_conditions,
    )?;
    sim.spend_coins(ctx.take(), &[alice.sk, launched.owner.sk])?;

    Ok(())
}

mod trades {
    //! Offers of CR-CATs, ported from the `credential_restricted` cases of `test_cat_trades` in
    //! chia-blockchain's `chia/_tests/wallet/cat_wallet/test_trades.py`.
    //!
    //! Like chia-blockchain's wallet, the maker requests CR-CATs to the pending approval puzzle of
    //! its puzzle hash, since the taker's VC authorizes the spend that pays them, and then claims
    //! them with its own VC. The taker's VC authorizes every other CR-CAT spend in the offer,
    //! including the maker's spends of the offered CR-CATs.

    use chia_protocol::{Coin, SpendBundle};
    use chia_puzzle_types::offer::{NotarizedPayment, Payment};
    use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
    use chia_sdk_test::sign_transaction;
    use indexmap::{IndexMap, indexmap};

    use crate::{
        Action, AssetInfo, CatAssetInfo, Id, Offer, PendingApproval, Relation, RequestedPayments,
        Spends, authorize_cr_cat_spends, primitives::vc_test_support::LaunchedVc,
    };
    use clvm_utils::ToTreeHash;

    use super::*;

    const XCH: u64 = 1_000;
    const CAT: u64 = 100;

    struct Trader {
        key: BlsPairWithCoin,
        launched: LaunchedVc,
        xch: Coin,
        cats: IndexMap<Bytes32, Vec<Cat>>,
    }

    impl Trader {
        fn keys(&self) -> IndexMap<Bytes32, chia_bls::PublicKey> {
            indexmap! { self.key.puzzle_hash => self.key.pk }
        }

        /// The VC authorization for spending a CR-CAT with this trader's VC.
        fn authorize(
            &self,
            ctx: &mut SpendContext,
            spend: &CrCatSpend,
            proofs: &VcProofs,
        ) -> Result<Option<VcAuthorization>, crate::DriverError> {
            VcAuthorization::from_vc(
                ctx,
                &self.launched.vc,
                proofs,
                spend.credential_restriction(),
            )
        }
    }

    struct Setup {
        sim: Simulator,
        ctx: SpendContext,
        maker: Trader,
        taker: Trader,
        proofs: VcProofs,
        asset_a: (Bytes32, CredentialRestriction),
        asset_b: (Bytes32, CredentialRestriction),
    }

    /// Two traders, each with a VC from its own provider DID, XCH, and two CR-CATs that accept
    /// either provider but require different flags (like the maker's and taker's CATs in
    /// chia-blockchain's test).
    fn setup() -> Result<Setup> {
        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();

        let proofs =
            VcProofs::from_flags(["foo".to_string(), "bar".to_string(), "zap".to_string()]);
        let maker_vc = launch_vc_with_proofs(&mut sim, &mut ctx, proofs.tree_hash()?.into())?;
        let taker_vc = launch_vc_with_proofs(&mut sim, &mut ctx, proofs.tree_hash()?.into())?;
        let providers = [maker_vc.did.info.launcher_id, taker_vc.did.info.launcher_id];

        let maker_key = sim.bls(0);
        let taker_key = sim.bls(0);

        let mut assets = Vec::new();
        let mut maker_cats = IndexMap::new();
        let mut taker_cats = IndexMap::new();

        for flags in [["foo", "bar"], ["bar", "zap"]] {
            let checker = ProofsChecker::new(flags.map(ToString::to_string).to_vec());
            let restriction = CredentialRestriction::from_flags(&mut ctx, &providers, &checker)?;
            let cats = issue_cr_cats_to(
                &mut sim,
                &mut ctx,
                restriction,
                &[(maker_key.puzzle_hash, CAT), (taker_key.puzzle_hash, CAT)],
            )?;
            let asset_id = cats[0].info.asset_id;
            maker_cats.insert(asset_id, vec![cats[0]]);
            taker_cats.insert(asset_id, vec![cats[1]]);
            assets.push((asset_id, restriction));
        }

        let maker_xch = sim.new_coin(maker_key.puzzle_hash, XCH);
        let taker_xch = sim.new_coin(taker_key.puzzle_hash, XCH);

        Ok(Setup {
            sim,
            ctx,
            maker: Trader {
                key: maker_key,
                launched: maker_vc,
                xch: maker_xch,
                cats: maker_cats,
            },
            taker: Trader {
                key: taker_key,
                launched: taker_vc,
                xch: taker_xch,
                cats: taker_cats,
            },
            proofs,
            asset_a: assets[0],
            asset_b: assets[1],
        })
    }

    /// Issues CR-CATs to the given puzzle hashes in a single issuance.
    fn issue_cr_cats_to(
        sim: &mut Simulator,
        ctx: &mut SpendContext,
        restriction: CredentialRestriction,
        outputs: &[(Bytes32, u64)],
    ) -> Result<Vec<Cat>> {
        let total = outputs.iter().map(|(_, amount)| amount).sum();
        let issuer = sim.bls(total);
        let issuer_p2 = StandardLayer::new(issuer.pk);

        let mut conditions = Conditions::new();
        for &(puzzle_hash, amount) in outputs {
            let memos = ctx.hint(puzzle_hash)?;
            conditions = conditions.create_coin(
                restriction.puzzle_hash(puzzle_hash.into()).into(),
                amount,
                memos,
            );
        }

        let (issue_cat, eve_children) =
            Cat::single_issuance(ctx, issuer.coin.coin_id(), None, total, conditions)?;
        issuer_p2.spend(ctx, issuer.coin, issue_cat)?;
        sim.spend_coins(ctx.take(), std::slice::from_ref(&issuer.sk))?;

        Ok(eve_children
            .into_iter()
            .zip(outputs)
            .map(|(cat, &(puzzle_hash, _))| {
                let info = CatInfo::new(cat.info.asset_id, None, puzzle_hash)
                    .with_credential_restriction(Some(restriction));
                assert_eq!(cat.coin.puzzle_hash, info.puzzle_hash().into());
                Cat::new(cat.coin, cat.lineage_proof, info)
            })
            .collect())
    }

    fn cat_balance(sim: &Simulator, info: CatInfo) -> u64 {
        sim.unspent_coins(info.puzzle_hash().into(), false)
            .iter()
            .map(|coin| coin.amount)
            .sum()
    }

    #[derive(Debug, Clone, Copy)]
    enum Scenario {
        ChiaForCat,
        CatForChia,
        CatForCat,
        ChiaForMultipleCat,
        MultipleCatForChia,
        ChiaAndCatForCat,
    }

    #[rstest]
    fn test_cr_cat_trades(
        #[values(
            Scenario::ChiaForCat,
            Scenario::CatForChia,
            Scenario::CatForCat,
            Scenario::ChiaForMultipleCat,
            Scenario::MultipleCatForChia,
            Scenario::ChiaAndCatForCat
        )]
        scenario: Scenario,
    ) -> Result<()> {
        let Setup {
            mut sim,
            mut ctx,
            maker,
            mut taker,
            proofs,
            asset_a,
            asset_b,
        } = setup()?;
        let ctx = &mut ctx;

        // What the maker offers and requests: XCH, and amounts of the two CR-CATs
        let (offered, requested): ((u64, u64, u64), (u64, u64, u64)) = match scenario {
            Scenario::ChiaForCat => ((10, 0, 0), (0, 0, 20)),
            Scenario::CatForChia => ((0, 30, 0), (40, 0, 0)),
            Scenario::CatForCat => ((0, 50, 0), (0, 0, 60)),
            Scenario::ChiaForMultipleCat => ((70, 0, 0), (0, 8, 9)),
            Scenario::MultipleCatForChia => ((0, 11, 12), (13, 0, 0)),
            Scenario::ChiaAndCatForCat => ((14, 15, 0), (0, 0, 16)),
        };

        // Make the offer
        let mut spends = Spends::new(maker.key.puzzle_hash);
        let mut offered_coin_ids = Vec::new();
        let mut actions = Vec::new();

        if offered.0 > 0 {
            spends.add(maker.xch);
            offered_coin_ids.push(maker.xch.coin_id());
            actions.push(Action::send(
                Id::Xch,
                SETTLEMENT_PAYMENT_HASH.into(),
                offered.0,
                chia_puzzle_types::Memos::None,
            ));
        }

        for ((asset_id, _), amount) in [(asset_a, offered.1), (asset_b, offered.2)] {
            if amount == 0 {
                continue;
            }

            for &cat in &maker.cats[&asset_id] {
                spends.add(cat);
                offered_coin_ids.push(cat.coin.coin_id());
            }

            actions.push(Action::send(
                Id::Existing(asset_id),
                SETTLEMENT_PAYMENT_HASH.into(),
                amount,
                chia_puzzle_types::Memos::None,
            ));
        }

        let nonce = Offer::nonce(offered_coin_ids);
        let maker_hint = ctx.hint(maker.key.puzzle_hash)?;
        let mut requested_payments = RequestedPayments::new();
        let mut asset_info = AssetInfo::new();

        if requested.0 > 0 {
            requested_payments.xch.push(NotarizedPayment::new(
                nonce,
                vec![Payment::new(maker.key.puzzle_hash, requested.0, maker_hint)],
            ));
        }

        let mut pending = Vec::new();

        for ((asset_id, restriction), amount) in [(asset_a, requested.1), (asset_b, requested.2)] {
            if amount == 0 {
                continue;
            }

            let pending_approval = PendingApproval::new(maker.key.puzzle_hash, amount);
            pending.push((asset_id, restriction, pending_approval));

            requested_payments.cats.insert(
                asset_id,
                vec![NotarizedPayment::new(
                    nonce,
                    vec![Payment::new(
                        pending_approval.tree_hash().into(),
                        amount,
                        maker_hint,
                    )],
                )],
            );
            asset_info.insert_cat(
                asset_id,
                CatAssetInfo::new(None).with_credential_restriction(Some(restriction)),
            )?;
        }

        let deltas = spends.apply(ctx, &actions)?;
        spends.conditions.required = spends
            .conditions
            .required
            .extend(requested_payments.assertions(ctx, &asset_info)?);
        spends.finish_with_keys(ctx, &deltas, Relation::AssertConcurrent, &maker.keys())?;

        let coin_spends = ctx.take();
        let signature = sign_transaction(&coin_spends, std::slice::from_ref(&maker.key.sk))?;
        let offer = Offer::from_input_spend_bundle(
            ctx,
            SpendBundle::new(coin_spends, signature),
            requested_payments,
            asset_info,
        )?;

        // The offer parses the same way from its spend bundle, including the CR-CATs
        let spend_bundle = offer.clone().to_spend_bundle(ctx)?;
        let parsed = Offer::from_spend_bundle(ctx, &spend_bundle)?;
        assert_eq!(
            parsed.offered_coins().amounts(),
            offer.offered_coins().amounts()
        );
        assert_eq!(
            parsed.requested_payments().amounts(),
            offer.requested_payments().amounts()
        );
        for ((asset_id, _), amount) in [(asset_a, offered.1), (asset_b, offered.2)] {
            assert_eq!(
                parsed
                    .offered_coins()
                    .amounts()
                    .cats
                    .get(&asset_id)
                    .copied()
                    .unwrap_or(0),
                u128::from(amount)
            );
        }
        let offer = parsed;

        // Take the offer
        let mut spends = Spends::new(taker.key.puzzle_hash);
        spends.add(offer.offered_coins().clone());

        if requested.0 > 0 {
            spends.add(taker.xch);
        }

        for ((asset_id, _), amount) in [(asset_a, requested.1), (asset_b, requested.2)] {
            if amount > 0 {
                for &cat in &taker.cats[&asset_id] {
                    spends.add(cat);
                }
            }
        }

        let deltas = spends.apply(ctx, &offer.requested_payments().actions())?;
        spends.finish_with_keys(ctx, &deltas, Relation::AssertConcurrent, &taker.keys())?;

        let coin_spends = ctx.take();
        let signature = sign_transaction(&coin_spends, std::slice::from_ref(&taker.key.sk))?;
        let spend_bundle = offer.take(SpendBundle::new(coin_spends, signature));

        // Without the VC authorizations, the offer can't be taken
        assert!(sim.new_transaction(spend_bundle.clone()).is_err());

        let authorizations =
            authorize_cr_cat_spends(ctx, spend_bundle.coin_spends, |ctx, spend| {
                taker.authorize(ctx, spend, &proofs)
            })?;
        assert!(!authorizations.authorized.is_empty());

        let new_taker_vc = taker.launched.vc.transfer(
            ctx,
            &taker.launched.owner_p2(),
            taker.launched.owner.puzzle_hash,
            authorizations.vc_conditions,
        )?;
        let vc_spends = ctx.take();
        let vc_signature =
            sign_transaction(&vc_spends, std::slice::from_ref(&taker.launched.owner.sk))?;

        sim.new_transaction(SpendBundle::new(
            [authorizations.coin_spends, vc_spends].concat(),
            &spend_bundle.aggregated_signature + &vc_signature,
        ))?;
        taker.launched.vc = new_taker_vc;

        // The taker receives the offered CR-CATs directly, and paid the requested ones
        for ((asset_id, restriction), offered_amount, requested_amount) in [
            (asset_a, offered.1, requested.1),
            (asset_b, offered.2, requested.2),
        ] {
            let info = CatInfo::new(asset_id, None, taker.key.puzzle_hash)
                .with_credential_restriction(Some(restriction));
            assert_eq!(
                cat_balance(&sim, info),
                CAT + offered_amount - requested_amount
            );
        }

        // The maker receives the requested CR-CATs pending approval, and claims them with its VC
        let mut maker_vc = maker.launched.vc;

        for (asset_id, restriction, pending_approval) in pending {
            let pending_info = CatInfo::new(asset_id, None, pending_approval.tree_hash().into())
                .with_credential_restriction(Some(restriction));
            let pending_coins = sim.unspent_coins(pending_info.puzzle_hash().into(), false);
            assert_eq!(pending_coins.len(), 1);
            assert_eq!(pending_coins[0].amount, pending_approval.amount);

            // Sync the pending CR-CAT from its parent, the settlement coin
            let parent_spend = sim
                .coin_spend(pending_coins[0].parent_coin_info)
                .expect("the settlement coin was spent");
            let puzzle = ctx.alloc(&parent_spend.puzzle_reveal)?;
            let puzzle = Puzzle::parse(ctx, puzzle);
            let solution = ctx.alloc(&parent_spend.solution)?;
            let pending_cat = Cat::parse_children(ctx, parent_spend.coin, puzzle, solution)?
                .expect("the parent is a CAT")
                .into_iter()
                .find(|cat| cat.coin == pending_coins[0])
                .expect("the pending CR-CAT is a child of the settlement coin");
            assert_eq!(pending_cat.info, pending_info);

            let authorization = VcAuthorization::from_vc(ctx, &maker_vc, &proofs, restriction)?
                .expect("the maker's VC can authorize the CR-CAT");
            let spend = pending_approval.spend(ctx, Bytes32::new([1; 32]))?;
            let claimed = Cat::spend_all(
                ctx,
                &[CatSpend::new(pending_cat, spend).with_vc_authorization(authorization)],
            )?;
            assert_eq!(claimed[0].info.p2_puzzle_hash, maker.key.puzzle_hash);

            maker_vc = maker_vc.transfer(
                ctx,
                &maker.launched.owner_p2(),
                maker.launched.owner.puzzle_hash,
                Conditions::new().create_puzzle_announcement(
                    vc_authorization_message(pending_cat.coin.coin_id()).into(),
                ),
            )?;
            sim.spend_coins(ctx.take(), std::slice::from_ref(&maker.launched.owner.sk))?;

            let maker_info = CatInfo::new(asset_id, None, maker.key.puzzle_hash)
                .with_credential_restriction(Some(restriction));
            let offered_amount = if asset_id == asset_a.0 {
                offered.1
            } else {
                offered.2
            };
            assert_eq!(
                cat_balance(&sim, maker_info),
                CAT - offered_amount + pending_approval.amount
            );
        }

        // The maker received the requested XCH
        if requested.0 > 0 {
            let maker_xch: u64 = sim
                .unspent_coins(maker.key.puzzle_hash, false)
                .iter()
                .map(|coin| coin.amount)
                .sum();
            assert_eq!(maker_xch, XCH - offered.0 + requested.0);
        }

        Ok(())
    }
}
