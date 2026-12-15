use chia_protocol::{Bytes, Bytes32};
use chia_puzzles::{CREDENTIAL_RESTRICTION_HASH, FLAG_PROOFS_CHECKER_HASH};
use chia_sdk_types::puzzles::{
    CREDENTIAL_STRUCT, CredentialRestrictionArgs, CredentialRestrictionInnerArgs,
    CredentialRestrictionSolution, FlagProofsCheckerArgs,
};
use chia_sha2::Sha256;
use clvm_traits::FromClvm;
use clvm_utils::{CurriedProgram, ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr, serde::node_from_bytes};

use crate::{DriverError, HashedPtr, Layer, Puzzle, SpendContext};

/// The prefix of the puzzle announcement a verifiable credential (VC) makes to authorize the
/// spend of a credential-restricted coin. See [`vc_authorization_message`].
pub const VC_AUTHORIZATION_PREFIX: u8 = 0xca;

/// The prefix of the coin announcements the credential restriction layer makes for each coin it
/// creates. Its inner puzzle can't make coin announcements that start with this prefix.
pub const CR_CREATE_COIN_ANNOUNCEMENT_PREFIX: u8 = 0xcd;

/// The message of the puzzle announcement that a verifiable credential (VC) must make to
/// authorize the spend of the credential-restricted coin with the given coin id.
///
/// It's `sha256(coin_id + 0xca)`.
pub fn vc_authorization_message(coin_id: Bytes32) -> Bytes32 {
    let mut hasher = Sha256::new();
    hasher.update(coin_id);
    hasher.update([VC_AUTHORIZATION_PREFIX]);
    hasher.finalize().into()
}

/// The message of the coin announcement that the credential restriction layer makes for a
/// `CREATE_COIN` of its inner puzzle, given the inner puzzle hash and amount of the new coin.
///
/// It's `0xcd + sha256(inner_puzzle_hash + amount)`, where the amount is encoded as a CLVM atom.
/// The VC authorizing the spend can assert these, to make sure the spend creates the coins it
/// expects.
pub fn cr_create_coin_announcement_message(inner_puzzle_hash: Bytes32, amount: u64) -> Bytes {
    let mut hasher = Sha256::new();
    hasher.update(inner_puzzle_hash);
    hasher.update(clvm_amount_bytes(amount));

    let mut message = vec![CR_CREATE_COIN_ANNOUNCEMENT_PREFIX];
    message.extend_from_slice(&hasher.finalize());
    message.into()
}

fn clvm_amount_bytes(amount: u64) -> Vec<u8> {
    let bytes = amount.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let mut result = bytes[start..].to_vec();

    if result.first().is_some_and(|&b| b & 0x80 != 0) {
        result.insert(0, 0);
    }

    result
}

/// The proofs checker used by chia-blockchain's CR-CATs, which requires the verifiable credential
/// to have each of a set of flags.
///
/// The puzzle is `flag_proofs_checker.clsp`, curried with a list of `(flag . "1")` pairs. They
/// must be sorted by flag in descending byte order, which [`ProofsChecker::new`] does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofsChecker {
    flags: Vec<String>,
}

impl ProofsChecker {
    /// The value each flag is paired with in the proofs.
    pub const FLAG_VALUE: &'static str = "1";

    /// Creates a [`ProofsChecker`] that requires each of the flags.
    pub fn new(mut flags: Vec<String>) -> Self {
        flags.sort_by(|a, b| b.as_bytes().cmp(a.as_bytes()));
        Self { flags }
    }

    /// The required flags, in the order they're curried into the puzzle (descending byte order).
    pub fn flags(&self) -> &[String] {
        &self.flags
    }

    fn args(&self) -> FlagProofsCheckerArgs<Vec<(String, String)>> {
        FlagProofsCheckerArgs::new(
            self.flags
                .iter()
                .map(|flag| (flag.clone(), Self::FLAG_VALUE.to_string()))
                .collect(),
        )
    }

