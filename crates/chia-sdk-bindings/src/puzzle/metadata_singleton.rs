use std::sync::{Arc, Mutex};

use bindy::Result;
use chia_protocol::{Bytes32, Coin};
use chia_sdk_driver::{
    MetadataSingleton as SdkMetadataSingleton, MetadataSingletonInfo as SdkMetadataSingletonInfo,
    SingletonInfo, SpendContext,
};
use clvm_utils::TreeHash;
use clvmr::Allocator;

use crate::{AsProgram, AsPtr, Program, Proof};

use super::Puzzle;

#[derive(Clone)]
pub struct MetadataSingleton {
    pub coin: Coin,
    pub proof: Proof,
    pub info: MetadataSingletonInfo,
}

impl MetadataSingleton {
    pub fn child_proof(&self) -> Result<Proof> {
        let ctx = self.info.metadata.0.lock().unwrap();
        Ok(self.as_ptr(&ctx).child_lineage_proof().into())
    }

    pub fn child(
        &self,
        p2_puzzle_hash: Bytes32,
        metadata: Program,
        amount: Option<u64>,
    ) -> Result<Self> {
        metadata.check_context(&self.info.metadata.0)?;
        let ctx = metadata.0.lock().unwrap();
        Ok(self
            .as_ptr(&ctx)
            .child(
                p2_puzzle_hash,
                metadata.as_ptr(&ctx),
                amount.unwrap_or(self.coin.amount),
            )
            .as_program(&metadata.0))
    }

    pub fn child_with(&self, info: MetadataSingletonInfo, amount: Option<u64>) -> Result<Self> {
        info.metadata.check_context(&self.info.metadata.0)?;
        let ctx = self.info.metadata.0.lock().unwrap();
        Ok(self
            .as_ptr(&ctx)
            .child_with(info.as_ptr(&ctx), amount.unwrap_or(self.coin.amount))
            .as_program(&self.info.metadata.0))
    }
}

impl AsProgram for SdkMetadataSingleton {
    type AsProgram = MetadataSingleton;

    fn as_program(&self, clvm: &Arc<Mutex<SpendContext>>) -> Self::AsProgram {
        MetadataSingleton {
            coin: self.coin,
            proof: self.proof.into(),
            info: self.info.as_program(clvm),
        }
    }
}

impl AsPtr for MetadataSingleton {
    type AsPtr = SdkMetadataSingleton;

    fn as_ptr(&self, allocator: &Allocator) -> Self::AsPtr {
        SdkMetadataSingleton::new(
            self.coin,
            self.proof.clone().into(),
            self.info.as_ptr(allocator),
        )
    }
}

#[derive(Clone)]
pub struct MetadataSingletonInfo {
    pub launcher_id: Bytes32,
    pub metadata: Program,
    pub metadata_updater_puzzle_hash: Bytes32,
    pub p2_puzzle_hash: Bytes32,
}

impl MetadataSingletonInfo {
    pub fn inner_puzzle_hash(&self) -> Result<TreeHash> {
        let ctx = self.metadata.0.lock().unwrap();
        Ok(self.as_ptr(&ctx).inner_puzzle_hash())
    }

    pub fn puzzle_hash(&self) -> Result<TreeHash> {
        let ctx = self.metadata.0.lock().unwrap();
        Ok(self.as_ptr(&ctx).puzzle_hash())
    }
}

impl AsProgram for SdkMetadataSingletonInfo {
    type AsProgram = MetadataSingletonInfo;

    fn as_program(&self, clvm: &Arc<Mutex<SpendContext>>) -> Self::AsProgram {
        MetadataSingletonInfo {
            launcher_id: self.launcher_id,
            metadata: self.metadata.as_program(clvm),
            metadata_updater_puzzle_hash: self.metadata_updater_puzzle_hash,
            p2_puzzle_hash: self.p2_puzzle_hash,
        }
    }
}

impl AsPtr for MetadataSingletonInfo {
    type AsPtr = SdkMetadataSingletonInfo;

    fn as_ptr(&self, allocator: &Allocator) -> Self::AsPtr {
        SdkMetadataSingletonInfo::new(
            self.launcher_id,
            self.metadata.as_ptr(allocator),
            self.metadata_updater_puzzle_hash,
            self.p2_puzzle_hash,
        )
    }
}

#[derive(Clone)]
pub struct ParsedMetadataSingletonInfo {
    pub info: MetadataSingletonInfo,
    pub p2_puzzle: Puzzle,
}

#[derive(Clone)]
pub struct ParsedMetadataSingleton {
    pub metadata_singleton: MetadataSingleton,
    pub p2_puzzle: Puzzle,
    pub p2_solution: Program,
}

#[derive(Clone)]
pub struct CreatedMetadataSingleton {
    pub metadata_singleton: MetadataSingleton,
    pub parent_conditions: Vec<Program>,
}
