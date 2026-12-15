use chia_protocol::{Bytes32, Coin, CoinSpend};
use chia_puzzle_types::{Memos, cat::CatSolution};
use chia_sdk_types::{
    Condition, Conditions, announcement_id,
    conditions::{AssertCoinAnnouncement, CreatePuzzleAnnouncement},
    puzzles::{
        ConditionsWithFeeAnnounceArgs, ConditionsWithFeeAnnounceSolution,
        CredentialRestrictionSolution,
    },
};
use clvm_traits::{FromClvm, ToClvm, clvm_list};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{
    Cat, CatLayer, CredentialRestriction, CredentialRestrictionLayer, DriverError, Layer, Puzzle,
    Spend, SpendContext, Vc, VcAuthorization, VcProofs, cr_create_coin_announcement_message,
    vc_authorization_message,
};

/// A spend of a credential-restricted CAT (CR-CAT), parsed from a coin spend.
///
/// A CR-CAT spend must be authorized by a verifiable credential (VC), which is spent in the same
/// bundle. chia-blockchain's wallet leaves the VC fields of the credential restriction layer's
/// solution empty when it offers CR-CATs, and the taker authorizes them with its own VC. Use
/// [`CrCatSpend::is_authorized`] to find such spends, and [`CrCatSpend::authorize`] to fill in
/// the VC fields.
#[derive(Debug, Clone)]
pub struct CrCatSpend {
    /// The CR-CAT that was spent.
    pub cat: Cat,
    /// The p2 puzzle inside the credential restriction layer.
    pub p2_puzzle: Puzzle,
    /// The solution to the p2 puzzle.
    pub p2_solution: NodePtr,
    /// The solution of the credential restriction layer, other than the inner solution.
    pub solution: CredentialRestrictionSolution<NodePtr, NodePtr, NodePtr>,
    /// The CR-CATs created by the spend.
    pub children: Vec<Cat>,
}

impl CrCatSpend {
    /// Parses a CR-CAT spend, returning [`None`] if the coin isn't a CR-CAT (or is a revocable
    /// CAT, whose credential restriction layer isn't supported here).
    pub fn parse(
        allocator: &mut Allocator,
        coin: Coin,
        puzzle: Puzzle,
        solution: NodePtr,
    ) -> Result<Option<Self>, DriverError> {
        let Some(parsed) = Cat::parse(allocator, coin, puzzle, solution)? else {
            return Ok(None);
        };

        if parsed.cat.info.credential_restriction.is_none() || parsed.revoked {
            return Ok(None);
        }

        let cat_solution = CatLayer::<Puzzle>::parse_solution(allocator, solution)?;
        let cr_solution = CredentialRestrictionSolution::<NodePtr, NodePtr, NodePtr>::from_clvm(
            allocator,
            cat_solution.inner_puzzle_solution,
        )?;

        let children = Cat::parse_children(allocator, coin, puzzle, solution)?.unwrap_or_default();

        Ok(Some(Self {
            cat: parsed.cat,
            p2_puzzle: parsed.p2_puzzle,
            p2_solution: parsed.p2_solution,
            solution: cr_solution,
            children,
        }))
    }

    /// Parses a CR-CAT spend from a [`CoinSpend`]. See [`CrCatSpend::parse`].
    pub fn parse_coin_spend(
        allocator: &mut Allocator,
        coin_spend: &CoinSpend,
    ) -> Result<Option<Self>, DriverError> {
        let puzzle = coin_spend.puzzle_reveal.to_clvm(allocator)?;
        let puzzle = Puzzle::parse(allocator, puzzle);
        let solution = coin_spend.solution.to_clvm(allocator)?;
        Self::parse(allocator, coin_spend.coin, puzzle, solution)
    }

    /// Whether the spend has been authorized by a verifiable credential. This doesn't check that
    /// the authorization is valid, or that the VC is spent.
    ///
    /// Like chia-blockchain, a spend is considered unauthorized if it doesn't specify the VC's
    /// inner puzzle hash.
    pub fn is_authorized(&self) -> bool {
        self.solution.vc_inner_puzzle_hash.is_some()
    }

