use super::*;
use crate::{
    Action, CatInfo, Id, OptionInfo, OptionType, OptionUnderlying, Relation, SingletonInfo, Spends,
};
use indexmap::indexmap;

#[rstest]
#[case::whole_balance(899, OptionType::Xch { amount:10 })]
#[case::change(0, OptionType::Cat {asset_id:[7;32].into(),amount:10})]
fn mint_and_transfer_option(#[case] fee: u64, #[case] strike: OptionType) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(1000);
    let bob = sim.bls(1);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(alice.coin);
    let deltas = spends.apply(
        ctx,
        &[
            Action::fee(fee),
            Action::mint_option(alice.puzzle_hash, 1 << 40, Id::Xch, 100, strike, 1),
        ],
    )?;
    let outputs = spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! {alice.puzzle_hash=>alice.pk},
    )?;
    let option = outputs.options[&Id::New(1)];
    let bundle = ctx.take();
    let tx = parse(ctx, &bundle, &alice, Reveals::default())?;
    assert_eq!(tx.committed_spends.len(), 2);
    assert!(tx.unsupported_coin_ids.is_empty());
    assert_eq!(tx.reserved_fee, fee);
    assert_eq!(tx.bundle_fee, Some(fee.into()));
    assert_eq!(tx.change_coin_ids.len(), if fee == 0 { 2 } else { 1 });
    assert!(tx.change_coin_ids.contains(&option.coin.coin_id()));
    let [backing] = tx.option_backings.as_slice() else {
        panic!()
    };
    assert!(backing.minted);
    assert_eq!(
        backing.terms,
        OptionUnderlying::new(
            option.info.launcher_id,
            alice.puzzle_hash,
            1 << 40,
            100,
            strike
        )
    );
    assert_eq!(backing.coin.coin_id(), option.info.underlying_coin_id);
    assert_eq!(backing.asset_id, None);
    assert_eq!(backing.hidden_puzzle_hash, None);
    assert!(
        tx.asset_flows
            .iter()
            .all(|flow| flow.unaccounted_amount == 0)
    );
    let xch = tx
        .asset_flows
        .iter()
        .find(|f| f.asset == ClearSigningAsset::Xch)
        .unwrap();
    assert_eq!(
        (xch.output_amount, xch.melted_amount),
        (999 - u128::from(fee), 1)
    );
    let issued=tx.asset_flows.iter().find(|f|matches!(f.asset, ClearSigningAsset::Option{launcher_id,..} if launcher_id==option.info.launcher_id)).unwrap();
    assert_eq!((issued.issued_amount, issued.output_amount), (1, 1));

    let launcher = option.info.launcher_id;
    let mut missing = bundle.clone();
    missing.retain(|s| s.coin.coin_id() != launcher);
    assert!(parse(ctx, &missing, &alice, Reveals::default()).is_err());
    let mut altered = bundle.clone();
    let launch = altered
        .iter_mut()
        .find(|s| s.coin.coin_id() == launcher)
        .unwrap();
    let ptr = ctx.alloc(&launch.solution)?;
    let mut sol: chia_puzzle_types::singleton::LauncherSolution<crate::OptionMetadata> =
        ctx.extract(ptr)?;
    sol.key_value_list.expiration_seconds += 1;
    launch.solution = ctx.serialize(&sol)?;
    assert!(parse(ctx, &altered, &alice, Reveals::default()).is_err());
    assert!(
        parse_wallet_transaction(
            ctx,
            &bundle,
            &sim.agg_sig_constants(),
            &[alice.pk],
            &[bob.puzzle_hash],
            Reveals::default()
        )
        .is_err()
    );
    let preview = parse(ctx, &bundle, &bob, Reveals::default())?;
    assert!(preview.committed_spends.is_empty() && preview.option_backings.is_empty());
    sim.spend_coins(bundle, slice::from_ref(&alice.sk))?;

    let child = option.transfer(
        ctx,
        &StandardLayer::new(alice.pk),
        bob.puzzle_hash,
        Conditions::new(),
    )?;
    let transfer = ctx.take();
    assert!(parse(ctx, &transfer, &alice, Reveals::default()).is_err());
    let mut reveals = Reveals::default();
    reveals.reveal_option_backing(backing.terms, backing.coin, None, None)?;
    let sent = parse(ctx, &transfer, &alice, reveals.clone())?;
    assert!(!sent.option_backings[0].minted);
    assert_eq!(
        sent.committed_spends[0].children[0].asset,
        ParsedAsset::Option(child)
    );
    assert!(sent.change_coin_ids.is_empty());
    assert!(
        parse_wallet_transaction(
            ctx,
            &transfer,
            &sim.agg_sig_constants(),
            &[alice.pk],
            &[],
            reveals
        )
        .is_err()
    );
    sim.spend_coins(transfer, &[alice.sk])?;
    Ok(())
}

