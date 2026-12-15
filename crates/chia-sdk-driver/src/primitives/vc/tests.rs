//! Tests ported from `chia/_tests/wallet/vc_wallet/test_vc_lifecycle.py` in chia-blockchain.

use anyhow::Result;
use chia_bls::{SecretKey, Signature};
use chia_consensus::validation_error::ErrorCode;
use chia_protocol::{Bytes32, Coin, CoinState, SpendBundle};
use chia_puzzle_types::{EveProof, LineageProof, Memos, Proof, singleton::SingletonArgs};
use chia_puzzles::ACS_TRANSFER_PROGRAM_HASH;
use chia_sdk_test::{BlsPairWithCoin, Simulator, SimulatorError};
use chia_sdk_types::{
    Condition, Conditions, Mod, announcement_id,
    puzzles::{
        CovenantLayerSolution, EML_DID_TRANSFER_PROGRAM_HASH, EmlCovenantMorpherArgs,
        EmlCovenantMorpherSelfArgs, EmlCovenantMorpherSolution, EmlUpdateMetadataWithDidSolution,
        ExigentMetadataLayerArgs, ExigentMetadataLayerSolution, RevocationArgs, RevocationSolution,
        STANDARD_BRICK_PUZZLE_HASH, StandardVcRevocationProvider, StandardVcRevocationPuzzleArgs,
        StandardVcRevocationPuzzleSolution, VcMagicCondition,
    },
};
use clvm_traits::{FromClvm, ToClvm, clvm_curried_args, clvm_list};
use clvm_utils::{CurriedProgram, ToTreeHash, TreeHash, tree_hash_atom};
use clvmr::{Allocator, NodePtr, serde::node_from_bytes};
use hex_literal::hex;
use indexmap::IndexMap;
use rstest::rstest;

use crate::{
    CovenantLayer, Did, DidTransferProgram, EmlCovenantMorpher, ExigentMetadataLayer, Launcher,
    Layer, Puzzle, RevocationLayer, SingletonInfo, Spend, SpendContext, StandardBrickPuzzle,
    StandardLayer, StdParentMorpher, TransferProgramCovenantAdapter,
};

use super::*;

/// `(i (q . entropy) 1 ())`, which outputs its solution as conditions.
fn acs(ctx: &mut SpendContext, entropy: &str) -> Result<NodePtr> {
    Ok(ctx.alloc(&clvm_list!(3, (1, entropy.to_string()), 1, ()))?)
}

fn spend(ctx: &mut SpendContext, coin: Coin, puzzle: NodePtr, solution: NodePtr) -> Result<()> {
    ctx.spend(coin, Spend::new(puzzle, solution))?;
    Ok(())
}

pub(crate) fn validation_error(result: Result<impl Sized, SimulatorError>) -> ErrorCode {
    match result {
        Err(SimulatorError::Validation(code)) => code,
        Err(error) => panic!("unexpected error: {error}"),
        Ok(_) => panic!("expected the spend to fail"),
    }
}

/// Submits the spends in the context without signing them. The signer runs every puzzle, so this
/// is needed to see the validation error of a spend that raises.
pub(crate) fn submit_unsigned(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
) -> Result<IndexMap<Bytes32, CoinState>, SimulatorError> {
    sim.new_transaction(SpendBundle::new(ctx.take(), Signature::default()))
}

/// Parses the child of a VC from the spend of `parent` in the simulator.
fn parse_vc_child(ctx: &mut SpendContext, sim: &Simulator, parent: Coin) -> Result<Option<Vc>> {
    let coin_spend = sim
        .coin_spend(parent.coin_id())
        .expect("missing parent spend");
    let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    let solution = ctx.alloc(&coin_spend.solution)?;
    Ok(Vc::parse_child(ctx, parent, puzzle, solution)?)
}

/// Checks whether the spend of `coin` in the simulator revealed a VC (or eve VC) puzzle.
fn is_vc_spend(ctx: &mut SpendContext, sim: &Simulator, coin: Coin) -> Result<bool> {
    let puzzle_reveal = sim
        .puzzle_reveal(coin.coin_id())
        .expect("missing puzzle reveal");
    let puzzle = ctx.alloc(&puzzle_reveal)?;
    let puzzle = Puzzle::parse(ctx, puzzle);
    Ok(Vc::is_vc_puzzle(ctx, puzzle)?)
}

/// A VC that has been launched with proofs set by its provider DID, and the keys that control them.
///
/// This is the starting point for tests that need a VC with proofs, such as spending CR-CATs.
#[derive(Debug, Clone)]
pub(crate) struct LaunchedVc {
    pub(crate) owner: BlsPairWithCoin,
    pub(crate) provider: BlsPairWithCoin,
    pub(crate) did: Did,
    pub(crate) vc: Vc,
}

impl LaunchedVc {
    pub(crate) fn owner_p2(&self) -> StandardLayer {
        StandardLayer::new(self.owner.pk)
    }

    pub(crate) fn provider_p2(&self) -> StandardLayer {
        StandardLayer::new(self.provider.pk)
    }

    pub(crate) fn keys(&self) -> [SecretKey; 2] {
        [self.owner.sk.clone(), self.provider.sk.clone()]
    }
}

/// Creates a provider DID and launches a VC owned by a new key, without any proofs.
pub(crate) fn launch_vc(sim: &mut Simulator, ctx: &mut SpendContext) -> Result<LaunchedVc> {
    let provider = sim.bls(1);
    let provider_p2 = StandardLayer::new(provider.pk);
    let (create_did, did) =
        Launcher::new(provider.coin.coin_id(), 1).create_simple_did(ctx, &provider_p2)?;
    provider_p2.spend(ctx, provider.coin, create_did)?;

    let owner = sim.bls(1);
    let owner_p2 = StandardLayer::new(owner.pk);
    let memos = ctx.hint(owner.puzzle_hash)?;
    let (mint_vc, vc) = Launcher::new(owner.coin.coin_id(), 1).mint_vc(
        ctx,
        did.info.launcher_id,
        owner.puzzle_hash,
        memos,
    )?;
    owner_p2.spend(ctx, owner.coin, mint_vc)?;

    sim.spend_coins(ctx.take(), &[owner.sk.clone(), provider.sk.clone()])?;

    Ok(LaunchedVc {
        owner,
        provider,
        did,
        vc,
    })
}

