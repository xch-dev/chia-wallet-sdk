use bindy::Result;
use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::Memos;
use chia_sdk_driver::{self as sdk, Launcher, SingletonInfo, VcInfo};
use clvm_utils::TreeHash;

use crate::{Clvm, Program, Proof, Puzzle, Spend, conditions_to_programs};

/// Calculates the full puzzle hash of a VC from its launcher id, proof provider, proof hash, and
/// credential inner puzzle hash (the hash of its revocation layer), the same way the credential
/// restriction layer of a CR-CAT does.
pub fn vc_puzzle_hash(
    launcher_id: Bytes32,
    proof_provider: Bytes32,
    proof_hash: Option<Bytes32>,
    credential_inner_puzzle_hash: Bytes32,
) -> Result<TreeHash> {
    Ok(VcInfo::puzzle_hash_from_parts(
        launcher_id,
        proof_provider,
        proof_hash,
        credential_inner_puzzle_hash.into(),
    ))
}

/// The puzzle hash of the eve VC for a launcher id, which is the initial puzzle hash of the
/// covenant layer in the VC's transfer program.
pub fn vc_eve_puzzle_hash(launcher_id: Bytes32) -> Result<TreeHash> {
    Ok(VcInfo::eve_puzzle_hash(launcher_id))
}

pub trait VcInfoExt {
    fn inner_puzzle_hash(&self) -> Result<TreeHash>;
    fn puzzle_hash(&self) -> Result<TreeHash>;
    fn metadata_hash(&self) -> Result<TreeHash>;
    fn transfer_program_hash(&self) -> Result<TreeHash>;
    fn revocation_layer_hash(&self) -> Result<TreeHash>;
}

impl VcInfoExt for VcInfo {
    fn inner_puzzle_hash(&self) -> Result<TreeHash> {
        Ok(SingletonInfo::inner_puzzle_hash(self))
    }

    fn puzzle_hash(&self) -> Result<TreeHash> {
        Ok(SingletonInfo::puzzle_hash(self))
    }

    fn metadata_hash(&self) -> Result<TreeHash> {
        Ok(VcInfo::metadata_hash(self))
    }

    fn transfer_program_hash(&self) -> Result<TreeHash> {
        Ok(VcInfo::transfer_program_hash(self))
    }

    fn revocation_layer_hash(&self) -> Result<TreeHash> {
        Ok(VcInfo::revocation_layer_hash(self))
    }
}

#[derive(Clone)]
pub struct VcCovenantProof {
    pub proof: Proof,
    pub parent_metadata_hash: Option<Bytes32>,
}

impl From<sdk::VcCovenantProof> for VcCovenantProof {
    fn from(value: sdk::VcCovenantProof) -> Self {
        Self {
            proof: value.proof.into(),
            parent_metadata_hash: value.parent_metadata_hash,
        }
    }
}

impl From<VcCovenantProof> for sdk::VcCovenantProof {
    fn from(value: VcCovenantProof) -> Self {
        Self::new(value.proof.into(), value.parent_metadata_hash)
    }
}

#[derive(Clone)]
pub struct Vc {
    pub coin: Coin,
    pub proof: Proof,
    pub covenant_proof: VcCovenantProof,
    pub info: VcInfo,
}

impl Vc {
    fn to_sdk(&self) -> sdk::Vc {
        self.clone().into()
    }

    pub fn child_proof(&self) -> Result<Proof> {
        Ok(self.to_sdk().child_lineage_proof().into())
    }

    pub fn child_covenant_proof(&self) -> Result<VcCovenantProof> {
        Ok(self.to_sdk().child_covenant_proof().into())
    }

    pub fn child(
        &self,
        p2_puzzle_hash: Bytes32,
        proof_hash: Option<Bytes32>,
        amount: u64,
    ) -> Result<Self> {
        Ok(self
            .to_sdk()
            .child(p2_puzzle_hash, proof_hash, amount)
            .into())
    }

    pub fn credential_inner_puzzle_hash(&self) -> Result<Bytes32> {
        Ok(self.to_sdk().credential_inner_puzzle_hash())
    }

    pub fn new_proofs_announcement(&self, new_proof_hash: Bytes32) -> Result<Bytes32> {
        Ok(self.to_sdk().new_proofs_announcement(new_proof_hash))
    }

    pub fn backdoor_announcement(&self) -> Result<Bytes32> {
        Ok(self.to_sdk().backdoor_announcement())
    }

