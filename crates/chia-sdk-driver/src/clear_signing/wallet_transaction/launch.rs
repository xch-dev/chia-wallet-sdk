//! Ordinary-wallet launches. A signature on an eve alone does not prove which
//! funding spend created it, or that a launcher's unsigned solution is fixed.
mod option;

use std::collections::{HashMap, HashSet};

use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    CoinProof, Memos, Proof,
    cat::{CatSolution, GenesisByCoinIdTailArgs},
    singleton::{LauncherSolution, SingletonArgs, SingletonSolution},
};
use chia_puzzles::SINGLETON_LAUNCHER_HASH;
use chia_sdk_types::{Condition, announcement_id, conditions::CreateCoin};
use clvm_traits::FromClvm;
use clvmr::NodePtr;

use super::{DidNftMint, WalletSpend, WalletTransaction};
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
        ParsedAsset::Did(Did {
            proof: Proof::Eve(_),
            ..
        }) | ParsedAsset::Option(crate::OptionContract {
            proof: Proof::Eve(_),
            ..
        }) | ParsedAsset::Cat(Cat {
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

pub(super) fn check_singleton(
    ctx: &SpendContext,
    coin: Coin,
    launcher_id: Bytes32,
    proof: Proof,
    solution: NodePtr,
) -> Result<bool, DriverError> {
    let sol = SingletonSolution::<NodePtr>::from_clvm(ctx, solution)?;
    let valid_parent = match proof {
        Proof::Eve(proof) => proof.parent_amount == 0 && coin.parent_coin_info == launcher_id,
        Proof::Lineage(proof) => {
            let hash =
                SingletonArgs::curry_tree_hash(launcher_id, proof.parent_inner_puzzle_hash.into());
            proof.parent_amount == 1
                && Coin::new(
                    proof.parent_parent_coin_info,
                    hash.into(),
                    proof.parent_amount,
                )
                .coin_id()
                    == coin.parent_coin_info
        }
    };
    Ok(coin.amount == 1 && sol.amount == 1 && valid_parent)
}

pub(super) fn check_did(
    ctx: &SpendContext,
    did: &Did,
    solution: NodePtr,
) -> Result<bool, DriverError> {
    Ok(
        check_singleton(ctx, did.coin, did.info.launcher_id, did.proof, solution)?
            && did.info.recovery_list_hash.is_none()
            && did.info.num_verifications_required == 1
            && did.info.metadata == HashedPtr::NIL
            && did.info.puzzle_hash() == did.coin.puzzle_hash.into(),
    )
}

pub(in crate::clear_signing) fn did_child(
    reveals: &mut Reveals,
    ctx: &SpendContext,
    did: &Did,
    output: CreateCoin<NodePtr>,
) -> Result<ParsedChild, DriverError> {
    if output.amount == 0
        && output.puzzle_hash == SINGLETON_LAUNCHER_HASH.into()
        && matches!(did.proof, Proof::Lineage(_))
    {
        let memos = charge_and_parse_memos(reveals, ctx, output, false)?;
        return Ok(ParsedChild {
            asset: ParsedAsset::Xch(Coin::new(did.coin.coin_id(), output.puzzle_hash, 0)),
            memos,
            transfer_type: TransferType::Sent,
        });
    }
    if output.amount.is_multiple_of(2) {
        return Err(DriverError::Custom(
            "unsupported even DID output, only an existing DID can create a zero-mojo NFT launcher"
                .into(),
        ));
    }
    if output.amount != did.coin.amount {
        return Err(DriverError::Custom(
            "continuing DID amount must equal its input amount".into(),
        ));
    }
    let invalid_hint =
        || DriverError::Custom("DID output requires a 32-byte destination hint".into());
    let Memos::Some(memos) = output.memos else {
        return Err(invalid_hint());
    };
    let (hint, _) = <(Bytes32, NodePtr)>::from_clvm(ctx, memos).map_err(|_| invalid_hint())?;
    let child = did.child(hint, did.info.metadata, output.amount);
    if child.info.inner_puzzle_hash() != output.puzzle_hash.into() {
        return Err(DriverError::Custom(
            "DID child puzzle does not match the hinted destination and unchanged state".into(),
        ));
    }
    let memos = charge_and_parse_memos(
        reveals,
        ctx,
        CreateCoin::new(hint, output.amount, output.memos),
        true,
    )?;
    if memos.clawback.is_some() || memos.fixed_conditions.is_some() {
        return Err(DriverError::Custom(
            "DID transfer to clawback or fixed-condition custody is unsupported".into(),
        ));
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
    delegated: HashMap<Bytes32, Vec<Condition>>,
    concurrent: HashMap<Bytes32, Vec<Bytes32>>,
    announcements: HashSet<(Bytes32, Bytes32)>,
}

impl Links {
    pub(super) fn record_delegated(&mut self, asset: &ParsedAsset, conditions: Vec<Condition>) {
        self.delegated.insert(asset.coin().coin_id(), conditions);
    }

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

    fn launcher(
        &self,
        ctx: &mut SpendContext,
        reveals: &mut Reveals,
        eve: Coin,
        launcher_id: Bytes32,
        proof: Proof,
        metadata: NodePtr,
    ) -> Result<Coin, DriverError> {
        let Proof::Eve(proof) = proof else {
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
            .ok_or_else(|| DriverError::Custom(format!("missing singleton launcher {id:?}")))?;
        reveals.budget_mut().charge_tree(ctx, reveal.solution)?;
        let solution = ctx.alloc(&LauncherSolution {
            singleton_puzzle_hash: eve.puzzle_hash,
            amount: eve.amount,
            key_value_list: metadata,
        })?;
        let hash = ctx.tree_hash(solution);
        if id != launcher_id
            || id != eve.parent_coin_info
            || proof.parent_amount != 0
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
                "funding does not assert the singleton launcher announcement for {id:?}"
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
        assertions: &mut indexmap::IndexSet<Bytes32>,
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
        let Some(first) = tx
            .committed_spends
            .iter()
            .find(|s| is_eve(&s.asset) || matches!(s.asset, ParsedAsset::Did(_)))
        else {
            return Ok(());
        };
        // Sage links all signed inputs in a ring. Do not let a separate signed
        // transaction supply the funding, change, or fee for this launch.
        let start = first.asset.coin().coin_id();
        let mut id = start;
        let mut seen = HashSet::new();
        if tx.committed_spends.len() == 1 && self.concurrent.is_empty() && !is_eve(&first.asset) {
            seen.insert(start);
        }
        while seen.insert(id) {
            let Some([next]) = self.concurrent.get(&id).map(Vec::as_slice) else {
                return Err(DriverError::Custom(format!(
                    "missing or ambiguous concurrent wallet spend link for {id:?}"
                )));
            };
            id = *next;
        }
        if id != start || seen.len() != tx.committed_spends.len() {
            return Err(DriverError::Custom("disconnected wallet inputs".into()));
        }
        let fee = tx.bundle_fee.ok_or_else(|| {
            DriverError::Custom(
                "cannot measure the transaction fee with an offer placeholder or funding deficit"
                    .into(),
            )
        })?;
        if fee != u128::from(tx.reserved_fee) {
            return Err(DriverError::Custom(
                "transaction fee does not match the reserved fee".into(),
            ));
        }

        if tx.committed_spends.iter().any(|s| {
            matches!(
                s.asset,
                ParsedAsset::Did(Did {
                    proof: Proof::Lineage(_),
                    ..
                })
            )
        }) {
            return self.verify_did_action(ctx, reveals, tx, destinations, removals, assertions);
        }
        if let ParsedAsset::Option(option) = &first.asset {
            let backing =
                self.verify_option_launch(ctx, reveals, tx, destinations, removals, option)?;
            tx.unsupported_coin_ids
                .retain(|id| *id != backing.terms.launcher_id);
            tx.option_backings.push(backing);
            return Ok(());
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
                    let launcher = self.launcher(
                        ctx,
                        reveals,
                        did.coin,
                        did.info.launcher_id,
                        did.proof,
                        NodePtr::NIL,
                    )?;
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
        ParsedAsset::Option(option) => option.info.p2_puzzle_hash,
        _ => return false,
    };
    coin.amount == spend.asset.coin().amount
        && !removals.contains(&coin.coin_id())
        && child.transfer_type == TransferType::Sent
        && child.memos.clawback.is_none()
        && child.memos.p2_puzzle_hash == owner
        && destinations.contains(&owner)
}

// No other signed actions can supply a missing approval, fund the fee or
// explain additional outputs of the DID. Changes to recovery and metadata,
// multiple mints and arbitrary delegated announcements remain unsupported.
impl Links {
    fn verify_did_action(
        &self,
        ctx: &mut SpendContext,
        reveals: &mut Reveals,
        tx: &mut WalletTransaction,
        destinations: &HashSet<Bytes32>,
        removals: &HashSet<Bytes32>,
        assertions: &mut indexmap::IndexSet<Bytes32>,
    ) -> Result<(), DriverError> {
        let mut issuer = None;
        let has_mint = tx
            .committed_spends
            .iter()
            .any(|s| matches!(s.asset, ParsedAsset::Nft(_)));
        let mut mint = None;
        let invalid = || {
            DriverError::Custom("cannot verify DID transfer or NFT mint inputs and outputs".into())
        };
        for s in &tx.committed_spends {
            let coin = s.asset.coin();
            let conditions = &self.delegated[&coin.coin_id()];
            if !conditions.iter().all(|c| match c {
                Condition::CreateCoin(_)
                | Condition::AssertConcurrentSpend(_)
                | Condition::Remark(_)
                | Condition::AssertBeforeSecondsAbsolute(_)
                | Condition::ReserveFee(_) => true,
                Condition::CreatePuzzleAnnouncement(_)
                | Condition::AssertPuzzleAnnouncement(_)
                | Condition::AssertCoinAnnouncement(_) => {
                    matches!(s.asset, ParsedAsset::Did(_)) && has_mint
                }
                Condition::TransferNft(_) => matches!(s.asset, ParsedAsset::Nft(_)),
                _ => false,
            }) {
                return Err(DriverError::Custom(
                    "unsupported delegated condition in DID transaction".into(),
                ));
            }
            if s.children.iter().any(|c| {
                c.transfer_type != TransferType::Sent
                    || c.memos.clawback.is_some()
                    || c.memos.fixed_conditions.is_some()
                    || removals.contains(&c.asset.coin().coin_id())
                        && !matches!(s.asset, ParsedAsset::Did(_))
            }) {
                return Err(invalid());
            }
            match &s.asset {
                ParsedAsset::Xch(_)
                    if destinations.contains(&coin.puzzle_hash)
                        && s.children
                            .iter()
                            .all(|c| destinations.contains(&c.asset.coin().puzzle_hash)) => {}
                ParsedAsset::Did(did)
                    if !is_eve(&s.asset)
                        && issuer.is_none()
                        && destinations.contains(&did.info.p2_puzzle_hash) =>
                {
                    issuer = Some((did, s));
                }
                ParsedAsset::Nft(nft) if mint.is_none() => mint = Some((nft, s)),
                _ => return Err(invalid()),
            }
        }
        let (did, spend) = issuer.ok_or_else(invalid)?;
        let mut children = spend.children.iter().filter_map(|c| {
            if let ParsedAsset::Did(did) = &c.asset {
                Some(did)
            } else {
                None
            }
        });
        let child = children.next().ok_or_else(invalid)?;
        if children.next().is_some()
            || removals.contains(&child.coin.coin_id())
            || spend.children.len() != 1 + usize::from(mint.is_some())
            || removals.len() != tx.committed_spends.len() + usize::from(mint.is_some())
        {
            return Err(invalid());
        }
        let Some((nft, nft_spend)) = mint else {
            return Ok(());
        };
        let launcher = self.launcher(
            ctx,
            reveals,
            nft.coin,
            nft.info.launcher_id,
            nft.proof,
            NodePtr::NIL,
        )?;
        // The launcher check proved the one required assertion. An additional
        // coin assertion would depend on an unverified spend.
        if self.announcements.len() != 1 {
            return Err(DriverError::Custom(
                "unexpected coin announcement assertion in DID mint".into(),
            ));
        }
        if !destinations.contains(&child.info.p2_puzzle_hash) {
            return Err(DriverError::Custom(
                "the issuing DID must return to a trusted wallet destination".into(),
            ));
        }
        let [output] = nft_spend.children.as_slice() else {
            return Err(invalid());
        };
        let ParsedAsset::Nft(assigned) = &output.asset else {
            return Err(invalid());
        };
        let sol = SingletonSolution::<NodePtr>::from_clvm(
            ctx,
            reveals
                .coin_spend(nft.coin.coin_id())
                .ok_or_else(invalid)?
                .solution,
        )?;
        if launcher.parent_coin_info != did.coin.coin_id()
            || !spend
                .children
                .iter()
                .any(|c| c.asset == ParsedAsset::Xch(launcher))
            || nft.info.p2_puzzle_hash != did.info.p2_puzzle_hash
            || nft.info.current_owner.is_some()
            || assigned.info.current_owner != Some(did.info.launcher_id)
            || assigned.info.p2_puzzle_hash != output.memos.p2_puzzle_hash
            || assigned.coin.amount != 1
            || nft.coin.amount != 1
            || sol.amount != 1
        {
            return Err(invalid());
        }
        let approval_error = || {
            DriverError::Custom("missing or inconsistent DID approval for NFT assignment".into())
        };
        let mut transfers = self.delegated[&nft.coin.coin_id()]
            .iter()
            .filter_map(Condition::as_transfer_nft);
        let transfer = transfers.next().ok_or_else(approval_error)?;
        if transfers.next().is_some()
            || transfer.launcher_id != Some(did.info.launcher_id)
            || transfer.singleton_inner_puzzle_hash != Some(did.info.inner_puzzle_hash().into())
            || !transfer.trade_prices.is_empty()
        {
            return Err(approval_error());
        }
        let assignment = crate::assignment_puzzle_announcement_id(nft.coin.puzzle_hash, transfer);
        let approval = announcement_id(did.coin.puzzle_hash, nft.info.launcher_id);
        let mut announced = false;
        let mut asserted = false;
        for c in &self.delegated[&did.coin.coin_id()] {
            match c {
                Condition::CreatePuzzleAnnouncement(c) => {
                    // The SDK can emit this once for minting and again for assignment.
                    if c.message.as_ref() != nft.info.launcher_id.as_ref() {
                        return Err(approval_error());
                    }
                    announced = true;
                }
                Condition::AssertPuzzleAnnouncement(c) => {
                    if c.announcement_id != assignment {
                        return Err(approval_error());
                    }
                    asserted = true;
                }
                _ => {}
            }
        }
        if !announced
            || !asserted
            || !assertions.swap_remove(&approval)
            || !assertions.swap_remove(&assignment)
            || !assertions.is_empty()
        {
            return Err(approval_error());
        }
        tx.did_nft_mints.push(DidNftMint {
            did_launcher_id: did.info.launcher_id,
            nft_launcher_id: nft.info.launcher_id,
        });
        tx.unsupported_coin_ids
            .retain(|id| *id != nft.info.launcher_id);
        Ok(())
    }
}