    /// The credential restriction of the CR-CAT.
    pub fn credential_restriction(&self) -> CredentialRestriction {
        self.cat
            .info
            .credential_restriction
            .expect("CR-CAT spends have a credential restriction")
    }

    /// The puzzle announcement the authorizing VC must make.
    pub fn vc_announcement(&self) -> CreatePuzzleAnnouncement {
        CreatePuzzleAnnouncement::new(vc_authorization_message(self.cat.coin.coin_id()).into())
    }

    /// The coin announcements the credential restriction layer makes for the children. The VC
    /// can assert these to make sure that it only authorizes a spend that creates them.
    pub fn child_assertions(&self) -> Vec<AssertCoinAnnouncement> {
        self.children
            .iter()
            .map(|child| {
                AssertCoinAnnouncement::new(announcement_id(
                    self.cat.coin.coin_id(),
                    cr_create_coin_announcement_message(
                        child.info.p2_puzzle_hash,
                        child.coin.amount,
                    ),
                ))
            })
            .collect()
    }

    /// Replaces the VC fields of the CR-CAT's coin spend with the authorization, returning the
    /// new coin spend. The puzzle and the rest of the solution are unchanged, so signatures on
    /// the p2 spend stay valid.
    pub fn authorize(
        ctx: &mut SpendContext,
        coin_spend: &CoinSpend,
        authorization: VcAuthorization,
    ) -> Result<CoinSpend, DriverError> {
        let solution = coin_spend.solution.to_clvm(ctx)?;
        let mut cat_solution = CatSolution::<NodePtr>::from_clvm(ctx, solution)?;

        cat_solution.inner_puzzle_solution = CredentialRestrictionLayer::authorize_solution(
            ctx,
            cat_solution.inner_puzzle_solution,
            authorization,
        )?;

        Ok(CoinSpend::new(
            coin_spend.coin,
            coin_spend.puzzle_reveal.clone(),
            ctx.serialize(&cat_solution)?,
        ))
    }
}

impl VcAuthorization {
    /// The authorization of a CR-CAT spend by a verifiable credential, revealing the proofs that
    /// the CR-CAT's [`ProofsChecker`](crate::ProofsChecker) requires.
    ///
    /// Returns [`None`] if the VC's proof provider isn't authorized, the proofs checker isn't a
    /// [`ProofsChecker`](crate::ProofsChecker), the proofs don't have each of its flags, or the
    /// proofs aren't the VC's.
    pub fn from_vc(
        ctx: &mut SpendContext,
        vc: &Vc,
        proofs: &VcProofs,
        restriction: CredentialRestriction,
    ) -> Result<Option<Self>, DriverError> {
        if !restriction
            .authorized_providers(ctx)?
            .contains(&vc.proof_provider())
        {
            return Ok(None);
        }

        let Some(checker) = restriction.flags_proofs_checker(ctx)? else {
            return Ok(None);
        };

        if vc.proof_hash() != Some(proofs.tree_hash()?.into())
            || !checker.flags().iter().all(|flag| {
                proofs
                    .key_value_pairs()
                    .get(flag)
                    .is_some_and(|value| value == crate::ProofsChecker::FLAG_VALUE)
            })
        {
            return Ok(None);
        }

        let proof_of_inclusions = proofs.prove_keys(ctx, checker.flags())?;

        Ok(Some(Self::new(
            proof_of_inclusions,
            NodePtr::NIL,
            vc.proof_provider(),
            vc.launcher_id(),
            vc.credential_inner_puzzle_hash(),
        )))
    }
}

/// The result of [`authorize_cr_cat_spends`].
#[derive(Debug, Clone)]
pub struct CrCatAuthorizations {
    /// The coin spends, in the same order, with the CR-CAT spends that were authorized replaced.
    pub coin_spends: Vec<CoinSpend>,
    /// The CR-CAT spends that were authorized.
    pub authorized: Vec<CrCatSpend>,
    /// The conditions the VC must output in the same spend bundle: a puzzle announcement for each
    /// authorized CR-CAT, and assertions of the coins each one creates.
    pub vc_conditions: Conditions,
}