    /// Constructs the proofs checker puzzle.
    pub fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(self.args())
    }

    /// Parses a [`ProofsChecker`] from a puzzle, returning [`None`] if it isn't the flag proofs
    /// checker, its flags aren't sorted, or a flag isn't paired with `"1"`.
    pub fn parse(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != FLAG_PROOFS_CHECKER_HASH.into() {
            return Ok(None);
        }

        let Ok(args) =
            FlagProofsCheckerArgs::<Vec<(String, String)>>::from_clvm(allocator, puzzle.args)
        else {
            return Ok(None);
        };

        if args
            .flags
            .iter()
            .any(|(_, value)| value != Self::FLAG_VALUE)
        {
            return Ok(None);
        }

        let checker = Self::new(args.flags.into_iter().map(|(flag, _)| flag).collect());

        // The puzzle only works if the curried flags are sorted, so don't round trip a different
        // puzzle than the one that was parsed.
        if checker.tree_hash() != puzzle.curried_puzzle_hash {
            return Ok(None);
        }

        Ok(Some(checker))
    }
}

impl ToTreeHash for ProofsChecker {
    fn tree_hash(&self) -> TreeHash {
        use chia_sdk_types::Mod;
        self.args().curry_tree_hash()
    }
}

/// The parameters of a credential restriction layer, other than its inner puzzle.
///
/// A coin with this layer can only be spent with the approval of a verifiable credential (VC)
/// issued by one of the authorized providers, whose proofs pass the proofs checker. This is what
/// makes a CAT a credential-restricted CAT (CR-CAT). See [`CredentialRestrictionLayer`].
///
/// The values are stored as [`HashedPtr`]s, so that this type is [`Copy`] like the rest of
/// [`CatInfo`](crate::CatInfo). They're only valid in the allocator they were created in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRestriction {
    /// The list of DID launcher ids whose VCs can authorize spends.
    pub authorized_providers: HashedPtr,
    /// The proofs checker puzzle, usually a [`ProofsChecker`].
    pub proofs_checker: HashedPtr,
}

impl CredentialRestriction {
    /// Creates a [`CredentialRestriction`] from the allocated authorized providers list and proofs
    /// checker puzzle.
    pub fn new(authorized_providers: HashedPtr, proofs_checker: HashedPtr) -> Self {
        Self {
            authorized_providers,
            proofs_checker,
        }
    }

    /// Allocates a [`CredentialRestriction`] with the authorized providers and a [`ProofsChecker`]
    /// for the flags, like chia-blockchain's CR-CATs.
    pub fn from_flags(
        ctx: &mut SpendContext,
        authorized_providers: &[Bytes32],
        proofs_checker: &ProofsChecker,
    ) -> Result<Self, DriverError> {
        let authorized_providers = ctx.alloc_hashed(&authorized_providers)?;
        let proofs_checker = proofs_checker.construct_puzzle(ctx)?;
        let proofs_checker = HashedPtr::from_ptr(ctx, proofs_checker);
        Ok(Self::new(authorized_providers, proofs_checker))
    }

    /// The DID launcher ids whose VCs can authorize spends.
    pub fn authorized_providers(&self, allocator: &Allocator) -> Result<Vec<Bytes32>, DriverError> {
        Ok(Vec::<Bytes32>::from_clvm(
            allocator,
            self.authorized_providers.ptr(),
        )?)
    }

    /// Parses the proofs checker as a [`ProofsChecker`], returning [`None`] if it's a different
    /// puzzle.
    pub fn flags_proofs_checker(
        &self,
        allocator: &Allocator,
    ) -> Result<Option<ProofsChecker>, DriverError> {
        ProofsChecker::parse(
            allocator,
            Puzzle::parse(allocator, self.proofs_checker.ptr()),
        )
    }

