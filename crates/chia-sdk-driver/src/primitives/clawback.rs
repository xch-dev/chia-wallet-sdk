// The `#[streamable]` macro generates an undocumented `new` constructor, and lint levels
// for it can only be set at the module level.
#![allow(missing_docs)]

use std::collections::HashSet;

use crate::{
    CostBudget, DriverError, Layer, P2OneOfManyLayer, PUZZLE_HASH_COST, Puzzle, Spend,
    SpendContext, SpendWithConditions,
};
use chia_protocol::{Bytes, Bytes32, Coin};
use chia_puzzles::AUGMENTED_CONDITION_HASH;
use chia_sdk_types::{
    Condition, Conditions, MerkleTree,
    conditions::Remark,
    puzzles::{
        AugmentedConditionArgs, AugmentedConditionSolution, P2_CURRIED_PUZZLE_HASH, P2CurriedArgs,
        P2CurriedSolution, P2OneOfManySolution,
    },
};
use chia_streamable_macro::streamable;
use chia_traits::Streamable;
use clvm_traits::ToClvm;
use clvm_traits::clvm_list;
use clvm_utils::{CurriedProgram, ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

/// The length of a serialized [`VersionedBlob`] with a [`Clawback`] in it: the version, the length of the payload, and
/// the timelock and two puzzle hashes.
const CLAWBACK_BLOB_LEN: usize = 2 + 4 + 8 + 32 + 32;

/// A versioned, serialized payload, used to embed [`Clawback`] info in a `REMARK` condition.
#[streamable]
pub struct VersionedBlob {
    /// The version of the payload format.
    version: u16,
    /// The serialized payload.
    blob: Bytes,
}

/// The original (v1) clawback, which is compatible with the Chia reference wallet.
///
/// A clawback coin's puzzle is a [`P2OneOfManyLayer`] with two paths:
/// - The receiver path wraps the receiver's puzzle with an `ASSERT_SECONDS_RELATIVE` condition
///   for the [`timelock`](Self::timelock), so the receiver can only claim it after the timelock.
/// - The sender path is a [`P2CurriedArgs`] puzzle for the sender's puzzle hash, which lets the
///   sender claw it back at any time.
///
/// The coin is created with an accompanying `REMARK` condition (see
/// [`Clawback::get_remark_condition`]) so that it can be discovered with
/// [`Clawback::parse_children`]. For the newer version, which uses an absolute expiration time and
/// is discovered through memos, see [`ClawbackV2`](crate::ClawbackV2).
///
/// # Example
///
/// Send a coin with a clawback, parse it from the parent spend, and claim it as the receiver:
///
/// ```
/// use chia_protocol::Coin;
/// use chia_puzzle_types::Memos;
/// use chia_sdk_driver::{Clawback, Puzzle, SpendContext, StandardLayer};
/// use chia_sdk_test::Simulator;
/// use chia_sdk_types::Conditions;
/// use clvm_utils::ToTreeHash;
///
/// let mut sim = Simulator::new();
/// let ctx = &mut SpendContext::new();
///
/// let alice = sim.bls(1);
/// let bob = sim.bls(0);
///
/// let clawback = Clawback {
///     timelock: 100,
///     sender_puzzle_hash: alice.puzzle_hash,
///     receiver_puzzle_hash: bob.puzzle_hash,
/// };
/// let clawback_puzzle_hash = clawback.tree_hash().into();
///
/// // Alice creates the clawback coin, along with the remark used to discover it.
/// let remark = clawback.get_remark_condition(ctx)?;
/// StandardLayer::new(alice.pk).spend(
///     ctx,
///     alice.coin,
///     Conditions::new()
///         .create_coin(clawback_puzzle_hash, 1, Memos::None)
///         .with(remark),
/// )?;
/// sim.spend_coins(ctx.take(), &[alice.sk])?;
///
/// // Bob finds the clawback by parsing Alice's spend.
/// let parent_spend = sim.coin_spend(alice.coin.coin_id()).unwrap();
/// let parent_puzzle = ctx.alloc(&parent_spend.puzzle_reveal)?;
/// let parent_puzzle = Puzzle::parse(ctx, parent_puzzle);
/// let parent_solution = ctx.alloc(&parent_spend.solution)?;
/// let parsed = Clawback::parse_child(ctx, parent_puzzle, parent_solution, clawback_puzzle_hash)?
///     .expect("the clawback should be found");
/// assert_eq!(parsed, clawback);
///
/// // Once the timelock has passed, Bob can claim the coin.
/// sim.pass_time(100);
/// sim.create_block();
/// let clawback_coin = Coin::new(alice.coin.coin_id(), clawback_puzzle_hash, 1);
/// parsed.claim_coin_spend(ctx, clawback_coin, &StandardLayer::new(bob.pk), Conditions::new())?;
/// sim.spend_coins(ctx.take(), &[bob.sk])?;
///
/// let bob_coin = Coin::new(clawback_coin.coin_id(), bob.puzzle_hash, 1);
/// assert!(sim.coin_state(bob_coin.coin_id()).is_some());
/// # Ok::<(), anyhow::Error>(())
/// ```
#[streamable]
#[derive(Copy)]
pub struct Clawback {
    /// The number of seconds until this clawback can be claimed by the recipient.
    pub timelock: u64,
    /// The original sender of the coin, who can claw it back until claimed.
    pub sender_puzzle_hash: Bytes32,
    /// The intended recipient who can claim after the timelock period is up.
    pub receiver_puzzle_hash: Bytes32,
}

impl Clawback {
    /// Parses the [`Clawback`] coins created by a parent coin spend.
    ///
    /// This runs the parent puzzle and looks for `REMARK` conditions with clawback info (see
    /// [`Clawback::get_remark_condition`]). A clawback is only returned if the spend also creates a
    /// coin with its puzzle hash. Malformed remarks are skipped. This never returns [`None`], but it
    /// returns an error if the parent spend fails to run.
    pub fn parse_children(
        allocator: &mut Allocator,
        parent_puzzle: Puzzle, // this could be any puzzle type
        parent_solution: NodePtr,
    ) -> Result<Option<Vec<Self>>, DriverError>
    where
        Self: Sized,
    {
        let mut budget = CostBudget::for_runs(1);
        let conditions = budget.run_conditions(allocator, parent_puzzle.ptr(), parent_solution)?;
        let mut outputs = Vec::<Clawback>::new();
        let mut metadatas = Vec::<Clawback>::new();
        let mut puzhashes = HashSet::<[u8; 32]>::new();
        for condition in conditions {
            match condition {
                Condition::CreateCoin(cc) => {
                    puzhashes.insert(cc.puzzle_hash.into());
                }
                Condition::Remark(rm) => match allocator.sexp(rm.rest) {
                    clvmr::SExp::Atom => {}
                    clvmr::SExp::Pair(first, rest) => {
                        match allocator.sexp(first) {
                            clvmr::SExp::Atom => {
                                let Some(atom) = allocator.small_number(first) else {
                                    continue;
                                };
                                if atom != 2 {
                                    continue;
                                } // magic number for Clawback in REMARK
                            }
                            clvmr::SExp::Pair(_, _) => continue,
                        }
                        // we have seen the magic number
                        // try to deserialise blob
                        match allocator.sexp(rest) {
                            clvmr::SExp::Atom => {}
                            clvmr::SExp::Pair(r_first, _r_rest) => match allocator.sexp(r_first) {
                                clvmr::SExp::Atom => {
                                    // Anyone can emit a REMARK, so skip it if it can't be deserialized
                                    // rather than failing to parse the rest of the children.
                                    // The length is checked first since the blob is copied, and many remarks
                                    // can share a large atom.
                                    if allocator.atom_len(r_first) != CLAWBACK_BLOB_LEN {
                                        continue;
                                    }
                                    let rest_atom = &allocator.atom(r_first);
                                    let Ok(blob) = VersionedBlob::from_bytes_unchecked(rest_atom)
                                    else {
                                        continue;
                                    };
                                    let Ok(clawback) =
                                        Clawback::from_bytes_unchecked(blob.blob.as_ref())
                                    else {
                                        continue;
                                    };
                                    // Its puzzle hash is calculated below.
                                    budget.charge(PUZZLE_HASH_COST)?;
                                    metadatas.push(clawback);
                                }
                                clvmr::SExp::Pair(_, _) => {}
                            },
                        }
                    }
                },
                _ => {}
            }
        }
        for &clawback in &metadatas {
            if puzhashes.contains(&clawback.tree_hash().to_bytes()) {
                outputs.push(clawback);
            }
        }
        Ok(Some(outputs))
    }

    /// Parses the [`Clawback`] with the given puzzle hash from a parent coin spend.
    ///
    /// Returns [`None`] if there is no such clawback. See [`Clawback::parse_children`].
    pub fn parse_child(
        allocator: &mut Allocator,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
        expected_puzzle_hash: Bytes32,
    ) -> Result<Option<Self>, DriverError> {
        let Some(children) = Self::parse_children(allocator, parent_puzzle, parent_solution)?
        else {
            return Ok(None);
        };

        Ok(children
            .into_iter()
            .find(|clawback| clawback.tree_hash() == expected_puzzle_hash.into()))
    }

    /// Calculates the puzzle hash of the receiver path, which wraps the receiver's puzzle hash
    /// with an `ASSERT_SECONDS_RELATIVE` condition for the timelock.
    pub fn receiver_path_puzzle_hash(&self) -> TreeHash {
        CurriedProgram {
            program: TreeHash::new(AUGMENTED_CONDITION_HASH),
            args: AugmentedConditionArgs::new(
                Condition::<TreeHash>::assert_seconds_relative(self.timelock),
                TreeHash::from(self.receiver_puzzle_hash),
            ),
        }
        .tree_hash()
    }

    /// Constructs the receiver path puzzle around `inner_puzzle`, which must be the puzzle
    /// whose hash is [`receiver_puzzle_hash`](Self::receiver_puzzle_hash).
    pub fn receiver_path_puzzle(
        &self,
        ctx: &mut SpendContext,
        inner_puzzle: NodePtr,
    ) -> Result<NodePtr, DriverError> {
        ctx.curry(AugmentedConditionArgs::new(
            Condition::<NodePtr>::assert_seconds_relative(self.timelock),
            inner_puzzle,
        ))
    }

    /// Calculates the puzzle hash of the sender path, a [`P2CurriedArgs`] puzzle for the sender's puzzle hash.
    pub fn sender_path_puzzle_hash(&self) -> TreeHash {
        CurriedProgram {
            program: P2_CURRIED_PUZZLE_HASH,
            args: P2CurriedArgs::new(self.sender_puzzle_hash),
        }
        .tree_hash()
    }

    /// Constructs the sender path puzzle.
    pub fn sender_path_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(P2CurriedArgs::new(self.sender_puzzle_hash))
    }

    /// Builds the [`MerkleTree`] of the receiver and sender path puzzle hashes.
    pub fn merkle_tree(&self) -> MerkleTree {
        MerkleTree::new(&[
            self.receiver_path_puzzle_hash().into(),
            self.sender_path_puzzle_hash().into(),
        ])
    }

    /// An alias of [`Clawback::to_layer`], to make handling between V1 and V2 more consistent.
    pub fn into_1_of_n(&self) -> P2OneOfManyLayer {
        self.to_layer()
    }

    /// Returns the [`P2OneOfManyLayer`] for the clawback's merkle root, which is the clawback puzzle.
    pub fn to_layer(&self) -> P2OneOfManyLayer {
        P2OneOfManyLayer::new(self.merkle_tree().root())
    }

    /// Returns the `REMARK` condition that makes this clawback discoverable.
    ///
    /// It should be output alongside the `CREATE_COIN` that creates the clawback coin. The remark
    /// contains the magic number 2 followed by the serialized clawback in a version 1 [`VersionedBlob`].
    pub fn get_remark_condition(
        &self,
        allocator: &mut Allocator,
    ) -> Result<Remark<NodePtr>, DriverError> {
        let vb = VersionedBlob {
            version: 1,
            blob: self
                .to_bytes()
                .map_err(|_| DriverError::InvalidMemo)?
                .into(),
        };
        // 2 is the magic number for clawback
        let node_ptr = clvm_list!(
            2,
            Bytes::new(vb.to_bytes().map_err(|_| DriverError::InvalidMemo)?)
        )
        .to_clvm(allocator)?;

        Ok(Remark::new(node_ptr))
    }

    /// Wraps a spend of the receiver's puzzle in the receiver path of the clawback.
    ///
    /// The coin can't be spent this way until the timelock has passed.
    pub fn receiver_spend(
        &self,
        ctx: &mut SpendContext,
        spend: Spend,
    ) -> Result<Spend, DriverError> {
        let merkle_tree = self.merkle_tree();

        let puzzle = self.receiver_path_puzzle(ctx, spend.puzzle)?;
        let solution = ctx.alloc(&AugmentedConditionSolution::new(spend.solution))?;

        let proof = merkle_tree
            .proof(ctx.tree_hash(puzzle).into())
            .ok_or(DriverError::InvalidMerkleProof)?;

        P2OneOfManyLayer::new(merkle_tree.root())
            .construct_spend(ctx, P2OneOfManySolution::new(proof, puzzle, solution))
    }

    /// Wraps a spend of the sender's puzzle in the sender path of the clawback.
    pub fn sender_spend(&self, ctx: &mut SpendContext, spend: Spend) -> Result<Spend, DriverError> {
        let merkle_tree = self.merkle_tree();

        let puzzle = self.sender_path_puzzle(ctx)?;
        let solution = ctx.alloc(&P2CurriedSolution::new(spend.puzzle, spend.solution))?;

        let proof = merkle_tree
            .proof(ctx.tree_hash(puzzle).into())
            .ok_or(DriverError::InvalidMerkleProof)?;

        P2OneOfManyLayer::new(merkle_tree.root())
            .construct_spend(ctx, P2OneOfManySolution::new(proof, puzzle, solution))
    }

    /// Creates a receiver spend that sends the full amount of `coin` to the receiver's puzzle hash
    /// (hinted), along with the extra `conditions`.
    ///
    /// `inner` must be the receiver's puzzle.
    pub fn claim_spend<I>(
        &self,
        ctx: &mut SpendContext,
        coin: Coin,
        inner: &I,
        conditions: Conditions,
    ) -> Result<Spend, DriverError>
    where
        I: SpendWithConditions,
    {
        let hint = ctx.hint(self.receiver_puzzle_hash)?;

        let inner_spend = inner.spend_with_conditions(
            ctx,
            conditions.create_coin(self.receiver_puzzle_hash, coin.amount, hint),
        )?;

        self.receiver_spend(ctx, inner_spend)
    }

    /// Like [`Clawback::claim_spend`], but adds the spend of `coin` to the [`SpendContext`].
    pub fn claim_coin_spend<I>(
        &self,
        ctx: &mut SpendContext,
        coin: Coin,
        inner: &I,
        conditions: Conditions,
    ) -> Result<(), DriverError>
    where
        I: SpendWithConditions,
    {
        let spend = self.claim_spend(ctx, coin, inner, conditions)?;
        ctx.spend(coin, spend)
    }

    /// Creates a sender spend that claws back the full amount of `coin` to the sender's puzzle hash
    /// (hinted), along with the extra `conditions`.
    ///
    /// `inner` must be the sender's puzzle.
    pub fn clawback_spend<I>(
        &self,
        ctx: &mut SpendContext,
        coin: Coin,
        inner: &I,
        conditions: Conditions,
    ) -> Result<Spend, DriverError>
    where
        I: SpendWithConditions,
    {
        let hint = ctx.hint(self.sender_puzzle_hash)?;

        let inner_spend = inner.spend_with_conditions(
            ctx,
            conditions.create_coin(self.sender_puzzle_hash, coin.amount, hint),
        )?;

        self.sender_spend(ctx, inner_spend)
    }

    /// Like [`Clawback::clawback_spend`], but adds the spend of `coin` to the [`SpendContext`].
    pub fn clawback_coin_spend<I>(
        &self,
        ctx: &mut SpendContext,
        coin: Coin,
        inner: &I,
        conditions: Conditions,
    ) -> Result<(), DriverError>
    where
        I: SpendWithConditions,
    {
        let spend = self.clawback_spend(ctx, coin, inner, conditions)?;
        ctx.spend(coin, spend)
    }
}