/// Authorizes each CR-CAT spend in `coin_spends` that isn't authorized yet, with the
/// authorization returned by `authorize`. Spends for which it returns [`None`] are left as is.
///
/// This is what the taker of an offer involving CR-CATs does, like chia-blockchain's
/// `VCWallet.add_vc_authorization`: the maker's spends of offered CR-CATs, the settlement coins
/// of offered CR-CATs, and the taker's spends of requested CR-CATs are all authorized by the
/// taker's VC. The VC must then be spent with [`CrCatAuthorizations::vc_conditions`].
///
/// Only the VC fields of the solutions change, so signatures on the spends stay valid.
pub fn authorize_cr_cat_spends<F>(
    ctx: &mut SpendContext,
    coin_spends: Vec<CoinSpend>,
    mut authorize: F,
) -> Result<CrCatAuthorizations, DriverError>
where
    F: FnMut(&mut SpendContext, &CrCatSpend) -> Result<Option<VcAuthorization>, DriverError>,
{
    let mut result = CrCatAuthorizations {
        coin_spends: Vec::with_capacity(coin_spends.len()),
        authorized: Vec::new(),
        vc_conditions: Conditions::new(),
    };

    for coin_spend in coin_spends {
        let Some(cr_cat_spend) = CrCatSpend::parse_coin_spend(ctx, &coin_spend)? else {
            result.coin_spends.push(coin_spend);
            continue;
        };

        if cr_cat_spend.is_authorized() {
            result.coin_spends.push(coin_spend);
            continue;
        }

        let Some(authorization) = authorize(ctx, &cr_cat_spend)? else {
            result.coin_spends.push(coin_spend);
            continue;
        };

        result
            .coin_spends
            .push(CrCatSpend::authorize(ctx, &coin_spend, authorization)?);

        let mut vc_conditions = std::mem::take(&mut result.vc_conditions).with(
            Condition::CreatePuzzleAnnouncement(cr_cat_spend.vc_announcement()),
        );

        for assertion in cr_cat_spend.child_assertions() {
            vc_conditions = vc_conditions.with(Condition::AssertCoinAnnouncement(assertion));
        }

        result.vc_conditions = vc_conditions;
        result.authorized.push(cr_cat_spend);
    }

    Ok(result)
}

/// The "pending approval" inner puzzle of credential-restricted CATs (CR-CATs).
///
/// chia-blockchain's wallet sends CR-CATs to this puzzle (wrapped in the credential restriction
/// layer) instead of directly to a recipient that might not have a verifiable credential (VC) yet.
/// That includes the CR-CATs requested by an offer. The puzzle can be spent by anyone, but it only
/// creates a coin of [`amount`](Self::amount) to [`target_puzzle_hash`](Self::target_puzzle_hash),
/// hinted to it, and the spend must still be authorized by a VC. The recipient claims it once they
/// have one.
///
/// The puzzle is `conditions_w_fee_announce.clsp`, curried with the `CREATE_COIN` condition. Its
/// solution is a nonce, which it makes a coin announcement of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingApproval {
    /// The puzzle hash that the CR-CAT is being sent to.
    pub target_puzzle_hash: Bytes32,
    /// The amount of the CR-CAT coin.
    pub amount: u64,
}

impl PendingApproval {
    /// Creates a [`PendingApproval`].
    pub fn new(target_puzzle_hash: Bytes32, amount: u64) -> Self {
        Self {
            target_puzzle_hash,
            amount,
        }
    }

    fn conditions(&self) -> PendingConditions {
        vec![clvm_list!(
            51,
            self.target_puzzle_hash,
            self.amount,
            vec![self.target_puzzle_hash]
        )]
    }