/// Launches a VC and has its provider DID set the proof hash.
pub(crate) fn launch_vc_with_proofs(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    proof_hash: Bytes32,
) -> Result<LaunchedVc> {
    let mut launched = launch_vc(sim, ctx)?;

    let (announcement, vc) = launched.vc.update_proofs(
        ctx,
        &launched.owner_p2(),
        proof_hash,
        launched.did.info.inner_puzzle_hash().into(),
        Conditions::new(),
    )?;
    let did = launched.did.update(
        ctx,
        &launched.provider_p2(),
        Conditions::new().create_puzzle_announcement(announcement.into()),
    )?;
    sim.spend_coins(ctx.take(), &launched.keys())?;

    launched.vc = vc;
    launched.did = did;
    Ok(launched)
}

#[test]
fn test_vc_hashes_match_chia_blockchain() -> Result<()> {
    // These were calculated with `VerifiedCredential` from chia-blockchain.
    let info = VcInfo::new(
        Bytes32::new([1; 32]),
        Bytes32::new([3; 32]),
        Some(Bytes32::new([4; 32])),
        Bytes32::new([2; 32]),
    );

    assert_eq!(
        info.puzzle_hash(),
        TreeHash::new(hex!(
            "ed3e506cadeec02a2d38db2bfe66023c9167e1dec25d7ef27eab420d3546eedc"
        ))
    );
    assert_eq!(
        info.inner_puzzle_hash(),
        TreeHash::new(hex!(
            "cf28e8b81ede4b5a88a74eefbd6899bb80062e4f83d57d873a774fef82d7d77d"
        ))
    );
    assert_eq!(
        info.revocation_layer_hash(),
        TreeHash::new(hex!(
            "811ff436da0f7fd60cc7c6e3b0787d62a621770821971c04c0e2f502d732b691"
        ))
    );
    assert_eq!(
        VcInfo {
            proof_hash: None,
            ..info
        }
        .puzzle_hash(),
        TreeHash::new(hex!(
            "ee4b1120fe40dc99bf3575442d10b1cf597371603889d8553b6fd6a7b584b915"
        ))
    );

    // The puzzle hash can also be calculated the way the credential restriction layer does.
    assert_eq!(
        VcInfo::puzzle_hash_from_parts(
            info.launcher_id,
            info.proof_provider,
            info.proof_hash,
            info.revocation_layer_hash(),
        ),
        info.puzzle_hash()
    );

    // The puzzle that's constructed matches the hash, and can be parsed back.
    let ctx = &mut SpendContext::new();
    let puzzle = info.into_layers().construct_puzzle(ctx)?;
    assert_eq!(ctx.tree_hash(puzzle), info.puzzle_hash());
    let puzzle = Puzzle::parse(ctx, puzzle);
    assert_eq!(VcInfo::parse(ctx, puzzle)?, Some(info));
    assert!(Vc::is_vc_puzzle(ctx, puzzle)?);

    assert_eq!(
        DidTransferProgram::new().tree_hash(),
        EML_DID_TRANSFER_PROGRAM_HASH
    );
    assert_eq!(
        StandardBrickPuzzle::new().tree_hash(),
        STANDARD_BRICK_PUZZLE_HASH
    );

    Ok(())
}

#[test]
fn test_covenant_layer() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    // Create a puzzle that will not pass the initial covenant check
    let fake_acs = acs(ctx, "fake")?;
    let fake_acs_hash = ctx.tree_hash(fake_acs).into();
    let acs = acs(ctx, "entropy")?;
    let acs_hash: Bytes32 = ctx.tree_hash(acs).into();

    // The output puzzle will be the same for both
    let covenant = CovenantLayer::new(acs_hash, StdParentMorpher::new(acs_hash), acs);
    let covenant_puzzle = covenant.construct_puzzle(ctx)?;
    let covenant_hash: Bytes32 = ctx.tree_hash(covenant_puzzle).into();

    let parsed = CovenantLayer::<StdParentMorpher, NodePtr>::parse_puzzle(
        ctx,
        Puzzle::parse(ctx, covenant_puzzle),
    )?
    .expect("not a covenant layer");
    assert_eq!(parsed.initial_puzzle_hash, acs_hash);
    assert_eq!(parsed.parent_morpher, covenant.parent_morpher);
    let reconstructed = parsed.construct_puzzle(ctx)?;
    assert_eq!(ctx.tree_hash(reconstructed), covenant_hash.into());
    assert_eq!(
        CovenantLayer::new(
            acs_hash,
            StdParentMorpher::new(acs_hash),
            TreeHash::from(acs_hash)
        )
        .tree_hash(),
        covenant_hash.into()
    );

    // Farm both coins, and spend them to create a coin with the covenant layer
    let fake_acs_coin = sim.new_coin(fake_acs_hash, 1);
    let acs_coin = sim.new_coin(acs_hash, 1);

    let create_covenant =
        ctx.alloc(&Conditions::new().create_coin(covenant_hash, 1, Memos::None))?;
    spend(ctx, fake_acs_coin, fake_acs, create_covenant)?;
    spend(ctx, acs_coin, acs, create_covenant)?;
    sim.spend_coins(ctx.take(), &[])?;

    let fake_acs_cov = Coin::new(fake_acs_coin.coin_id(), covenant_hash, 1);
    let acs_cov = Coin::new(acs_coin.coin_id(), covenant_hash, 1);

    let recreate = Conditions::new().create_coin(covenant_hash, 1, Memos::None);
    let recreate = ctx.alloc(&recreate)?;

    // With the honest coin, attempt to spend the non-eve case too soon
    let solution = covenant.construct_solution(
        ctx,
        CovenantLayerSolution::new(
            Proof::Lineage(LineageProof {
                parent_parent_coin_info: acs_coin.parent_coin_info,
                parent_inner_puzzle_hash: acs_hash,
                parent_amount: acs_coin.amount,
            }),
            (),
            recreate,
        ),
    )?;
    spend(ctx, acs_cov, covenant_puzzle, solution)?;
    assert_eq!(
        validation_error(sim.spend_coins(ctx.take(), &[])),
        ErrorCode::AssertMyParentIdFailed
    );

    // Try the initial spend, which the fake origin coin should fail
    for (parent, cov) in [(fake_acs_coin, fake_acs_cov), (acs_coin, acs_cov)] {
        let solution = covenant.construct_solution(
            ctx,
            CovenantLayerSolution::new(
                Proof::Eve(EveProof {
                    parent_parent_coin_info: parent.parent_coin_info,
                    parent_amount: parent.amount,
                }),
                (),
                recreate,
            ),
        )?;
        spend(ctx, cov, covenant_puzzle, solution)?;
        let result = sim.spend_coins(ctx.take(), &[]);

        if parent == fake_acs_coin {
            assert_eq!(validation_error(result), ErrorCode::AssertMyParentIdFailed);
        } else {
            result?;
        }
    }

    // The non-eve spend now works, since the parent had the covenant layer
    let new_acs_cov = Coin::new(acs_cov.coin_id(), covenant_hash, 1);
    let solution = covenant.construct_solution(
        ctx,
        CovenantLayerSolution::new(
            Proof::Lineage(LineageProof {
                parent_parent_coin_info: acs_cov.parent_coin_info,
                parent_inner_puzzle_hash: acs_hash,
                parent_amount: acs_cov.amount,
            }),
            (),
            recreate,
        ),
    )?;
    spend(ctx, new_acs_cov, covenant_puzzle, solution)?;
    sim.spend_coins(ctx.take(), &[])?;

    Ok(())
}