    /// Calculates the puzzle hash of the layer with an inner puzzle with the given hash.
    pub fn puzzle_hash(&self, inner_puzzle_hash: TreeHash) -> TreeHash {
        CredentialRestrictionArgs::curry_tree_hash_with_inner(
            self.authorized_providers.tree_hash(),
            self.proofs_checker.tree_hash(),
            inner_puzzle_hash,
        )
    }

    /// Constructs the full puzzle of the layer around the inner puzzle.
    pub fn construct_puzzle(
        &self,
        ctx: &mut SpendContext,
        inner_puzzle: NodePtr,
    ) -> Result<NodePtr, DriverError> {
        let credential_struct = node_from_bytes(ctx, &CREDENTIAL_STRUCT)?;

        let first_curry = ctx.curry(CredentialRestrictionArgs::new(
            credential_struct,
            self.authorized_providers.ptr(),
            self.proofs_checker.ptr(),
        ))?;

        let self_hash = ctx.tree_hash(first_curry);

        ctx.alloc(&CurriedProgram {
            program: first_curry,
            args: CredentialRestrictionInnerArgs::new(self_hash.into(), inner_puzzle),
        })
    }

    /// The solution of the layer for spending `coin_id` before a verifiable credential (VC) has
    /// authorized it. The spend can't be pushed until an authorization is added with
    /// [`CredentialRestrictionLayer::authorize_solution`].
    ///
    /// This is how chia-blockchain makes the spends of offered CR-CATs, which the taker
    /// authorizes with its own VC. Like chia-blockchain, the VC's inner puzzle hash is left
    /// empty, but the rest of the solution is filled in so that the puzzle can still be run (to
    /// calculate the coins it creates, for example): if the proofs checker is a
    /// [`ProofsChecker`], the proofs are its flags, and the provider is the first authorized
    /// provider. Otherwise, the VC fields are all empty.
    pub fn unauthorized_solution<I>(
        &self,
        ctx: &mut SpendContext,
        coin_id: Bytes32,
        inner_solution: I,
    ) -> Result<CredentialRestrictionSolution<NodePtr, NodePtr, I>, DriverError> {
        let mut solution = CredentialRestrictionSolution {
            proof_of_inclusions: NodePtr::NIL,
            proof_checker_solution: NodePtr::NIL,
            provider_id: None,
            vc_launcher_id: None,
            vc_inner_puzzle_hash: None,
            my_coin_id: Some(coin_id),
            inner_solution,
        };

        if let Some(checker) = self.flags_proofs_checker(ctx)?
            && let Some(&provider_id) = self.authorized_providers(ctx)?.first()
        {
            solution.proof_of_inclusions = ctx.alloc(&checker.args().flags)?;
            solution.provider_id = Some(provider_id);
        }

        Ok(solution)
    }
}

/// The values that identify the verifiable credential (VC) authorizing the spend of a
/// credential-restricted coin, and reveal its proofs.
///
/// These are the fields of [`CredentialRestrictionSolution`] other than the coin id and inner
/// solution. The VC must also be spent in the same bundle, making a puzzle announcement of
/// [`vc_authorization_message`] for each coin it authorizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcAuthorization {
    /// A partially revealed tree of the VC's proofs, whose tree hash is its proof hash. It
    /// must reveal the key/value pairs required by the proofs checker.
    pub proof_of_inclusions: NodePtr,
    /// The solution passed to the proofs checker. [`ProofsChecker`] ignores it.
    pub proof_checker_solution: NodePtr,
    /// The DID launcher id of the VC's proof provider.
    pub provider_id: Bytes32,
    /// The launcher id of the VC.
    pub vc_launcher_id: Bytes32,
    /// The inner puzzle hash of the VC, below its exigent metadata layer.
    pub vc_inner_puzzle_hash: Bytes32,
}

