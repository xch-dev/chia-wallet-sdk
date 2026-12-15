//! Clear signing of revocable CAT spends that run the TAIL, which is only verified if the vault's TAIL message can't
//! be consumed by a path of the coin that doesn't run the TAIL.

use anyhow::Result;
use chia_consensus::validation_error::ErrorCode;
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::Memos;
use chia_sdk_test::{Simulator, SimulatorError};
use chia_sdk_types::{
    Condition, Conditions, MessageFlags, MessageSide,
    conditions::ReceiveMessage,
    puzzles::{EverythingWithSingletonTailArgs, EverythingWithSingletonTailSolution},
};
use clvm_utils::ToTreeHash;
use clvmr::NodePtr;
use rstest::rstest;

use super::tests::{cat_asset_flow, issue_revocable_cat, xch_asset_flow};
use crate::{
    Action, Cat, CatInfo, CatSpend, Delta, Id, Issuance, P2ConditionsOrSingleton,
    P2ConditionsOrSingletonVersion, P2Singleton, ParsedAsset, Puzzle, Reveals, Spend, SpendContext,
    SpendKind, Spends, TestVault, TransactionData, VaultTransaction, VerifiedSpend,
    parse_delegated_spend, parse_vault_message, parse_vault_transaction,
};

const AMOUNT: u64 = 10;

struct Setup {
    sim: Simulator,
    ctx: SpendContext,
    alice: TestVault,
    tail_spend: Spend,
    /// A puzzle that outputs its solution, which stands in for a holder (or issuer) other than the vault.
    other_puzzle: NodePtr,
    other_puzzle_hash: Bytes32,
}

impl Setup {
    fn new() -> Result<Self> {
        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();

        // The vault keeps some XCH after issuing, to receive the melted value as change.
        let alice = TestVault::mint(&mut sim, &mut ctx, AMOUNT + 1)?;

        let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
            alice.info.launcher_id,
            Bytes::default(),
        ))?;
        let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
            alice.info.custody_hash.into(),
        ))?;

        let other_puzzle = ctx.alloc(&1)?;
        let other_puzzle_hash = ctx.tree_hash(other_puzzle).into();

        Ok(Self {
            sim,
            ctx,
            alice,
            tail_spend: Spend::new(tail_puzzle, tail_solution),
            other_puzzle,
            other_puzzle_hash,
        })
    }

    fn id(cat: Cat) -> Id {
        Id::Existing(cat.info.asset_id)
    }

    fn issue_action(&self, hidden_puzzle_hash: Bytes32) -> Action {
        Action::issue_cat(self.tail_spend, Some(hidden_puzzle_hash), AMOUNT)
    }

    /// Issues the revocable CAT to the vault, with the hidden puzzle hash.
    fn issue(&mut self, hidden_puzzle_hash: Bytes32) -> Result<Cat> {
        issue_revocable_cat(
            &mut self.sim,
            &mut self.ctx,
            &self.alice,
            hidden_puzzle_hash,
            AMOUNT,
        )
    }

    /// Issues the revocable CAT, with the vault as the issuer, and sends it to the other puzzle. Also returns the
    /// spend of the coin's parent.
    fn issue_to_holder(&mut self) -> Result<(Cat, CoinSpend)> {
        let cat = self.issue(self.alice.p2_puzzle_hash)?;

        let mut spends = Spends::new(self.alice.p2_puzzle_hash);
        spends.add(cat);

        let result = self.alice.custom_spend(
            &mut self.sim,
            &mut self.ctx,
            &[Action::send(
                Self::id(cat),
                self.other_puzzle_hash,
                AMOUNT,
                Memos::None,
            )],
            spends,
            Conditions::new(),
        )?;

        let held = result.outputs.cats[0][0];
        let parent_spend = result
            .spend_bundle
            .coin_spends
            .into_iter()
            .find(|coin_spend| coin_spend.coin.coin_id() == held.coin.parent_coin_info)
            .expect("the parent is spent");

        Ok((held, parent_spend))
    }

    fn xch_coin(&self) -> Coin {
        self.sim.unspent_coins(self.alice.p2_puzzle_hash, false)[0]
    }

    fn melt_action(&self, cat: Cat) -> Action {
        Action::run_tail(Self::id(cat), self.tail_spend, Delta::new(0, AMOUNT))
    }

    /// Revokes the holder's coin and melts it, the way the action system does.
    fn revoke_and_melt(&mut self, cat: Cat) -> Result<TransactionData> {
        let mut spends = Spends::new(self.alice.p2_puzzle_hash);
        spends.add_for_revocation(cat)?;
        spends.add(self.xch_coin());

        let action = self.melt_action(cat);
        self.alice.partial_custom_spend(
            &mut self.sim,
            &mut self.ctx,
            &[action],
            spends,
            Conditions::new(),
        )
    }

    /// Parses the transaction, revealing the nonces and the spends of coins from earlier transactions.
    fn parse(
        &mut self,
        result: &TransactionData,
        nonces: &[usize],
        earlier_spends: &[CoinSpend],
    ) -> Result<VaultTransaction> {
        let coin_spends: Vec<CoinSpend> = result
            .spend_bundle
            .coin_spends
            .iter()
            .chain(earlier_spends)
            .cloned()
            .collect();
        let mut reveals = Reveals::from_coin_spends(&mut self.ctx, &coin_spends)?;

        for &nonce in nonces {
            reveals.reveal_vault_nonce(nonce);
        }

        Ok(parse_vault_transaction(
            reveals,
            &mut self.ctx,
            self.alice.info.launcher_id,
            result.delegated_spend,
        )?)
    }

    /// The conditions with which the other puzzle consumes the vault's message to the coin.
    fn receive_message(
        &mut self,
        result: &TransactionData,
        coin_id: Bytes32,
    ) -> Result<Conditions> {
        let message = parse_delegated_spend(&self.ctx, result.delegated_spend)?
            .into_iter()
            .filter_map(|condition| match condition {
                Condition::SendMessage(message) => Some(message),
                _ => None,
            })
            .map(|message| parse_vault_message(&self.ctx, message))
            .find(|message| {
                message
                    .as_ref()
                    .is_ok_and(|message| message.spent_coin_id == coin_id)
            })
            .expect("the vault sends the coin a message")?;

        let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
            | MessageFlags::COIN.encode(MessageSide::Receiver);
        let sender_puzzle_hash = self.ctx.alloc(&result.vault_spend.coin.puzzle_hash)?;

        let mut conditions = Conditions::new();
        conditions.push(ReceiveMessage::new(
            mode,
            message.data,
            vec![sender_puzzle_hash],
        ));
        Ok(conditions)
    }
}