#[test]
fn test_did_tp() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let acs = acs(ctx, "entropy")?;
    let acs_hash: Bytes32 = ctx.tree_hash(acs).into();

    // A mock singleton, `(a 5 11)` curried with a singleton struct and an inner puzzle
    let mock_singleton_mod = ctx.alloc(&clvm_list!(2, 5, 11))?;
    let mock_singleton_mod_hash: Bytes32 = ctx.tree_hash(mock_singleton_mod).into();
    let mock_launcher_id = Bytes32::default();
    let mock_launcher_hash = Bytes32::new([1; 32]);

    // Make a mock exigent metadata layer
    // Prepends new metadata and new transfer program as REMARK condition to conditions of TP
    // (mod (METADATA TP solution) (a (q . (c (c (q . 1) (c 2 (c 5 ()))) 11)) (a TP (list METADATA () solution))))
    let mock_ownership_layer = node_from_bytes(
        ctx,
        &hex!(
            "ff02ffff01ff04ffff04ffff0101ffff04ff02ffff04ff05ff80808080ff0b80ffff02ff05ffff04ff02ffff04ff80ffff04ff0bff808080808080"
        ),
    )?;

    // Create it with mock singleton info
    let transfer_program = DidTransferProgram {
        singleton_mod_hash: mock_singleton_mod_hash,
        singleton_launcher_hash: mock_launcher_hash,
    };
    let transfer_program_puzzle = transfer_program.construct_puzzle(ctx)?;
    assert_eq!(
        DidTransferProgram::parse_puzzle(ctx, Puzzle::parse(ctx, transfer_program_puzzle))?,
        Some(transfer_program)
    );
    assert!(!transfer_program.is_standard());

    let eml_puzzle = ctx.alloc(&CurriedProgram {
        program: mock_ownership_layer,
        args: clvm_curried_args!((mock_launcher_id, ()), transfer_program_puzzle),
    })?;
    let eml_coin = sim.new_coin(ctx.tree_hash(eml_puzzle).into(), 1);

    // Define parameters for next few spend attempts
    let provider_inner_puzzle_hash = acs_hash;
    let my_coin_id = eml_coin.coin_id();
    let new_metadata = "SUCCESS".to_string();
    let new_transfer_program_hash: Bytes32 = tree_hash_atom(b"NEW TP").into();
    let bad_data = Bytes32::default();

    let eml_solution = |ctx: &mut SpendContext,
                        provider_inner_puzzle_hash: Bytes32,
                        my_coin_id: Bytes32|
     -> Result<NodePtr> {
        Ok(ctx.alloc(&clvm_list!(EmlUpdateMetadataWithDidSolution::new(
            provider_inner_puzzle_hash,
            my_coin_id,
            new_metadata.clone(),
            Some(new_transfer_program_hash),
        )))?)
    };

    // Try to update metadata and tp without any announcement
    let solution = eml_solution(ctx, bad_data, my_coin_id)?;
    spend(ctx, eml_coin, eml_puzzle, solution)?;
    assert_eq!(
        validation_error(sim.spend_coins(ctx.take(), &[])),
        ErrorCode::AssertPuzzleAnnouncementFailed
    );

    // Create the "DID" now
    let mock_singleton = ctx.alloc(&CurriedProgram {
        program: mock_singleton_mod,
        args: clvm_curried_args!(
            (
                mock_singleton_mod_hash,
                (mock_launcher_id, mock_launcher_hash)
            ),
            acs
        ),
    })?;
    let did_coin = sim.new_coin(ctx.tree_hash(mock_singleton).into(), 1);

    let mut hasher = chia_sha2::Sha256::new();
    hasher.update(my_coin_id);
    hasher.update(tree_hash_atom(new_metadata.as_bytes()));
    hasher.update(new_transfer_program_hash);
    let announcement = Bytes32::new(hasher.finalize());

    let did_solution = ctx.alloc(&clvm_list!(
        Conditions::<NodePtr>::new().create_puzzle_announcement(announcement.into())
    ))?;

    // Try to pass the wrong coin id
    let solution = eml_solution(ctx, provider_inner_puzzle_hash, bad_data)?;
    spend(ctx, eml_coin, eml_puzzle, solution)?;
    spend(ctx, did_coin, mock_singleton, did_solution)?;
    assert_eq!(
        validation_error(sim.spend_coins(ctx.take(), &[])),
        ErrorCode::AssertMyCoinIdFailed
    );

    // Actually use announcement
    let solution = eml_solution(ctx, provider_inner_puzzle_hash, my_coin_id)?;
    spend(ctx, eml_coin, eml_puzzle, solution)?;
    spend(ctx, did_coin, mock_singleton, did_solution)?;
    sim.spend_coins(ctx.take(), &[])?;

    let output = ctx.run(eml_puzzle, solution)?;
    let conditions = Vec::<NodePtr>::from_clvm(&**ctx, output)?;
    let remark = conditions
        .into_iter()
        .find(|&condition| {
            matches!(
                Condition::<NodePtr>::from_clvm(&**ctx, condition),
                Ok(Condition::Remark(_))
            )
        })
        .expect("missing remark");
    let expected = ctx.alloc(&clvm_list!(
        1,
        (mock_launcher_id, new_metadata),
        new_transfer_program_hash
    ))?;
    assert_eq!(ctx.tree_hash(remark), ctx.tree_hash(expected));

    Ok(())
}