impl VcAuthorization {
    /// Creates a [`VcAuthorization`].
    pub fn new(
        proof_of_inclusions: NodePtr,
        proof_checker_solution: NodePtr,
        provider_id: Bytes32,
        vc_launcher_id: Bytes32,
        vc_inner_puzzle_hash: Bytes32,
    ) -> Self {
        Self {
            proof_of_inclusions,
            proof_checker_solution,
            provider_id,
            vc_launcher_id,
            vc_inner_puzzle_hash,
        }
    }

    /// The solution of the credential restriction layer for spending `coin_id` with this
    /// authorization.
    pub fn solution<I>(
        &self,
        coin_id: Bytes32,
        inner_solution: I,
    ) -> CredentialRestrictionSolution<NodePtr, NodePtr, I> {
        CredentialRestrictionSolution {
            proof_of_inclusions: self.proof_of_inclusions,
            proof_checker_solution: self.proof_checker_solution,
            provider_id: Some(self.provider_id),
            vc_launcher_id: Some(self.vc_launcher_id),
            vc_inner_puzzle_hash: Some(self.vc_inner_puzzle_hash),
            my_coin_id: Some(coin_id),
            inner_solution,
        }
    }
}

/// The credential restriction [`Layer`], which only allows a coin to be spent with the approval of
/// a verifiable credential (VC). See [`CredentialRestriction`].
///
/// The `CREATE_COIN` conditions output by the inner puzzle are wrapped in the same layer, and
/// the layer makes a coin announcement for each of them (see
/// [`cr_create_coin_announcement_message`]). A CAT with this layer between the CAT layer and the
/// p2 puzzle is a credential-restricted CAT (CR-CAT), and is represented by
/// [`CatInfo::credential_restriction`](crate::CatInfo::credential_restriction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRestrictionLayer<I> {
    /// The authorized providers and proofs checker.
    pub restriction: CredentialRestriction,
    /// The inner puzzle layer, commonly used for determining ownership.
    pub inner_puzzle: I,
}

impl<I> CredentialRestrictionLayer<I> {
    /// Creates a [`CredentialRestrictionLayer`] around the inner puzzle.
    pub fn new(restriction: CredentialRestriction, inner_puzzle: I) -> Self {
        Self {
            restriction,
            inner_puzzle,
        }
    }
}

impl CredentialRestrictionLayer<Puzzle> {
    /// Replaces the VC fields of an existing credential restriction layer solution with the
    /// authorization, leaving the coin id and inner solution unchanged.
    ///
    /// This completes a spend made without an authorization (see
    /// [`CredentialRestriction::unauthorized_solution`]), for example a CR-CAT spend in an offer.
    pub fn authorize_solution(
        ctx: &mut SpendContext,
        solution: NodePtr,
        authorization: VcAuthorization,
    ) -> Result<NodePtr, DriverError> {
        let solution =
            CredentialRestrictionSolution::<NodePtr, NodePtr, NodePtr>::from_clvm(ctx, solution)?;

        let coin_id = solution
            .my_coin_id
            .ok_or(DriverError::MissingCredentialRestrictionCoinId)?;

        ctx.alloc(&authorization.solution(coin_id, solution.inner_solution))
    }
}