fn only_issuance(tx: &VaultTransaction) -> &Issuance {
    assert_eq!(tx.issuances.len(), 1);
    &tx.issuances[0]
}

fn cat_info(spend: &VerifiedSpend) -> CatInfo {
    let ParsedAsset::Cat(cat) = &spend.asset else {
        panic!("the spend is of a CAT");
    };
    cat.info
}

fn is_validation_error(error: &anyhow::Error, code: ErrorCode) -> bool {
    matches!(
        error.downcast_ref::<SimulatorError>(),
        Some(SimulatorError::Validation(actual)) if *actual == code
    )
}

/// The holder's coin is revoked into a child that the vault controls with both paths, and the child runs the TAIL. So
/// the melt is verified, and every asset flow is accounted for.
#[test]
fn test_clear_signing_revoke_and_melt_is_verified() -> Result<()> {
    let mut s = Setup::new()?;
    let (cat, _) = s.issue_to_holder()?;

    let result = s.revoke_and_melt(cat)?;
    let tx = s.parse(&result, &[], &[])?;

    let issuance = only_issuance(&tx);
    assert!(issuance.verified);
    assert_eq!(issuance.extra_delta, -i64::try_from(AMOUNT)?);

    // The TAIL is run by the child of the revoked coin, rather than by the revoked coin itself.
    let revoked = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == cat.coin)
        .expect("the revoked coin is verified");
    assert!(revoked.revoked);

    let child = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin().coin_id() == issuance.coin_id)
        .expect("the child that runs the TAIL is verified");
    assert!(!child.revoked);
    assert_eq!(child.asset.coin().parent_coin_info, cat.coin.coin_id());

    let info = cat_info(child);
    assert_eq!(info.p2_puzzle_hash, s.alice.p2_puzzle_hash);
    assert_eq!(info.hidden_puzzle_hash, Some(s.alice.p2_puzzle_hash));

    assert!(
        tx.asset_flows
            .iter()
            .all(|flow| flow.unaccounted_amount == 0)
    );
    assert_eq!(
        cat_asset_flow(&tx.asset_flows).melted_amount,
        u128::from(AMOUNT)
    );
    assert_eq!(
        xch_asset_flow(&tx.asset_flows).issued_amount,
        u128::from(AMOUNT)
    );

    s.sim.new_transaction(result.spend_bundle)?;

    assert!(
        s.sim
            .coin_state(cat.coin.coin_id())
            .is_some_and(|state| state.spent_height.is_some())
    );
    assert!(
        s.sim
            .coin_state(issuance.coin_id)
            .is_some_and(|state| state.spent_height.is_some())
    );

    Ok(())
}

