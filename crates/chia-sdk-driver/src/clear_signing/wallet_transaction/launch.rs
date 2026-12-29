//! Ordinary-wallet launches. A signature on an eve alone does not prove which
//! funding spend created it, or that a launcher's unsigned solution is fixed.
use std::collections::{HashMap, HashSet};

use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    CoinProof, Memos, Proof,
    cat::{CatSolution, GenesisByCoinIdTailArgs},
    singleton::{LauncherSolution, SingletonSolution},
};
use chia_puzzles::SINGLETON_LAUNCHER_HASH;
use chia_sdk_types::{Condition, announcement_id, conditions::CreateCoin};
use clvm_traits::FromClvm;
use clvmr::NodePtr;

use super::{WalletSpend, WalletTransaction};
use crate::{
    Cat, Did, DriverError, HashedPtr, ParsedAsset, ParsedChild, Reveals, SingletonInfo,
    SpendContext, TransferType, clear_signing::children::charge_and_parse_memos,
};

fn invalid() -> DriverError {
    DriverError::Custom("cannot verify wallet launch funding, custody or amounts".into())
}

pub(super) fn is_eve(asset: &ParsedAsset) -> bool {
    matches!(
        asset,
        ParsedAsset::Did(_)
            | ParsedAsset::Cat(Cat {
                lineage_proof: None,
                ..
            })
    )
}

// Only the SDK's single-coin genesis ring is recognized. Neither the ring
// parameters nor an arbitrary TAIL's behavior are fixed by the p2 signature.
pub(super) fn check_cat(
    ctx: &SpendContext,
    reveals: &mut Reveals,
    cat: &Cat,
    solution: NodePtr,
    conditions: &[Condition],
) -> Result<bool, DriverError> {
    let coin = cat.coin;
    let sol = CatSolution::<NodePtr>::from_clvm(ctx, solution)?;
    for c in conditions {
        if let Condition::RunCatTail(tail) = c {
            reveals.budget_mut().charge_tree(ctx, tail.program)?;
        }
    }
    let Some(tail) = crate::parse_run_cat_tail(ctx, conditions)? else {
        return Ok(false);
    };
    let expected: Bytes32 = GenesisByCoinIdTailArgs::curry_tree_hash(coin.parent_coin_info).into();
    Ok(cat.lineage_proof.is_none()
        && cat.info.asset_id == expected
        && tail.asset_id == expected
        && coin.amount > 0
        && sol.extra_delta == 0
        && sol.prev_subtotal == 0
        && sol.this_coin_info == coin
        && sol.prev_coin_id == coin.coin_id()
        && sol.next_coin_proof
            == CoinProof {
                parent_coin_info: coin.parent_coin_info,
                inner_puzzle_hash: cat.info.inner_puzzle_hash().into(),
                amount: coin.amount,
            }
        && conditions.iter().all(|c| match c {
            Condition::RunCatTail(t) => t.solution == NodePtr::NIL && t.puzzle_hash.is_none(),
            Condition::CreateCoin(_) | Condition::AssertConcurrentSpend(_) => true,
            _ => false,
        }))
}

pub(super) fn check_did(
    ctx: &SpendContext,
    did: &Did,
    solution: NodePtr,
) -> Result<bool, DriverError> {
    let Proof::Eve(proof) = did.proof else {
        return Ok(false);
    };
    let sol = SingletonSolution::<NodePtr>::from_clvm(ctx, solution)?;
    Ok(did.coin.amount == 1
        && sol.amount == 1
        && proof.parent_amount == 0
        && did.coin.parent_coin_info == did.info.launcher_id
        && did.info.recovery_list_hash.is_none()
        && did.info.num_verifications_required == 1
        && did.info.metadata == HashedPtr::NIL
        && did.info.puzzle_hash() == did.coin.puzzle_hash.into())
}

pub(in crate::clear_signing) fn did_child(
    reveals: &mut Reveals,
    ctx: &SpendContext,
    did: &Did,
    output: CreateCoin<NodePtr>,
) -> Result<ParsedChild, DriverError> {
    let Memos::Some(memos) = output.memos else {
        return Err(invalid());
    };
    let (hint, _) = <(Bytes32, NodePtr)>::from_clvm(ctx, memos)?;
    let child = did.child(hint, did.info.metadata, output.amount);
    if output.amount != did.coin.amount
        || child.info.inner_puzzle_hash() != output.puzzle_hash.into()
    {
        return Err(invalid());
    }
    let memos = charge_and_parse_memos(
        reveals,
        ctx,
        CreateCoin::new(hint, output.amount, output.memos),
        true,
    )?;
    if memos.clawback.is_some() || memos.fixed_conditions.is_some() {
        return Err(invalid());
    }
    let transfer_type = crate::clear_signing::children::calculate_transfer_type(
        reveals,
        &memos,
        None,
        output.amount,
    )?;
    Ok(ParsedChild {
        asset: ParsedAsset::Did(child),
        memos,
        transfer_type,
    })
}

#[derive(Default)]
pub(super) struct Links {
    concurrent: HashMap<Bytes32, Vec<Bytes32>>,
    announcements: HashSet<(Bytes32, Bytes32)>,
}

impl Links {
    pub(super) fn record(&mut self, id: Bytes32, conditions: &[Condition]) {
        for condition in conditions {
            match condition {
                Condition::AssertConcurrentSpend(c) => {
                    self.concurrent.entry(id).or_default().push(c.coin_id);
                }
                Condition::AssertCoinAnnouncement(c) => {
                    self.announcements.insert((id, c.announcement_id));
                }
                _ => {}
            }
        }
    }

