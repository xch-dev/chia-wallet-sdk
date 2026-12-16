//! Clear signing of the transactions that each action builds when it's run by a vault, for the actions that the other
//! clear signing tests don't use.
//!
//! Option contracts aren't assets that clear signing recognises, so the transactions that spend them are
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

fn final_did(tx: &VaultTransaction) -> Did {
    let mut dids = crate::iter_final_children(&tx.spends).filter_map(|child| {
        let ParsedAsset::Did(did) = child.asset else {
            return None;
        };
        assert_eq!(child.memos.p2_puzzle_hash, did.info.p2_puzzle_hash);
        Some(did)
    });
    let did = dids.next().unwrap();
    assert!(dids.next().is_none());
    did
}

/// Creates a DID in the vault.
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

    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(final_did(&tx), did);
    assert_eq!(
        flow(
            &tx,
            &ClearSigningAsset::Did {
                launcher_id: did.info.launcher_id
            }
        ),
        (1, 1, 0, 0, 0)
    );
    assert_eq!(flow(&tx, &ClearSigningAsset::Xch).4, 0);

    Ok(())
}

#[test]
fn test_clear_signing_multiple_did_launchers() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::create_empty_did(), Action::create_empty_did()],
    )?;
    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(result.outputs.dids.len(), 2);
    let children: Vec<_> = crate::iter_final_children(&tx.spends).collect();
    assert_eq!(children.len(), 2);
    assert!(
        children
            .iter()
            .all(|child| matches!(child.asset, ParsedAsset::Did(_)))
    );
    assert_eq!(flow(&tx, &ClearSigningAsset::Xch), (2, 0, 0, 2, 0));
    Ok(())
}

#[test]
fn test_clear_signing_did_from_even_singleton_output() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let parent = create_did(&mut sim, &mut ctx, &alice)?;
    // The DID creates an even launcher, and the XCH input funds the eve.
    let (launch, eve) = crate::Launcher::new(parent.coin.coin_id(), 0)
        .with_singleton_amount(1)
        .create_eve_did(
            &mut ctx,
            alice.p2_puzzle_hash,
            None,
            1,
            crate::HashedPtr::NIL,
        )?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(parent);
    spends.add(eve);
    let parent = spends
        .dids
        .get_mut(&Id::Existing(parent.info.launcher_id))
        .unwrap()
        .last_mut()?;
    let crate::SpendKind::Conditions(conditions) = &mut parent.kind else {
        unreachable!()
    };
    conditions.add_conditions(launch);
    let mut deltas = Deltas::new();
    deltas.update(Id::Xch).output = 1;
    alice.select_coins(&sim, &mut spends, &deltas)?;
    let result =
        alice.partial_applied_spend(&mut sim, &mut ctx, spends, &deltas, Conditions::new())?;
    sim.new_transaction(result.spend_bundle.clone())?;
    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(flow(&tx, &ClearSigningAsset::Xch), (1, 0, 0, 1, 0));
    Ok(())
}

#[test]
fn test_clear_signing_did_forged_lineage() -> Result<()> {
    use chia_puzzle_types::{EveProof, Proof, singleton::SingletonSolution};
    use clvm_traits::ToClvm;
    use clvmr::NodePtr;
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let actions = [Action::update_did(
        Id::Existing(did.info.launcher_id),
        None,
        None,
        None,
    )];
    let mut result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let index = result
        .spend_bundle
        .coin_spends
        .iter()
        .position(|s| s.coin == did.coin)
        .unwrap();
    let ptr = result.spend_bundle.coin_spends[index]
        .solution
        .to_clvm(&mut *ctx)?;
    let mut solution: SingletonSolution<NodePtr> = ctx.extract(ptr)?;
    let Proof::Lineage(mut lineage) = solution.lineage_proof else {
        panic!("expected a non-eve spend")
    };
    lineage.parent_inner_puzzle_hash = Bytes32::default();
    for proof in [
        Proof::Lineage(lineage),
        Proof::Eve(EveProof {
            parent_parent_coin_info: Bytes32::default(),
            parent_amount: 1,
        }),
    ] {
        solution.lineage_proof = proof;
        result.spend_bundle.coin_spends[index].solution = ctx.serialize(&solution)?;
        assert!(matches!(
            parse(&mut ctx, &alice, &result),
            Err(DriverError::InvalidSingletonStruct)
        ));
    }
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

    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(
        tx.spends
            .iter()
            .filter(|s| matches!(s.asset, ParsedAsset::Did(_)))
            .count(),
        2
    );
    assert_eq!(final_did(&tx), did);

    Ok(())
}