/// The holder sees the revocation in the mempool, and replaces the revocation of their coin with a spend of its p2
/// puzzle, which consumes the vault's message. The vault's messages to the child commit to its coin id, which commits
/// to its parent, puzzle hash and amount. So either the holder's spend creates the same child, and the melt still
/// happens, or the child doesn't exist and the vault's messages to it can't be received, which fails the transaction.
#[rstest]
#[case::recreates_child(true)]
#[case::keeps_the_tokens(false)]
fn test_clear_signing_revoke_and_melt_holder_race(#[case] recreates_child: bool) -> Result<()> {
    let mut s = Setup::new()?;
    let (cat, _) = s.issue_to_holder()?;

    let result = s.revoke_and_melt(cat)?;
    let tx = s.parse(&result, &[], &[])?;
    let child_id = only_issuance(&tx).coin_id;

    let child_spend = result
        .spend_bundle
        .coin_spends
        .iter()
        .find(|coin_spend| coin_spend.coin.coin_id() == child_id)
        .expect("the child is spent")
        .clone();

    let mut conditions = s.receive_message(&result, cat.coin.coin_id())?;

    let replacement = if recreates_child {
        // The revocation layer wraps the p2 puzzle's outputs, so this creates the same child as the revocation did.
        conditions =
            conditions.create_coin(s.alice.p2_puzzle_hash, child_spend.coin.amount, Memos::None);
        let solution = s.ctx.alloc(&conditions)?;

        let child_puzzle = s.ctx.alloc(&child_spend.puzzle_reveal)?;
        let child_solution = s.ctx.alloc(&child_spend.solution)?;
        let child = Cat::parse(
            &s.ctx,
            child_spend.coin,
            Puzzle::parse(&s.ctx, child_puzzle),
            child_solution,
        )?
        .expect("the child is a CAT");
        assert_eq!(child.cat.coin, child_spend.coin);

        Cat::spend_all(
            &mut s.ctx,
            &[
                CatSpend::new(cat, Spend::new(s.other_puzzle, solution)),
                CatSpend::new(
                    child.cat,
                    Spend::new(child.p2_puzzle.ptr(), child.p2_solution),
                ),
            ],
        )?;

        s.ctx.take()
    } else {
        // The holder keeps the tokens, and adds XCH to cover the value the melt would have returned as change, so that
        // the only thing wrong with the transaction is that the child doesn't exist.
        conditions = conditions.create_coin(s.other_puzzle_hash, AMOUNT, Memos::None);
        let solution = s.ctx.alloc(&conditions)?;

        Cat::spend_all(
            &mut s.ctx,
            &[CatSpend::new(cat, Spend::new(s.other_puzzle, solution))],
        )?;

        let funding = s.sim.new_coin(s.other_puzzle_hash, AMOUNT);
        let funding_solution = s.ctx.alloc(&Conditions::new())?;
        let funding_puzzle = s.ctx.serialize(&s.other_puzzle)?;
        let funding_solution = s.ctx.serialize(&funding_solution)?;

        let mut coin_spends = s.ctx.take();
        coin_spends.push(CoinSpend::new(funding, funding_puzzle, funding_solution));
        coin_spends
    };

    let coin_spends: Vec<CoinSpend> = result
        .spend_bundle
        .coin_spends
        .iter()
        .filter(|coin_spend| coin_spend.coin != cat.coin && coin_spend.coin.coin_id() != child_id)
        .cloned()
        .chain(replacement)
        .collect();

    let outcome = s
        .sim
        .new_transaction(SpendBundle::new(coin_spends, result.signature));

    if recreates_child {
        outcome?;

        // The holder's coin is spent, and the child melts it, so none of the CAT is left.
        assert!(
            s.sim
                .coin_state(child_id)
                .is_some_and(|state| state.spent_height.is_some())
        );
        assert_eq!(
            s.sim.unspent_coins(cat.coin.puzzle_hash, false).len()
                + s.sim
                    .unspent_coins(child_spend.coin.puzzle_hash, false)
                    .len(),
            0
        );
    } else {
        let error = anyhow::Error::from(outcome.expect_err("the child doesn't exist"));
        assert!(
            is_validation_error(&error, ErrorCode::MessageNotSentOrReceived),
            "{error}"
        );
    }

    Ok(())
}