#[rstest]
#[case::plain(None)]
#[case::revocable(Some([8;32].into()))]
fn requested_option_requires_exact_terms(#[case] revoker: Option<Bytes32>) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(100);
    let terms = OptionUnderlying::new(
        [1; 32].into(),
        [2; 32].into(),
        1 << 40,
        500,
        OptionType::RevocableCat {
            asset_id: [3; 32].into(),
            hidden_puzzle_hash: [4; 32].into(),
            amount: 5,
        },
    );
    let asset_id = Bytes32::new([6; 32]);
    let lock = CatInfo::new(asset_id, revoker, terms.tree_hash().into());
    let backing = Coin::new([5; 32].into(), lock.puzzle_hash().into(), 500);
    let info = OptionInfo::new(
        terms.launcher_id,
        backing.coin_id(),
        terms.delegated_puzzle().tree_hash().into(),
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let hash = info.puzzle_hash().into();
    for amount in [1, 2, 3] {
        let payment = NotarizedPayment::new(
            alice.coin.coin_id(),
            vec![Payment::new(alice.puzzle_hash, amount, Memos::None)],
        );
        let assertion = announcement_id(hash, tree_hash_notarized_payment(ctx, &payment));
        StandardLayer::new(alice.pk).spend(
            ctx,
            alice.coin,
            Conditions::new()
                .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 100, Memos::None)
                .assert_puzzle_announcement(assertion),
        )?;
        let settlement =
            SettlementLayer.construct_spend(ctx, SettlementPaymentsSolution::new(vec![payment]))?;
        let puzzle = info.into_layers(settlement.puzzle).construct_puzzle(ctx)?;
        ctx.spend(
            Coin::new(Bytes32::default(), hash, 0),
            Spend::new(puzzle, settlement.solution),
        )?;
        let bundle = ctx.take();
        let mut reveals = Reveals::default();
        reveals.reveal_option_backing(terms, backing, Some(asset_id), revoker)?;
        let parsed = parse(ctx, &bundle, &alice, reveals.clone());
        if amount != 1 {
            assert!(parsed.is_err());
            continue;
        }
        let tx = parsed?;
        assert_eq!(tx.option_backings[0].hidden_puzzle_hash, revoker);
        assert_eq!(tx.option_backings[0].terms, terms);
        assert_eq!(tx.received_payments.len(), 1);
        assert!(tx.received_payments[0].nonce_bound);
        assert_eq!(tx.received_payments[0].payment.amount, 1);
        assert!(tx.preview_spends.is_empty());
        assert_eq!(tx.committed_spends.len(), 1);
        assert!(parse(ctx, &bundle, &alice, Reveals::default()).is_err());
        assert!(
            reveals
                .reveal_option_backing(terms, backing, None, None)
                .is_err()
        );
        for (wrong, hidden) in [
            (terms, revoker.xor(Some([9; 32].into()))),
            (
                OptionUnderlying {
                    seconds: terms.seconds + 1,
                    ..terms
                },
                revoker,
            ),
            (
                OptionUnderlying {
                    strike_type: OptionType::Cat {
                        asset_id: [3; 32].into(),
                        amount: 5,
                    },
                    ..terms
                },
                revoker,
            ),
            (
                OptionUnderlying {
                    creator_puzzle_hash: alice.puzzle_hash,
                    ..terms
                },
                revoker,
            ),
        ] {
            let mut bad = Reveals::default();
            bad.reveal_option_backing(wrong, backing, Some(asset_id), hidden)?;
            assert!(parse(ctx, &bundle, &alice, bad).is_err());
        }
    }
    Ok(())
}

