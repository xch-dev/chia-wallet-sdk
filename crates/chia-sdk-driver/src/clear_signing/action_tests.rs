//! Clear signing of the transactions that each action builds when it's run by a vault, for the actions that the other
//! clear signing tests don't use.
//!
//! DIDs and option contracts aren't assets that clear signing recognises, so the transactions that spend them are
//! rejected for now. Those tests pin the current behaviour, so that it's a deliberate change when support is added.

use anyhow::Result;
use chia_protocol::Bytes32;
use chia_puzzle_types::{Memos, nft::NftMetadata};
use chia_puzzles::{NFT_METADATA_UPDATER_DEFAULT_HASH, SINGLETON_LAUNCHER_HASH};
use chia_sdk_test::Simulator;
use chia_sdk_types::Conditions;

use crate::{
    Action, Cat, ClearSigningAsset, Deltas, Did, DriverError, Id, IssuanceKind, MetadataUpdate,
    Nft, OptionType, ParsedAsset, Reveals, SpendContext, Spends, TestVault, TransactionData,
    TransferType, UriKind, VaultTransaction, parse_vault_transaction,
};

/// Clear signs the vault's transaction, from all of its coin spends.
fn parse(
    ctx: &mut SpendContext,
    vault: &TestVault,
    result: &TransactionData,
) -> Result<VaultTransaction, DriverError> {
    let reveals = Reveals::from_coin_spends(ctx, &result.spend_bundle.coin_spends)?;
    parse_vault_transaction(reveals, ctx, vault.info.launcher_id, result.delegated_spend)
}

fn flow(tx: &VaultTransaction, asset: &ClearSigningAsset) -> (u128, u128, u128, u128, u128) {
    let flow = tx
        .asset_flows
        .iter()
        .find(|flow| &flow.asset == asset)
        .expect("missing asset flow");
    (
        flow.input_amount,
        flow.output_amount,
        flow.issued_amount,
        flow.melted_amount,
        flow.unaccounted_amount,
    )
}

fn nft_asset(nft: &Nft) -> ClearSigningAsset {
    ClearSigningAsset::Nft {
        launcher_id: nft.info.launcher_id,
        metadata: nft.info.metadata,
        metadata_updater_puzzle_hash: nft.info.metadata_updater_puzzle_hash,
        royalty_puzzle_hash: nft.info.royalty_puzzle_hash,
        royalty_basis_points: nft.info.royalty_basis_points,
    }
}

/// The NFTs that the verified spends of the transaction create.
fn child_nfts(tx: &VaultTransaction) -> Vec<Nft> {
    tx.spends
        .iter()
        .flat_map(|spend| &spend.children)
        .filter_map(|child| match &child.asset {
            ParsedAsset::Nft(nft) => Some(*nft),
            _ => None,
        })
        .collect()
}

/// Creates a DID in the vault, which can't be clear signed, and returns it.
fn create_did(sim: &mut Simulator, ctx: &mut SpendContext, alice: &TestVault) -> Result<Did> {
    let result = alice.spend(sim, ctx, &[Action::create_empty_did()])?;
    Ok(result.outputs.dids[&Id::New(0)])
}

#[test]
fn test_clear_signing_create_did() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let result = alice.spend(&mut sim, &mut ctx, &[Action::create_empty_did()])?;
    let did = result.outputs.dids[&Id::New(0)];
    assert_eq!(did.info.p2_puzzle_hash, alice.p2_puzzle_hash);

    // The vault sends a message to the eve DID's spend, but clear signing doesn't recognise DIDs, so it treats the
    // coin as XCH with an unknown custody puzzle.
    assert!(matches!(
        parse(&mut ctx, &alice, &result),
        Err(DriverError::InvalidLinkedCustody)
    ));

    Ok(())
}