#[test]
fn test_clear_signing_did_transitions() -> Result<()> {
    use clvm_utils::ToTreeHash;
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let mut did = create_did(&mut sim, &mut ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let recovery = Bytes32::new([7; 32]);
    let metadata = ctx.alloc_hashed(&"first")?;
    let updated = ctx.alloc_hashed(&"second")?;
    let second = crate::P2Singleton::new(alice.info.launcher_id, 42);
    alice
        .p2_puzzles
        .insert(second.tree_hash(), crate::TestP2Puzzle::P2Singleton(second));
    let destination = second.tree_hash().into();
    let hint = ctx.hint(destination)?;
    for actions in [
        vec![Action::update_did(id, None, None, Some(metadata))],
        vec![Action::update_did(id, Some(Some(recovery)), Some(1), None)],
        // An approval can use the normal path even with recovery enabled.
        vec![Action::update_did(id, None, None, None)],
        vec![
            Action::update_did(id, Some(None), Some(0), Some(updated)),
            Action::send(id, destination, 1, hint),
        ],
    ] {
        let mut spends = Spends::new(alice.p2_puzzle_hash);
        spends.add(did);
        let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
        let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
        reveals.reveal_vault_nonce(42);
        let tx = parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
        )?;
        assert!(tx.spends.iter().any(|s| s.asset == ParsedAsset::Did(did)));
        did = result.outputs.dids[&id];
        assert_eq!(final_did(&tx), did);
        assert!(tx.p2_puzzle_hashes.contains(&did.info.p2_puzzle_hash));
        assert_eq!(
            flow(
                &tx,
                &ClearSigningAsset::Did {
                    launcher_id: did.info.launcher_id
                }
            ),
            (1, 1, 0, 0, 0)
        );
    }
    assert_eq!(did.info.metadata, updated);
    assert_eq!(did.info.p2_puzzle_hash, destination);
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let result = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &[Action::update_did(id, None, None, None)],
        spends,
        Conditions::new(),
    )?;
    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(tx.spends[0].asset, ParsedAsset::Did(did));
    assert_eq!(
        final_did(&tx).info,
        crate::DidInfo {
            p2_puzzle_hash: alice.p2_puzzle_hash,
            ..did.info
        }
    );
    Ok(())
}

#[test]
fn test_clear_signing_did_unbound_custody() -> Result<()> {
    use crate::{
        ClearSigningOptions, P2ConditionsOrSingleton, TestP2Puzzle,
        parse_vault_transaction_with_options,
    };
    use clvm_utils::ToTreeHash;
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let p2 = P2ConditionsOrSingleton::new(alice.info.launcher_id, 0, Bytes32::new([3; 32]));
    alice
        .p2_puzzles
        .insert(p2.tree_hash(), TestP2Puzzle::P2ConditionsOrSingleton(p2));
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let hash = p2.tree_hash().into();
    let actions = [Action::send(id, hash, 1, ctx.hint(hash)?)];
    let sent = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let did = sent.outputs.dids[&id];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    spends
        .conditions
        .required
        .push(chia_sdk_types::Condition::assert_my_coin_id(
            did.coin.coin_id(),
        ));
    let actions = [Action::update_did(id, None, None, None)];
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(p2);
    assert!(matches!(
        parse_vault_transaction_with_options(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
            ClearSigningOptions {
                allow_unbound_p2_conditions_or_singleton_spends: true
            }
        ),
        Err(DriverError::InvalidLinkedCustody)
    ));
    Ok(())
}

