use crate::{Spend, VcAuthorization};

use super::Cat;

/// A [`Cat`] paired with the inner spend to use for it, as passed to [`Cat::spend_all`].
#[derive(Debug, Clone, Copy)]
pub struct CatSpend {
    /// The CAT coin being spent.
    pub cat: Cat,
    /// The spend of the p2 puzzle, or of the hidden puzzle if [`hidden`](Self::hidden) is set.
    pub spend: Spend,
    /// Whether to spend the hidden puzzle of the [`RevocationLayer`](crate::RevocationLayer)
    /// instead of the p2 puzzle. Only valid for revocable CATs.
    pub hidden: bool,
    /// The verifiable credential authorization, if this is a credential-restricted CAT (CR-CAT).
    ///
    /// If it's [`None`] for a CR-CAT, the VC fields of the credential restriction layer's solution
    /// are left (mostly) empty, so the spend must be authorized later (for example by the taker of an
    /// offer) with [`CredentialRestrictionLayer::authorize_solution`](crate::CredentialRestrictionLayer::authorize_solution).
    /// It's ignored for CATs without a credential restriction layer.
    pub vc_authorization: Option<VcAuthorization>,
}

impl CatSpend {
    /// Creates a normal spend of the CAT's p2 puzzle.
    pub fn new(cat: Cat, spend: Spend) -> Self {
        Self {
            cat,
            spend,
            hidden: false,
            vc_authorization: None,
        }
    }

    /// Creates a revocation spend, where `spend` is a spend of the hidden puzzle
    /// whose hash is [`CatInfo::hidden_puzzle_hash`](crate::CatInfo::hidden_puzzle_hash).
    pub fn revoke(cat: Cat, spend: Spend) -> Self {
        Self {
            cat,
            spend,
            hidden: true,
            vc_authorization: None,
        }
    }

    /// Returns a copy of this spend that is authorized by a verifiable credential, for spending a
    /// credential-restricted CAT (CR-CAT).
    #[must_use]
    pub fn with_vc_authorization(self, vc_authorization: VcAuthorization) -> Self {
        Self {
            vc_authorization: Some(vc_authorization),
            ..self
        }
    }
}