#[test]
fn test_clear_signing_update_did() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;

    let metadata = ctx.alloc_hashed(&"metadata")?;
    let actions = [Action::update_did(
        Id::Existing(did.info.launcher_id),
        Some(Some(Bytes32::new([1; 32]))),
        Some(1),
        Some(metadata),
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let did = result.outputs.dids[&Id::Existing(did.info.launcher_id)];
    assert_eq!(did.info.recovery_list_hash, Some(Bytes32::new([1; 32])));
    assert_eq!(did.info.metadata, metadata);

    assert!(matches!(
        parse(&mut ctx, &alice, &result),
        Err(DriverError::InvalidLinkedCustody)
    ));

    Ok(())
}

#[test]
fn test_clear_signing_mint_nft_from_did() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;

    let actions = [Action::mint_empty_nft_from_did(Id::Existing(
        did.info.launcher_id,
    ))];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    // The NFT's mojo comes from XCH, since the DID can't create an odd coin other than itself.
    alice.select_coins(
        &sim,
        &mut spends,
        &Deltas::from_actions(&[Action::mint_empty_nft()]),
    )?;
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let nft = result.outputs.nfts[&Id::New(0)];
    assert_eq!(nft.info.p2_puzzle_hash, alice.p2_puzzle_hash);

    // The DID that the NFT is minted from is the parent of the launcher, so it has to be spent too, and clear signing
    // doesn't recognise it.
    assert!(matches!(
        parse(&mut ctx, &alice, &result),
        Err(DriverError::InvalidLinkedCustody)
    ));

    Ok(())
}

#[test]
fn test_clear_signing_mint_nft_from_nft() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let result = alice.spend(&mut sim, &mut ctx, &[Action::mint_empty_nft()])?;
    let parent = result.outputs.nfts[&Id::New(0)];

    let royalty_puzzle_hash = Bytes32::new([1; 32]);
    let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_nft_from_nft(
            Id::Existing(parent.info.launcher_id),
            metadata,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            royalty_puzzle_hash,
            300,
            1,
        )],
    )?;
    let minted = result.outputs.nfts[&Id::New(0)];

    let tx = parse(&mut ctx, &alice, &result)?;

    // The parent NFT is spent to create the launcher, which is an even child (so it's XCH), and is recreated as is.
    let parent_spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset == ParsedAsset::Nft(parent))
        .expect("the parent NFT spend is verified");
    assert_eq!(parent_spend.children.len(), 2);

    let launcher = parent_spend
        .children
        .iter()
        .find(|child| matches!(child.asset, ParsedAsset::Xch(_)))
        .expect("the launcher is created by the parent NFT");
    assert_eq!(launcher.asset.coin().amount, 0);
    assert_eq!(
        launcher.memos.p2_puzzle_hash,
        SINGLETON_LAUNCHER_HASH.into()
    );
    assert_eq!(
        launcher.asset.coin().coin_id(),
        minted.info.launcher_id,
        "the launcher is the minted NFT's"
    );

    assert_eq!(tx.nft_mints.len(), 1);
    let mint = &tx.nft_mints[0];
    assert_eq!(mint.launcher_id, minted.info.launcher_id);
    assert_eq!(mint.minter, Some(ParsedAsset::Nft(parent)));

    // The minted NFT is shown with the details it was minted with, and both NFTs stay in the vault.
    let nfts = child_nfts(&tx);
    assert_eq!(nfts.len(), 2);
    let parent_child = nfts
        .iter()
        .find(|nft| nft.info.launcher_id == parent.info.launcher_id)
        .unwrap();
    assert_eq!(parent_child.info.p2_puzzle_hash, alice.p2_puzzle_hash);

    let minted_child = nfts
        .iter()
        .find(|nft| nft.info.launcher_id == minted.info.launcher_id)
        .unwrap();
    assert_eq!(minted_child.info.p2_puzzle_hash, alice.p2_puzzle_hash);
    assert_eq!(minted_child.info.metadata, metadata);
    assert_eq!(minted_child.info.royalty_puzzle_hash, royalty_puzzle_hash);
    assert_eq!(minted_child.info.royalty_basis_points, 300);

    assert_eq!(
        flow(&tx, &ClearSigningAsset::Xch),
        (1, 0, 0, 1, 0),
        "input, output, issued, melted, unaccounted"
    );
    assert_eq!(flow(&tx, &nft_asset(parent_child)), (1, 1, 0, 0, 0));
    assert_eq!(flow(&tx, &nft_asset(minted_child)), (0, 1, 1, 0, 0));

    let unbind = |id| {
        let mut spends = tx.spends.clone();
        let spend = spends
            .iter_mut()
            .find(|s| s.asset.coin().coin_id() == id)
            .unwrap();
        spend.custody =
            crate::CustodyInfo::P2ConditionsOrSingleton(crate::P2ConditionsOrSingletonInfo {
                launcher_id: alice.info.launcher_id,
                nonce: 0,
                conditions: spend.custody.conditions().to_vec(),
                p2_puzzle_hash: alice.p2_puzzle_hash,
                fixed_path_version: None,
            });
        spends
    };
    // An alternate path of the parent could consume the message without creating the launcher.
    let spends = unbind(parent.coin.coin_id());
    assert!(super::vault_transaction::verified_nft_mints(&spends).is_empty());

    // Either path of the eve spends that exact coin. Only its children are uncertain.
    let spends = unbind(mint.eve_coin_id);
    let mints = super::vault_transaction::verified_nft_mints(&spends);
    assert_eq!(mints.len(), 1);
    let mut unbound = tx.clone();
    unbound.asset_flows =
        super::vault_transaction::build_asset_flows(&mints, &spends, &[], &[], &[], &[], 0);
    assert_eq!(flow(&unbound, &ClearSigningAsset::Xch), (1, 0, 0, 1, 0));
    assert_eq!(flow(&unbound, &nft_asset(minted_child)), (0, 0, 1, 0, 1));
    assert!(
        crate::iter_final_children(&spends)
            .all(|child| child.asset == ParsedAsset::Nft(*parent_child))
    );

    // The signed message stays the same when only the revealed proof is forged.
    for id in [parent.coin.coin_id(), mint.eve_coin_id] {
        let mut coins = result.spend_bundle.coin_spends.clone();
        let spend = coins.iter_mut().find(|s| s.coin.coin_id() == id).unwrap();
        let ptr = ctx.alloc(&spend.solution)?;
        let mut solution: chia_puzzle_types::singleton::SingletonSolution<clvmr::NodePtr> =
            ctx.extract(ptr)?;
        match &mut solution.lineage_proof {
            chia_puzzle_types::Proof::Eve(proof) => proof.parent_amount += 2,
            chia_puzzle_types::Proof::Lineage(proof) => {
                proof.parent_inner_puzzle_hash = Bytes32::default();
            }
        }
        spend.solution = ctx.serialize(&solution)?;
        let reveals = Reveals::from_coin_spends(&mut ctx, &coins)?;
        assert!(matches!(
            parse_vault_transaction(
                reveals,
                &mut ctx,
                alice.info.launcher_id,
                result.delegated_spend
            ),
            Err(DriverError::InvalidNftLineage)
        ));
    }
    Ok(())
}