#[test]
fn test_revocation_layer() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let acs = acs(ctx, "entropy")?;
    let acs_hash: Bytes32 = ctx.tree_hash(acs).into();

    // Setup and farm the puzzle
    let hidden_puzzle = ctx.alloc(&(1, clvm_list!(clvm_list!(61, 1))))?; // assert a coin announcement
    let hidden_puzzle_hash: Bytes32 = ctx.tree_hash(hidden_puzzle).into();
    let layer = RevocationLayer::new(hidden_puzzle_hash, acs_hash);
    let puzzle = layer.construct_puzzle(ctx)?;
    assert_eq!(
        RevocationLayer::parse_puzzle(ctx, Puzzle::parse(ctx, puzzle))?,
        Some(layer)
    );

    let coin = sim.new_coin(layer.tree_hash().into(), 1);

    // Reveal the wrong puzzle
    let solution = ctx.alloc(&RevocationSolution::new(true, acs, ()))?;
    spend(ctx, coin, puzzle, solution)?;
    assert_eq!(
        validation_error(submit_unsigned(&mut sim, ctx)),
        ErrorCode::GeneratorRuntimeError
    );

    // Spend the hidden puzzle (make announcement fail)
    let solution = ctx.alloc(&RevocationSolution::new(
        true,
        hidden_puzzle,
        Bytes32::default(),
    ))?;
    spend(ctx, coin, puzzle, solution)?;
    assert_eq!(
        validation_error(sim.spend_coins(ctx.take(), &[])),
        ErrorCode::AssertCoinAnnouncementFailed
    );

    // Spend the inner puzzle
    let brick_hash = Bytes32::default();
    let wrapped_brick_hash = RevocationLayer::new(hidden_puzzle_hash, brick_hash).tree_hash();
    let conditions = ctx.alloc(&Conditions::new().create_coin(brick_hash, 0, Memos::None))?;
    let solution = ctx.alloc(&RevocationSolution::new(false, acs, conditions))?;
    spend(ctx, coin, puzzle, solution)?;
    sim.spend_coins(ctx.take(), &[])?;

    let child = Coin::new(coin.coin_id(), wrapped_brick_hash.into(), 0);
    assert!(sim.coin_state(child.coin_id()).is_some());

    Ok(())
}

#[test]
fn test_magic_tp_condition() -> Result<()> {
    let mut allocator = Allocator::new();

    let launcher_id = Bytes32::new([7; 32]);
    let eve_proof = Proof::Eve(EveProof {
        parent_parent_coin_info: Bytes32::new([1; 32]),
        parent_amount: 1,
    });
    let steady_proof = Proof::Lineage(LineageProof {
        parent_parent_coin_info: Bytes32::new([2; 32]),
        parent_inner_puzzle_hash: Bytes32::new([3; 32]),
        parent_amount: 1,
    });
    let steady_morpher = EmlCovenantMorpherSolution::new(Some(Bytes32::new([4; 32])), launcher_id);
    let eve_morpher = EmlCovenantMorpherSolution::new(None, launcher_id);

    // The standard condition has a nil transfer program solution
    let standard = VcMagicCondition::new(steady_proof, steady_morpher, ());
    let ptr = standard.to_clvm(&mut allocator)?;
    let parsed = VcMagicCondition::<NodePtr>::from_clvm(&allocator, ptr)?;
    assert_eq!(parsed.morpher_solution.launcher_id, launcher_id);
    assert_eq!(parsed.lineage_proof, steady_proof);
    assert_eq!(parsed.morpher_solution, steady_morpher);
    assert!(<()>::from_clvm(&allocator, parsed.transfer_program_solution).is_ok());

    // An eve lineage proof only has two elements
    let eve = VcMagicCondition::new(eve_proof, eve_morpher, ());
    let ptr = eve.to_clvm(&mut allocator)?;
    let parsed = VcMagicCondition::<()>::from_clvm(&allocator, ptr)?;
    assert_eq!(parsed, eve);
    assert!(matches!(parsed.lineage_proof, Proof::Eve(_)));
    assert_eq!(parsed.morpher_solution.parent_metadata_hash, None);

    // The opcode is -10
    let (opcode, _) = <(i8, NodePtr)>::from_clvm(&allocator, ptr)?;
    assert_eq!(opcode, -10);

    // With a DID transfer program solution
    let tp_solution = EmlUpdateMetadataWithDidSolution::new(
        Bytes32::new([8; 32]),
        Bytes32::new([5; 32]),
        Bytes32::new([6; 32]),
        None,
    );
    let with_tp = VcMagicCondition::new(steady_proof, steady_morpher, tp_solution);
    let ptr = with_tp.to_clvm(&mut allocator)?;
    let parsed =
        VcMagicCondition::<EmlUpdateMetadataWithDidSolution<Bytes32>>::from_clvm(&allocator, ptr)?;
    assert_eq!(parsed, with_tp);

    // Revoking uses the ACS transfer program hash as the solution
    let revoke = VcMagicCondition::new(
        steady_proof,
        steady_morpher,
        Bytes32::from(ACS_TRANSFER_PROGRAM_HASH),
    );
    let ptr = revoke.to_clvm(&mut allocator)?;
    let parsed = VcMagicCondition::<Bytes32>::from_clvm(&allocator, ptr)?;
    assert_eq!(
        parsed.transfer_program_solution,
        ACS_TRANSFER_PROGRAM_HASH.into()
    );

    // Something that isn't a magic condition doesn't parse
    let ptr = clvm_list!(-11, steady_proof, steady_morpher, ()).to_clvm(&mut allocator)?;
    assert!(VcMagicCondition::<NodePtr>::from_clvm(&allocator, ptr).is_err());

    Ok(())
}