#[test]
fn test_clear_signing_asserted_did_needs_message() -> Result<()> {
    use crate::SingletonInfo;
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let hint = ctx.hint(alice.p2_puzzle_hash)?;
    let quoted = ctx.delegated_spend(Conditions::new().create_coin(
        did.info.inner_puzzle_hash().into(),
        1,
        hint,
    ))?;
    let hash = ctx.tree_hash(quoted.puzzle).into();
    let child = did.child(hash, did.info.metadata, 1);
    child.spend(&mut ctx, quoted)?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let actions = [Action::send(id, hash, 1, ctx.hint(hash)?)];
    let result = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &actions,
        spends,
        Conditions::new().assert_concurrent_spend(child.coin.coin_id()),
    )?;
    assert!(matches!(
        parse(&mut ctx, &alice, &result),
        Err(DriverError::InvalidLinkedCustody)
    ));
    Ok(())
}

#[test]
fn test_clear_signing_did_transfer_hint() -> Result<()> {
    for forged in [false, true] {
        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();
        let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
        let did = create_did(&mut sim, &mut ctx, &alice)?;
        let mut spends = Spends::new(alice.p2_puzzle_hash);
        spends.add(did);
        let destination = sim.bls(0).puzzle_hash;
        let hint = ctx.hint(if forged {
            alice.p2_puzzle_hash
        } else {
            destination
        })?;
        let actions = [Action::send(
            Id::Existing(did.info.launcher_id),
            destination,
            1,
            hint,
        )];
        let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
        let tx = parse(&mut ctx, &alice, &result);
        if forged {
            assert!(matches!(tx, Err(DriverError::MissingChild)));
        } else {
            let tx = tx?;
            assert_eq!(final_did(&tx).info.p2_puzzle_hash, destination);
            assert!(!tx.p2_puzzle_hashes.contains(&destination));
        }
    }
    Ok(())
}

#[test]
fn test_clear_signing_did_requires_bound_normal_spend() -> Result<()> {
    use chia_puzzle_types::{
        did::{DidRecoverySolution, DidSolution},
        singleton::SingletonSolution,
    };
    use clvmr::NodePtr;

    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let did = create_did(&mut sim, &mut ctx, &alice)?;
    let id = Id::Existing(did.info.launcher_id);
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    let actions = [Action::update_did(
        id,
        None,
        None,
        Some(ctx.alloc_hashed(&"new")?),
    )];
    // A valid recreation of the same coin is not authorized by the update message.
    let mut alternative = Spends::new(alice.p2_puzzle_hash);
    alternative.add(did);
    let recreation = alice.partial_custom_spend(
        &mut sim,
        &mut ctx,
        &[Action::update_did(id, None, None, None)],
        alternative,
        Conditions::new(),
    )?;
    let mut result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let intermediate_id = result.outputs.dids[&id].coin.parent_coin_info;

    // The true p2 hint alone can't explain the change of state.
    let parent = result
        .spend_bundle
        .coin_spends
        .iter()
        .find(|s| s.coin == did.coin)
        .unwrap();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, std::slice::from_ref(parent))?;
    let spend = *reveals.coin_spend(did.coin.coin_id()).unwrap();
    let parsed = crate::parse_spend(&mut reveals, &mut ctx, &spend)?;
    assert!(matches!(
        crate::parse_children(
            &mut reveals,
            &mut ctx,
            &parsed.asset,
            spend,
            parsed.custody.unwrap().conditions()
        ),
        Err(DriverError::MissingChild)
    ));

    let mut substituted = result.spend_bundle.coin_spends.clone();
    let alternative = recreation
        .spend_bundle
        .coin_spends
        .iter()
        .find(|s| s.coin == did.coin)
        .unwrap();
    substituted
        .iter_mut()
        .find(|s| s.coin == did.coin)
        .unwrap()
        .solution = alternative.solution.clone();
    let reveals = Reveals::from_coin_spends(&mut ctx, &substituted)?;
    assert!(matches!(
        parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend
        ),
        Err(DriverError::UnmatchedVaultMessage)
    ));

    let intermediate = result
        .spend_bundle
        .coin_spends
        .iter_mut()
        .find(|s| s.coin.coin_id() == intermediate_id)
        .unwrap();
    let solution = ctx.alloc(&SingletonSolution {
        lineage_proof: did.proof,
        amount: did.coin.amount,
        inner_solution: DidSolution::<NodePtr>::Recover(Box::new(DidRecoverySolution {
            amount: did.coin.amount,
            new_inner_puzzle_hash: alice.p2_puzzle_hash,
            recovery_coins: vec![],
            public_key: sim.bls(0).pk,
            recovery_list_reveal: vec![],
        })),
    })?;
    intermediate.solution = ctx.serialize(&solution)?;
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

    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(final_did(&tx).info, did.info);
    assert!(child_nfts(&tx).contains(&nft));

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

    // No continuing DID child.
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