#[test]
fn cat_backed_mint_separates_fee_lock_and_change() -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(500);
    let hint = ctx.hint(alice.puzzle_hash)?;
    let (issue, cats) = Cat::single_issuance(
        ctx,
        alice.coin.coin_id(),
        None,
        500,
        Conditions::new().create_coin(alice.puzzle_hash, 500, hint),
    )?;
    StandardLayer::new(alice.pk).spend(ctx, alice.coin, issue)?;
    sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;
    let asset_id = cats[0].info.asset_id;
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(sim.new_coin(alice.puzzle_hash, 10));
    spends.add(cats[0]);
    let actions = [
        Action::fee(7),
        Action::mint_option(
            alice.puzzle_hash,
            1 << 40,
            Id::Existing(asset_id),
            300,
            OptionType::Xch { amount: 10 },
            1,
        ),
    ];
    let deltas = spends.apply(ctx, &actions)?;
    spends.finish_with_keys(
        ctx,
        &deltas,
        Relation::AssertConcurrent,
        &indexmap! {alice.puzzle_hash=>alice.pk},
    )?;
    let bundle = ctx.take();
    let tx = parse(ctx, &bundle, &alice, Reveals::default())?;
    assert_eq!(tx.committed_spends.len(), 3);
    assert_eq!(tx.reserved_fee, 7);
    assert_eq!(tx.change_coin_ids.len(), 3);
    assert!(tx.unsupported_coin_ids.is_empty());
    let backing = tx.option_backings[0];
    assert_eq!(backing.asset_id, Some(asset_id));
    assert_eq!(backing.coin.amount, 300);
    assert!(!tx.change_coin_ids.contains(&backing.coin.coin_id()));
    assert!(tx.asset_flows.iter().all(|f| f.unaccounted_amount == 0));
    let cat = tx
        .asset_flows
        .iter()
        .find(|f| matches!(f.asset, ClearSigningAsset::Cat { .. }))
        .unwrap();
    assert_eq!((cat.input_amount, cat.output_amount), (500, 500));
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}

#[rstest]
#[case::external_creator(0)]
#[case::unreserved_fee(1)]
#[case::redirected_option(2)]
#[case::invalid_strike(3)]
#[case::disconnected(4)]
fn refuse_unverified_option_launch(#[case] variant: u8) -> anyhow::Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = sim.bls(500);
    let bob = sim.bls(1);
    let mut spends = Spends::new(alice.puzzle_hash);
    spends.add(alice.coin);
    let creator = if variant == 0 {
        bob.puzzle_hash
    } else {
        alice.puzzle_hash
    };
    let strike = if variant == 3 {
        OptionType::Cat {
            asset_id: Bytes32::default(),
            amount: 10,
        }
    } else {
        OptionType::Xch { amount: 10 }
    };
    let mut actions = vec![Action::mint_option(
        creator,
        1 << 40,
        Id::Xch,
        100,
        strike,
        1,
    )];
    if variant == 1 {
        actions.push(Action::Fee(crate::FeeAction {
            amount: 7,
            reserved: false,
        }));
    }
    if variant == 2 {
        actions.push(Action::send(
            Id::New(0),
            bob.puzzle_hash,
            1,
            ctx.hint(bob.puzzle_hash)?,
        ));
    }
    let relation = if variant == 4 {
        Relation::None
    } else {
        Relation::AssertConcurrent
    };
    let deltas = spends.apply(ctx, &actions)?;
    spends.finish_with_keys(
        ctx,
        &deltas,
        relation,
        &indexmap! {alice.puzzle_hash=>alice.pk},
    )?;
    let bundle = ctx.take();
    let error = parse(ctx, &bundle, &alice, Reveals::default()).unwrap_err();
    let expected = match variant {
        0 | 2 => "option launch",
        1 => "reserved fee",
        3 => "strike",
        4 => "concurrent",
        _ => unreachable!(),
    };
    assert!(error.to_string().contains(expected), "{error}");
    sim.spend_coins(bundle, &[alice.sk])?;
    Ok(())
}