    /// Constructs the puzzle.
    pub fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(ConditionsWithFeeAnnounceArgs::new(self.conditions()))
    }

    /// The spend of the puzzle, which makes a coin announcement of the nonce.
    pub fn spend(&self, ctx: &mut SpendContext, nonce: Bytes32) -> Result<Spend, DriverError> {
        let puzzle = self.construct_puzzle(ctx)?;
        let solution = ctx.alloc(&ConditionsWithFeeAnnounceSolution { nonce })?;
        Ok(Spend::new(puzzle, solution))
    }

    /// Parses a [`PendingApproval`] from a puzzle, returning [`None`] if it isn't one.
    pub fn parse(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(curried) = puzzle.as_curried() else {
            return Ok(None);
        };

        if curried.mod_hash != chia_puzzles::CONDITIONS_W_FEE_ANNOUNCE_HASH.into() {
            return Ok(None);
        }

        let Ok(args) =
            ConditionsWithFeeAnnounceArgs::<Vec<Condition>>::from_clvm(allocator, curried.args)
        else {
            return Ok(None);
        };

        let [Condition::CreateCoin(create_coin)] = args.conditions.as_slice() else {
            return Ok(None);
        };

        let pending = Self::new(create_coin.puzzle_hash, create_coin.amount);

        // The memos must be exactly the target puzzle hash for the puzzle hash to match
        if pending.tree_hash() != curried.curried_puzzle_hash {
            return Ok(None);
        }

        if !matches!(create_coin.memos, Memos::Some(_)) {
            return Ok(None);
        }

        Ok(Some(pending))
    }
}

type PendingConditions = Vec<(i32, (Bytes32, (u64, (Vec<Bytes32>, ()))))>;

impl ToTreeHash for PendingApproval {
    fn tree_hash(&self) -> TreeHash {
        use chia_sdk_types::Mod;
        ConditionsWithFeeAnnounceArgs::new(self.conditions()).curry_tree_hash()
    }
}

#[cfg(test)]
mod tests {
    use chia_protocol::SpendBundle;
    use chia_puzzle_types::{
        LineageProof,
        offer::{NotarizedPayment, Payment},
    };
    use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
    use chia_sdk_types::Conditions;
    use hex_literal::hex;

    use crate::{AssetInfo, CatInfo, CatSpend, Offer, ProofsChecker, RequestedPayments};

    use super::*;

    fn restriction(ctx: &mut SpendContext) -> anyhow::Result<CredentialRestriction> {
        Ok(CredentialRestriction::from_flags(
            ctx,
            &[Bytes32::new([1; 32])],
            &ProofsChecker::new(vec!["flag".to_string()]),
        )?)
    }

    /// The vector was generated with chia-blockchain's `PendingApprovalPuzzle`.
    #[test]
    fn test_pending_approval_matches_reference() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let pending = PendingApproval::new(Bytes32::new([4; 32]), 1000);
        let expected = TreeHash::new(hex!(
            "bbccd102f99e50383171fa6459362b56a9f4540fe813c37ec49ab4e665aba76e"
        ));
        assert_eq!(pending.tree_hash(), expected);

        let puzzle = pending.construct_puzzle(&mut ctx)?;
        assert_eq!(ctx.tree_hash(puzzle), expected);
        assert_eq!(
            PendingApproval::parse(&ctx, Puzzle::parse(&ctx, puzzle))?,
            Some(pending)
        );

        // It creates the coin to the target, hinted to it, and announces the nonce
        let spend = pending.spend(&mut ctx, Bytes32::new([5; 32]))?;
        let output = ctx.run(spend.puzzle, spend.solution)?;
        let conditions: Vec<Condition> = ctx.extract(output)?;
        assert_eq!(conditions.len(), 2);
        let announcement = conditions[0]
            .as_create_coin_announcement()
            .expect("the first condition is the nonce announcement");
        assert_eq!(announcement.message.as_ref(), [5; 32]);
        let create_coin = conditions[1]
            .as_create_coin()
            .expect("the second condition creates the coin");
        assert_eq!(create_coin.puzzle_hash, Bytes32::new([4; 32]));
        assert_eq!(create_coin.amount, 1000);

