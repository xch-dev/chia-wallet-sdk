use bindy::{Error, Result};
use chia_protocol::{Bytes32, CoinSpend};
use chia_sdk_driver::{
    self as sdk, CredentialRestriction, HashedPtr, PendingApproval, ProofsChecker, SpendContext,
    VcProofs,
};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, ObjectType};

use crate::{Clvm, Program, Puzzle, Spend, Vc, conditions_to_programs};

pub fn vc_authorization_message(coin_id: Bytes32) -> Result<Bytes32> {
    Ok(sdk::vc_authorization_message(coin_id))
}

pub trait CredentialRestrictionExt {
    fn puzzle_hash(&self, inner_puzzle_hash: TreeHash) -> Result<TreeHash>;
    fn authorized_providers_hash(&self) -> Result<TreeHash>;
    fn proofs_checker_hash(&self) -> Result<TreeHash>;
}

impl CredentialRestrictionExt for CredentialRestriction {
    fn puzzle_hash(&self, inner_puzzle_hash: TreeHash) -> Result<TreeHash> {
        Ok(self.puzzle_hash(inner_puzzle_hash))
    }

    fn authorized_providers_hash(&self) -> Result<TreeHash> {
        Ok(self.authorized_providers.tree_hash())
    }

    fn proofs_checker_hash(&self) -> Result<TreeHash> {
        Ok(self.proofs_checker.tree_hash())
    }
}

/// A [`CredentialRestriction`] refers to its authorized providers and proofs checker by pointer,
/// so it can only be used with the [`Clvm`] that created or parsed it. This makes sure that it
/// belongs to `allocator`, rather than silently using another CLVM's values.
pub(crate) fn check_credential_restriction(
    allocator: &Allocator,
    restriction: &CredentialRestriction,
) -> Result<()> {
    for value in [restriction.authorized_providers, restriction.proofs_checker] {
        // Nodes are allocated after their children, so if the root is in bounds, so is the tree
        let ptr = value.ptr();
        let in_bounds = match ptr.object_type() {
            ObjectType::Pair => (ptr.index() as usize) < allocator.allocated_pair_count(),
            ObjectType::Bytes => (ptr.index() as usize) < allocator.allocated_atom_count(),
            ObjectType::SmallAtom => true,
        };

        if !in_bounds || HashedPtr::from_ptr(allocator, ptr) != value {
            return Err(Error::Custom(
                "The credential restriction belongs to a different Clvm instance".to_string(),
            ));
        }
    }

    Ok(())
}

pub(crate) fn check_cat_info(allocator: &Allocator, info: &sdk::CatInfo) -> Result<()> {
    match &info.credential_restriction {
        Some(restriction) => check_credential_restriction(allocator, restriction),
        None => Ok(()),
    }
}

pub trait VcProofsExt: Sized {
    fn from_flags(flags: Vec<String>) -> Result<Self>;
    fn keys(&self) -> Result<Vec<String>>;
    fn value(&self, key: String) -> Result<Option<String>>;
    fn tree_hash(&self) -> Result<TreeHash>;
}

impl VcProofsExt for VcProofs {
    fn from_flags(flags: Vec<String>) -> Result<Self> {
        Ok(VcProofs::from_flags(flags))
    }

    fn keys(&self) -> Result<Vec<String>> {
        Ok(self.key_value_pairs().keys().cloned().collect())
    }

    fn value(&self, key: String) -> Result<Option<String>> {
        Ok(self.key_value_pairs().get(&key).cloned())
    }

    fn tree_hash(&self) -> Result<TreeHash> {
        Ok(VcProofs::tree_hash(self)?)
    }
}

#[derive(Clone)]
pub struct VcAuthorization {
    pub proof_of_inclusions: Program,
    pub proof_checker_solution: Program,
    pub provider_id: Bytes32,
    pub vc_launcher_id: Bytes32,
    pub vc_inner_puzzle_hash: Bytes32,
}

impl From<VcAuthorization> for sdk::VcAuthorization {
    fn from(value: VcAuthorization) -> Self {
        sdk::VcAuthorization::new(
            value.proof_of_inclusions.1,
            value.proof_checker_solution.1,
            value.provider_id,
            value.vc_launcher_id,
            value.vc_inner_puzzle_hash,
        )
    }
}

