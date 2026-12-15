use chia_protocol::Bytes32;
use chia_puzzle_types::cat::CatArgs;
use chia_sdk_types::{Mod, puzzles::RevocationArgs};
use clvm_utils::TreeHash;
use clvmr::{Allocator, NodePtr};

use crate::{
    CatLayer, CredentialRestriction, CredentialRestrictionLayer, DriverError, Layer, Puzzle,
    RevocationLayer, SpendContext,
};

/// Information needed to construct the outer puzzle of a CAT.
/// This includes the [`CatLayer`], and the [`RevocationLayer`] and [`CredentialRestrictionLayer`]
/// if present. However, it does not include the inner puzzle, which must be stored separately.
///
/// The layers are nested in this order: CAT, revocation, credential restriction, p2 puzzle.
/// chia-blockchain only makes credential-restricted CATs (CR-CATs) without a revocation layer.
///
/// This type can be used on its own for parsing, or as part of the [`Cat`](crate::Cat) primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatInfo {
    /// The hash of the TAIL (Token and Asset Issuance Limitations) program.
    /// This is what controls the supply, and thus the main way to identify a CAT.
    /// You can spend multiple CAT coins at once, as long as they have the same [`asset_id`](Self::asset_id).
    pub asset_id: Bytes32,

    /// The hash of the hidden puzzle, if this is a revocable CAT.
    /// A revocable CAT is one in which the inner puzzle is wrapped in the [`RevocationLayer`].
    pub hidden_puzzle_hash: Option<Bytes32>,

    /// The authorized providers and proofs checker, if this is a credential-restricted CAT
    /// (CR-CAT). A CR-CAT is one in which the p2 puzzle is wrapped in the
    /// [`CredentialRestrictionLayer`], so every spend must be approved by a verifiable credential.
    ///
    /// The values are pointers into the allocator the [`CatInfo`] was parsed or created with.
    pub credential_restriction: Option<CredentialRestriction>,

    /// The hash of the inner puzzle to this CAT. For revocable CATs, it's the inner puzzle of the [`RevocationLayer`].
    /// For CR-CATs, it's the inner puzzle of the [`CredentialRestrictionLayer`].
    /// If you encode this puzzle hash as bech32m, it's the same as the current owner's address.
    pub p2_puzzle_hash: Bytes32,
}

impl CatInfo {
    /// Creates a new [`CatInfo`] from its asset id, optional hidden puzzle hash, and p2 puzzle hash.
    pub fn new(
        asset_id: Bytes32,
        hidden_puzzle_hash: Option<Bytes32>,
        p2_puzzle_hash: Bytes32,
    ) -> Self {
        Self {
            asset_id,
            hidden_puzzle_hash,
            credential_restriction: None,
            p2_puzzle_hash,
        }
    }

    /// Returns a copy of this [`CatInfo`] with the [`CredentialRestrictionLayer`] set, making it a
    /// credential-restricted CAT (CR-CAT), or removed if it's [`None`].
    #[must_use]
    pub fn with_credential_restriction(
        self,
        credential_restriction: Option<CredentialRestriction>,
    ) -> Self {
        Self {
            credential_restriction,
            ..self
        }
    }

    /// Parses a [`CatInfo`] from a [`Puzzle`] by extracting the [`CatLayer`], and the
    /// [`RevocationLayer`] or [`CredentialRestrictionLayer`] if present.
    ///
    /// This will return a tuple of the [`CatInfo`] and its p2 puzzle. If the CAT is
    /// revocable, the p2 puzzle will be [`None`], since it's not revealed until the CAT is spent.
    /// For the same reason, a credential restriction layer inside a revocation layer isn't
    /// detected, and is treated as part of the p2 puzzle.
    ///
    /// If the puzzle is not a CAT, this will return [`None`] instead of an error.
    /// However, if the puzzle should have been a CAT but had a parsing error, this will return an error.
    pub fn parse(
        allocator: &Allocator,
        puzzle: Puzzle,
    ) -> Result<Option<(Self, Option<Puzzle>)>, DriverError> {
        let Some(cat_layer) = CatLayer::<Puzzle>::parse_puzzle(allocator, puzzle)? else {
            return Ok(None);
        };

        if let Some(revocation_layer) =
            RevocationLayer::parse_puzzle(allocator, cat_layer.inner_puzzle)?
        {
            let info = Self::new(
                cat_layer.asset_id,
                Some(revocation_layer.hidden_puzzle_hash),
                revocation_layer.inner_puzzle_hash,
            );
            Ok(Some((info, None)))
        } else if let Some(cr_layer) =
            CredentialRestrictionLayer::<Puzzle>::parse_puzzle(allocator, cat_layer.inner_puzzle)?
        {
            let info = Self::new(
                cat_layer.asset_id,
                None,
                cr_layer.inner_puzzle.curried_puzzle_hash().into(),
            )
            .with_credential_restriction(Some(cr_layer.restriction));
            Ok(Some((info, Some(cr_layer.inner_puzzle))))
        } else {
            let info = Self::new(
                cat_layer.asset_id,
                None,
                cat_layer.inner_puzzle.curried_puzzle_hash().into(),
            );
            Ok(Some((info, Some(cat_layer.inner_puzzle))))
        }
    }

    /// Calculates the inner puzzle hash of the CAT.
    ///
    /// This is only different than the [`p2_puzzle_hash`](Self::p2_puzzle_hash) for revocable CATs
    /// and CR-CATs.
    pub fn inner_puzzle_hash(&self) -> TreeHash {
        let mut inner_puzzle_hash = TreeHash::from(self.p2_puzzle_hash);

        if let Some(credential_restriction) = self.credential_restriction {
            inner_puzzle_hash = credential_restriction.puzzle_hash(inner_puzzle_hash);
        }

        if let Some(hidden_puzzle_hash) = self.hidden_puzzle_hash {
            inner_puzzle_hash =
                RevocationArgs::new(hidden_puzzle_hash, inner_puzzle_hash.into()).curry_tree_hash();
        }

        inner_puzzle_hash
    }

    /// Calculates the full puzzle hash of the CAT, which is the hash of the outer [`CatLayer`].
    pub fn puzzle_hash(&self) -> TreeHash {
        CatArgs::curry_tree_hash(self.asset_id, self.inner_puzzle_hash())
    }

    /// Calculates the full puzzle of the CAT. If the CAT is revocable, the [`Self::p2_puzzle_hash`]
    /// is used instead of the passed in p2 puzzle reveal. This is because the revocation layer
    /// reveals the inner puzzle in the solution instead of the puzzle.
    pub fn construct_puzzle(
        &self,
        ctx: &mut SpendContext,
        p2_puzzle: NodePtr,
    ) -> Result<NodePtr, DriverError> {
        let mut inner_puzzle = p2_puzzle;

        if let Some(credential_restriction) = self.credential_restriction {
            inner_puzzle = credential_restriction.construct_puzzle(ctx, inner_puzzle)?;
        }

        if let Some(hidden_puzzle_hash) = self.hidden_puzzle_hash {
            let inner_puzzle_hash = match self.credential_restriction {
                Some(credential_restriction) => credential_restriction
                    .puzzle_hash(self.p2_puzzle_hash.into())
                    .into(),
                None => self.p2_puzzle_hash,
            };
            inner_puzzle = ctx.curry(RevocationArgs::new(hidden_puzzle_hash, inner_puzzle_hash))?;
        }

        ctx.curry(CatArgs::new(self.asset_id, inner_puzzle))
    }
}