        Ok(())
    }

    /// Ported from `test_proofs_checker_and_pending_approval_match_failures` in chia-blockchain's
    /// `test_cr_cat_drivers_edge_cases.py`.
    #[test]
    fn test_pending_approval_parse_failures() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let acs = ctx.alloc(&1)?;
        assert_eq!(
            PendingApproval::parse(&ctx, Puzzle::parse(&ctx, acs))?,
            None
        );

        // Wrong curried conditions
        let not_conditions = ctx.curry(ConditionsWithFeeAnnounceArgs::new(1))?;
        let two_remarks = ctx.curry(ConditionsWithFeeAnnounceArgs::new([
            clvm_list!(1, "x"),
            clvm_list!(1, "y"),
        ]))?;
        let one_remark = ctx.curry(ConditionsWithFeeAnnounceArgs::new([clvm_list!(
            1,
            "not create coin"
        )]))?;
        let no_hint = ctx.curry(ConditionsWithFeeAnnounceArgs::new([clvm_list!(
            51,
            Bytes32::default(),
            1
        )]))?;

        for puzzle in [not_conditions, two_remarks, one_remark, no_hint] {
            assert_eq!(
                PendingApproval::parse(&ctx, Puzzle::parse(&ctx, puzzle))?,
                None
            );
        }

        Ok(())
    }

    fn cr_cat(ctx: &mut SpendContext, p2_puzzle_hash: Bytes32, amount: u64) -> anyhow::Result<Cat> {
        let restriction = restriction(ctx)?;
        let info = CatInfo::new(Bytes32::new([9; 32]), None, p2_puzzle_hash)
            .with_credential_restriction(Some(restriction));
        Ok(Cat::new(
            Coin::new(Bytes32::new([8; 32]), info.puzzle_hash().into(), amount),
            Some(LineageProof {
                parent_parent_coin_info: Bytes32::default(),
                parent_inner_puzzle_hash: Bytes32::default(),
                parent_amount: amount,
            }),
            info,
        ))
    }

    /// Ported from `test_crcat_is_cr_cat_and_spend_errors` in chia-blockchain's
    /// `test_cr_cat_drivers_edge_cases.py`, along with the parsing of CR-CAT spends and children
    /// done by `CRCATSpend.from_coin_spend`.
    #[test]
    fn test_cr_cat_spend_parse_and_authorize() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let acs = ctx.alloc(&1)?;
        let acs_hash: Bytes32 = ctx.tree_hash(acs).into();
        let cat = cr_cat(&mut ctx, acs_hash, 100)?;

        // A plain CAT, and a non-CAT, aren't CR-CATs
        let not_cat = Coin::new(Bytes32::default(), acs_hash, 1);
        let nil = ctx.alloc(&())?;
        let acs_puzzle = Puzzle::parse(&ctx, acs);
        assert!(CrCatSpend::parse(&mut ctx, not_cat, acs_puzzle, nil)?.is_none());

        let plain_info = CatInfo::new(Bytes32::new([9; 32]), None, acs_hash);
        let plain = Cat::new(
            Coin::new(Bytes32::default(), plain_info.puzzle_hash().into(), 100),
            cat.lineage_proof,
            plain_info,
        );
        let conditions = ctx.alloc(&Conditions::new().create_coin(acs_hash, 100, Memos::None))?;
        Cat::spend_all(
            &mut ctx,
            &[CatSpend::new(plain, Spend::new(acs, conditions))],
        )?;
        let plain_spend = ctx.take().remove(0);
        let mut allocator = Allocator::new();
        assert!(CrCatSpend::parse_coin_spend(&mut allocator, &plain_spend)?.is_none());

        // An unauthorized CR-CAT spend
        let conditions = ctx.alloc(
            &Conditions::new()
                .create_coin(acs_hash, 60, Memos::None)
                .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 40, Memos::None),
        )?;
        Cat::spend_all(&mut ctx, &[CatSpend::new(cat, Spend::new(acs, conditions))])?;
        let coin_spend = ctx.take().remove(0);

        let mut allocator = Allocator::new();
        let parsed = CrCatSpend::parse_coin_spend(&mut allocator, &coin_spend)?
            .expect("the spend is a CR-CAT spend");
        assert!(!parsed.is_authorized());
        assert_eq!(parsed.cat.coin, cat.coin);
        assert_eq!(parsed.cat.info.p2_puzzle_hash, acs_hash);
        assert_eq!(parsed.solution.my_coin_id, Some(cat.coin.coin_id()));
        assert_eq!(parsed.children.len(), 2);
        assert!(
            parsed
                .children
                .iter()
                .all(|child| child.info.credential_restriction == cat.info.credential_restriction)
        );
        assert_eq!(
            parsed.children[1].info.p2_puzzle_hash,
            SETTLEMENT_PAYMENT_HASH.into()
        );
        assert_eq!(
            parsed.children[1].coin.puzzle_hash,
            cat.child(SETTLEMENT_PAYMENT_HASH.into(), 40)
                .coin
                .puzzle_hash
        );
        assert_eq!(
            parsed.vc_announcement().message.as_ref(),
            vc_authorization_message(cat.coin.coin_id()).as_ref()
        );
        assert_eq!(parsed.child_assertions().len(), 2);

        // Authorizing it fills in the VC fields, without changing anything else
        let proofs = ctx.alloc(&("flag", "1"))?;
        let authorization = VcAuthorization::new(
            proofs,
            NodePtr::NIL,
            Bytes32::new([1; 32]),
            Bytes32::new([2; 32]),
            Bytes32::new([3; 32]),
        );
        let authorized = CrCatSpend::authorize(&mut ctx, &coin_spend, authorization)?;
        assert_eq!(authorized.coin, coin_spend.coin);
        assert_eq!(authorized.puzzle_reveal, coin_spend.puzzle_reveal);

        let mut allocator = Allocator::new();
        let parsed = CrCatSpend::parse_coin_spend(&mut allocator, &authorized)?
            .expect("the spend is a CR-CAT spend");
        assert!(parsed.is_authorized());
        assert_eq!(parsed.solution.provider_id, Some(Bytes32::new([1; 32])));
        assert_eq!(parsed.solution.vc_launcher_id, Some(Bytes32::new([2; 32])));
        assert_eq!(
            parsed.solution.vc_inner_puzzle_hash,
            Some(Bytes32::new([3; 32]))
        );
        assert_eq!(parsed.children.len(), 2);

        // The same spend, authorized up front
        Cat::spend_all(
            &mut ctx,
            &[
                CatSpend::new(cat, Spend::new(acs, conditions))
                    .with_vc_authorization(authorization),
            ],
        )?;
        assert_eq!(ctx.take().remove(0), authorized);

        Ok(())
    }

    /// The repro from chia-wallet-sdk#614: an offer that requests a CR-CAT, as made by
    /// chia-blockchain's wallet (paid to the pending approval puzzle of the maker's puzzle hash),
    /// failed to parse with `UnsupportedRequestedAsset`.
    #[test]
    fn test_offer_requesting_cr_cat() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let asset_id = Bytes32::new([9; 32]);
        let restriction = restriction(&mut ctx)?;
        let maker_puzzle_hash = Bytes32::new([6; 32]);
        let pending = PendingApproval::new(maker_puzzle_hash, 1000);

        let mut asset_info = AssetInfo::new();
        asset_info.insert_cat(
            asset_id,
            crate::CatAssetInfo::new(None).with_credential_restriction(Some(restriction)),
        )?;

        let memos = ctx.hint(maker_puzzle_hash)?;
        let mut requested_payments = RequestedPayments::new();
        requested_payments.cats.insert(
            asset_id,
            vec![NotarizedPayment::new(
                Bytes32::new([7; 32]),
                vec![Payment::new(pending.tree_hash().into(), 1000, memos)],
            )],
        );

        let offer = Offer::new(
            SpendBundle::new(vec![], chia_bls::Signature::default()),
            crate::OfferCoins::new(),
            requested_payments,
            asset_info,
        );
        let spend_bundle = offer.to_spend_bundle(&mut ctx)?;

        // The requested payment's puzzle is CAT -> CR -> settlement payments
        let settlement_puzzle_hash = CatInfo::new(asset_id, None, SETTLEMENT_PAYMENT_HASH.into())
            .with_credential_restriction(Some(restriction))
            .puzzle_hash();
        assert_eq!(
            spend_bundle.coin_spends[0].coin.puzzle_hash,
            settlement_puzzle_hash.into()
        );

        let parsed = Offer::from_spend_bundle(&mut ctx, &spend_bundle)?;
        let payments = &parsed.requested_payments().cats[&asset_id];
        assert_eq!(payments.len(), 1);
        assert_eq!(
            payments[0].payments[0].puzzle_hash,
            pending.tree_hash().into()
        );
        assert_eq!(parsed.requested_payments().amounts().cats[&asset_id], 1000);

        let info = parsed
            .asset_info()
            .cat(asset_id)
            .expect("the CAT has asset info");
        assert_eq!(info.credential_restriction, Some(restriction));
        assert_eq!(
            parsed.asset_info().settlement_puzzle_hash(Some(asset_id))?,
            settlement_puzzle_hash.into()
        );
        assert_eq!(
            parsed
                .asset_info()
                .settlement_asset_id(settlement_puzzle_hash.into())?,
            Some(asset_id)
        );

        Ok(())
    }

    /// A spend bundle made with chia-blockchain's CR-CAT drivers by
    /// `offers/test_data/cr_cat_offer.py`. It requests a CR-CAT the way chia-blockchain's trade
    /// manager does (paid to the pending approval puzzle of the maker's puzzle hash), and offers a
    /// CR-CAT whose spend isn't authorized by a VC yet, the way its CR-CAT wallet makes it (with
    /// proofs and a provider, but no VC inner puzzle hash).
    #[test]
    fn test_parse_reference_cr_cat_offer() -> anyhow::Result<()> {
        use chia_traits::Streamable;

        const BUNDLE: &str = include_str!("../../offers/test_data/cr_cat_offer.hex");

        let spend_bundle = SpendBundle::from_bytes(&hex::decode(BUNDLE.trim())?)?;
        let mut ctx = SpendContext::new();
        let offer = Offer::from_spend_bundle(&mut ctx, &spend_bundle)?;

        let requested_asset = Bytes32::new([10; 32]);
        let offered_asset = Bytes32::new([11; 32]);

        // The requested CR-CAT payment
        let pending = PendingApproval::new(Bytes32::new([6; 32]), 1000);
        let payments = &offer.requested_payments().cats[&requested_asset];
        assert_eq!(payments[0].nonce, Bytes32::new([7; 32]));
        assert_eq!(
            payments[0].payments[0].puzzle_hash,
            pending.tree_hash().into()
        );
        assert_eq!(
            Bytes32::new(hex!(
                "d2fe23a48b5b7a9bcb7a21425ffed7a86b0031187308209e7e617c7dc1002f3a"
            )),
            pending.tree_hash().into()
        );

        let requested_info = offer
            .asset_info()
            .cat(requested_asset)
            .expect("the requested CAT has asset info");
        let restriction = requested_info
            .credential_restriction
            .expect("the requested CAT is credential restricted");
        assert_eq!(
            restriction.authorized_providers(&ctx)?,
            vec![Bytes32::new([1; 32]), Bytes32::new([2; 32])]
        );
        assert_eq!(
            restriction.flags_proofs_checker(&ctx)?,
            Some(ProofsChecker::new(vec![
                "foo".to_string(),
                "bar".to_string()
            ]))
        );
        assert_eq!(
            offer
                .asset_info()
                .settlement_puzzle_hash(Some(requested_asset))?,
            Bytes32::new(hex!(
                "c61dfe1d7b0658f4e96257c4ee54c0827501d38c35aa30658c88a8bbc7fde3b7"
            ))
        );

        // The offered CR-CAT settlement coin is counted, and the change isn't
        let offered = &offer.offered_coins().cats[&offered_asset];
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].coin.amount, 300);
        assert_eq!(
            offered[0].coin.coin_id(),
            Bytes32::new(hex!(
                "e37afd9906876a06b5c641f767ee1942c635c0fce71fdf32a5eb86f7cec178f0"
            ))
        );
        assert_eq!(offered[0].info.credential_restriction, Some(restriction));
        assert_eq!(offer.offered_coins().amounts().cats[&offered_asset], 300);

        // The taker provides the requested CR-CAT, and is left with the offered one
        let arbitrage = offer.arbitrage();
        assert_eq!(arbitrage.offered.cats[&requested_asset], 1000);
        assert_eq!(arbitrage.requested.cats[&offered_asset], 300);

        // The maker's spend isn't authorized by a VC, which the taker must add
        let mut allocator = Allocator::new();
        let maker_spend =
            CrCatSpend::parse_coin_spend(&mut allocator, &spend_bundle.coin_spends[1])?
                .expect("the maker's spend is a CR-CAT spend");
        assert!(!maker_spend.is_authorized());
        assert_eq!(maker_spend.children.len(), 2);

        // Encoding the offer again gives the same spend bundle
        assert_eq!(offer.to_spend_bundle(&mut ctx)?, spend_bundle);

        Ok(())
    }
}