    pub fn standard_magic_condition(&self, clvm: Clvm) -> Result<Program> {
        let mut ctx = clvm.0.lock().unwrap();
        let ptr = ctx.alloc(&self.to_sdk().standard_magic_condition())?;
        Ok(Program(clvm.0.clone(), ptr))
    }

    pub fn new_proofs_magic_condition(
        &self,
        clvm: Clvm,
        new_proof_hash: Bytes32,
        provider_inner_puzzle_hash: Bytes32,
    ) -> Result<Program> {
        let mut ctx = clvm.0.lock().unwrap();
        let ptr = ctx.alloc(
            &self
                .to_sdk()
                .new_proofs_magic_condition(new_proof_hash, provider_inner_puzzle_hash),
        )?;
        Ok(Program(clvm.0.clone(), ptr))
    }

    pub fn revoke_magic_condition(&self, clvm: Clvm) -> Result<Program> {
        let mut ctx = clvm.0.lock().unwrap();
        let ptr = ctx.alloc(&self.to_sdk().revoke_magic_condition())?;
        Ok(Program(clvm.0.clone(), ptr))
    }

    pub fn activate_backdoor(
        &self,
        clvm: Clvm,
        provider_inner_puzzle_hash: Bytes32,
        announcement_nonce: Option<Bytes32>,
    ) -> Result<Bytes32> {
        let mut ctx = clvm.0.lock().unwrap();
        Ok(self.to_sdk().activate_backdoor(
            &mut ctx,
            provider_inner_puzzle_hash,
            announcement_nonce,
        )?)
    }
}

impl From<sdk::Vc> for Vc {
    fn from(value: sdk::Vc) -> Self {
        Self {
            coin: value.coin,
            proof: value.proof.into(),
            covenant_proof: value.covenant_proof.into(),
            info: value.info,
        }
    }
}

impl From<Vc> for sdk::Vc {
    fn from(value: Vc) -> Self {
        Self::new(
            value.coin,
            value.proof.into(),
            value.covenant_proof.into(),
            value.info,
        )
    }
}

#[derive(Clone)]
pub struct VcMint {
    pub vc: Vc,
    pub parent_conditions: Vec<Program>,
}

impl Clvm {
    pub fn mint_vc(
        &self,
        parent_coin_id: Bytes32,
        proof_provider: Bytes32,
        p2_puzzle_hash: Bytes32,
        memos: Option<Program>,
    ) -> Result<VcMint> {
        let mut ctx = self.0.lock().unwrap();

        let memos = memos.map_or(Memos::None, |memos| Memos::Some(memos.1));

        let (parent_conditions, vc) = Launcher::new(parent_coin_id, 1).mint_vc(
            &mut ctx,
            proof_provider,
            p2_puzzle_hash,
            memos,
        )?;

        Ok(VcMint {
            parent_conditions: conditions_to_programs(&mut ctx, &self.0, parent_conditions)?,
            vc: vc.into(),
        })
    }

    pub fn spend_vc(&self, vc: Vc, inner_spend: Spend) -> Result<Option<Vc>> {
        let mut ctx = self.0.lock().unwrap();

        Ok(sdk::Vc::from(vc)
            .spend(
                &mut ctx,
                sdk::Spend::new(inner_spend.puzzle.1, inner_spend.solution.1),
            )?
            .map(Into::into))
    }
}

impl Puzzle {
    pub fn parse_vc_info(&self) -> Result<Option<VcInfo>> {
        let ctx = self.program.0.lock().unwrap();
        let puzzle = sdk::Puzzle::from(self.clone());
        Ok(VcInfo::parse(&ctx, puzzle)?)
    }

    pub fn is_vc(&self) -> Result<bool> {
        let ctx = self.program.0.lock().unwrap();
        let puzzle = sdk::Puzzle::from(self.clone());
        Ok(sdk::Vc::is_vc_puzzle(&ctx, puzzle)?)
    }

    pub fn parse_child_vc(
        &self,
        parent_coin: Coin,
        parent_solution: Program,
    ) -> Result<Option<Vc>> {
        let mut ctx = self.program.0.lock().unwrap();
        let puzzle = sdk::Puzzle::from(self.clone());
        Ok(sdk::Vc::parse_child(&mut ctx, parent_coin, puzzle, parent_solution.1)?.map(Into::into))
    }
}
