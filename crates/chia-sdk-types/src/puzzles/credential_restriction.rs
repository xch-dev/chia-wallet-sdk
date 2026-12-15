use std::borrow::Cow;

use chia_protocol::Bytes32;
use chia_puzzles::{
    CONDITIONS_W_FEE_ANNOUNCE, CONDITIONS_W_FEE_ANNOUNCE_HASH, CREDENTIAL_RESTRICTION,
    CREDENTIAL_RESTRICTION_HASH, FLAG_PROOFS_CHECKER, FLAG_PROOFS_CHECKER_HASH,
};
use clvm_traits::{FromClvm, ToClvm};
use clvm_utils::{TreeHash, curry_tree_hash, tree_hash_atom};
use hex_literal::hex;

use crate::Mod;

/// The serialized `CREDENTIAL_STRUCT` that is curried into every credential restriction layer.
///
/// It contains the hashes needed to calculate the puzzle hash of a verifiable credential (VC)
/// from its launcher id, proof provider, proof hash, and inner puzzle hash:
///
/// ```text
/// (((SINGLETON_MOD_HASH . SINGLETON_LAUNCHER_HASH) . (EXIGENT_METADATA_LAYER_HASH . EML_TP_COVENANT_ADAPTER_HASH))
///   . (INITIAL_SINGLETON_INNER_PUZHASH . (TWO_AND_COVENANT_MOD_HASH . REST_COVENANT_ARGS_HASH)))
/// ```
///
/// It's the same for every CR-CAT, so it's stored as a constant (matching chia-blockchain's
/// `chia.wallet.vc_wallet.cr_cat_drivers.CREDENTIAL_STRUCT`).
pub const CREDENTIAL_STRUCT: [u8; 238] = hex!(
    "
    ffffffa07faa3253bfddd1e0decb0906b2dc6247bbc4cf608f58345d173adb63e8b47c9f
    a0eff07522495060c066f66f32acc2a77e3a3e737aca8baea4d1a64ea4cdc13da9ffa0d5
    fd32e069fda83e230ccd8f6a7c4f652231aed5c755514b3d996cbeff4182b8a04218fbeb
    bb6f3c0907ebe8a672fa5d1e4bc655645a3a0073601e6c9b50b07c47ffa043309e9613bc
    9d8156b52cfe1e396b43448c59286bf0b3d3dd283eeea7eb9c09ffa102b5be18e51e657d
    accb75aa3d068677c2f145fd2bcc8607c87dc22e724b9d26f5a0a0029cf5e5f1404d0778
    fee5f3b00dc9bd585862ab61df26cd9378dd178e95f3
    "
);

/// The tree hash of [`CREDENTIAL_STRUCT`].
pub const CREDENTIAL_STRUCT_HASH: TreeHash = TreeHash::new(hex!(
    "1a8b870f60e55f68e6af7732eef75287c945fe85933940e8baf5e915fef2d632"
));

/// The first set of curried arguments of the credential restriction layer, which is the layer
/// that makes a CAT a credential-restricted CAT (CR-CAT).
///
/// The credential restriction puzzle is curried twice. These are the static arguments, which are
/// curried first. The result is curried again with its own tree hash and the inner puzzle (see
/// [`CredentialRestrictionInnerArgs`]), so that the layer can cheaply wrap the coins it creates.
///
/// Every spend of the layer must be authorized by a verifiable credential (VC) whose proof
/// provider is one of the [`authorized_providers`](Self::authorized_providers), and whose proofs
/// are accepted by the [`proofs_checker`](Self::proofs_checker).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct CredentialRestrictionArgs<S, P, C> {
    /// The [`CREDENTIAL_STRUCT`], which is the same for every CR-CAT.
    pub credential_struct: S,
    /// The list of DID launcher ids whose VCs can authorize spends.
    pub authorized_providers: P,
    /// The program that checks the proofs revealed from the VC, such as
    /// [`FlagProofsCheckerArgs`].
    pub proofs_checker: C,
}

impl<S, P, C> CredentialRestrictionArgs<S, P, C> {
    /// Creates new [`CredentialRestrictionArgs`].
    pub fn new(credential_struct: S, authorized_providers: P, proofs_checker: C) -> Self {
        Self {
            credential_struct,
            authorized_providers,
            proofs_checker,
        }
    }
}

impl CredentialRestrictionArgs<TreeHash, TreeHash, TreeHash> {
    /// Calculates the full puzzle hash of the credential restriction layer, from the tree hashes
    /// of the authorized providers list, the proofs checker, and the inner puzzle.
    pub fn curry_tree_hash_with_inner(
        authorized_providers_hash: TreeHash,
        proofs_checker_hash: TreeHash,
        inner_puzzle_hash: TreeHash,
    ) -> TreeHash {
        let first_curry_hash = Self::new(
            CREDENTIAL_STRUCT_HASH,
            authorized_providers_hash,
            proofs_checker_hash,
        )
        .curry_tree_hash();

        curry_tree_hash(
            first_curry_hash,
            &[
                tree_hash_atom(&first_curry_hash.to_bytes()),
                inner_puzzle_hash,
            ],
        )
    }
}

impl<S, P, C> Mod for CredentialRestrictionArgs<S, P, C> {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&CREDENTIAL_RESTRICTION)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(CREDENTIAL_RESTRICTION_HASH)
    }
}

