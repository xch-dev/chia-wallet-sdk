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

    // The launcher has an amount of 0, since an NFT can't create an odd coin other than itself. So the minted NFT's
    // mojo comes from an XCH coin that the vault spends without creating anything.
    //
    // This pins the current accounting, which is misleading: the eve NFT is created by the launcher, which isn't a
    // verified spend, so it's counted as an input of its own rather than as XCH melted into an NFT (as it is when
    // minting from XCH), and the XCH coin that funds it is left unaccounted for, which reads as a fee.
    assert_eq!(
        flow(&tx, &ClearSigningAsset::Xch),
        (1, 0, 0, 0, 1),
        "input, output, issued, melted, unaccounted"
    );
    assert_eq!(flow(&tx, &nft_asset(parent_child)), (1, 1, 0, 0, 0));
    assert_eq!(flow(&tx, &nft_asset(minted_child)), (1, 1, 0, 0, 0));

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
    let expected = if cfg!(feature = "clear-signing-core") {
        (1000, 0, 0, 0, 1000)
    } else {
        (1000, 1000, 0, 0, 0)
    };
    assert_eq!(flow(&tx, &cat_asset), expected);

    Ok(())
}