#[test]
fn test_clear_signing_bulk_nft_minters() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 10)?;
    let initial = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_empty_nft(), Action::mint_empty_nft()],
    )?;
    let parent = initial.outputs.nfts[&Id::New(0)];
    let owner = initial.outputs.nfts[&Id::New(1)];
    let id = Id::Existing(parent.info.launcher_id);
    let recipient = Bytes32::new([42; 32]);
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::mint_empty_nft_from_nft(id),
            Action::mint_empty_nft_from_nft(id),
            Action::mint_empty_nft_from_nft(id),
            Action::send(Id::New(0), recipient, 1, Memos::None),
            Action::update_nft(
                Id::New(1),
                vec![],
                Some(crate::TransferNftById::new(
                    Some(Id::Existing(owner.info.launcher_id)),
                    vec![],
                )),
            ),
            Action::fee(2),
            Action::Fee(crate::FeeAction {
                amount: 1,
                reserved: false,
            }),
        ],
    )?;
    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(tx.reserved_fee, 2);
    assert_eq!(flow(&tx, &ClearSigningAsset::Xch), (8, 2, 0, 3, 1));
    assert_eq!(tx.nft_mints.len(), 3);
    let mut amounts = Vec::new();
    for mint in &tx.nft_mints {
        assert_eq!(mint.minter, Some(ParsedAsset::Nft(parent)));
        let eve = tx
            .spends
            .iter()
            .find(|s| s.asset.coin().coin_id() == mint.eve_coin_id)
            .unwrap();
        assert_eq!(eve.asset.coin().parent_coin_info, mint.launcher_id);
        let launcher = tx
            .spends
            .iter()
            .flat_map(|s| &s.children)
            .find(|c| c.asset.coin().coin_id() == mint.launcher_id)
            .unwrap();
        amounts.push(launcher.asset.coin().amount);
        assert!(
            !crate::iter_final_children(&tx.spends)
                .any(|c| c.asset.coin().coin_id() == mint.launcher_id)
        );
    }
    amounts.sort_unstable();
    assert_eq!(amounts, [0, 2, 4]);
    let children = child_nfts(&tx);
    assert!(children.iter().any(|n| n.info.p2_puzzle_hash == recipient));
    assert!(
        children
            .iter()
            .any(|n| n.info.current_owner == Some(owner.info.launcher_id))
    );
    Ok(())
}