fn assign(id: Id, owner: Option<Id>) -> Action {
    Action::update_nft(id, vec![], Some(crate::TransferNftById::new(owner, vec![])))
}

#[test]
fn test_clear_signing_owner_did_and_send() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let minted = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::create_empty_did(),
            Action::mint_empty_nft(),
            Action::mint_empty_nft(),
        ],
    )?;
    let did = minted.outputs.dids[&Id::New(0)];
    let first = minted.outputs.nfts[&Id::New(1)];
    let second = minted.outputs.nfts[&Id::New(2)];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(did);
    spends.add(first);
    spends.add(second);
    let owner = Some(Id::Existing(did.info.launcher_id));
    let destination = sim.bls(0).puzzle_hash;
    let first_id = Id::Existing(first.info.launcher_id);
    let actions = [
        assign(first_id, owner),
        assign(Id::Existing(second.info.launcher_id), owner),
        Action::send(first_id, destination, 1, ctx.hint(destination)?),
    ];
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let tx = parse(&mut ctx, &alice, &result)?;
    assert_eq!(tx.nft_owner_assignments.len(), 2);
    for nft in [first, second] {
        assert!(
            tx.nft_owner_assignments
                .contains(&crate::NftOwnerAssignment {
                    coin_id: nft.coin.coin_id(),
                    launcher_id: nft.info.launcher_id,
                    previous_owner: None,
                    new_owner: Some(did.info.launcher_id),
                    approval: Some(crate::NftOwnerApproval::Did(did)),
                })
        );
    }
    assert_eq!(final_did(&tx).info.p2_puzzle_hash, alice.p2_puzzle_hash);
    assert!(
        child_nfts(&tx)
            .iter()
            .any(|child| child.info.launcher_id == first.info.launcher_id
                && child.info.p2_puzzle_hash == destination)
    );

    // Remove one half of the proof, leaving the other NFT's announcements intact.
    for remove_assertion in [true, false] {
        let mut spends = tx.spends.clone();
        let owner = spends
            .iter_mut()
            .find(|s| s.asset == ParsedAsset::Did(did))
            .unwrap();
        let crate::CustodyInfo::P2Singleton(p2) = &mut owner.custody else {
            panic!()
        };
        let index = p2
            .conditions
            .iter()
            .position(|c| {
                if remove_assertion {
                    matches!(c, chia_sdk_types::Condition::AssertPuzzleAnnouncement(_))
                } else {
                    matches!(c, chia_sdk_types::Condition::CreatePuzzleAnnouncement(_))
                }
            })
            .unwrap();
        p2.conditions.remove(index);
        let changes = super::nft_ownership::owner_assignments(&spends);
        assert_eq!(changes.iter().filter(|c| c.approval.is_some()).count(), 1);
    }
    // The owner's assertion commits to the trade prices as well as both puzzle identities.
    let mut repriced = tx.spends.clone();
    let target = repriced
        .iter_mut()
        .find(|s| s.asset.coin() == first.coin)
        .unwrap();
    let crate::CustodyInfo::P2Singleton(p2) = &mut target.custody else {
        unreachable!()
    };
    let transfer = p2
        .conditions
        .iter_mut()
        .find_map(|c| match c {
            chia_sdk_types::Condition::TransferNft(transfer) => Some(transfer),
            _ => None,
        })
        .unwrap();
    transfer
        .trade_prices
        .push(chia_sdk_types::conditions::TradePrice::new(
            100,
            chia_puzzles::SETTLEMENT_PAYMENT_HASH.into(),
        ));
    let assertion = crate::assignment_puzzle_announcement_id(first.coin.puzzle_hash, transfer);
    let changes = super::nft_ownership::owner_assignments(&repriced);
    assert_eq!(changes.len(), 2);
    for change in changes {
        assert_eq!(
            change.approval.is_some(),
            change.launcher_id == second.info.launcher_id
        );
    }
    let approver = repriced
        .iter_mut()
        .find(|s| s.asset.coin() == did.coin)
        .unwrap();
    let crate::CustodyInfo::P2Singleton(p2) = &mut approver.custody else {
        unreachable!()
    };
    p2.conditions
        .push(chia_sdk_types::Condition::assert_puzzle_announcement(
            assertion,
        ));
    assert_eq!(
        super::nft_ownership::owner_assignments(&repriced),
        tx.nft_owner_assignments
    );

    let mut spends = tx.spends;
    let owner = spends
        .iter_mut()
        .find(|s| s.asset == ParsedAsset::Did(did))
        .unwrap();
    let ParsedAsset::Did(owner) = &mut owner.asset else {
        unreachable!()
    };
    owner.info.p2_puzzle_hash = destination;
    assert!(
        super::nft_ownership::owner_assignments(&spends)
            .iter()
            .all(|c| c.approval.is_none())
    );
    Ok(())
}