impl ToTreeHash for Clawback {
    fn tree_hash(&self) -> TreeHash {
        self.to_layer().tree_hash()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        slice,
        time::{Duration, Instant},
    };

    use chia_protocol::{Coin, SpendBundle};
    use chia_puzzle_types::Memos;
    use chia_sdk_test::Simulator;
    use clvm_traits::{ToClvm, clvm_quote};

    use crate::{SpendWithConditions, StandardLayer};

    use super::*;

    #[test]
    #[allow(clippy::similar_names)]
    fn test_clawback_v1_parse_and_claim() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);

        let bob = sim.bls(1);
        let bob_p2 = StandardLayer::new(bob.pk);

        let clawback = Clawback {
            timelock: 1,
            sender_puzzle_hash: alice.puzzle_hash,
            receiver_puzzle_hash: bob.puzzle_hash,
        };
        let clawback_puzzle_hash = clawback.tree_hash().into();
        let coin = alice.coin;
        let conditions = Conditions::new()
            .create_coin(clawback_puzzle_hash, 1, Memos::None)
            .with(clawback.get_remark_condition(ctx)?);
        alice_p2.spend(ctx, coin, conditions)?;

        let cs = ctx.take();

        let clawback_coin = Coin::new(coin.coin_id(), clawback_puzzle_hash, 1);

        sim.spend_coins(cs, &[alice.sk])?;

        let puzzle_reveal = sim
            .puzzle_reveal(coin.coin_id())
            .expect("missing puzzle")
            .to_clvm(ctx)?;

        let solution = sim
            .solution(coin.coin_id())
            .expect("missing solution")
            .to_clvm(ctx)?;

        let puzzle = Puzzle::parse(ctx, puzzle_reveal);

        // check we can recreate Clawback from the spend
        let children = Clawback::parse_children(ctx, puzzle, solution)
            .expect("we should have found the child")
            .expect("we should have found children");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0], clawback);

        let parsed = Clawback::parse_child(ctx, puzzle, solution, clawback_puzzle_hash)?
            .expect("parse_child should find the clawback");
        assert_eq!(parsed, clawback);
        assert!(Clawback::parse_child(ctx, puzzle, solution, Bytes32::default())?.is_none());

        let bob_inner = bob_p2.spend_with_conditions(ctx, Conditions::new().reserve_fee(1))?;
        let receiver_spend = clawback.receiver_spend(ctx, bob_inner)?;
        ctx.spend(clawback_coin, receiver_spend)?;

        // The timelock is relative to the block the clawback coin was created in.
        sim.create_block();
        sim.spend_coins(ctx.take(), &[bob.sk])?;

        Ok(())
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn test_clawback_v1_claim() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);

        let bob = sim.bls(0);
        let bob_p2 = StandardLayer::new(bob.pk);

        let clawback = Clawback {
            timelock: 1,
            sender_puzzle_hash: alice.puzzle_hash,
            receiver_puzzle_hash: bob.puzzle_hash,
        };
        let clawback_puzzle_hash = clawback.tree_hash().into();
        let conditions = Conditions::new()
            .create_coin(clawback_puzzle_hash, 1, Memos::None)
            .with(clawback.get_remark_condition(ctx)?);

        alice_p2.spend(ctx, alice.coin, conditions)?;
        let clawback_coin = Coin::new(alice.coin.coin_id(), clawback_puzzle_hash, 1);

        sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

        clawback.claim_coin_spend(ctx, clawback_coin, &bob_p2, Conditions::new())?;

        // The timelock is relative to the block the clawback coin was created in.
        sim.create_block();
        sim.spend_coins(ctx.take(), &[bob.sk])?;

        assert!(
            sim.coin_state(Coin::new(clawback_coin.coin_id(), bob.puzzle_hash, 1).coin_id())
                .is_some()
        );

        Ok(())
    }

    #[test]
    fn test_clawback_compatible_with_python() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let bytes = hex_literal::hex!(
            "00000001e3b0c44298fc1c149afbf4c8996fb924000000000000000000000000000000014eb7420f8651b09124e1d40cdc49eeddacbaa0c25e6ae5a0a482fac8e3b5259f000001977420dc00ff02ffff01ff02ffff01ff02ffff03ff0bffff01ff02ffff03ffff09ff05ffff1dff0bffff1effff0bff0bffff02ff06ffff04ff02ffff04ff17ff8080808080808080ffff01ff02ff17ff2f80ffff01ff088080ff0180ffff01ff04ffff04ff04ffff04ff05ffff04ffff02ff06ffff04ff02ffff04ff17ff80808080ff80808080ffff02ff17ff2f808080ff0180ffff04ffff01ff32ff02ffff03ffff07ff0580ffff01ff0bffff0102ffff02ff06ffff04ff02ffff04ff09ff80808080ffff02ff06ffff04ff02ffff04ff0dff8080808080ffff01ff0bffff0101ff058080ff0180ff018080ffff04ffff01b0b50b02adba343fff8bf3a94e92ed7df43743aedf0006b81a6c00ae573c0cce7d08216f60886fe84e4078a5209b0e5171ff018080ff80ffff01ffff33ffa0aeb663f32c4cfe1122710bc03cdc086f87e3243c055e8bebba42189cafbaf465ff840098968080ffff01ff02ffc04e00010000004800000000000000644eb7420f8651b09124e1d40cdc49eeddacbaa0c25e6ae5a0a482fac8e3b5259f5abb5d5568b4a7411dd97b3356cfedfac09b5fb35621a7fa29ab9b59dc905fb68080ff8080a8a06f869d849d69f194df0c5e003a302aa360309a8a75eb50867f8f4c90484d8fe6cc63d4d3bc1f4d5ac456e75678ad09209f744a4aea5857e2771f0c351623f90f72418d086862c66d4270d8b04c13814d8279050ff9e9944c8d491377da87"
        );
        let sb = SpendBundle::from_bytes(&bytes)?;
        let puzzle_clvm = sb.coin_spends[0].puzzle_reveal.to_clvm(ctx)?;
        let puz = Puzzle::parse(ctx, puzzle_clvm);
        let sol = sb.coin_spends[0].solution.to_clvm(ctx)?;
        let children = Clawback::parse_children(ctx, puz, sol)
            .expect("we should have found the child")
            .expect("we should have found children");
        assert_eq!(children.len(), 1);
        Ok(())
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn test_clawback_v1_sender_spend() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);

        let clawback = Clawback {
            timelock: u64::MAX,
            sender_puzzle_hash: alice.puzzle_hash,
            receiver_puzzle_hash: Bytes32::default(),
        };
        let clawback_puzzle_hash = clawback.tree_hash().into();

        alice_p2.spend(
            ctx,
            alice.coin,
            Conditions::new().create_coin(clawback_puzzle_hash, 1, Memos::None),
        )?;
        let clawback_coin = Coin::new(alice.coin.coin_id(), clawback_puzzle_hash, 1);

        sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

        let inner = alice_p2.spend_with_conditions(ctx, Conditions::new().reserve_fee(1))?;
        let sender_spend = clawback.sender_spend(ctx, inner)?;
        ctx.spend(clawback_coin, sender_spend)?;

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        Ok(())
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn test_clawback_v1_clawback() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);

        let clawback = Clawback {
            timelock: u64::MAX,
            sender_puzzle_hash: alice.puzzle_hash,
            receiver_puzzle_hash: Bytes32::default(),
        };
        let clawback_puzzle_hash = clawback.tree_hash().into();
        let conditions = Conditions::new()
            .create_coin(clawback_puzzle_hash, 1, Memos::None)
            .with(clawback.get_remark_condition(ctx)?);

        alice_p2.spend(ctx, alice.coin, conditions)?;
        let clawback_coin = Coin::new(alice.coin.coin_id(), clawback_puzzle_hash, 1);

        sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

        clawback.clawback_coin_spend(ctx, clawback_coin, &alice_p2, Conditions::new())?;

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        assert!(
            sim.coin_state(Coin::new(clawback_coin.coin_id(), alice.puzzle_hash, 1).coin_id())
                .is_some()
        );

        Ok(())
    }

    /// Calculating the puzzle hash of each clawback takes much longer than parsing its remark.
    #[test]
    fn test_clawback_parse_limits_remarks() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();

        let clawback = Clawback {
            timelock: 1,
            sender_puzzle_hash: Bytes32::new([1; 32]),
            receiver_puzzle_hash: Bytes32::new([2; 32]),
        };
        let create_coin =
            Conditions::new().create_coin(clawback.tree_hash().into(), 1, Memos::None);
        let create_coin = ctx.alloc(&create_coin)?;
        let remark = clawback.get_remark_condition(ctx)?;
        let remark = ctx.alloc(&remark)?;

        let puzzle = ctx.alloc(&1)?;
        let puzzle = Puzzle::parse(ctx, puzzle);
        let mut parse = |remarks: usize| -> anyhow::Result<Result<_, DriverError>> {
            let mut solution = create_coin;
            for _ in 0..remarks {
                solution = ctx.new_pair(remark, solution)?;
            }
            Ok(Clawback::parse_children(ctx, puzzle, solution))
        };

        assert_eq!(parse(1000)??.unwrap().len(), 1000);
        assert!(matches!(
            parse(250_000)?,
            Err(DriverError::CostBudgetExceeded)
        ));

        Ok(())
    }

    /// Remarks can share a large blob, which isn't copied for each of them.
    #[test]
    fn test_clawback_parse_skips_large_blobs() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();

        let blob = VersionedBlob {
            version: 1,
            blob: vec![1; 4_000_000].into(),
        };
        let blob = Bytes::new(blob.to_bytes()?);
        let remark = ctx.alloc(&clvm_list!(1, 2, blob))?;
        let puzzle = ctx.alloc(&clvm_quote!(vec![remark; 1_000_000]))?;
        let puzzle = Puzzle::parse(ctx, puzzle);

        let start = Instant::now();
        assert_eq!(
            Clawback::parse_children(ctx, puzzle, NodePtr::NIL)?,
            Some(vec![])
        );
        assert!(start.elapsed() < Duration::from_secs(30));

        Ok(())
    }

    #[test]
    fn test_clawback_parse_skips_malformed_remark() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();

        let clawback = Clawback {
            timelock: 1,
            sender_puzzle_hash: Bytes32::new([1; 32]),
            receiver_puzzle_hash: Bytes32::new([2; 32]),
        };

        // Uses the clawback magic number, but the blob can't be deserialized.
        let malformed_remark = ctx.alloc(&clvm_list!(1, 2, Bytes::new(vec![0xff])))?;

        let conditions = Conditions::new()
            .with(Condition::Other(malformed_remark))
            .create_coin(clawback.tree_hash().into(), 1, Memos::None)
            .with(clawback.get_remark_condition(ctx)?);

        // The identity puzzle outputs its solution as conditions.
        let puzzle = ctx.alloc(&1)?;
        let puzzle = Puzzle::parse(ctx, puzzle);
        let solution = ctx.alloc(&conditions)?;

        let children = Clawback::parse_children(ctx, puzzle, solution)?
            .expect("we should have found children");
        assert_eq!(children, vec![clawback]);

        Ok(())
    }
}