#[test]
fn test_vc_driver_match_edge_cases() -> Result<()> {
    let ctx = &mut SpendContext::new();

    let acs = acs(ctx, "entropy")?;
    let acs_hash: Bytes32 = ctx.tree_hash(acs).into();
    let acs_puzzle = Puzzle::parse(ctx, acs);

    // StandardBrickPuzzle
    assert_eq!(StandardBrickPuzzle::parse_puzzle(ctx, acs_puzzle)?, None);
    let brick = StandardBrickPuzzle::new().construct_puzzle(ctx)?;
    assert_eq!(ctx.tree_hash(brick), STANDARD_BRICK_PUZZLE_HASH);
    assert_eq!(
        StandardBrickPuzzle::parse_puzzle(ctx, Puzzle::parse(ctx, brick))?,
        Some(StandardBrickPuzzle::new())
    );

    // CovenantLayer / StdParentMorpher / adapter / DID TP match failures
    assert_eq!(
        CovenantLayer::<Puzzle, Puzzle>::parse_puzzle(ctx, acs_puzzle)?.map(|_| ()),
        None
    );
    assert_eq!(StdParentMorpher::parse_puzzle(ctx, acs_puzzle)?, None);
    assert_eq!(
        TransferProgramCovenantAdapter::<Puzzle>::parse_puzzle(ctx, acs_puzzle)?.map(|_| ()),
        None
    );
    assert_eq!(DidTransferProgram::parse_puzzle(ctx, acs_puzzle)?, None);

    let morpher = StdParentMorpher::new(acs_hash);
    let morpher_puzzle = morpher.construct_puzzle(ctx)?;
    assert_eq!(ctx.tree_hash(morpher_puzzle), morpher.tree_hash());
    assert_eq!(
        StdParentMorpher::parse_puzzle(ctx, Puzzle::parse(ctx, morpher_puzzle))?,
        Some(morpher)
    );
    let did_tp = DidTransferProgram::new().construct_puzzle(ctx)?;
    assert_eq!(
        DidTransferProgram::parse_puzzle(ctx, Puzzle::parse(ctx, did_tp))?,
        Some(DidTransferProgram::new())
    );

    // Solution match failures (atoms / wrong arity)
    let one = ctx.alloc(&1)?;
    assert!(CovenantLayerSolution::<NodePtr, NodePtr>::from_clvm(&**ctx, one).is_err());
    assert!(EmlUpdateMetadataWithDidSolution::<NodePtr>::from_clvm(&**ctx, one).is_err());
    assert!(RevocationSolution::<NodePtr, NodePtr>::from_clvm(&**ctx, one).is_err());
    assert!(EmlCovenantMorpherSolution::from_clvm(&**ctx, one).is_err());
    assert!(ExigentMetadataLayerSolution::<NodePtr>::from_clvm(&**ctx, one).is_err());
    assert!(StandardVcRevocationPuzzleSolution::from_clvm(&**ctx, one).is_err());

    let ptr = ctx.alloc(&clvm_list!(1, 2))?;
    assert!(CovenantLayerSolution::<NodePtr, NodePtr>::from_clvm(&**ctx, ptr).is_err());
    assert!(RevocationSolution::<NodePtr, NodePtr>::from_clvm(&**ctx, ptr).is_err());
    // Unlike chia-blockchain's driver, extra trailing elements in a list are ignored, so `(1 2)`
    // parses as an exigent metadata layer solution.
    assert!(ExigentMetadataLayerSolution::<NodePtr>::from_clvm(&**ctx, ptr).is_ok());
    let ptr = ctx.alloc(&clvm_list!(1, 2, 3))?;
    assert!(EmlUpdateMetadataWithDidSolution::<NodePtr>::from_clvm(&**ctx, ptr).is_err());
    let ptr = ctx.alloc(&clvm_list!(1))?;
    assert!(EmlCovenantMorpherSolution::from_clvm(&**ctx, ptr).is_err());
    let ptr = ctx.alloc(&clvm_list!(1, 1, 1, 1, 1))?;
    assert!(StandardVcRevocationPuzzleSolution::from_clvm(&**ctx, ptr).is_err());

    // Positive solution round-trips / alternate lineage shapes
    let conditions = ctx.alloc(&Conditions::<NodePtr>::new())?;
    let cov_sol = CovenantLayerSolution::new(
        Proof::Eve(EveProof {
            parent_parent_coin_info: Bytes32::default(),
            parent_amount: 1,
        }),
        (),
        conditions,
    );
    let ptr = ctx.alloc(&cov_sol)?;
    let matched_cov = CovenantLayerSolution::<NodePtr, NodePtr>::from_clvm(&**ctx, ptr)?;
    let Proof::Eve(eve) = matched_cov.lineage_proof else {
        panic!("expected an eve proof");
    };
    assert_eq!(eve.parent_parent_coin_info, Bytes32::default());
    assert_eq!(eve.parent_amount, 1);

    let did_tp_sol = EmlUpdateMetadataWithDidSolution::new(
        Bytes32::default(),
        Bytes32::new([1; 32]),
        "meta".to_string(),
        None,
    );
    let ptr = ctx.alloc(&did_tp_sol)?;
    assert_eq!(
        EmlUpdateMetadataWithDidSolution::<String>::from_clvm(&**ctx, ptr)?,
        did_tp_sol
    );
    let did_tp_sol_with_tp = EmlUpdateMetadataWithDidSolution {
        new_transfer_program_hash: Some(Bytes32::new([2; 32])),
        ..did_tp_sol.clone()
    };
    let ptr = ctx.alloc(&did_tp_sol_with_tp)?;
    assert_eq!(
        EmlUpdateMetadataWithDidSolution::<String>::from_clvm(&**ctx, ptr)?,
        did_tp_sol_with_tp
    );

    let ptr = ctx.alloc(&RevocationSolution::new(false, acs, conditions))?;
    let matched_rev = RevocationSolution::<NodePtr, NodePtr>::from_clvm(&**ctx, ptr)?;
    assert!(!matched_rev.hidden);
    assert_eq!(ctx.tree_hash(matched_rev.puzzle), acs_hash.into());

    let eml_morph_sol = EmlCovenantMorpherSolution::new(None, Bytes32::default());
    let ptr = ctx.alloc(&eml_morph_sol)?;
    let expected = ctx.alloc(&clvm_list!((), Bytes32::default()))?;
    assert_eq!(ctx.tree_hash(ptr), ctx.tree_hash(expected));
    assert_eq!(
        EmlCovenantMorpherSolution::from_clvm(&**ctx, ptr)?,
        eml_morph_sol
    );
    let eml_morph_sol_hash =
        EmlCovenantMorpherSolution::new(Some(Bytes32::new([3; 32])), Bytes32::default());
    let ptr = ctx.alloc(&eml_morph_sol_hash)?;
    assert_eq!(
        EmlCovenantMorpherSolution::from_clvm(&**ctx, ptr)?,
        eml_morph_sol_hash
    );

    let ptr = ctx.alloc(&ExigentMetadataLayerSolution::new(conditions))?;
    let matched_eml_sol = ExigentMetadataLayerSolution::<NodePtr>::from_clvm(&**ctx, ptr)?;
    assert_eq!(
        ctx.tree_hash(matched_eml_sol.inner_solution),
        ctx.tree_hash(conditions)
    );

    let brick_sol = StandardVcRevocationPuzzleSolution {
        launcher_id: Bytes32::default(),
        metadata_hash: Bytes32::new([1; 32]),
        transfer_program_hash: Bytes32::new([2; 32]),
        this_hash_hash: tree_hash_atom(&STANDARD_BRICK_PUZZLE_HASH.to_bytes()).into(),
        inner_puzzle_hash: Bytes32::new([3; 32]),
        my_amount: 1,
        lineage_proof: Proof::Lineage(LineageProof {
            parent_parent_coin_info: Bytes32::default(),
            parent_inner_puzzle_hash: Bytes32::new([4; 32]),
            parent_amount: 1,
        }),
        parent_metadata_hash: None,
        announcement_nonce: None,
        provider: StandardVcRevocationProvider {
            provider_inner_puzzle_hash: Bytes32::new([5; 32]),
            my_coin_id: Bytes32::new([6; 32]),
        },
    };
    let ptr = ctx.alloc(&brick_sol)?;
    assert_eq!(
        StandardVcRevocationPuzzleSolution::from_clvm(&**ctx, ptr)?,
        brick_sol
    );
    let zero = Bytes32::default();
    let ptr = ctx.alloc(&clvm_list!(
        zero,
        zero,
        zero,
        zero,
        zero,
        1,
        clvm_list!(zero, zero, 1),
        (),
        (),
        clvm_list!(zero) // wrong provider/coin arity
    ))?;
    assert!(StandardVcRevocationPuzzleSolution::from_clvm(&**ctx, ptr).is_err());

    // EmlCovenantMorpher match failure paths
    assert_eq!(
        EmlCovenantMorpher::parse_puzzle(ctx, Puzzle::parse(ctx, one))?,
        None
    );
    assert_eq!(EmlCovenantMorpher::parse_puzzle(ctx, acs_puzzle)?, None);
    let morpher = EmlCovenantMorpher::new(DidTransferProgram::new().tree_hash().into());
    let morpher_puzzle = morpher.construct_puzzle(ctx)?;
    assert_eq!(ctx.tree_hash(morpher_puzzle), morpher.tree_hash());
    let matched_morpher =
        EmlCovenantMorpher::parse_puzzle(ctx, Puzzle::parse(ctx, morpher_puzzle))?
            .expect("not a morpher");
    assert_eq!(
        matched_morpher.transfer_program_hash,
        EML_DID_TRANSFER_PROGRAM_HASH.into()
    );

    let inner = VcInnerInfo {
        covenant_initial_puzzle_hash: VcInfo::eve_puzzle_hash(Bytes32::default()).into(),
        proof_provider: Bytes32::default(),
        proof_hash: None,
        p2_puzzle_hash: acs_hash,
    };
    assert_eq!(
        inner.into_layers().inner_puzzle.tree_hash(),
        VcInfo::new(Bytes32::default(), Bytes32::default(), None, acs_hash).revocation_layer_hash()
    );

    // VcInnerInfo::parse failure paths
    assert_eq!(VcInnerInfo::parse(ctx, acs_puzzle)?, None);

    let not_a_pair = ctx.alloc(&"not a pair".to_string())?;
    let vc_metadata = ctx.alloc(&(Bytes32::default(), ()))?;

    let parse_eml = |ctx: &mut SpendContext,
                     metadata: NodePtr,
                     transfer_program: NodePtr,
                     inner_puzzle: NodePtr|
     -> Result<Option<VcInnerInfo>> {
        let puzzle = ExigentMetadataLayer::new(metadata, transfer_program, inner_puzzle)
            .construct_puzzle(ctx)?;
        Ok(VcInnerInfo::parse(ctx, Puzzle::parse(ctx, puzzle))?)
    };

    // bad_meta_eml
    assert_eq!(parse_eml(ctx, not_a_pair, acs, acs)?, None);

    // wrong_tp_eml
    assert_eq!(parse_eml(ctx, vc_metadata, acs, acs)?, None);

    // wrong_covenant
    let tp = TransferProgramCovenantAdapter::new(acs).construct_puzzle(ctx)?;
    assert_eq!(parse_eml(ctx, vc_metadata, tp, acs)?, None);

    // covenant_bad_morpher
    let tp = TransferProgramCovenantAdapter::new(CovenantLayer::new(
        acs_hash,
        acs,
        DidTransferProgram::new(),
    ))
    .construct_puzzle(ctx)?;
    assert_eq!(parse_eml(ctx, vc_metadata, tp, acs)?, None);

    // covenant_bad_did
    let tp = TransferProgramCovenantAdapter::new(CovenantLayer::new(
        acs_hash,
        EmlCovenantMorpher::new(DidTransferProgram::new().tree_hash().into()),
        acs,
    ))
    .construct_puzzle(ctx)?;
    assert_eq!(parse_eml(ctx, vc_metadata, tp, acs)?, None);

    // covenant_bad_revocation
    let vc_tp = inner.into_layers().transfer_program.construct_puzzle(ctx)?;
    assert_eq!(parse_eml(ctx, vc_metadata, vc_tp, acs)?, None);

    // covenant_bad_brick
    let bad_brick = RevocationLayer::new(acs_hash, acs_hash).construct_puzzle(ctx)?;
    assert_eq!(parse_eml(ctx, vc_metadata, vc_tp, bad_brick)?, None);

    // The standard construction parses
    let good =
        RevocationLayer::new(STANDARD_BRICK_PUZZLE_HASH.into(), acs_hash).construct_puzzle(ctx)?;
    assert_eq!(parse_eml(ctx, vc_metadata, vc_tp, good)?, Some(inner));

    Ok(())
}