impl VcAuthorization {
    fn from_sdk(clvm: &Clvm, value: sdk::VcAuthorization) -> Self {
        Self {
            proof_of_inclusions: Program(clvm.0.clone(), value.proof_of_inclusions),
            proof_checker_solution: Program(clvm.0.clone(), value.proof_checker_solution),
            provider_id: value.provider_id,
            vc_launcher_id: value.vc_launcher_id,
            vc_inner_puzzle_hash: value.vc_inner_puzzle_hash,
        }
    }
}

#[derive(Clone)]
pub struct CrCatAuthorizations {
    pub coin_spends: Vec<CoinSpend>,
    pub authorized_coin_ids: Vec<Bytes32>,
    pub vc_conditions: Vec<Program>,
}

pub trait PendingApprovalExt {
    fn puzzle_hash(&self) -> Result<TreeHash>;
}

impl PendingApprovalExt for PendingApproval {
    fn puzzle_hash(&self) -> Result<TreeHash> {
        Ok(self.tree_hash())
    }
}

impl Clvm {
    pub fn credential_restriction_with_flags(
        &self,
        authorized_providers: Vec<Bytes32>,
        flags: Vec<String>,
    ) -> Result<CredentialRestriction> {
        let mut ctx = self.0.lock().unwrap();
        Ok(CredentialRestriction::from_flags(
            &mut ctx,
            &authorized_providers,
            &ProofsChecker::new(flags),
        )?)
    }

    pub fn credential_restriction_authorized_providers(
        &self,
        restriction: CredentialRestriction,
    ) -> Result<Vec<Bytes32>> {
        let ctx = self.0.lock().unwrap();
        check_credential_restriction(&ctx, &restriction)?;
        Ok(restriction.authorized_providers(&ctx)?)
    }

    pub fn credential_restriction_flags(
        &self,
        restriction: CredentialRestriction,
    ) -> Result<Option<Vec<String>>> {
        let ctx = self.0.lock().unwrap();
        check_credential_restriction(&ctx, &restriction)?;
        Ok(restriction
            .flags_proofs_checker(&ctx)?
            .map(|checker| checker.flags().to_vec()))
    }

    pub fn vc_authorization(
        &self,
        vc: Vc,
        proofs: VcProofs,
        restriction: CredentialRestriction,
    ) -> Result<Option<VcAuthorization>> {
        let mut ctx = self.0.lock().unwrap();
        check_credential_restriction(&ctx, &restriction)?;
        let authorization =
            sdk::VcAuthorization::from_vc(&mut ctx, &vc.into(), &proofs, restriction)?;
        Ok(authorization.map(|authorization| VcAuthorization::from_sdk(self, authorization)))
    }

    pub fn authorize_cr_cat_spends(
        &self,
        coin_spends: Vec<CoinSpend>,
        vc: Vc,
        proofs: VcProofs,
    ) -> Result<CrCatAuthorizations> {
        let mut ctx = self.0.lock().unwrap();
        let vc = sdk::Vc::from(vc);

        let result = sdk::authorize_cr_cat_spends(
            &mut ctx,
            coin_spends,
            |ctx: &mut SpendContext, spend| {
                sdk::VcAuthorization::from_vc(ctx, &vc, &proofs, spend.credential_restriction())
            },
        )?;

        Ok(CrCatAuthorizations {
            coin_spends: result.coin_spends,
            authorized_coin_ids: result
                .authorized
                .iter()
                .map(|spend| spend.cat.coin.coin_id())
                .collect(),
            vc_conditions: conditions_to_programs(&mut ctx, &self.0, result.vc_conditions)?,
        })
    }

    pub fn spend_pending_approval(
        &self,
        pending_approval: PendingApproval,
        nonce: Bytes32,
    ) -> Result<Spend> {
        let mut ctx = self.0.lock().unwrap();
        let spend = pending_approval.spend(&mut ctx, nonce)?;

        Ok(Spend {
            puzzle: Program(self.0.clone(), spend.puzzle),
            solution: Program(self.0.clone(), spend.solution),
        })
    }
}

impl Puzzle {
    pub fn parse_pending_approval(&self) -> Result<Option<PendingApproval>> {
        let puzzle = sdk::Puzzle::from(self.clone());
        let ctx = self.program.0.lock().unwrap();
        Ok(PendingApproval::parse(&ctx, puzzle)?)
    }
}