#[test]
fn test_clear_signing_owner_is_not_a_minter() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 4)?;
    let initial = alice.spend(&mut sim, &mut ctx, &[Action::mint_empty_nft()])?;
    let owner = initial.outputs.nfts[&Id::New(0)].info.launcher_id;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::mint_empty_nft(),
            Action::update_nft(
                Id::New(0),
                vec![],
                Some(crate::TransferNftById::new(
                    Some(Id::Existing(owner)),
                    vec![],
                )),
            ),
            Action::send(Id::Xch, SINGLETON_LAUNCHER_HASH.into(), 2, Memos::None),
        ],
    )?;
    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(tx.nft_mints.len(), 1);
    assert_eq!(tx.nft_mints[0].minter, None);
    assert_eq!(
        tx.nft_mints[0].launcher_id,
        result.outputs.nfts[&Id::New(0)].info.launcher_id
    );
    assert_eq!(flow(&tx, &ClearSigningAsset::Xch), (3, 2, 0, 1, 0));
    assert!(
        crate::iter_final_children(&tx.spends).any(|c| c.asset.coin().puzzle_hash
            == SINGLETON_LAUNCHER_HASH.into()
            && c.asset.coin().amount == 2)
    );
    Ok(())
}

#[test]
fn test_clear_signing_secured_nft_minters() -> Result<()> {
    use crate::{BagAsset, BagCoin, BagFormat, HashedPtr, SecureTheBag, SecuredMint, SpendKind};
    use chia_protocol::Coin;

    for unroll in [false, true] {
        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();
        let alice = TestVault::mint(&mut sim, &mut ctx, 27)?;
        let initial = alice.spend(&mut sim, &mut ctx, &[Action::mint_empty_nft()])?;
        let parent = initial.outputs.nfts[&Id::New(0)];
        let id = Id::Existing(parent.info.launcher_id);
        let mut mints: Vec<_> = (0..26)
            .map(|i| {
                SecuredMint::new(
                    HashedPtr::NIL,
                    NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
                    Bytes32::default(),
                    0,
                    Bytes32::new([i; 32]),
                )
            })
            .collect();
        mints[0] = mints[0].with_melt_public_key(sim.bls(0).pk);
        let bag = SecureTheBag::build(
            BagFormat::Legacy {
                leaf_width: Some(3),
                sorted: false,
            },
            BagAsset::Xch,
            mints.iter().map(SecuredMint::bag_payment),
        )?;
        let root = Coin::new(parent.coin.coin_id(), bag.root_hash(), bag.total_amount());
        let mut spends = Spends::new(alice.p2_puzzle_hash);
        spends.add(parent);
        let SpendKind::Conditions(source) = &mut spends.nfts.get_mut(&id).unwrap().last_mut()?.kind
        else {
            unreachable!()
        };
        source.add_conditions(Conditions::new().create_coin(
            root.puzzle_hash,
            root.amount,
            Memos::None,
        ));
        // Fund the NFT's even output with the remaining XCH.
        let actions = [Action::Fee(crate::FeeAction {
            amount: root.amount,
            reserved: false,
        })];
        alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
        let mut result =
            alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
        let mut expected = Vec::new();
        {
            let coins = bag.unroll(&mut ctx, BagCoin::Xch(root))?;
            for mint in &mints {
                let puzzle_hash = mint.pre_launcher_puzzle_hash();
                let coin = coins
                    .iter()
                    .find(|c| c.p2_puzzle_hash() == puzzle_hash)
                    .unwrap();
                let output = mint.mint(&mut ctx, coin.coin())?;
                if mint.melt_public_key.is_none() {
                    expected.push(output.launcher.coin_id());
                }
            }
            let unrolled = ctx.take();
            if unroll {
                result.spend_bundle.coin_spends.extend(unrolled);
            }
        }
        sim.new_transaction(result.spend_bundle.clone())?;
        let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
        reveals.reveal_bag(bag);
        let parse = |ctx: &mut SpendContext, reveals| {
            parse_vault_transaction(reveals, ctx, alice.info.launcher_id, result.delegated_spend)
        };
        assert!(
            parse(&mut ctx, reveals.clone())?
                .secured_nft_mints
                .is_empty()
        );
        for mint in &mints {
            reveals.reveal_secured_mint(mint);
        }
        let tx = parse(&mut ctx, reveals)?;
        assert_eq!(flow(&tx, &ClearSigningAsset::Xch), (26, 26, 0, 0, 0));
        assert!(tx.nft_mints.is_empty());
        let mut actual = Vec::new();
        for mint in tx.secured_nft_mints {
            assert_eq!(mint.minter, Some(ParsedAsset::Nft(parent)));
            assert_eq!(mint.root_coin_id, root.coin_id());
            actual.push(mint.launcher_id);
        }
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }
    Ok(())
}