/// Before the action system ran the TAIL on a child of the revoked coin, it ran it on the revoked coin itself. The
/// holder could then spend the coin with its p2 puzzle instead, consuming the TAIL's message without running the
/// TAIL. So the melt isn't verified, and the melted amount is left unaccounted for. Revealing the coin's parent doesn't
/// change that, since it's a CAT, so the coin can be spent without running the TAIL.
#[rstest]
#[case::parent_unrevealed(false)]
#[case::parent_revealed(true)]
fn test_clear_signing_revoke_and_melt_directly_isnt_verified(
    #[case] reveal_parent: bool,
) -> Result<()> {
    let mut s = Setup::new()?;
    let (cat, parent_spend) = s.issue_to_holder()?;

    let mut spends = Spends::new(s.alice.p2_puzzle_hash);
    spends.add_for_revocation(cat)?;
    spends.add(s.xch_coin());

    // The action system no longer runs the TAIL on a revocation spend, so the revocation is only marked once the TAIL
    // has been added to its conditions.
    let id = Setup::id(cat);
    spends.cats[&id].items[0].revoke = false;
    let action = s.melt_action(cat);
    let deltas = spends.apply(&mut s.ctx, &[action])?;
    spends.cats[&id].items[0].revoke = true;
    assert_eq!(spends.cats[&id].items.len(), 1);

    let result = s.alice.partial_applied_spend(
        &mut s.sim,
        &mut s.ctx,
        spends,
        &deltas,
        Conditions::new(),
    )?;
    let earlier_spends = if reveal_parent {
        vec![parent_spend]
    } else {
        vec![]
    };
    let tx = s.parse(&result, &[], &earlier_spends)?;

    let issuance = only_issuance(&tx);
    assert_eq!(issuance.coin_id, cat.coin.coin_id());
    assert_eq!(issuance.extra_delta, -i64::try_from(AMOUNT)?);
    assert!(!issuance.verified);

    let cat_flow = cat_asset_flow(&tx.asset_flows);
    assert_eq!(cat_flow.melted_amount, 0);
    assert_eq!(cat_flow.unaccounted_amount, u128::from(AMOUNT));

    // It's still a valid transaction.
    s.sim.new_transaction(result.spend_bundle)?;

    Ok(())
}

/// Whose p2 puzzle the hidden puzzle hash of a coin that the vault holds is.
#[derive(Debug, Clone, Copy)]
enum Issuer {
    /// The vault's own p2 puzzle, which the coin is also held with.
    SameP2Puzzle,
    /// Another p2 puzzle of the vault, whose nonce is revealed.
    RevealedNonce,
    /// Another p2 puzzle of the vault, whose nonce isn't revealed, so it can't be known to be the vault's.
    UnrevealedNonce,
    /// A p2 puzzle of another vault.
    OtherVault,
    /// A [`P2ConditionsOrSingleton`] of the vault, whose fixed path could revoke the coin without the vault.
    P2ConditionsOrSingleton,
    /// A puzzle that can output anything.
    Other,
}