#[rstest]
fn test_vc_inner_puzzle_match_round_trip(
    #[values(None, Some(Bytes32::new([4; 32])))] proof_hash: Option<Bytes32>,
) -> Result<()> {
    let ctx = &mut SpendContext::new();

    let acs = acs(ctx, "entropy")?;
    let acs_hash: Bytes32 = ctx.tree_hash(acs).into();

    let launcher_id = Bytes32::new([1; 32]);
    let info = VcInfo::new(launcher_id, Bytes32::new([3; 32]), proof_hash, acs_hash);
    let inner = info.inner_info();

    let puzzle = inner.into_layers().construct_puzzle(ctx)?;
    let matched = VcInnerInfo::parse(ctx, Puzzle::parse(ctx, puzzle))?.expect("not a vc");
    assert_eq!(matched, inner);
    assert_eq!(ctx.tree_hash(puzzle), matched.tree_hash());
    assert_eq!(matched.tree_hash(), info.inner_puzzle_hash());
    assert!(matched.has_launcher_id(launcher_id));
    assert!(!matched.has_launcher_id(Bytes32::new([2; 32])));

    // A VC with a different launcher id isn't a VC
    let puzzle = ctx.curry(SingletonArgs::new(Bytes32::new([2; 32]), puzzle))?;
    assert_eq!(VcInfo::parse(ctx, Puzzle::parse(ctx, puzzle))?, None);
    assert!(!Vc::is_vc_puzzle(ctx, Puzzle::parse(ctx, puzzle))?);

    Ok(())
}