#[test]
fn test_clear_signing_update_nft_metadata() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let metadata = ctx.alloc_hashed(&NftMetadata {
        data_hash: Some(Bytes32::default()),
        data_uris: vec!["https://example.com/1.png".to_string()],
        ..Default::default()
    })?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_nft(
            metadata,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            Bytes32::default(),
            0,
            1,
        )],
    )?;
    let nft = result.outputs.nfts[&Id::New(0)];

    let update = MetadataUpdate {
        kind: UriKind::Data,
        uri: "https://example.com/2.png".to_string(),
    }
    .spend(&mut ctx)?;
    let actions = [Action::update_nft(
        Id::Existing(nft.info.launcher_id),
        vec![update],
        None,
    )];

    // The NFT is added from the mint's outputs, since its metadata is allocated in this spend context.
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(nft);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let tx = parse(&mut ctx, &alice, &result)?;

    assert_eq!(tx.spends.len(), 1);
    let spend = &tx.spends[0];
    assert_eq!(spend.asset, ParsedAsset::Nft(nft));
    assert_eq!(spend.children.len(), 1);

    // The child has the updated metadata, so that's what's shown.
    let child = &spend.children[0];
    assert_eq!(child.transfer_type, TransferType::Sent);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);
    let ParsedAsset::Nft(child_nft) = &child.asset else {
        panic!("expected an NFT child");
    };
    assert_eq!(child_nft.info.launcher_id, nft.info.launcher_id);
    assert_ne!(child_nft.info.metadata, nft.info.metadata);
    assert_eq!(
        child_nft.info.metadata_updater_puzzle_hash,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into()
    );

    let new_metadata: NftMetadata = ctx.extract(child_nft.info.metadata.ptr())?;
    assert_eq!(
        new_metadata.data_uris,
        vec![
            "https://example.com/2.png".to_string(),
            "https://example.com/1.png".to_string()
        ]
    );
    assert_eq!(
        child_nft.info.metadata,
        result.outputs.nfts[&Id::Existing(nft.info.launcher_id)]
            .info
            .metadata
    );

    // The NFT's asset flow is keyed by its launcher id, and carries the details of the first coin it saw, which is
    // the spent coin with the old metadata. So there's no flow with the new metadata.
    assert_eq!(flow(&tx, &nft_asset(&nft)), (1, 1, 0, 0, 0));
    assert!(
        !tx.asset_flows
            .iter()
            .any(|flow| flow.asset == nft_asset(child_nft))
    );

    Ok(())
}

#[test]
fn test_clear_signing_mint_option() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_option(
            alice.p2_puzzle_hash,
            100,
            Id::Xch,
            1,
            OptionType::Xch { amount: 5 },
            1,
        )],
    )?;
    let option = result.outputs.options[&Id::New(0)];
    assert_eq!(option.info.p2_puzzle_hash, alice.p2_puzzle_hash);

    // The vault sends a message to the eve option's spend, but clear signing doesn't recognise option contracts.
    assert!(matches!(
        parse(&mut ctx, &alice, &result),
        Err(DriverError::InvalidLinkedCustody)
    ));

    Ok(())
}