    fn did_launcher(
        &self,
        ctx: &mut SpendContext,
        reveals: &mut Reveals,
        did: &Did,
    ) -> Result<Coin, DriverError> {
        let Proof::Eve(proof) = did.proof else {
            return Err(invalid());
        };
        let launcher = Coin::new(
            proof.parent_parent_coin_info,
            SINGLETON_LAUNCHER_HASH.into(),
            0,
        );
        let id = launcher.coin_id();
        let reveal = *reveals
            .coin_spend(id)
            .ok_or_else(|| DriverError::Custom(format!("missing DID launcher {id:?}")))?;
        reveals.budget_mut().charge_tree(ctx, reveal.solution)?;
        let solution = ctx.alloc(&LauncherSolution {
            singleton_puzzle_hash: did.coin.puzzle_hash,
            amount: did.coin.amount,
            key_value_list: (),
        })?;
        let hash = ctx.tree_hash(solution);
        if id != did.info.launcher_id
            || reveal.coin != launcher
            || ctx.tree_hash(reveal.solution) != hash
        {
            return Err(invalid());
        }
        if !self
            .announcements
            .contains(&(launcher.parent_coin_info, announcement_id(id, hash)))
        {
            return Err(DriverError::Custom(format!(
                "funding does not assert the DID launcher announcement for {id:?}"
            )));
        }
        Ok(launcher)
    }

    pub(super) fn verify(
        self,
        ctx: &mut SpendContext,
        reveals: &mut Reveals,
        tx: &mut WalletTransaction,
        destinations: &HashSet<Bytes32>,
        removals: &HashSet<Bytes32>,
    ) -> Result<(), DriverError> {
        if self
            .concurrent
            .values()
            .flatten()
            .any(|id| !removals.contains(id))
        {
            return Err(DriverError::Custom(
                "missing concurrent wallet spend".into(),
            ));
        }
        let Some(first) = tx.committed_spends.iter().find(|s| is_eve(&s.asset)) else {
            return Ok(());
        };
        // Sage links all signed inputs in a ring. Do not let a separate signed
        // transaction supply the funding, change, or fee for this launch.
        let start = first.asset.coin().coin_id();
        let mut id = start;
        let mut seen = HashSet::new();
        while seen.insert(id) {
            let Some([next]) = self.concurrent.get(&id).map(Vec::as_slice) else {
                return Err(DriverError::Custom(format!(
                    "missing or ambiguous concurrent launch link for {id:?}"
                )));
            };
            id = *next;
        }
        if id != start || seen.len() != tx.committed_spends.len() {
            return Err(DriverError::Custom(
                "disconnected wallet launch inputs".into(),
            ));
        }
        let fee = tx.bundle_fee.ok_or_else(|| {
            DriverError::Custom(
                "cannot measure the launch fee with an offer placeholder or funding deficit".into(),
            )
        })?;
        if fee != u128::from(tx.reserved_fee) {
            return Err(DriverError::Custom(
                "launch fee does not match the reserved fee".into(),
            ));
        }

        let mut funding = HashMap::new();
        let mut launchers = HashSet::new();
        for spend in &tx.committed_spends {
            let coin = spend.asset.coin();
            if let ParsedAsset::Xch(_) = spend.asset {
                if !destinations.contains(&coin.puzzle_hash) {
                    return Err(invalid());
                }
                for child in &spend.children {
                    funding.insert(child.asset.coin(), coin.puzzle_hash);
                }
            } else if !is_eve(&spend.asset) {
                return Err(invalid());
            }
        }
        for spend in tx.committed_spends.iter().filter(|s| is_eve(&s.asset)) {
            let (source, owner) = match &spend.asset {
                ParsedAsset::Cat(cat) => (cat.coin, cat.info.p2_puzzle_hash),
                ParsedAsset::Did(did) => {
                    let launcher = self.did_launcher(ctx, reveals, did)?;
                    if !launchers.insert(launcher.coin_id()) {
                        return Err(invalid());
                    }
                    tx.did_launcher_ids.push(launcher.coin_id());
                    (launcher, did.info.p2_puzzle_hash)
                }
                _ => return Err(invalid()),
            };
            if funding.remove(&source) != Some(owner) {
                return Err(DriverError::Custom(format!(
                    "missing or mismatched launch funding for {:?}",
                    source.coin_id()
                )));
            }
            if !trusted_output(spend, destinations, removals) {
                return Err(DriverError::Custom(format!(
                    "unverified launch output for {:?}",
                    spend.asset.coin().coin_id()
                )));
            }
        }
        if let Some(coin) = funding.keys().find(|coin| {
            !destinations.contains(&coin.puzzle_hash) || removals.contains(&coin.coin_id())
        }) {
            return Err(DriverError::Custom(format!(
                "unverified XCH change for launch {:?}",
                coin.coin_id()
            )));
        }
        if removals.len() != seen.len() + launchers.len() {
            return Err(DriverError::Custom(
                "unrelated spend in wallet launch".into(),
            ));
        }
        tx.unsupported_coin_ids.retain(|id| !launchers.contains(id));
        Ok(())
    }
}

fn trusted_output(
    spend: &WalletSpend,
    destinations: &HashSet<Bytes32>,
    removals: &HashSet<Bytes32>,
) -> bool {
    let [child] = spend.children.as_slice() else {
        return false;
    };
    let coin = child.asset.coin();
    let owner = match &child.asset {
        ParsedAsset::Cat(cat) => cat.info.p2_puzzle_hash,
        ParsedAsset::Did(did) => did.info.p2_puzzle_hash,
        _ => return false,
    };
    coin.amount == spend.asset.coin().amount
        && !removals.contains(&coin.coin_id())
        && child.transfer_type == TransferType::Sent
        && child.memos.clawback.is_none()
        && child.memos.p2_puzzle_hash == owner
        && destinations.contains(&owner)
}