impl<I> Layer for CredentialRestrictionLayer<I>
where
    I: Layer,
{
    type Solution = CredentialRestrictionSolution<NodePtr, NodePtr, I::Solution>;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(outer) = puzzle.as_curried() else {
            return Ok(None);
        };

        let first_curry =
            CurriedProgram::<NodePtr, NodePtr>::from_clvm(allocator, puzzle.ptr())?.program;

        let Some(first) = Puzzle::parse(allocator, first_curry).as_curried() else {
            return Ok(None);
        };

        if first.mod_hash != CREDENTIAL_RESTRICTION_HASH.into() {
            return Ok(None);
        }

        let args = CredentialRestrictionArgs::<NodePtr, NodePtr, NodePtr>::from_clvm(
            allocator, first.args,
        )?;

        let credential_struct = HashedPtr::from_ptr(allocator, args.credential_struct);

        if credential_struct.tree_hash() != chia_sdk_types::puzzles::CREDENTIAL_STRUCT_HASH {
            return Err(DriverError::InvalidModHash);
        }

        let inner_args =
            CredentialRestrictionInnerArgs::<NodePtr>::from_clvm(allocator, outer.args)?;

        if inner_args.self_hash != first.curried_puzzle_hash.into() {
            return Err(DriverError::InvalidModHash);
        }

        let Some(inner_puzzle) =
            I::parse_puzzle(allocator, Puzzle::parse(allocator, inner_args.inner_puzzle))?
        else {
            return Ok(None);
        };

        Ok(Some(Self {
            restriction: CredentialRestriction::new(
                HashedPtr::from_ptr(allocator, args.authorized_providers),
                HashedPtr::from_ptr(allocator, args.proofs_checker),
            ),
            inner_puzzle,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        let solution = CredentialRestrictionSolution::<NodePtr, NodePtr, NodePtr>::from_clvm(
            allocator, solution,
        )?;

        Ok(CredentialRestrictionSolution {
            proof_of_inclusions: solution.proof_of_inclusions,
            proof_checker_solution: solution.proof_checker_solution,
            provider_id: solution.provider_id,
            vc_launcher_id: solution.vc_launcher_id,
            vc_inner_puzzle_hash: solution.vc_inner_puzzle_hash,
            my_coin_id: solution.my_coin_id,
            inner_solution: I::parse_solution(allocator, solution.inner_solution)?,
        })
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let inner_puzzle = self.inner_puzzle.construct_puzzle(ctx)?;
        self.restriction.construct_puzzle(ctx, inner_puzzle)
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        let inner_solution = self
            .inner_puzzle
            .construct_solution(ctx, solution.inner_solution)?;

        ctx.alloc(&CredentialRestrictionSolution {
            proof_of_inclusions: solution.proof_of_inclusions,
            proof_checker_solution: solution.proof_checker_solution,
            provider_id: solution.provider_id,
            vc_launcher_id: solution.vc_launcher_id,
            vc_inner_puzzle_hash: solution.vc_inner_puzzle_hash,
            my_coin_id: solution.my_coin_id,
            inner_solution,
        })
    }
}

impl<I> ToTreeHash for CredentialRestrictionLayer<I>
where
    I: ToTreeHash,
{
    fn tree_hash(&self) -> TreeHash {
        self.restriction.puzzle_hash(self.inner_puzzle.tree_hash())
    }
}

#[cfg(test)]
mod tests {
    use chia_sdk_types::{Mod, puzzles::CREDENTIAL_STRUCT_HASH, run_puzzle};
    use clvm_traits::clvm_quote;
    use hex_literal::hex;
    use rstest::rstest;

    use super::*;

    fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.is_empty() {
            return vec![vec![]];
        }

        let mut result = Vec::new();

        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let item = rest.remove(i);

            for mut permutation in permutations(&rest) {
                permutation.insert(0, item.clone());
                result.push(permutation);
            }
        }

        result
    }

    fn flags(flags: &[&str]) -> Vec<String> {
        flags.iter().map(ToString::to_string).collect()
    }

    /// The vectors in these tests were generated with chia-blockchain's
    /// `chia.wallet.vc_wallet.cr_cat_drivers`.
    #[test]
    fn test_proofs_checker_matches_reference() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let checker = ProofsChecker::new(flags(&["foo", "bar", "zap"]));
        assert_eq!(checker.flags(), ["zap", "foo", "bar"]);

        let puzzle = checker.construct_puzzle(&mut ctx)?;
        assert_eq!(
            ctx.tree_hash(puzzle),
            TreeHash::new(hex!(
                "8bb0c3d028b58d842c1ea9fbb50ee8c3410853e9a20234efbbca6898117abba4"
            ))
        );
        assert_eq!(ctx.tree_hash(puzzle), checker.tree_hash());

        let empty = ProofsChecker::new(vec![]);
        assert_eq!(
            empty.tree_hash(),
            TreeHash::new(hex!(
                "0188fe7dce27bc53bda4a46e0a006cec5d51ae048817a0203da600a3aea1864a"
            ))
        );

        // Flags are sorted in descending byte order, like the reference wallet
        assert_eq!(
            ProofsChecker::new(flags(&["ab", "b", "a", ""])).flags(),
            ["b", "ab", "a", ""]
        );
        assert_eq!(
            ProofsChecker::new(flags(&["a", "b"])),
            ProofsChecker::new(flags(&["b", "a"]))
        );

        Ok(())
    }

    #[test]
    fn test_credential_restriction_matches_reference() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let checker = ProofsChecker::new(flags(&["foo", "bar", "zap"]));
        let restriction = CredentialRestriction::from_flags(
            &mut ctx,
            &[Bytes32::new([1; 32]), Bytes32::new([2; 32])],
            &checker,
        )?;

        let expected = TreeHash::new(hex!(
            "4d794cab1af53a65f4f652058e20eb91f98eb56e4d8a3b01a2316f429b755fa5"
        ));
        assert_eq!(
            restriction.puzzle_hash(Bytes32::new([3; 32]).into()),
            expected
        );

        let inner = ctx.alloc(&Bytes32::new([3; 32]))?;
        let inner_hash = ctx.tree_hash(inner);
        let puzzle = restriction.construct_puzzle(&mut ctx, inner)?;
        assert_eq!(ctx.tree_hash(puzzle), restriction.puzzle_hash(inner_hash));

        Ok(())
    }

    /// Ported from `test_proofs_checker` in chia-blockchain's `test_vc_lifecycle.py`, which
    /// checks that every permutation of the flags passes the proofs checker.
    #[rstest]
    fn test_proofs_checker(#[values(1, 2, 3, 4, 5)] num_proofs: usize) -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let all_flags: Vec<String> = (0..num_proofs).map(|i| i.to_string()).collect();
        let checker = ProofsChecker::new(all_flags.clone());
        let puzzle = checker.construct_puzzle(&mut ctx)?;

        let mut passes = |proofs: Vec<(String, String)>| -> anyhow::Result<bool> {
            let solution = ctx.alloc(&(proofs, (NodePtr::NIL, ())))?;
            // The checker either returns nil or raises when the proofs don't pass
            Ok(run_puzzle(&mut ctx, puzzle, solution).is_ok_and(|output| output != NodePtr::NIL))
        };

        for proof_list in permutations(&all_flags) {
            let proofs = proof_list
                .into_iter()
                .map(|flag| (flag, "1".to_string()))
                .collect();
            assert!(passes(proofs)?);
        }

        // Missing a flag, or having the wrong value, fails the check
        let missing = all_flags[1..]
            .iter()
            .map(|flag| (flag.clone(), "1".to_string()))
            .collect();
        assert!(!passes(missing)?);

        let wrong_value = all_flags
            .iter()
            .map(|flag| (flag.clone(), "0".to_string()))
            .collect();
        assert!(!passes(wrong_value)?);

        Ok(())
    }

    /// Ported from `test_proofs_checker_and_pending_approval_match_failures` in chia-blockchain's
    /// `test_cr_cat_drivers_edge_cases.py`.
    #[test]
    fn test_proofs_checker_parse() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        // The anyone-can-spend puzzle isn't a proofs checker
        let acs = ctx.alloc(&1)?;
        assert_eq!(ProofsChecker::parse(&ctx, Puzzle::parse(&ctx, acs))?, None);

        let checker = ProofsChecker::new(flags(&["flag"]));
        let puzzle = checker.construct_puzzle(&mut ctx)?;
        assert_eq!(
            ProofsChecker::parse(&ctx, Puzzle::parse(&ctx, puzzle))?,
            Some(checker)
        );

        // Unsorted flags can't be checked, so they aren't parsed as a proofs checker
        let unsorted = ctx.curry(FlagProofsCheckerArgs::new(vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "1".to_string()),
        ]))?;
        assert_eq!(
            ProofsChecker::parse(&ctx, Puzzle::parse(&ctx, unsorted))?,
            None
        );

        // Neither are flags that aren't paired with "1"
        let wrong_value = ctx.curry(FlagProofsCheckerArgs::new(vec![(
            "a".to_string(),
            "2".to_string(),
        )]))?;
        assert_eq!(
            ProofsChecker::parse(&ctx, Puzzle::parse(&ctx, wrong_value))?,
            None
        );

        Ok(())
    }

    /// Ported from `test_cat_outer_puzzle` in chia-blockchain's `test_cr_outer_puzzle.py`, which
    /// nests a credential restriction layer in another and round trips it.
    #[test]
    fn test_nested_credential_restriction_layers() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let restriction = CredentialRestriction::from_flags(
            &mut ctx,
            &[Bytes32::default(), Bytes32::default()],
            &ProofsChecker::new(vec![]),
        )?;

        let acs = ctx.alloc(&1)?;
        let acs_hash = ctx.tree_hash(acs);
        let layer = CredentialRestrictionLayer::new(
            restriction,
            CredentialRestrictionLayer::new(restriction, acs),
        );

        let puzzle = layer.construct_puzzle(&mut ctx)?;
        assert_eq!(
            ctx.tree_hash(puzzle),
            TreeHash::new(hex!(
                "c75c2780fb6cce242c1d497da2c017fa2256625a536283308e06387c4a168e5a"
            ))
        );
        assert_eq!(
            ctx.tree_hash(puzzle),
            restriction.puzzle_hash(restriction.puzzle_hash(acs_hash))
        );

        let parsed =
            CredentialRestrictionLayer::<CredentialRestrictionLayer<NodePtr>>::parse_puzzle(
                &ctx,
                Puzzle::parse(&ctx, puzzle),
            )?
            .expect("the puzzle is a credential restriction layer");
        assert_eq!(parsed.restriction, restriction);
        assert_eq!(parsed.inner_puzzle.restriction, restriction);
        assert_eq!(ctx.tree_hash(parsed.inner_puzzle.inner_puzzle), acs_hash);
        assert_eq!(
            parsed.restriction.authorized_providers(&ctx)?,
            vec![Bytes32::default(), Bytes32::default()]
        );
        assert_eq!(
            parsed.restriction.flags_proofs_checker(&ctx)?,
            Some(ProofsChecker::new(vec![]))
        );

        // The solution round trips, including the inner layer's solution
        let inner_solution = ctx.alloc(&[clvm_quote!(())])?;
        let authorization = VcAuthorization::new(
            NodePtr::NIL,
            NodePtr::NIL,
            Bytes32::new([1; 32]),
            Bytes32::new([2; 32]),
            Bytes32::new([3; 32]),
        );
        let coin_id = Bytes32::new([4; 32]);
        let solution = layer.construct_solution(
            &mut ctx,
            authorization.solution(coin_id, authorization.solution(coin_id, inner_solution)),
        )?;
        let parsed_solution =
            CredentialRestrictionLayer::<CredentialRestrictionLayer<NodePtr>>::parse_solution(
                &ctx, solution,
            )?;
        assert_eq!(
            parsed_solution.inner_solution.inner_solution,
            inner_solution
        );
        assert_eq!(parsed_solution.my_coin_id, Some(coin_id));
        assert_eq!(parsed_solution.provider_id, Some(Bytes32::new([1; 32])));

        Ok(())
    }

    /// Ported from `test_credential_restriction_match_failures` in chia-blockchain's
    /// `test_cr_cat_drivers_edge_cases.py`.
    ///
    /// chia-blockchain doesn't match a credential restriction layer whose proofs checker isn't the
    /// flag proofs checker. The SDK does, since the layer works with any proofs checker, but
    /// [`CredentialRestriction::flags_proofs_checker`] returns [`None`] for it.
    #[test]
    fn test_unknown_proofs_checker() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let authorized_providers = ctx.alloc_hashed(&[Bytes32::default()])?;
        let bad_checker = ctx.alloc_hashed(&"bad checker")?;
        let restriction = CredentialRestriction::new(authorized_providers, bad_checker);

        let acs = ctx.alloc(&1)?;
        let puzzle = restriction.construct_puzzle(&mut ctx, acs)?;

        let parsed =
            CredentialRestrictionLayer::<NodePtr>::parse_puzzle(&ctx, Puzzle::parse(&ctx, puzzle))?
                .expect("the puzzle is a credential restriction layer");
        assert_eq!(parsed.restriction, restriction);
        assert_eq!(parsed.restriction.flags_proofs_checker(&ctx)?, None);

        // A solution with the wrong number of arguments doesn't parse
        let bad_solution = ctx.alloc(&[1, 2, 3])?;
        assert!(CredentialRestrictionLayer::<NodePtr>::parse_solution(&ctx, bad_solution).is_err());

        Ok(())
    }

    #[test]
    fn test_credential_restriction_args_hash() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let credential_struct = node_from_bytes(&mut ctx, &CREDENTIAL_STRUCT)?;
        assert_eq!(ctx.tree_hash(credential_struct), CREDENTIAL_STRUCT_HASH);

        let providers = ctx.alloc(&[Bytes32::new([7; 32])])?;
        let checker = ProofsChecker::new(flags(&["x"])).construct_puzzle(&mut ctx)?;
        let first = ctx.curry(CredentialRestrictionArgs::new(
            credential_struct,
            providers,
            checker,
        ))?;
        let expected = CredentialRestrictionArgs::new(
            CREDENTIAL_STRUCT_HASH,
            ctx.tree_hash(providers),
            ctx.tree_hash(checker),
        )
        .curry_tree_hash();
        assert_eq!(ctx.tree_hash(first), expected);

        Ok(())
    }

    #[test]
    fn test_vc_announcement_messages() {
        // The amount is encoded as a CLVM atom, so leading zeros are trimmed and a sign byte is
        // added when needed
        assert_eq!(clvm_amount_bytes(0), Vec::<u8>::new());
        assert_eq!(clvm_amount_bytes(1), vec![1]);
        assert_eq!(clvm_amount_bytes(0x80), vec![0, 0x80]);
        assert_eq!(clvm_amount_bytes(0x1234), vec![0x12, 0x34]);
        assert_eq!(
            clvm_amount_bytes(u64::MAX),
            vec![0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
        );

        // Generated with chia-blockchain's `b"\xcd" + std_hash(puzzle_hash + int_to_bytes(amount))`
        for (amount, expected) in [
            (
                1,
                hex!("cd1fd4247443c9440cb3c48c28851937196bc156032d70a96c98e127ecb347e45f"),
            ),
            (
                0x80,
                hex!("cd72d13751eec2e376559441e191ba7040de53c0b08b374467ec3faffacc9f5990"),
            ),
            (
                1000,
                hex!("cdd457e78ce166c32b6b737ed99682cda73cab1c84ca82cf7f39cc81ad0285a852"),
            ),
        ] {
            assert_eq!(
                cr_create_coin_announcement_message(Bytes32::default(), amount).as_ref(),
                expected
            );
        }

        // chia-blockchain's `CRCAT.expected_announcement`
        assert_eq!(
            vc_authorization_message(Bytes32::default()),
            Bytes32::new(hex!(
                "26ee473a092d77c7b3b2cb7b4d30fe5c6824c8136d0d2990851e3a7eb1673737"
            ))
        );
    }
}