#[rstest]
fn test_vc_inner_puzzle_match_fixed_arguments(
    #[values(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)] argument: usize,
) -> Result<()> {
    let ctx = &mut SpendContext::new();

    let acs = acs(ctx, "entropy")?;
    let acs_hash: Bytes32 = ctx.tree_hash(acs).into();

    let inner =
        VcInfo::new(Bytes32::new([1; 32]), Bytes32::new([3; 32]), None, acs_hash).inner_info();
    let layers = inner.into_layers();
    let changed = Bytes32::new([9; 32]);

    let puzzle = if argument < 7 {
        let mut args = EmlCovenantMorpherArgs::new(EML_DID_TRANSFER_PROGRAM_HASH.into());
        match argument {
            0 => args.covenant_mod_hash = changed,
            1 => args.eml_mod_hash = changed,
            2 => args.adapter_mod_hash = changed,
            3 => args.singleton_mod_hash = changed,
            4 => args.singleton_launcher_hash_hash = changed,
            5 => args.transfer_program_hash = changed,
            _ => {}
        }
        let first_curry = ctx.curry(args)?;
        let self_hash = if argument == 6 {
            changed
        } else {
            ctx.tree_hash(first_curry).into()
        };
        let morpher = ctx.alloc(&CurriedProgram {
            program: first_curry,
            args: EmlCovenantMorpherSelfArgs::new(self_hash),
        })?;
        let covenant = layers.transfer_program.covenant_layer;
        ExigentMetadataLayer::new(
            layers.metadata,
            TransferProgramCovenantAdapter::new(CovenantLayer::new(
                covenant.initial_puzzle_hash,
                morpher,
                covenant.inner_puzzle,
            )),
            layers.inner_puzzle,
        )
        .construct_puzzle(ctx)?
    } else {
        let mut args = StandardVcRevocationPuzzleArgs::new();
        match argument - 7 {
            0 => args.singleton_mod_hash = changed,
            1 => args.singleton_launcher_hash_hash = changed,
            2 => args.ownership_layer_mod_hash = changed,
            3 => args.revocation_layer_mod_hash = changed,
            4 => args.default_transfer_program_hash = changed,
            _ => unreachable!(),
        }
        ExigentMetadataLayer::new(
            layers.metadata,
            layers.transfer_program,
            RevocationLayer::new(args.curry_tree_hash().into(), acs_hash),
        )
        .construct_puzzle(ctx)?
    };

    assert_ne!(ctx.tree_hash(puzzle), inner.tree_hash());
    assert_eq!(VcInnerInfo::parse(ctx, Puzzle::parse(ctx, puzzle))?, None);

    Ok(())
}