#[test]
fn test_clear_signing_melt_singleton() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::create_empty_did(),
            Action::melt_singleton(Id::New(0), 1),
        ],
    )?;
    assert!(result.outputs.dids.is_empty());

    // Only DIDs and option contracts can be melted, and clear signing recognises neither.
    assert!(matches!(
        parse(&mut ctx, &alice, &result),
        Err(DriverError::InvalidLinkedCustody)
    ));

    Ok(())
}

#[test]
fn test_clear_signing_single_issue_cat() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let result = alice.spend(&mut sim, &mut ctx, &[Action::single_issue_cat(None, 1000)])?;
    let cat = result.outputs.cats[&Id::New(0)][0];

    let tx = parse(&mut ctx, &alice, &result)?;

    // The genesis by coin id TAIL isn't one that clear signing classifies, so the issuance isn't verified.
    assert_eq!(tx.issuances.len(), 1);
    let issuance = &tx.issuances[0];
    assert_eq!(issuance.asset_id, cat.info.asset_id);
    assert_eq!(issuance.kind, IssuanceKind::Unknown);
    assert!(!issuance.verified);

    // The issued CAT is shown going back to the vault.
    let cats: Vec<Cat> = tx
        .spends
        .iter()
        .flat_map(|spend| &spend.children)
        .filter_map(|child| match &child.asset {
            ParsedAsset::Cat(cat) => Some(*cat),
            _ => None,
        })
        .collect();
    assert_eq!(cats, [cat]);
    assert_eq!(cat.info.p2_puzzle_hash, alice.p2_puzzle_hash);
    assert_eq!(cat.coin.amount, 1000);

    // The eve CAT is created from an XCH coin, so its value is counted as XCH melted into the CAT, even though the
    // issuance itself isn't verified.
    let cat_asset = ClearSigningAsset::Cat {
        asset_id: cat.info.asset_id,
        hidden_puzzle_hash: None,
    };
    assert_eq!(flow(&tx, &ClearSigningAsset::Xch), (1000, 0, 0, 1000, 0));
    assert_eq!(flow(&tx, &cat_asset), (0, 1000, 1000, 0, 0));

    Ok(())
}

#[test]
fn test_clear_signing_revoke_cat() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // Alice issues a revocable CAT whose hidden puzzle is her vault, and sends it to Bob.
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::single_issue_cat(Some(alice.p2_puzzle_hash), 1000)],
    )?;
    let cat = result.outputs.cats[&Id::New(0)][0];
    let id = Id::Existing(cat.info.asset_id);

    let hint = ctx.hint(bob.p2_puzzle_hash)?;
    let actions = [Action::send(id, bob.p2_puzzle_hash, 1000, hint)];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(cat);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let bobs_cat = result.outputs.cats[&id][0];
    assert_eq!(bobs_cat.info.p2_puzzle_hash, bob.p2_puzzle_hash);

    // Then she revokes part of it back to herself.
    let actions = [Action::send(id, alice.p2_puzzle_hash, 400, Memos::None)];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add_for_revocation(bobs_cat)?;
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let tx = parse(&mut ctx, &alice, &result)?;

    assert_eq!(tx.spends.len(), 1);
    let spend = &tx.spends[0];
    assert!(spend.revoked);
    assert_eq!(spend.asset, ParsedAsset::Cat(bobs_cat));

    // Both children keep the revocation layer, and the change goes back to the vault, since it's the issuer that's
    // spending the coin.
    let mut children: Vec<(Bytes32, u64, Option<Bytes32>)> = spend
        .children
        .iter()
        .map(|child| {
            let ParsedAsset::Cat(cat) = &child.asset else {
                panic!("expected a CAT child");
            };
            (
                child.memos.p2_puzzle_hash,
                cat.coin.amount,
                cat.info.hidden_puzzle_hash,
            )
        })
        .collect();
    children.sort();
    let mut expected = vec![
        (alice.p2_puzzle_hash, 400, Some(alice.p2_puzzle_hash)),
        (alice.p2_puzzle_hash, 600, Some(alice.p2_puzzle_hash)),
    ];
    expected.sort();
    assert_eq!(children, expected);

    // The revoked coin counts as an input of the vault, even though it was held by Bob.
    let cat_asset = ClearSigningAsset::Cat {
        asset_id: cat.info.asset_id,
        hidden_puzzle_hash: Some(alice.p2_puzzle_hash),
    };
    assert_eq!(flow(&tx, &cat_asset), (1000, 1000, 0, 0, 0));

    Ok(())
}