#[test]
fn test_clear_signing_owner_nft_replace_and_clear() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();
    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let minted = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::mint_empty_nft(),
            Action::mint_nft(
                crate::HashedPtr::NIL,
                chia_sdk_types::puzzles::ANY_METADATA_UPDATER_HASH.into(),
                Bytes32::default(),
                0,
                1,
            ),
            Action::mint_empty_nft(),
        ],
    )?;
    let mut nft = minted.outputs.nfts[&Id::New(0)];
    let handle = minted.outputs.nfts[&Id::New(1)];
    let ordinary = minted.outputs.nfts[&Id::New(2)];
    let id = Id::Existing(nft.info.launcher_id);
    for (owner, approval) in [
        (
            Some(handle),
            Some(crate::NftOwnerApproval::XcHandles(handle)),
        ),
        (
            Some(ordinary),
            Some(crate::NftOwnerApproval::OtherNft(ordinary.info.launcher_id)),
        ),
        (None, None),
    ] {
        let mut spends = Spends::new(alice.p2_puzzle_hash);
        spends.add(nft);
        if let Some(owner) = owner {
            spends.add(owner);
        }
        let new_owner = owner.map(|o| o.info.launcher_id);
        let mut result = alice.custom_spend(
            &mut sim,
            &mut ctx,
            &[assign(id, new_owner.map(Id::Existing))],
            spends,
            Conditions::new(),
        )?;
        let tx = parse(&mut ctx, &alice, &result)?;
        assert_eq!(
            tx.nft_owner_assignments,
            [crate::NftOwnerAssignment {
                coin_id: nft.coin.coin_id(),
                launcher_id: nft.info.launcher_id,
                previous_owner: nft.info.current_owner,
                new_owner,
                approval,
            }]
        );
        // A transfer condition without a continuing NFT cannot establish a new owner.
        let mut no_child = tx.spends.clone();
        no_child
            .iter_mut()
            .find(|s| s.asset.coin() == nft.coin)
            .unwrap()
            .children
            .clear();
        assert!(super::nft_ownership::owner_assignments(&no_child).is_empty());

        if let Some(owner) = owner {
            use chia_puzzle_types::{Proof, singleton::SingletonSolution};
            use clvm_traits::ToClvm;
            use clvmr::NodePtr;

            // The vault does not sign the approving singleton's lineage proof.
            let spend = result
                .spend_bundle
                .coin_spends
                .iter_mut()
                .find(|s| s.coin == owner.coin)
                .unwrap();
            let ptr = spend.solution.to_clvm(&mut *ctx)?;
            let mut solution: SingletonSolution<NodePtr> = ctx.extract(ptr)?;
            let Proof::Lineage(proof) = &mut solution.lineage_proof else {
                panic!("expected non-eve owner")
            };
            proof.parent_inner_puzzle_hash = Bytes32::default();
            spend.solution = ctx.serialize(&solution)?;
            let forged = parse(&mut ctx, &alice, &result)?;
            assert_eq!(forged.nft_owner_assignments[0].new_owner, new_owner);
            assert!(forged.nft_owner_assignments[0].approval.is_none());
        }
        nft = result.outputs.nfts[&id];
        assert_eq!(nft.info.current_owner, new_owner);
    }
    Ok(())
}
