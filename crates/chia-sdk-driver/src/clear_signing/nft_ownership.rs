use std::collections::{HashMap, HashSet};

use chia_protocol::Bytes32;
use chia_sdk_types::{Condition, puzzles::ANY_METADATA_UPDATER_HASH};

use crate::{
    Did, Nft, ParsedAsset, SingletonInfo, VerifiedSpend, assignment_puzzle_announcement_id,
};

use super::{parsed_spend::verify_singleton, vault_transaction::bound_spends};

/// A verified NFT owner change or reapproval. Ownership is independent of the p2 that controls custody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NftOwnerAssignment {
    /// Input coin of this step, including intermediate spends of the same NFT.
    pub coin_id: Bytes32,
    /// Launcher id of the NFT being assigned.
    pub launcher_id: Bytes32,
    /// Owner before this spend, if any.
    pub previous_owner: Option<Bytes32>,
    /// Owner after this spend. None means the owner was cleared.
    pub new_owner: Option<Bytes32>,
    /// Present only when the same verified singleton spend emitted both matching conditions.
    /// A launcher id alone does not identify a singleton's type.
    pub approval: Option<NftOwnerApproval>,
}

/// Evidence for the new owner's approval. This does not imply a custody transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NftOwnerApproval {
    /// A verified DID spend.
    Did(Did),
    /// A verified NFT using the Any metadata updater, the `XCHandles` display convention.
    /// This is not proof of registry provenance.
    XcHandles(Nft),
    /// Another verified NFT, unclassified beyond its launcher id.
    OtherNft(Bytes32),
}

pub(super) fn owner_assignments(spends: &[VerifiedSpend]) -> Vec<NftOwnerAssignment> {
    let mut assignments = Vec::new();
    let mut pending = HashMap::new();
    for spend in bound_spends(spends) {
        let ParsedAsset::Nft(nft) = &spend.asset else {
            continue;
        };
        // The singleton may melt instead of continuing. A transfer condition alone
        // cannot establish an owner for a child that doesn't exist.
        let Some(child) = spend.children.iter().find_map(|child| match &child.asset {
            ParsedAsset::Nft(child) if child.info.launcher_id == nft.info.launcher_id => {
                Some(child)
            }
            _ => None,
        }) else {
            continue;
        };
        let Some(transfer) = spend
            .custody
            .conditions()
            .iter()
            .find_map(Condition::as_transfer_nft)
        else {
            continue;
        };

        // Index the exact assertion (including trade prices) by the required approving puzzle.
        // A launcher alone doesn't distinguish successive spends of one singleton.
        if let (Some(owner), Some(inner)) =
            (transfer.launcher_id, transfer.singleton_inner_puzzle_hash)
        {
            let assertion = assignment_puzzle_announcement_id(nft.coin.puzzle_hash, transfer);
            pending
                .entry((owner, inner, assertion))
                .or_insert_with(Vec::new)
                .push(assignments.len());
        }
        assignments.push(NftOwnerAssignment {
            coin_id: nft.coin.coin_id(),
            launcher_id: nft.info.launcher_id,
            previous_owner: nft.info.current_owner,
            new_owner: child.info.current_owner,
            approval: None,
        });
    }

    if !pending.is_empty() {
        for spend in bound_spends(spends) {
            match_approvals(spend, &mut pending, &mut assignments);
        }
    }

    // An offer can emit TRANSFER_NFT for royalties alone.
    assignments.retain(|a| a.previous_owner != a.new_owner || a.approval.is_some());
    assignments
}

fn match_approvals(
    spend: &VerifiedSpend,
    pending: &mut HashMap<(Bytes32, Bytes32, Bytes32), Vec<usize>>,
    assignments: &mut [NftOwnerAssignment],
) {
    if !matches!(spend.asset, ParsedAsset::Nft(_) | ParsedAsset::Did(_)) {
        return;
    }
    // Both halves of actions/update_nft.rs::assign_owner must come from this spend.
    let conditions = spend.custody.conditions();
    let created: HashSet<_> = conditions
        .iter()
        .filter_map(|condition| match condition {
            Condition::CreatePuzzleAnnouncement(c) => Bytes32::try_from(&c.message).ok(),
            _ => None,
        })
        .collect();
    if created.is_empty() {
        return;
    }
    let (id, inner, approval) = match &spend.asset {
        ParsedAsset::Did(did) => (
            did.info.launcher_id,
            did.info.inner_puzzle_hash(),
            NftOwnerApproval::Did(*did),
        ),
        ParsedAsset::Nft(nft) => {
            // A solution can supply arbitrary lineage even when its delegated conditions match.
            let Ok(inner) = verify_singleton(nft) else {
                return;
            };
            let approval =
                if nft.info.metadata_updater_puzzle_hash == ANY_METADATA_UPDATER_HASH.into() {
                    NftOwnerApproval::XcHandles(*nft)
                } else {
                    NftOwnerApproval::OtherNft(nft.info.launcher_id)
                };
            (nft.info.launcher_id, inner, approval)
        }
        _ => return,
    };
    for condition in conditions {
        if let Condition::AssertPuzzleAnnouncement(c) = condition
            && let Some(indices) = pending.get_mut(&(id, inner.into(), c.announcement_id))
            && let Some(&index) = indices.first()
            && created.contains(&assignments[index].launcher_id)
        {
            for index in indices.drain(..) {
                assignments[index].approval = Some(approval.clone());
            }
        }
    }
}