/// The second set of curried arguments of the credential restriction layer, which are curried
/// into the program that already has the [`CredentialRestrictionArgs`] curried in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct CredentialRestrictionInnerArgs<I> {
    /// The tree hash of the program with the [`CredentialRestrictionArgs`] curried in.
    pub self_hash: Bytes32,
    /// The inner puzzle, which is usually the owner's p2 puzzle.
    pub inner_puzzle: I,
}

impl<I> CredentialRestrictionInnerArgs<I> {
    /// Creates new [`CredentialRestrictionInnerArgs`].
    pub fn new(self_hash: Bytes32, inner_puzzle: I) -> Self {
        Self {
            self_hash,
            inner_puzzle,
        }
    }
}

/// The solution of the credential restriction layer.
///
/// The fields other than [`inner_solution`](Self::inner_solution) identify the verifiable
/// credential (VC) that authorizes the spend, and reveal the proofs that the proofs checker
/// requires. The VC must create a puzzle announcement of `sha256(my_coin_id + 0xca)`.
///
/// chia-blockchain's wallet leaves the VC fields empty (nil) in the spends of offered CR-CATs,
/// and the taker fills them in with its own VC. Such a spend can't be pushed until then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct CredentialRestrictionSolution<P, C, I> {
    /// A partially revealed tree of key/value pairs whose tree hash is the VC's proof hash.
    /// The pairs that are revealed are passed to the proofs checker.
    pub proof_of_inclusions: P,
    /// The solution passed to the proofs checker (unused by [`FlagProofsCheckerArgs`]).
    pub proof_checker_solution: C,
    /// The DID launcher id of the VC's proof provider. It must be an authorized provider.
    pub provider_id: Option<Bytes32>,
    /// The launcher id of the VC.
    pub vc_launcher_id: Option<Bytes32>,
    /// The inner puzzle hash of the VC (below its exigent metadata layer).
    pub vc_inner_puzzle_hash: Option<Bytes32>,
    /// The coin id of the coin being spent.
    pub my_coin_id: Option<Bytes32>,
    /// The solution of the inner puzzle.
    pub inner_solution: I,
}

/// The curried arguments of the flag proofs checker, which is the proofs checker used by
/// chia-blockchain's CR-CATs.
///
/// It's curried with a list of `(flag . "1")` pairs, sorted by flag in descending byte order
/// (see `ProofsChecker` in the driver crate). It accepts the proofs if, after sorting them the
/// same way, they start with exactly those pairs.
#[derive(Debug, Clone, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct FlagProofsCheckerArgs<F> {
    /// The sorted list of `(flag . "1")` pairs.
    pub flags: F,
}

impl<F> FlagProofsCheckerArgs<F> {
    /// Creates new [`FlagProofsCheckerArgs`].
    pub fn new(flags: F) -> Self {
        Self { flags }
    }
}

impl<F> Mod for FlagProofsCheckerArgs<F> {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&FLAG_PROOFS_CHECKER)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(FLAG_PROOFS_CHECKER_HASH)
    }
}

/// The curried arguments of the `conditions_w_fee_announce` puzzle, which outputs a fixed list of
/// conditions along with a coin announcement of the nonce in its solution.
///
/// chia-blockchain uses it as the "pending approval" inner puzzle of CR-CATs. A CR-CAT sent to
/// someone who might not have a VC yet (including the payments requested by an offer) is sent to
/// this puzzle, with a single `CREATE_COIN` to the recipient. The recipient then claims it with
/// their VC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct ConditionsWithFeeAnnounceArgs<C> {
    /// The conditions to output.
    pub conditions: C,
}

impl<C> ConditionsWithFeeAnnounceArgs<C> {
    /// Creates new [`ConditionsWithFeeAnnounceArgs`].
    pub fn new(conditions: C) -> Self {
        Self { conditions }
    }
}

impl<C> Mod for ConditionsWithFeeAnnounceArgs<C> {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&CONDITIONS_W_FEE_ANNOUNCE)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(CONDITIONS_W_FEE_ANNOUNCE_HASH)
    }
}

/// The solution of the `conditions_w_fee_announce` puzzle (see [`ConditionsWithFeeAnnounceArgs`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct ConditionsWithFeeAnnounceSolution<N> {
    /// The message of the coin announcement the puzzle creates.
    pub nonce: N,
}

#[cfg(test)]
mod tests {
    use chia_puzzles::{
        EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH, EXIGENT_METADATA_LAYER_HASH,
        SINGLETON_LAUNCHER_HASH, SINGLETON_TOP_LAYER_V1_1_HASH,
    };
    use clvm_utils::tree_hash;
    use clvmr::{Allocator, serde::node_from_bytes};

    use super::*;

    #[test]
    fn test_credential_struct() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let ptr = node_from_bytes(&mut allocator, &CREDENTIAL_STRUCT)?;
        assert_eq!(tree_hash(&allocator, ptr), CREDENTIAL_STRUCT_HASH);

        #[allow(clippy::type_complexity)]
        let (((singleton, launcher), (eml, adapter)), _): (
            ((Bytes32, Bytes32), (Bytes32, Bytes32)),
            clvmr::NodePtr,
        ) = FromClvm::from_clvm(&allocator, ptr)?;

        assert_eq!(singleton, SINGLETON_TOP_LAYER_V1_1_HASH.into());
        assert_eq!(launcher, SINGLETON_LAUNCHER_HASH.into());
        assert_eq!(eml, EXIGENT_METADATA_LAYER_HASH.into());
        assert_eq!(adapter, EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH.into());

        Ok(())
    }
}