/// A coin that the vault holds is melted with its p2 puzzle. If its hidden puzzle is also known to be the vault's,
/// both paths only output what the vault's message commits to, so the melt is verified and the spend's fee is trusted.
/// Otherwise the issuer could revoke the coin instead, without running the TAIL or reserving the fee.
#[rstest]
#[case::same_p2_puzzle(Issuer::SameP2Puzzle, true)]
#[case::revealed_nonce(Issuer::RevealedNonce, true)]
#[case::unrevealed_nonce(Issuer::UnrevealedNonce, false)]
#[case::other_vault(Issuer::OtherVault, false)]
#[case::p2_conditions_or_singleton(Issuer::P2ConditionsOrSingleton, false)]
#[case::other(Issuer::Other, false)]
fn test_clear_signing_melt_vault_held_revocable_cat(
    #[case] issuer: Issuer,
    #[case] bound: bool,
) -> Result<()> {
    let mut s = Setup::new()?;

    let other_nonce = P2Singleton::new(s.alice.info.launcher_id, 1)
        .tree_hash()
        .into();
    let hidden_puzzle_hash = match issuer {
        Issuer::SameP2Puzzle => s.alice.p2_puzzle_hash,
        Issuer::RevealedNonce | Issuer::UnrevealedNonce => other_nonce,
        Issuer::OtherVault => P2Singleton::new(Bytes32::new([7; 32]), 0)
            .tree_hash()
            .into(),
        Issuer::P2ConditionsOrSingleton => P2ConditionsOrSingleton::from_quoted_conditions_hash(
            s.alice.info.launcher_id,
            0,
            Bytes32::new([1; 32]),
            P2ConditionsOrSingletonVersion::FixedPuzzleMember,
        )
        .tree_hash()
        .into(),
        Issuer::Other => s.other_puzzle_hash,
    };
    let nonces: &[usize] = if matches!(issuer, Issuer::RevealedNonce) {
        &[1]
    } else {
        &[]
    };

    let cat = s.issue(hidden_puzzle_hash)?;
    let id = Setup::id(cat);

    let mut spends = Spends::new(s.alice.p2_puzzle_hash);
    spends.add(cat);
    spends.add(s.xch_coin());

    let action = s.melt_action(cat);
    let deltas = spends.apply(&mut s.ctx, &[action])?;

    // The coin runs the TAIL itself, since it isn't revoked, and reserves a fee that only it pays.
    let SpendKind::Conditions(spend) = &mut spends.cats[&id].items[0].kind else {
        unreachable!("the CAT is spent with conditions");
    };
    spend.add_conditions(Conditions::new().reserve_fee(1));

    let result = s.alice.partial_applied_spend(
        &mut s.sim,
        &mut s.ctx,
        spends,
        &deltas,
        Conditions::new(),
    )?;
    let tx = s.parse(&result, nonces, &[])?;

    let issuance = only_issuance(&tx);
    assert_eq!(issuance.coin_id, cat.coin.coin_id());
    assert_eq!(issuance.verified, bound);
    assert_eq!(tx.reserved_fee, u64::from(bound));

    let unaccounted = if bound { 0 } else { u128::from(AMOUNT) };
    assert_eq!(
        cat_asset_flow(&tx.asset_flows).unaccounted_amount,
        unaccounted
    );

    Ok(())
}

/// The eve coin of an issuance has no CAT lineage to prove, so every spend of it must run the TAIL, and the issuance is
/// verified even if the issuer's path isn't the vault's.
#[test]
fn test_clear_signing_revocable_eve_issuance_is_verified() -> Result<()> {
    let mut s = Setup::new()?;

    let action = s.issue_action(s.other_puzzle_hash);
    let result = s.alice.partial_spend(&mut s.sim, &mut s.ctx, &[action])?;
    let tx = s.parse(&result, &[], &[])?;

    let issuance = only_issuance(&tx);
    assert!(issuance.verified);
    assert_eq!(issuance.extra_delta, 0);

    let eve = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin().coin_id() == issuance.coin_id)
        .expect("the eve coin is verified");
    assert_eq!(cat_info(eve).hidden_puzzle_hash, Some(s.other_puzzle_hash));

    s.sim.new_transaction(result.spend_bundle)?;

    Ok(())
}