#[rstest]
fn test_vc_lifecycle(#[values(true, false)] test_syncing: bool) -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    // Gotta make some DIDs first
    let other = sim.bls(1);
    let other_p2 = StandardLayer::new(other.pk);
    let (create_did, other_did) =
        Launcher::new(other.coin.coin_id(), 1).create_simple_did(ctx, &other_p2)?;
    other_p2.spend(ctx, other.coin, create_did)?;
    sim.spend_coins(ctx.take(), std::slice::from_ref(&other.sk))?;

    // Now let's launch the VC
    let LaunchedVc {
        owner,
        provider,
        mut did,
        mut vc,
    } = launch_vc(&mut sim, ctx)?;
    let owner_p2 = StandardLayer::new(owner.pk);
    let provider_p2 = StandardLayer::new(provider.pk);
    let provider_inner_puzzle_hash: Bytes32 = did.info.inner_puzzle_hash().into();

    assert_eq!(vc.info.proof_provider, did.info.launcher_id);
    assert_eq!(vc.info.proof_hash, None);
    assert_eq!(vc.info.p2_puzzle_hash, owner.puzzle_hash);
    assert_eq!(vc.coin.puzzle_hash, vc.info.puzzle_hash().into());
    assert!(sim.coin_state(vc.coin.coin_id()).is_some());

    let eve = Coin::new(
        vc.info.launcher_id,
        VcInfo::eve_puzzle_hash(vc.info.launcher_id).into(),
        1,
    );
    assert_eq!(vc.coin.parent_coin_info, eve.coin_id());
    assert!(is_vc_spend(ctx, &sim, eve)?);

    if test_syncing {
        let parsed = parse_vc_child(ctx, &sim, eve)?.expect("not a vc");
        assert_eq!(parsed, vc);
        vc = parsed;
    }

    // The launcher isn't a VC
    let launcher = Coin::new(
        owner.coin.coin_id(),
        chia_puzzles::SINGLETON_LAUNCHER_HASH.into(),
        1,
    );
    assert!(!is_vc_spend(ctx, &sim, launcher)?);

    // Update the proofs with a proper announcement
    let new_proofs = ctx.alloc(&(("test", "1"), ("test2", "1")))?;
    let new_proof_hash: Bytes32 = ctx.tree_hash(new_proofs).into();

    for (use_did, correct_did) in [(false, false), (true, false), (true, true)] {
        let (announcement, new_vc) = vc.update_proofs(
            ctx,
            &owner_p2,
            new_proof_hash,
            provider_inner_puzzle_hash,
            Conditions::new(),
        )?;
        assert_eq!(announcement, vc.new_proofs_announcement(new_proof_hash));

        let announce = Conditions::new().create_puzzle_announcement(announcement.into());
        let mut keys = vec![owner.sk.clone()];
        let mut new_did = None;

        if use_did {
            if correct_did {
                new_did = Some(did.update(ctx, &provider_p2, announce)?);
                keys.push(provider.sk.clone());
            } else {
                let _ = other_did.update(ctx, &other_p2, announce)?;
                keys.push(other.sk.clone());
            }
        }

        let result = sim.spend_coins(ctx.take(), &keys);

        if use_did && correct_did {
            result?;
            did = new_did.expect("missing did");

            if test_syncing {
                let parsed = parse_vc_child(ctx, &sim, vc.coin)?.expect("not a vc");
                assert_eq!(parsed, new_vc);
                assert!(is_vc_spend(ctx, &sim, vc.coin)?);
                vc = parsed;
            } else {
                vc = new_vc;
            }
        } else {
            assert_eq!(
                validation_error(result),
                ErrorCode::AssertPuzzleAnnouncementFailed
            );
        }
    }

    assert_eq!(vc.info.proof_hash, Some(new_proof_hash));
    assert!(sim.coin_state(vc.coin.coin_id()).is_some());

    // The VC can output arbitrary announcements, which is how it authorizes CR-CATs. Another coin
    // asserts the announcement from the puzzle hash that the credential restriction layer
    // calculates.
    let acs = acs(ctx, "entropy")?;
    let acs_coin = sim.new_coin(ctx.tree_hash(acs).into(), 1);
    let message = Bytes32::new([42; 32]);
    let vc_puzzle_hash = VcInfo::puzzle_hash_from_parts(
        vc.launcher_id(),
        vc.proof_provider(),
        vc.proof_hash(),
        vc.credential_inner_puzzle_hash().into(),
    );
    assert_eq!(vc_puzzle_hash, vc.coin.puzzle_hash.into());
    let assertion = ctx.alloc(
        &Conditions::new()
            .assert_puzzle_announcement(announcement_id(vc_puzzle_hash.into(), message)),
    )?;

    for forget_vc in [true, false] {
        spend(ctx, acs_coin, acs, assertion)?;

        let mut new_vc = None;

        if !forget_vc {
            new_vc = Some(vc.transfer(
                ctx,
                &owner_p2,
                owner.puzzle_hash,
                Conditions::new().create_puzzle_announcement(message.into()),
            )?);
        }

        let result = sim.spend_coins(ctx.take(), std::slice::from_ref(&owner.sk));

        if forget_vc {
            assert_eq!(
                validation_error(result),
                ErrorCode::AssertPuzzleAnnouncementFailed
            );
        } else {
            result?;
            let new_vc = new_vc.expect("missing vc");

            if test_syncing {
                let parsed = parse_vc_child(ctx, &sim, vc.coin)?.expect("not a vc");
                assert_eq!(parsed, new_vc);
                vc = parsed;
            } else {
                vc = new_vc;
            }
        }
    }

    assert_eq!(vc.info.proof_hash, Some(new_proof_hash));

    // Yoink the coin away from the inner puzzle
    let save_point = sim.clone();

    for correct_did in [false, true] {
        let announcement = vc.activate_backdoor(ctx, provider_inner_puzzle_hash, None)?;
        assert_eq!(announcement, vc.backdoor_announcement());

        let announce = Conditions::new().create_puzzle_announcement(announcement.into());

        let keys = if correct_did {
            let _ = did.update(ctx, &provider_p2, announce)?;
            [provider.sk.clone()]
        } else {
            let _ = other_did.update(ctx, &other_p2, announce)?;
            [other.sk.clone()]
        };

        let result = sim.spend_coins(ctx.take(), &keys);

        if correct_did {
            result?;

            if test_syncing {
                assert_eq!(parse_vc_child(ctx, &sim, vc.coin)?, None);
            }
        } else {
            assert_eq!(
                validation_error(result),
                ErrorCode::AssertPuzzleAnnouncementFailed
            );
        }
    }

    // Verify the end state
    let yoinked_puzzle_hash = SingletonArgs::curry_tree_hash(
        vc.launcher_id(),
        ExigentMetadataLayerArgs::curry_tree_hash_from(
            ().tree_hash(),
            ACS_TRANSFER_PROGRAM_HASH.into(),
            owner.puzzle_hash.into(),
        ),
    );
    let yoinked = Coin::new(
        vc.coin.coin_id(),
        yoinked_puzzle_hash.into(),
        vc.coin.amount,
    );
    let state = sim
        .coin_state(yoinked.coin_id())
        .expect("missing yoinked coin");
    assert_eq!(state.spent_height, None);

    // Rewind to pre-yoink state
    sim = save_point;

    let cleared = vc.revoke(ctx, &owner_p2, Conditions::new())?;
    sim.spend_coins(ctx.take(), std::slice::from_ref(&owner.sk))?;

    if test_syncing {
        assert_eq!(parse_vc_child(ctx, &sim, vc.coin)?, None);
    }

    // Verify the end state
    let cleared_puzzle_hash = SingletonArgs::curry_tree_hash(
        vc.launcher_id(),
        ExigentMetadataLayerArgs::curry_tree_hash_from(
            ().tree_hash(),
            ACS_TRANSFER_PROGRAM_HASH.into(),
            RevocationArgs::new(STANDARD_BRICK_PUZZLE_HASH.into(), owner.puzzle_hash)
                .curry_tree_hash(),
        ),
    );
    assert_eq!(cleared.puzzle_hash, cleared_puzzle_hash.into());
    let state = sim
        .coin_state(cleared.coin_id())
        .expect("missing cleared coin");
    assert_eq!(state.spent_height, None);

    Ok(())
}

#[test]
fn test_launch_vc_with_proofs() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let proof_hash = Bytes32::new([42; 32]);
    let launched = launch_vc_with_proofs(&mut sim, ctx, proof_hash)?;

    assert_eq!(launched.vc.info.proof_hash, Some(proof_hash));
    assert_eq!(
        launched.vc.info.proof_provider,
        launched.did.info.launcher_id
    );
    assert!(sim.coin_state(launched.vc.coin.coin_id()).is_some());
    assert!(sim.coin_state(launched.did.coin.coin_id()).is_some());

    // The VC can be spent again with the standard magic condition
    let vc = launched.vc.transfer(
        ctx,
        &launched.owner_p2(),
        launched.owner.puzzle_hash,
        Conditions::new(),
    )?;
    sim.spend_coins(ctx.take(), &launched.keys()[..1])?;
    assert_eq!(parse_vc_child(ctx, &sim, launched.vc.coin)?, Some(vc));

    Ok(())
}

#[test]
fn test_vc_spend_requires_magic_condition() -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();

    let launched = launch_vc(&mut sim, ctx)?;
    let vc = launched.vc;

    // Without the magic condition, the exigent metadata layer fails, so there's no child.
    let conditions = Conditions::new().create_coin(launched.owner.puzzle_hash, 1, Memos::None);
    assert_eq!(vc.spend_with(ctx, &launched.owner_p2(), conditions)?, None);
    assert_eq!(
        validation_error(submit_unsigned(&mut sim, ctx)),
        ErrorCode::GeneratorRuntimeError
    );

    // With it, the spend works and the child is a VC
    let magic = ctx.alloc(&vc.standard_magic_condition())?;
    let conditions = Conditions::new()
        .create_coin(launched.owner.puzzle_hash, 1, Memos::None)
        .with(Condition::Other(magic));
    let child = vc
        .spend_with(ctx, &launched.owner_p2(), conditions)?
        .expect("not a vc");
    sim.spend_coins(ctx.take(), std::slice::from_ref(&launched.owner.sk))?;
    assert_eq!(child, vc.child(launched.owner.puzzle_hash, None, 1));
    assert_eq!(parse_vc_child(ctx, &sim, vc.coin)?, Some(child));

    Ok(())
}
