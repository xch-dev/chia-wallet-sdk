use std::collections::HashSet;

use anyhow::Result;
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::{
    CoinProof, Memos,
    offer::{NotarizedPayment, Payment, SettlementPaymentsSolution},
    singleton::SingletonStruct,
};
use chia_puzzles::{
    NFT_METADATA_UPDATER_DEFAULT_HASH, SETTLEMENT_PAYMENT, SETTLEMENT_PAYMENT_HASH,
    SINGLETON_LAUNCHER_HASH,
};
use chia_sdk_test::Simulator;
use chia_sdk_types::{
    Condition, Conditions, MessageFlags, MessageSide, Mod, announcement_id,
    conditions::{MeltSingleton, ReceiveMessage, RunCatTail, TradePrice, TransferNft},
    puzzles::{
        EverythingWithSingletonTailArgs, EverythingWithSingletonTailSolution, P2OneOfManySolution,
        RevocationArgs, SettlementPayment,
    },
    tree_hash_notarized_payment,
};
use clvm_traits::{clvm_list, clvm_quote};
use clvm_utils::{ToTreeHash, TreeHash, tree_hash};
use clvmr::NodePtr;
use rstest::rstest;

use crate::{
    Action, AssetFlow, BURN_PUZZLE_HASH, BagAsset, BagCoin, BagFormat, BagPayment, Bulletin,
    BulletinMessage, Cat, CatInfo, CatSpend, ClawbackInfo, ClawbackPath, ClawbackV2,
    ClearSigningAsset, ClearSigningOptions, CustodyInfo, Delta, Deltas, DriverError, DropCoin,
    FeeAction, HashedPtr, Id, IssuanceKind, Layer, LinkedOffer, MetadataSingletonInfo, Nft,
    NftInfo, Offer, OfferPreSplitInfo, OptionInfo, P2ConditionsOrSingleton,
    P2ConditionsOrSingletonVersion, ParsedAsset, ParsedBagPayment, ParsedChild, Puzzle,
    RevealedP2Puzzle, Reveals, SecureTheBag, SecureTheBagInfo, SingleCatSpend, Spend, SpendContext,
    SpendKind, Spends, TestP2Puzzle, TestVault, TransactionData, TransferNftById, TransferType,
    VaultOutput, VaultTransaction, get_extra_delta_message, iter_final_children,
    parse_delegated_spend, parse_vault_transaction, parse_vault_transaction_with_options,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AssetKind {
    Xch,
    Cat,
    RevocableCat,
}

pub(super) struct IssuedAsset {
    pub(super) id: Id,
    pub(super) asset_id: Option<Bytes32>,
    pub(super) hidden_puzzle_hash: Option<Bytes32>,
}

pub(super) fn issue_asset(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &TestVault,
    asset_kind: AssetKind,
    amount: u64,
) -> Result<IssuedAsset> {
    let hidden_puzzle_hash = if matches!(asset_kind, AssetKind::RevocableCat) {
        Some(Bytes32::default())
    } else {
        None
    };

    let (id, asset_id) = if let AssetKind::Cat | AssetKind::RevocableCat = asset_kind {
        let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
            alice.info.launcher_id,
            Bytes::default(),
        ))?;
        let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
            alice.info.custody_hash.into(),
        ))?;

        let result = alice.spend(
            sim,
            ctx,
            &[Action::issue_cat(
                Spend::new(tail_puzzle, tail_solution),
                hidden_puzzle_hash,
                amount,
            )],
        )?;

        let reveals = Reveals::from_coin_spends(ctx, &result.spend_bundle.coin_spends)?;
        let tx =
            parse_vault_transaction(reveals, ctx, alice.info.launcher_id, result.delegated_spend)?;

        let asset_id = result.outputs.cats[0][0].info.asset_id;
        let id = Id::Existing(asset_id);

        assert_eq!(tx.issuances.len(), 1);

        let issuance = &tx.issuances[0];
        assert_eq!(issuance.asset_id, asset_id);
        assert_eq!(issuance.extra_delta, 0);
        assert!(issuance.verified);

        let xch = xch_asset_flow(&tx.asset_flows);
        assert_eq!(xch.issued_amount, 0);
        assert_eq!(xch.melted_amount, u128::from(amount));
        assert_eq!(xch.unaccounted_amount, 0);

        let cat = cat_asset_flow(&tx.asset_flows);
        assert_eq!(cat.issued_amount, u128::from(amount));
        assert_eq!(cat.melted_amount, 0);
        assert_eq!(
            cat.unaccounted_amount,
            if cfg!(feature = "clear-signing-core") && hidden_puzzle_hash.is_some() {
                u128::from(amount)
            } else {
                0
            }
        );

        (id, Some(asset_id))
    } else {
        (Id::Xch, None)
    };

    Ok(IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    })
}

fn check_asset(
    asset: &ParsedAsset,
    asset_id: Option<Bytes32>,
    hidden_puzzle_hash: Option<Bytes32>,
    amount: u64,
) {
    if let Some(asset_id) = asset_id {
        let ParsedAsset::Cat(cat) = asset else {
            panic!("Expected CAT child");
        };
        assert_eq!(cat.info.asset_id, asset_id);
        assert_eq!(cat.info.hidden_puzzle_hash, hidden_puzzle_hash);
    } else {
        assert!(matches!(asset, ParsedAsset::Xch(_)));
    }

    assert_eq!(asset.coin().amount, amount);
}

fn unwrap_nft(asset: &ParsedAsset) -> &Nft {
    let ParsedAsset::Nft(nft) = asset else {
        panic!("Expected NFT asset");
    };
    nft
}

pub(super) fn asset_flow(flows: &[AssetFlow], asset: ClearSigningAsset) -> Option<&AssetFlow> {
    flows.iter().find(|flow| flow.asset == asset)
}

pub(super) fn xch_asset_flow(flows: &[AssetFlow]) -> &AssetFlow {
    flows
        .iter()
        .find(|flow| matches!(flow.asset, ClearSigningAsset::Xch))
        .unwrap()
}

pub(super) fn cat_asset_flow(flows: &[AssetFlow]) -> &AssetFlow {
    flows
        .iter()
        .find(|flow| matches!(flow.asset, ClearSigningAsset::Cat { .. }))
        .unwrap()
}

fn nft_asset_flow<'a>(flows: &'a [AssetFlow], nft: &Nft) -> &'a AssetFlow {
    asset_flow(
        flows,
        ClearSigningAsset::Nft {
            launcher_id: nft.info.launcher_id,
            metadata: nft.info.metadata,
            metadata_updater_puzzle_hash: nft.info.metadata_updater_puzzle_hash,
            royalty_puzzle_hash: nft.info.royalty_puzzle_hash,
            royalty_basis_points: nft.info.royalty_basis_points,
        },
    )
    .unwrap()
}

#[rstest]
fn test_clear_signing_vault_child() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let result = alice.spend(&mut sim, &mut ctx, &[])?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        tx.vault_child,
        Some(VaultOutput::new(alice.info.custody_hash.into(), 1))
    );
    assert_eq!(tx.p2_puzzle_hashes, vec![alice.p2_puzzle_hash]);
    assert_eq!(tx.spends.len(), 0);

    Ok(())
}

#[rstest]
fn test_clear_signing_drop_coins() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let spends = Spends::new(alice.p2_puzzle_hash);
    let vault_conditions = Conditions::new().create_coin(Bytes32::default(), 0, Memos::None);
    let result = alice.custom_spend(&mut sim, &mut ctx, &[], spends, vault_conditions)?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 0);
    assert_eq!(tx.drop_coins, [DropCoin::new(Bytes32::default(), 0)]);

    Ok(())
}

#[rstest]
fn test_clear_signing_xch_funded_drop_coin() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let actions = [Action::Fee(FeeAction {
        amount: 2,
        reserved: false,
    })];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let drop_coin = DropCoin::new(Bytes32::default(), 2);
    let vault_conditions =
        Conditions::new().create_coin(drop_coin.puzzle_hash, drop_coin.amount, Memos::None);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.drop_coins, [drop_coin]);

    let xch = xch_asset_flow(&tx.asset_flows);
    assert_eq!(xch.unaccounted_amount, 0);

    Ok(())
}

#[rstest]
fn test_clear_signing_mint_two_nfts_from_drop_coin() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let actions = [Action::Fee(FeeAction {
        amount: 2,
        reserved: false,
    })];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let drop_coin = DropCoin::new(alice.p2_puzzle_hash, 2);
    let vault_conditions =
        Conditions::new().create_coin(drop_coin.puzzle_hash, drop_coin.amount, Memos::None);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;
    assert_eq!(tx.drop_coins, [drop_coin]);

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_empty_nft(), Action::mint_empty_nft()],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let xch = xch_asset_flow(&tx.asset_flows);
    assert_eq!(xch.input_amount, 2);
    assert_eq!(xch.melted_amount, 2);
    assert_eq!(xch.unaccounted_amount, 0);

    let nfts: Vec<&Nft> = tx
        .spends
        .iter()
        .filter_map(|spend| match &spend.asset {
            ParsedAsset::Nft(_) => Some(unwrap_nft(&spend.children[0].asset)),
            _ => None,
        })
        .collect();
    assert_eq!(nfts.len(), 2);

    for nft in nfts {
        assert_eq!(nft_asset_flow(&tx.asset_flows, nft).unaccounted_amount, 0);
    }

    Ok(())
}

#[rstest]
#[case(0, 0)]
#[case(10, 0)]
#[case(10, 10)]
#[case(20, 0)]
#[case(20, 10)]
#[case(20, 20)]
fn test_clear_signing_reserved_fee(
    #[case] total_fee: u64,
    #[case] reserved_fee: u64,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 50)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::Fee(FeeAction {
                amount: reserved_fee,
                reserved: true,
            }),
            Action::Fee(FeeAction {
                amount: total_fee - reserved_fee,
                reserved: false,
            }),
        ],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        asset_flow(&tx.asset_flows, ClearSigningAsset::Xch)
            .map_or(0, |flow| flow.unaccounted_amount),
        u128::from(total_fee - reserved_fee)
    );
    assert_eq!(tx.reserved_fee, reserved_fee);

    Ok(())
}

#[rstest]
fn test_clear_signing_self_transfer(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 42)?;

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 42)?;

    let memos = ctx.memos(&["Hello, world!"])?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, alice.p2_puzzle_hash, 42, memos)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];

    check_asset(&spend.asset, asset_id, hidden_puzzle_hash, 42);
    assert!(spend.clawback.is_none());
    let CustodyInfo::P2Singleton(p2_singleton) = &spend.custody else {
        panic!("Expected P2 singleton custody");
    };
    assert_eq!(p2_singleton.launcher_id, alice.info.launcher_id);
    assert_eq!(p2_singleton.nonce, 0);
    assert_eq!(p2_singleton.p2_puzzle_hash, alice.p2_puzzle_hash);
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];

    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 42);
    assert_eq!(child.asset.coin().amount, 42);
    assert_eq!(child.memos.clawback, None);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);
    assert_eq!(child.memos.human_readable_memos, vec!["Hello, world!"]);

    Ok(())
}

#[rstest]
fn test_clear_signing_intermediate_p2_singleton() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None),
            Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None),
        ],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 2);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 2);

    let child_1 = &spend.children[0];
    assert_eq!(child_1.asset.coin().amount, 1);
    assert_eq!(child_1.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    let intermediate_child = &spend.children[1];
    assert_eq!(intermediate_child.asset.coin().amount, 0);
    assert_eq!(
        intermediate_child.memos.p2_puzzle_hash,
        alice.p2_puzzle_hash
    );

    let intermediate_spend = &tx.spends[1];
    assert_eq!(intermediate_spend.children.len(), 1);
    assert_eq!(
        intermediate_spend.asset.coin().coin_id(),
        intermediate_child.asset.coin().coin_id()
    );

    let child_2 = &intermediate_spend.children[0];
    assert_eq!(child_2.asset.coin().amount, 1);
    assert_eq!(child_2.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    Ok(())
}

#[rstest]
fn test_clear_signing_intermediate_delegated_conditions(
    #[values(false, true)] asserted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let delegated_spend =
        ctx.delegated_spend(Conditions::new().create_coin(alice.p2_puzzle_hash, 1, Memos::None))?;
    let puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle).into();

    let actions = [
        Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None),
        Action::send(Id::Xch, puzzle_hash, 1, Memos::None),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let intermediate_coin = Coin::new(input_coin_id, puzzle_hash, 1);

    ctx.spend(intermediate_coin, delegated_spend)?;

    if asserted {
        spends
            .conditions
            .required
            .push(Condition::assert_concurrent_spend(
                intermediate_coin.coin_id(),
            ));
    }

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), if asserted { 2 } else { 1 });

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 2);

    let child_1 = &spend.children[0];
    assert_eq!(child_1.asset.coin().amount, 1);
    assert_eq!(child_1.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    let intermediate_child = &spend.children[1];
    assert_eq!(intermediate_child.asset.coin().amount, 1);
    assert_eq!(intermediate_child.memos.p2_puzzle_hash, puzzle_hash);

    if asserted {
        let intermediate_spend = &tx.spends[1];
        assert_eq!(intermediate_spend.children.len(), 1);
        assert_eq!(
            intermediate_spend.asset.coin().coin_id(),
            intermediate_child.asset.coin().coin_id()
        );

        let child_2 = &intermediate_spend.children[0];
        assert_eq!(child_2.asset.coin().amount, 1);
        assert_eq!(child_2.memos.p2_puzzle_hash, alice.p2_puzzle_hash);
    }

    let final_children = iter_final_children(&tx.spends);
    assert_eq!(final_children.count(), 2);

    Ok(())
}

/// A quoted conditions puzzle with a condition that clear signing can't interpret is an error if its spend is
/// asserted, rather than being left out of the transaction. `(81 -1)` is valid on chain, since consensus treats a
/// negative absolute timelock as always true.
#[rstest]
fn test_clear_signing_asserted_unparseable_delegated_conditions(
    #[values(false, true)] asserted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let trivially_true_timelock = ctx.alloc(&clvm_list!(81, -1))?;
    let delegated_spend = ctx.delegated_spend(
        Conditions::new()
            .create_coin(alice.p2_puzzle_hash, 1, Memos::None)
            .with(Condition::Other(trivially_true_timelock)),
    )?;
    let puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle).into();

    let actions = [
        Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None),
        Action::send(Id::Xch, puzzle_hash, 1, Memos::None),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let intermediate_coin = Coin::new(input_coin_id, puzzle_hash, 1);

    ctx.spend(intermediate_coin, delegated_spend)?;

    if asserted {
        spends
            .conditions
            .required
            .push(Condition::assert_concurrent_spend(
                intermediate_coin.coin_id(),
            ));
    }

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    if asserted {
        assert!(matches!(tx, Err(DriverError::InvalidDelegatedSpendFormat)));
    } else {
        assert_eq!(tx?.spends.len(), 1);
    }

    Ok(())
}

#[rstest]
fn test_clear_signing_chained_delegated_conditions(
    #[values(false, true)] root_asserted: bool,
    #[values(false, true)] chained_asserted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let chained_delegated_spend =
        ctx.delegated_spend(Conditions::new().create_coin(alice.p2_puzzle_hash, 1, Memos::None))?;
    let chained_puzzle_hash = tree_hash(&ctx, chained_delegated_spend.puzzle).into();

    let root_delegated_spend =
        ctx.delegated_spend(Conditions::new().create_coin(chained_puzzle_hash, 1, Memos::None))?;
    let root_puzzle_hash = tree_hash(&ctx, root_delegated_spend.puzzle).into();

    let actions = [
        Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None),
        Action::send(Id::Xch, root_puzzle_hash, 1, Memos::None),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let root_coin = Coin::new(input_coin_id, root_puzzle_hash, 1);
    let chained_coin = Coin::new(root_coin.coin_id(), chained_puzzle_hash, 1);

    ctx.spend(root_coin, root_delegated_spend)?;
    ctx.spend(chained_coin, chained_delegated_spend)?;

    if root_asserted {
        spends
            .conditions
            .required
            .push(Condition::assert_concurrent_spend(root_coin.coin_id()));
    }

    if chained_asserted {
        spends
            .conditions
            .required
            .push(Condition::assert_concurrent_spend(chained_coin.coin_id()));
    }

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        tx.spends.len(),
        if root_asserted && chained_asserted {
            3
        } else if root_asserted {
            2
        } else {
            1
        }
    );

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 2);

    let child_1 = &spend.children[0];
    assert_eq!(child_1.asset.coin().amount, 1);
    assert_eq!(child_1.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    let root_child = &spend.children[1];
    assert_eq!(root_child.asset.coin().amount, 1);
    assert_eq!(root_child.memos.p2_puzzle_hash, root_puzzle_hash);

    if root_asserted {
        let root_spend = &tx.spends[1];
        assert_eq!(root_spend.children.len(), 1);
        assert_eq!(
            root_spend.asset.coin().coin_id(),
            root_child.asset.coin().coin_id()
        );

        let chained_child = &root_spend.children[0];
        assert_eq!(chained_child.asset.coin().amount, 1);
        assert_eq!(chained_child.memos.p2_puzzle_hash, chained_puzzle_hash);

        if chained_asserted {
            let chained_spend = &tx.spends[2];
            assert_eq!(chained_spend.children.len(), 1);
            assert_eq!(
                chained_spend.asset.coin().coin_id(),
                chained_child.asset.coin().coin_id()
            );

            let child_2 = &chained_spend.children[0];
            assert_eq!(child_2.asset.coin().amount, 1);
            assert_eq!(child_2.memos.p2_puzzle_hash, alice.p2_puzzle_hash);
        }
    }

    Ok(())
}

#[rstest]
fn test_clear_signing_transfer(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
    #[values(0, 100)] fee: u64,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000 + fee)?;
    let bob_puzzle_hash = "bob".tree_hash().into();

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1000)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[
            Action::send(id, bob_puzzle_hash, 1000, Memos::None),
            Action::fee(fee),
        ],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        asset_flow(&tx.asset_flows, ClearSigningAsset::Xch)
            .map_or(0, |flow| flow.unaccounted_amount),
        0
    );
    assert_eq!(tx.reserved_fee, fee);
    assert_eq!(
        tx.spends.len(),
        if matches!(asset_kind, AssetKind::Xch) || fee == 0 {
            1
        } else {
            2
        }
    );

    let spend = &tx.spends.last().unwrap();
    assert!(!spend.revoked);
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];

    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 1000);
    assert_eq!(child.memos.p2_puzzle_hash, bob_puzzle_hash);

    Ok(())
}

#[rstest]
fn test_clear_signing_melt() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let IssuedAsset { id, .. } = issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 900)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, alice.p2_puzzle_hash, 900, Memos::None)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let cat = cat_asset_flow(&tx.asset_flows);

    assert_eq!(cat.input_amount, 900);
    assert_eq!(cat.output_amount, 900);
    assert_eq!(cat.unaccounted_amount, 0);

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let tail_spend = Spend::new(tail_puzzle, tail_solution);
    let supply_delta = Delta::new(0, 750);

    let mut spends = Spends::new(alice.p2_puzzle_hash);

    let actions = [Action::run_tail(id, tail_spend, supply_delta)];

    let mut deltas = Deltas::from_actions(&actions);
    deltas.set_needed(Id::Xch);
    alice.select_coins(&sim, &mut spends, &deltas)?;

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let xch = xch_asset_flow(&tx.asset_flows);
    let cat = cat_asset_flow(&tx.asset_flows);

    assert_eq!(xch.input_amount, 100);
    assert_eq!(xch.output_amount, 850);
    assert_eq!(xch.issued_amount, 750);
    assert_eq!(xch.melted_amount, 0);
    assert_eq!(xch.unaccounted_amount, 0);

    assert_eq!(cat.input_amount, 900);
    assert_eq!(cat.output_amount, 150);
    assert_eq!(cat.issued_amount, 0);
    assert_eq!(cat.melted_amount, 750);
    assert_eq!(cat.unaccounted_amount, 0);

    Ok(())
}

#[rstest]
fn test_clear_signing_run_tail_increases_cat_supply() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2000)?;

    let IssuedAsset { id, .. } = issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 900)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, alice.p2_puzzle_hash, 900, Memos::None)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let cat = cat_asset_flow(&tx.asset_flows);

    assert_eq!(cat.input_amount, 900);
    assert_eq!(cat.output_amount, 900);
    assert_eq!(cat.unaccounted_amount, 0);

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let tail_spend = Spend::new(tail_puzzle, tail_solution);
    let supply_delta = Delta::new(750, 0);

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::run_tail(id, tail_spend, supply_delta)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let xch = xch_asset_flow(&tx.asset_flows);
    let cat = cat_asset_flow(&tx.asset_flows);

    assert_eq!(xch.input_amount, 1100);
    assert_eq!(xch.output_amount, 350);
    assert_eq!(xch.issued_amount, 0);
    assert_eq!(xch.melted_amount, 750);
    assert_eq!(xch.unaccounted_amount, 0);

    assert_eq!(cat.input_amount, 900);
    assert_eq!(cat.output_amount, 1650);
    assert_eq!(cat.issued_amount, 750);
    assert_eq!(cat.melted_amount, 0);
    assert_eq!(cat.unaccounted_amount, 0);

    Ok(())
}

#[rstest]
fn test_clear_signing_mint_nft() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let result = alice.spend(&mut sim, &mut ctx, &[Action::mint_empty_nft()])?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 2);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 0);
    assert_eq!(child.memos.p2_puzzle_hash, SINGLETON_LAUNCHER_HASH.into());

    let nft_spend = &tx.spends[1];
    let parent_nft = unwrap_nft(&nft_spend.asset);
    assert_eq!(nft_spend.children.len(), 1);

    let child_nft = unwrap_nft(&nft_spend.children[0].asset);
    assert_eq!(child_nft.info.launcher_id, parent_nft.info.launcher_id);
    assert_eq!(child_nft.info.p2_puzzle_hash, alice.p2_puzzle_hash);

    let xch = xch_asset_flow(&tx.asset_flows);
    assert_eq!(xch.unaccounted_amount, 0);

    let nft = nft_asset_flow(&tx.asset_flows, child_nft);
    assert_eq!(nft.unaccounted_amount, 0);

    Ok(())
}

#[rstest]
fn test_clear_signing_transfer_nft() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let result = alice.spend(&mut sim, &mut ctx, &[Action::mint_empty_nft()])?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;
    let nft = unwrap_nft(&tx.spends[1].children[0].asset);

    let hint = ctx.hint(BURN_PUZZLE_HASH)?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            Id::Existing(nft.info.launcher_id),
            BURN_PUZZLE_HASH,
            1,
            hint,
        )],
    )?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child_nft = unwrap_nft(&spend.children[0].asset);
    assert_eq!(child_nft.info.p2_puzzle_hash, BURN_PUZZLE_HASH);

    Ok(())
}

#[rstest]
fn test_clear_signing_p2_singleton_cat_issuance(
    #[values(None, Some(Bytes32::default()))] hidden_puzzle_hash: Option<Bytes32>,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let expected_asset_id: Bytes32 = ctx.tree_hash(tail_puzzle).into();

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::issue_cat(
            Spend::new(tail_puzzle, tail_solution),
            hidden_puzzle_hash,
            1000,
        )],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.issuances.len(), 1);

    let issuance = &tx.issuances[0];
    assert_eq!(issuance.asset_id, expected_asset_id);

    let IssuanceKind::EverythingWithSingleton {
        singleton_struct_hash,
        nonce,
    } = &issuance.kind
    else {
        panic!("wrong issuance kind");
    };

    assert_eq!(
        *singleton_struct_hash,
        SingletonStruct::new(alice.info.launcher_id)
            .tree_hash()
            .into()
    );
    assert_eq!(nonce, &Bytes::default());

    let cat_spend = tx
        .spends
        .iter()
        .find(|spend| matches!(spend.asset, ParsedAsset::Cat(_)))
        .expect("expected the eve cat spend to be verified");
    assert_eq!(cat_spend.asset.coin().coin_id(), issuance.coin_id);

    Ok(())
}

#[rstest]
fn test_clear_signing_delegated_conditions_cat_issuance() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let asset_id: Bytes32 = ctx.tree_hash(tail_puzzle).into();

    let hint = ctx.hint(alice.p2_puzzle_hash)?;
    let eve_conditions = Conditions::new()
        .run_cat_tail(None, tail_puzzle, tail_solution)
        .create_coin(alice.p2_puzzle_hash, 1000, hint);
    let delegated_spend = ctx.delegated_spend(eve_conditions)?;
    let delegated_puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle).into();
    let eve_info = CatInfo::new(asset_id, None, delegated_puzzle_hash);

    let actions = [Action::send(
        Id::Xch,
        eve_info.puzzle_hash().into(),
        1000,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let eve_coin = Coin::new(input_coin_id, eve_info.puzzle_hash().into(), 1000);
    let eve = Cat::new(eve_coin, None, eve_info);

    Cat::spend_all(&mut ctx, &[CatSpend::new(eve, delegated_spend)])?;

    spends
        .conditions
        .required
        .push(Condition::assert_concurrent_spend(eve_coin.coin_id()));

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.issuances.len(), 1);

    let issuance = &tx.issuances[0];
    assert_eq!(issuance.asset_id, asset_id);

    let IssuanceKind::EverythingWithSingleton {
        singleton_struct_hash,
        nonce,
    } = &issuance.kind
    else {
        panic!("wrong issuance kind");
    };

    assert_eq!(
        *singleton_struct_hash,
        SingletonStruct::new(alice.info.launcher_id)
            .tree_hash()
            .into()
    );
    assert_eq!(nonce, &Bytes::default());

    let cat_spend = tx
        .spends
        .iter()
        .find(|spend| matches!(spend.asset, ParsedAsset::Cat(_)))
        .expect("expected the eve cat spend to be verified");
    assert_eq!(cat_spend.asset.coin().coin_id(), issuance.coin_id);

    Ok(())
}

#[test]
fn test_clear_signing_minimum_extra_delta() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let asset_id: Bytes32 = ctx.tree_hash(tail_puzzle).into();

    let delegated_spend =
        ctx.delegated_spend(Conditions::new().run_cat_tail(None, tail_puzzle, tail_solution))?;
    let delegated_puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle).into();
    let eve_info = CatInfo::new(asset_id, None, delegated_puzzle_hash);

    let actions = [Action::send(
        Id::Xch,
        eve_info.puzzle_hash().into(),
        1000,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let eve_coin = Coin::new(input_coin_id, eve_info.puzzle_hash().into(), 1000);
    let eve = Cat::new(eve_coin, None, eve_info);

    // An untrusted transaction can claim to melt the most that an extra delta can represent
    eve.spend(
        &mut ctx,
        SingleCatSpend {
            p2_spend: delegated_spend,
            prev_coin_id: eve_coin.coin_id(),
            next_coin_proof: CoinProof {
                parent_coin_info: eve_coin.parent_coin_info,
                inner_puzzle_hash: delegated_puzzle_hash,
                amount: eve_coin.amount,
            },
            prev_subtotal: 0,
            extra_delta: i64::MIN,
            revoke: false,
        },
    )?;

    spends
        .conditions
        .required
        .push(Condition::assert_concurrent_spend(eve_coin.coin_id()));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.issuances.len(), 1);
    assert_eq!(tx.issuances[0].extra_delta, i64::MIN);

    let melted = u128::from(i64::MIN.unsigned_abs());
    assert_eq!(cat_asset_flow(&tx.asset_flows).melted_amount, melted);
    assert_eq!(xch_asset_flow(&tx.asset_flows).issued_amount, melted);

    Ok(())
}

/// A TAIL that isn't recognized is arbitrary code whose conditions are added to the CAT spend's, so they could receive
/// a message. So the eve CAT that runs it doesn't bind a nonce, even though it's a descendant of the vault's spend.
#[test]
fn test_clear_signing_unknown_tail_issuance() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let tail_puzzle = ctx.alloc(&clvm_quote!(()))?;
    let asset_id: Bytes32 = ctx.tree_hash(tail_puzzle).into();

    let delegated_spend =
        ctx.delegated_spend(Conditions::new().run_cat_tail(None, tail_puzzle, NodePtr::NIL))?;
    let delegated_puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle).into();
    let eve_info = CatInfo::new(asset_id, None, delegated_puzzle_hash);

    let actions = [Action::send(
        Id::Xch,
        eve_info.puzzle_hash().into(),
        1000,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let eve_coin = Coin::new(input_coin_id, eve_info.puzzle_hash().into(), 1000);
    let eve = Cat::new(eve_coin, None, eve_info);

    eve.spend(
        &mut ctx,
        SingleCatSpend {
            p2_spend: delegated_spend,
            prev_coin_id: eve_coin.coin_id(),
            next_coin_proof: CoinProof {
                parent_coin_info: eve_coin.parent_coin_info,
                inner_puzzle_hash: delegated_puzzle_hash,
                amount: eve_coin.amount,
            },
            prev_subtotal: 0,
            extra_delta: -1000,
            revoke: false,
        },
    )?;

    spends
        .conditions
        .required
        .push(Condition::assert_concurrent_spend(eve_coin.coin_id()));

    let notarized_payment = NotarizedPayment::new(
        eve_coin.coin_id(),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &notarized_payment),
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(tx.spends.iter().any(|spend| spend.asset.coin() == eve_coin));
    assert_eq!(tx.received_payments.len(), 1);
    assert!(!tx.received_payments[0].nonce_bound);

    assert_eq!(tx.issuances.len(), 1);
    assert_eq!(tx.issuances[0].kind, IssuanceKind::Unknown);
    assert_eq!(tx.issuances[0].extra_delta, -1000);
    assert!(!tx.issuances[0].verified);

    // The extra delta isn't verified, so it isn't counted as a melt.
    assert_eq!(cat_asset_flow(&tx.asset_flows).melted_amount, 0);
    assert_eq!(xch_asset_flow(&tx.asset_flows).issued_amount, 0);

    Ok(())
}

/// Sends 1000 mojos from the vault to an eve CAT whose TAIL is an everything with singleton TAIL for
/// `tail_launcher_id`, and whose p2 puzzle is a quoted list of conditions that runs it, then melts all of it. The vault
/// sends the eve CAT the extra delta message, which the test wallet only does by itself for the vault's own TAIL.
pub(super) fn melt_eve_cat(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    vault: &TestVault,
    tail_launcher_id: Bytes32,
) -> Result<TransactionData> {
    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        tail_launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        vault.info.custody_hash.into(),
    ))?;
    let asset_id: Bytes32 = ctx.tree_hash(tail_puzzle).into();

    let delegated_spend =
        ctx.delegated_spend(Conditions::new().run_cat_tail(None, tail_puzzle, tail_solution))?;
    let delegated_puzzle_hash = tree_hash(ctx, delegated_spend.puzzle).into();
    let eve_info = CatInfo::new(asset_id, None, delegated_puzzle_hash);

    let actions = [Action::send(
        Id::Xch,
        eve_info.puzzle_hash().into(),
        1000,
        Memos::None,
    )];

    let mut spends = Spends::new(vault.p2_puzzle_hash);
    vault.select_coins(sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let eve_coin = Coin::new(input_coin_id, eve_info.puzzle_hash().into(), 1000);
    let eve = Cat::new(eve_coin, None, eve_info);

    eve.spend(
        ctx,
        SingleCatSpend {
            p2_spend: delegated_spend,
            prev_coin_id: eve_coin.coin_id(),
            next_coin_proof: CoinProof {
                parent_coin_info: eve_coin.parent_coin_info,
                inner_puzzle_hash: delegated_puzzle_hash,
                amount: eve_coin.amount,
            },
            prev_subtotal: 0,
            extra_delta: -1000,
            revoke: false,
        },
    )?;

    let mut vault_conditions = Conditions::new();

    if tail_launcher_id != vault.info.launcher_id {
        let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
            | MessageFlags::COIN.encode(MessageSide::Receiver);
        let eve_coin_id = ctx.alloc(&eve_coin.coin_id())?;
        vault_conditions =
            vault_conditions.send_message(mode, get_extra_delta_message(-1000), vec![eve_coin_id]);
    }

    vault.partial_custom_spend(sim, ctx, &actions, spends, vault_conditions)
}

#[test]
fn test_clear_signing_verified_issuance() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let result = melt_eve_cat(&mut sim, &mut ctx, &alice, alice.info.launcher_id)?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.issuances.len(), 1);
    assert!(tx.issuances[0].verified);
    assert_eq!(cat_asset_flow(&tx.asset_flows).melted_amount, 1000);
    assert_eq!(xch_asset_flow(&tx.asset_flows).issued_amount, 1000);

    Ok(())
}

#[test]
fn test_clear_signing_issuance_of_another_singleton() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    // The TAIL is authorized by a different singleton, so the vault's message to the eve CAT doesn't authorize the
    // extra delta. The eve CAT's p2 puzzle could receive the message itself, so the melt isn't guaranteed.
    let result = melt_eve_cat(&mut sim, &mut ctx, &alice, Bytes32::new([7; 32]))?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;

    assert!(matches!(
        parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
        ),
        Err(DriverError::UnmatchedVaultMessage)
    ));

    Ok(())
}

#[rstest]
fn test_clear_signing_bulletin() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    let mut deltas = Deltas::new();
    deltas.set_needed(Id::Xch);
    alice.select_coins(&sim, &mut spends, &deltas)?;

    let parent_coin_id = spends.xch.items[0].asset.coin_id();
    let messages = vec![
        BulletinMessage::new("First".to_string(), "This is the first message".to_string()),
        BulletinMessage::new(
            "Second".to_string(),
            "This is the second message".to_string(),
        ),
    ];

    let (parent_conditions, bulletin) =
        Bulletin::create(parent_coin_id, alice.p2_puzzle_hash, messages)?;

    let SpendKind::Conditions(kind) = &mut spends.xch.items[0].kind else {
        panic!("expected conditions spend");
    };

    kind.add_conditions(parent_conditions);

    let TestP2Puzzle::P2Singleton(p2_singleton) = alice.p2_puzzles[&alice.p2_puzzle_hash.into()]
    else {
        panic!("expected p2 singleton");
    };

    let bulletin_conditions = bulletin.conditions(&mut ctx)?;
    let delegated_spend = ctx.delegated_spend(bulletin_conditions)?;
    let delegated_puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle);
    let p2_spend =
        p2_singleton.spend(&mut ctx, alice.info.custody_hash.into(), 1, delegated_spend)?;
    bulletin.spend(&mut ctx, p2_spend)?;

    let vault_conditions = Conditions::new().send_message(
        MessageFlags::PUZZLE.encode(MessageSide::Sender)
            | MessageFlags::COIN.encode(MessageSide::Receiver),
        delegated_puzzle_hash.to_vec().into(),
        vec![ctx.alloc(&bulletin.coin.coin_id())?],
    );
    let result = alice.custom_spend(&mut sim, &mut ctx, &[], spends, vault_conditions)?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 2);

    // The second spend is actually the parent that created the bulletin, due to the ordering of spends above.
    let spend = &tx.spends[1];

    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];

    // The child is not parsed as a bulletin here, but since it's ephemeral and 0 amount it probably doesn't matter much.
    // We can revisit this later if it's necessary to parse this.
    assert_eq!(child.asset, ParsedAsset::Bulletin(bulletin.clone()));
    assert_eq!(child.memos.clawback, None);
    assert_eq!(child.memos.p2_puzzle_hash, bulletin.coin.puzzle_hash);

    // The first spend is the bulletin itself, and the more interesting thing to check.
    let ParsedAsset::Bulletin(parsed) = &tx.spends[0].asset else {
        panic!("Expected bulletin asset");
    };
    assert_eq!(parsed, &bulletin);

    Ok(())
}

#[rstest]
fn test_clear_signing_create_clawback(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1)?;

    let clawback = ClawbackV2::new(
        alice.p2_puzzle_hash,
        bob.p2_puzzle_hash,
        1000,
        1,
        asset_id.is_some(),
    );
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, clawback.tree_hash().into(), 1, memos)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 1);
    assert_eq!(child.memos.clawback, Some(clawback));
    assert_eq!(child.memos.p2_puzzle_hash, bob.p2_puzzle_hash);

    Ok(())
}

#[rstest]
fn test_clear_signing_claw_back(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1)?;

    let clawback = ClawbackV2::new(
        alice.p2_puzzle_hash,
        bob.p2_puzzle_hash,
        1000,
        1,
        asset_id.is_some(),
    );
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, clawback.tree_hash().into(), 1, memos)],
    )?;

    alice
        .p2_puzzles
        .insert(clawback.tree_hash(), TestP2Puzzle::Clawback(clawback));

    let actions = [Action::send(id, alice.p2_puzzle_hash, 1, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let vault_conditions = Conditions::new().assert_before_seconds_absolute(clawback.seconds);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    check_asset(&spend.asset, asset_id, hidden_puzzle_hash, 1);
    assert_eq!(
        spend.clawback,
        Some(ClawbackInfo::new(clawback, ClawbackPath::Sender))
    );
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 1);
    assert_eq!(child.memos.clawback, None);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    Ok(())
}

#[rstest]
fn test_clear_signing_spend_clawback(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let mut bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1)?;

    let clawback = ClawbackV2::new(
        alice.p2_puzzle_hash,
        bob.p2_puzzle_hash,
        1000,
        1,
        asset_id.is_some(),
    );
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, clawback.tree_hash().into(), 1, memos)],
    )?;

    sim.set_next_timestamp(2000)?;

    bob.p2_puzzles
        .insert(clawback.tree_hash(), TestP2Puzzle::Clawback(clawback));

    let actions = [Action::send(id, alice.p2_puzzle_hash, 1, Memos::None)];
    let mut spends = Spends::new(bob.p2_puzzle_hash);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let result = bob.custom_spend(
        &mut sim,
        &mut ctx,
        &actions,
        spends,
        Conditions::new().assert_seconds_absolute(clawback.seconds),
    )?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    check_asset(&spend.asset, asset_id, hidden_puzzle_hash, 1);
    assert_eq!(
        spend.clawback,
        Some(ClawbackInfo::new(clawback, ClawbackPath::Receiver))
    );
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 1);
    assert_eq!(child.memos.clawback, None);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    Ok(())
}

#[test]
fn test_clear_signing_clawback_to_settlement_payment() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let clawback = ClawbackV2::new(
        alice.p2_puzzle_hash,
        SETTLEMENT_PAYMENT_HASH.into(),
        1000,
        1,
        false,
    );
    let memos = ctx.memos(&clvm_list!(
        Bytes32::from(SETTLEMENT_PAYMENT_HASH),
        clawback.memo()
    ))?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let child = &tx.spends[0].children[0];
    assert_eq!(child.memos.clawback, Some(clawback));
    assert_eq!(child.transfer_type, TransferType::Sent);
    assert_eq!(xch_asset_flow(&tx.asset_flows).output_amount, 1);
    assert_eq!(xch_asset_flow(&tx.asset_flows).unaccounted_amount, 0);

    Ok(())
}

#[rstest]
fn test_clear_signing_unasserted_claw_back_timestamp() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, false);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    alice
        .p2_puzzles
        .insert(clawback.tree_hash(), TestP2Puzzle::Clawback(clawback));

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None)],
    )?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let result = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    assert!(matches!(
        result.unwrap_err(),
        DriverError::UnguaranteedClawBack
    ));

    Ok(())
}

#[rstest]
fn test_clear_signing_unrevealed_clawback() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, false);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    alice
        .p2_puzzles
        .insert(clawback.tree_hash(), TestP2Puzzle::Clawback(clawback));

    let actions = [Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let vault_conditions = Conditions::new().assert_before_seconds_absolute(clawback.seconds);
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let result = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    assert!(matches!(
        result.unwrap_err(),
        DriverError::InvalidLinkedCustody
    ));

    Ok(())
}

#[rstest]
#[case::expiry_asserted(Some(1000))]
#[case::before_expiry_asserted(Some(999))]
#[case::expiry_unasserted(None)]
fn test_clear_signing_push_through(#[case] earliest_time: Option<u64>) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    let clawback_coin = sim.unspent_coins(clawback.tree_hash().into(), false)[0];

    sim.set_next_timestamp(2000)?;

    // The vault only pays the fee, and asserts the push-through spend that nobody needs to sign.
    let actions = [Action::Fee(FeeAction {
        amount: 1,
        reserved: true,
    })];

    let mut vault_conditions = Conditions::new().assert_concurrent_spend(clawback_coin.coin_id());

    if let Some(earliest_time) = earliest_time {
        vault_conditions = vault_conditions.assert_seconds_absolute(earliest_time);
    }

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.reserved_fee, 1);

    // Unless the vault asserts that the clawback has expired, the clawback coin could be clawed back to the sender
    // instead, so the push-through can't be shown.
    if cfg!(feature = "clear-signing-core")
        || earliest_time.is_none_or(|time| time < clawback.seconds)
    {
        assert_eq!(tx.spends.len(), 1);
        assert!(tx.spends[0].clawback.is_none());
        return Ok(());
    }

    assert_eq!(tx.spends.len(), 2);

    let spend = &tx.spends[1];
    check_asset(&spend.asset, None, None, 1);
    assert_eq!(spend.asset.coin(), clawback_coin);
    assert_eq!(
        spend.clawback,
        Some(ClawbackInfo::new(clawback, ClawbackPath::PushThrough))
    );
    assert!(matches!(spend.custody, CustodyInfo::DelegatedConditions(_)));
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    check_asset(&child.asset, None, None, 1);
    assert_eq!(child.memos.clawback, None);
    assert_eq!(child.memos.p2_puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(child.transfer_type, TransferType::Sent);

    let xch = xch_asset_flow(&tx.asset_flows);
    assert_eq!(xch.unaccounted_amount, 0);

    Ok(())
}

#[test]
fn test_clear_signing_push_through_partially_expired() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let expired = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let unexpired = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 2000, 1, true);

    for clawback in [expired, unexpired] {
        let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;
        let _ = alice.spend(
            &mut sim,
            &mut ctx,
            &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
        )?;
    }

    let expired_coin = sim.unspent_coins(expired.tree_hash().into(), false)[0];
    let unexpired_coin = sim.unspent_coins(unexpired.tree_hash().into(), false)[0];

    sim.set_next_timestamp(3000)?;

    let actions = [Action::Fee(FeeAction {
        amount: 1,
        reserved: true,
    })];

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(expired_coin.coin_id())
        .assert_concurrent_spend(unexpired_coin.coin_id())
        .assert_seconds_absolute(expired.seconds);

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    expired.push_through_coin_spend(&mut ctx, expired_coin)?;
    unexpired.push_through_coin_spend(&mut ctx, unexpired_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(expired);
    reveals.reveal_clawback(unexpired);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // Only the clawback that the vault asserted the expiry of can be shown.
    // Expiry permits the receiver path too. No assertion requires this child.
    if cfg!(feature = "clear-signing-core") {
        assert_eq!(tx.spends.len(), 1);
        assert!(tx.spends[0].clawback.is_none());
        return Ok(());
    }
    assert_eq!(tx.spends.len(), 2);
    assert_eq!(tx.spends[1].asset.coin(), expired_coin);

    Ok(())
}

#[test]
fn test_clear_signing_push_through_replaceable_expiry() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    let clawback_coin = sim.unspent_coins(clawback.tree_hash().into(), false)[0];

    // The receiver path of this clawback claims to assert the expiry, but it could be replaced with the sender path.
    let receiver_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_seconds_absolute(clawback.seconds)
    ))?;
    let decoy = ClawbackV2::new(
        alice.p2_puzzle_hash,
        ctx.tree_hash(receiver_puzzle).into(),
        5000,
        1,
        false,
    );

    let actions = [Action::send(
        Id::Xch,
        decoy.tree_hash().into(),
        1,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let decoy_coin = Coin::new(
        spends.xch.items[0].asset.coin_id(),
        decoy.tree_hash().into(),
        1,
    );

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(decoy_coin.coin_id());

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let decoy_spend = decoy.receiver_spend(&mut ctx, Spend::new(receiver_puzzle, NodePtr::NIL))?;
    ctx.spend(decoy_coin, decoy_spend)?;
    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    reveals.reveal_clawback(decoy);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(
        tx.spends
            .iter()
            .all(|spend| ![clawback_coin, decoy_coin].contains(&spend.asset.coin()))
    );

    Ok(())
}

#[test]
fn test_clear_signing_push_through_ephemeral_clawback() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    sim.set_next_timestamp(2000)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let actions = [Action::send(
        Id::Xch,
        clawback.tree_hash().into(),
        1,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let clawback_coin = Coin::new(
        spends.xch.items[0].asset.coin_id(),
        clawback.tree_hash().into(),
        1,
    );

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds);

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // Expiry permits the receiver path too. No assertion requires this child.
    if cfg!(feature = "clear-signing-core") {
        assert_eq!(tx.spends.len(), 1);
        assert!(tx.spends[0].clawback.is_none());
        return Ok(());
    }
    assert_eq!(tx.spends.len(), 2);
    assert_eq!(tx.spends[1].asset.coin(), clawback_coin);
    assert_eq!(tx.spends[1].children.len(), 1);
    assert_eq!(
        tx.spends[1].children[0].memos.p2_puzzle_hash,
        bob.p2_puzzle_hash
    );

    Ok(())
}

#[test]
fn test_clear_signing_push_through_spent_child() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // The receiver's puzzle sends the clawback's value on to Bob.
    let receiver_puzzle = ctx.alloc(&clvm_quote!(Conditions::new().create_coin(
        bob.p2_puzzle_hash,
        1,
        Memos::None
    )))?;
    let receiver_puzzle_hash: Bytes32 = ctx.tree_hash(receiver_puzzle).into();

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, receiver_puzzle_hash, 1000, 1, false);
    let memos = ctx.memos(&clvm_list!(receiver_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    let clawback_coin = sim.unspent_coins(clawback.tree_hash().into(), false)[0];
    let child_coin = Coin::new(clawback_coin.coin_id(), receiver_puzzle_hash, 1);

    sim.set_next_timestamp(2000)?;

    let actions = [Action::Fee(FeeAction {
        amount: 1,
        reserved: true,
    })];

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(child_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds);

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    ctx.spend(child_coin, Spend::new(receiver_puzzle, NodePtr::NIL))?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 3);
    assert_eq!(tx.spends[1].asset.coin(), clawback_coin);
    assert_eq!(tx.spends[2].asset.coin(), child_coin);
    assert_eq!(
        tx.spends[2].children[0].memos.p2_puzzle_hash,
        bob.p2_puzzle_hash
    );

    Ok(())
}

#[test]
fn test_clear_signing_push_through_amount_mismatch() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    // The clawback's amount isn't committed to by the coin, which has more value than the push-through outputs.
    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 2, memos)],
    )?;

    let clawback_coin = sim.unspent_coins(clawback.tree_hash().into(), false)[0];

    sim.set_next_timestamp(2000)?;

    let actions = [Action::Fee(FeeAction {
        amount: 1,
        reserved: true,
    })];

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds);

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);
    assert!(tx.spends[0].clawback.is_none());

    Ok(())
}

#[test]
fn test_clear_signing_push_through_wrong_puzzle() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    let clawback_coin = sim.unspent_coins(clawback.tree_hash().into(), false)[0];

    let actions = [Action::Fee(FeeAction {
        amount: 1,
        reserved: true,
    })];

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds);

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    // The merkle proof is for the push-through path, but the revealed puzzle isn't.
    let merkle_tree = clawback.merkle_tree();
    let merkle_proof = merkle_tree
        .proof(clawback.push_through_path_hash())
        .expect("merkle proof should exist");
    let puzzle = ctx.alloc(&clvm_quote!(Conditions::new()))?;
    let spend = clawback.into_1_of_n().construct_spend(
        &mut ctx,
        P2OneOfManySolution::new(merkle_proof, puzzle, NodePtr::NIL),
    )?;
    ctx.spend(clawback_coin, spend)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    assert!(matches!(tx, Err(DriverError::InvalidMerkleProof)));

    Ok(())
}

#[test]
fn test_clear_signing_unrelated_unparseable_spend() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let coin = vault_coin(&alice, 1000);

    // A spend of a coin owned by another vault, whose delegated spend isn't quoted conditions.
    let TestP2Puzzle::P2Singleton(bob_p2_singleton) = bob.p2_puzzles[&bob.p2_puzzle_hash.into()]
    else {
        panic!("expected p2 singleton");
    };
    let bob_coin = Coin::new(Bytes32::new([1; 32]), bob.p2_puzzle_hash, 1000);
    let bob_spend = bob_p2_singleton.spend(
        &mut ctx,
        bob.info.custody_hash.into(),
        1,
        Spend::new(NodePtr::NIL, NodePtr::NIL),
    )?;
    ctx.spend(bob_coin, bob_spend)?;
    let bob_coin_spends = ctx.take();

    let delegated_spend = ctx.delegated_spend(Conditions::new().create_coin(
        alice.p2_puzzle_hash,
        1000,
        Memos::None,
    ))?;
    let tx = parse_linked_spend(
        &mut ctx,
        &alice,
        coin,
        delegated_spend,
        Conditions::new(),
        &bob_coin_spends,
    )??;

    assert_eq!(tx.spends.len(), 1);
    assert_eq!(tx.spends[0].asset.coin(), coin);

    Ok(())
}

/// Mints a vault and locks one of its coins in a clawback to Bob.
fn push_through_setup(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
) -> Result<(TestVault, ClawbackV2, Coin)> {
    let alice = TestVault::mint(sim, ctx, 3)?;
    let bob = TestVault::mint(sim, ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, true);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        sim,
        ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    let clawback_coin = sim.unspent_coins(clawback.tree_hash().into(), false)[0];

    Ok((alice, clawback, clawback_coin))
}

/// Creates a clawback whose receiver is a quoted puzzle, so that its spend isn't bound to a vault message.
fn decoy_clawback(
    ctx: &mut SpendContext,
    conditions: Conditions,
    seconds: u64,
) -> Result<(ClawbackV2, NodePtr)> {
    let puzzle = ctx.alloc(&clvm_quote!(conditions))?;
    let sender_puzzle = ctx.alloc(&clvm_quote!(Conditions::new()))?;
    let clawback = ClawbackV2::new(
        ctx.tree_hash(sender_puzzle).into(),
        ctx.tree_hash(puzzle).into(),
        seconds,
        1,
        false,
    );
    Ok((clawback, puzzle))
}

#[test]
fn test_clear_signing_replaceable_spend_chain_asserts_expiry() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let (alice, clawback, clawback_coin) = push_through_setup(&mut sim, &mut ctx)?;

    // A coin that really would assert the expiry, but only a replaceable spend asserts that it's spent.
    let expiry_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_seconds_absolute(clawback.seconds)
    ))?;
    let expiry_puzzle_hash: Bytes32 = ctx.tree_hash(expiry_puzzle).into();

    let actions = [Action::send(Id::Xch, expiry_puzzle_hash, 1, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let parent = spends.xch.items[0].asset.coin_id();
    let expiry_coin = Coin::new(parent, expiry_puzzle_hash, 1);

    let (decoy, decoy_puzzle) = decoy_clawback(
        &mut ctx,
        Conditions::new().assert_concurrent_spend(expiry_coin.coin_id()),
        5000,
    )?;

    // The decoy has to be a child of a verified spend, so it's created by a second output.
    let actions = [
        actions[0].clone(),
        Action::send(Id::Xch, decoy.tree_hash().into(), 1, Memos::None),
    ];
    let decoy_coin = Coin::new(parent, decoy.tree_hash().into(), 1);

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(decoy_coin.coin_id());

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let decoy_spend = decoy.receiver_spend(&mut ctx, Spend::new(decoy_puzzle, NodePtr::NIL))?;
    ctx.spend(decoy_coin, decoy_spend)?;
    ctx.spend(expiry_coin, Spend::new(expiry_puzzle, NodePtr::NIL))?;
    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    reveals.reveal_clawback(decoy);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(
        tx.spends
            .iter()
            .all(|spend| ![clawback_coin, decoy_coin, expiry_coin].contains(&spend.asset.coin()))
    );

    Ok(())
}

#[test]
fn test_clear_signing_replaceable_spend_asserts_spend() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let (alice, clawback, clawback_coin) = push_through_setup(&mut sim, &mut ctx)?;

    let (decoy, decoy_puzzle) = decoy_clawback(
        &mut ctx,
        Conditions::new()
            .assert_concurrent_spend(clawback_coin.coin_id())
            .reserve_fee(1),
        5000,
    )?;

    let actions = [Action::send(
        Id::Xch,
        decoy.tree_hash().into(),
        1,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let decoy_coin = Coin::new(
        spends.xch.items[0].asset.coin_id(),
        decoy.tree_hash().into(),
        1,
    );

    // The vault truthfully asserts the expiry, but it doesn't assert that the clawback is spent.
    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(decoy_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds);

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let decoy_spend = decoy.receiver_spend(&mut ctx, Spend::new(decoy_puzzle, NodePtr::NIL))?;
    ctx.spend(decoy_coin, decoy_spend)?;
    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    reveals.reveal_clawback(decoy);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.reserved_fee, 0);
    assert!(
        tx.spends
            .iter()
            .all(|spend| spend.asset.coin() != clawback_coin)
    );

    Ok(())
}

#[test]
fn test_clear_signing_replaceable_spend_asserts_expiration() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;

    // The vault claws back a coin, which relies on the transaction expiring before the clawback does.
    let refund_puzzle = ctx.alloc(&clvm_quote!(Conditions::new().create_coin(
        alice.p2_puzzle_hash,
        1,
        Memos::None
    )))?;
    let (clawback, _) = decoy_clawback(&mut ctx, Conditions::new(), 1000)?;
    let clawback = ClawbackV2::new(
        ctx.tree_hash(refund_puzzle).into(),
        clawback.receiver_puzzle_hash,
        clawback.seconds,
        clawback.amount,
        clawback.hinted,
    );

    // Only a replaceable spend says that the transaction expires in time.
    let (decoy, decoy_puzzle) = decoy_clawback(
        &mut ctx,
        Conditions::new().assert_before_seconds_absolute(500),
        5000,
    )?;

    let actions = [
        Action::send(Id::Xch, clawback.tree_hash().into(), 1, Memos::None),
        Action::send(Id::Xch, decoy.tree_hash().into(), 1, Memos::None),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let parent = spends.xch.items[0].asset.coin_id();
    let clawback_coin = Coin::new(parent, clawback.tree_hash().into(), 1);
    let decoy_coin = Coin::new(parent, decoy.tree_hash().into(), 1);

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(decoy_coin.coin_id());

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let claw_back_spend =
        clawback.sender_spend(&mut ctx, Spend::new(refund_puzzle, NodePtr::NIL))?;
    ctx.spend(clawback_coin, claw_back_spend)?;
    let decoy_spend = decoy.receiver_spend(&mut ctx, Spend::new(decoy_puzzle, NodePtr::NIL))?;
    ctx.spend(decoy_coin, decoy_spend)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    reveals.reveal_clawback(decoy);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    assert!(matches!(tx, Err(DriverError::UnguaranteedClawBack)));

    Ok(())
}

#[rstest]
#[case::expiry_asserted(Some(1000))]
#[case::before_expiry_asserted(Some(999))]
#[case::expiry_unasserted(None)]
fn test_clear_signing_receiver_path_without_message(
    #[case] earliest_time: Option<u64>,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let (clawback, receiver_puzzle) = decoy_clawback(
        &mut ctx,
        Conditions::new().create_coin(bob.p2_puzzle_hash, 1, Memos::None),
        1000,
    )?;

    let actions = [Action::send(
        Id::Xch,
        clawback.tree_hash().into(),
        1,
        Memos::None,
    )];

    sim.set_next_timestamp(2000)?;

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let clawback_coin = Coin::new(
        spends.xch.items[0].asset.coin_id(),
        clawback.tree_hash().into(),
        1,
    );

    let mut vault_conditions = Conditions::new().assert_concurrent_spend(clawback_coin.coin_id());

    if let Some(earliest_time) = earliest_time {
        vault_conditions = vault_conditions.assert_seconds_absolute(earliest_time);
    }

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    let vault_spend_bundle = result.spend_bundle.clone();

    let spend = clawback.receiver_spend(&mut ctx, Spend::new(receiver_puzzle, NodePtr::NIL))?;
    ctx.spend(clawback_coin, spend)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // Before the clawback expires, the receiver path could be replaced with the sender path. After it expires, it
    // could be replaced with the push-through path. So the receiver's children aren't shown, even once the vault
    // asserts that the clawback has expired.
    assert!(
        tx.spends
            .iter()
            .all(|spend| spend.asset.coin() != clawback_coin)
    );
    assert!(tx.spends.iter().all(|spend| {
        spend
            .children
            .iter()
            .all(|child| child.asset.coin().puzzle_hash != bob.p2_puzzle_hash)
    }));

    // Anyone can push the clawback through instead, which still satisfies the vault's assertion, but only creates a
    // coin with the receiver's puzzle hash. Bob's coin isn't created in this transaction.
    let bob_coins = sim.unspent_coins(bob.p2_puzzle_hash, false);

    let mut push_through_bundle = vault_spend_bundle;
    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    push_through_bundle.coin_spends.extend(ctx.take());
    #[cfg(feature = "clear-signing-core")]
    {
        let mut alternative =
            Reveals::from_coin_spends(&mut ctx, &push_through_bundle.coin_spends)?;
        alternative.reveal_clawback(clawback);
        let other = parse_vault_transaction(
            alternative,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
        )?;
        assert!(other.spends.iter().all(|s| s.asset.coin() != clawback_coin));
        assert_eq!(other.asset_flows, tx.asset_flows);
    }
    sim.new_transaction(push_through_bundle)?;

    assert_eq!(sim.unspent_coins(bob.p2_puzzle_hash, false), bob_coins);
    assert_eq!(
        sim.unspent_coins(clawback.receiver_puzzle_hash, false)
            .len(),
        1
    );

    Ok(())
}

#[rstest]
#[case::expiry_unasserted(false)]
#[case::expiry_asserted_by_clawback_spend(true)]
fn test_clear_signing_receiver_path_requires_vault_expiry(
    #[case] spend_asserts_expiry: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let mut bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, bob.p2_puzzle_hash, 1000, 1, false);
    let memos = ctx.memos(&clvm_list!(bob.p2_puzzle_hash, clawback.memo()))?;

    let _ = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, clawback.tree_hash().into(), 1, memos)],
    )?;

    sim.set_next_timestamp(2000)?;

    bob.p2_puzzles
        .insert(clawback.tree_hash(), TestP2Puzzle::Clawback(clawback));

    let actions = [Action::send(Id::Xch, alice.p2_puzzle_hash, 1, Memos::None)];
    let mut spends = Spends::new(bob.p2_puzzle_hash);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    // The sender path could consume the vault's message instead, so the clawback spend can't vouch for itself.
    if spend_asserts_expiry {
        let SpendKind::Conditions(spend) = &mut spends.xch.items[0].kind else {
            unreachable!("the clawback is spent with conditions");
        };
        spend.add_conditions(Conditions::new().assert_seconds_absolute(clawback.seconds));
    }

    let result = bob.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    );

    assert!(matches!(tx, Err(DriverError::UnguaranteedClawbackExpiry)));

    Ok(())
}

#[test]
fn test_clear_signing_sender_path_cant_assert_its_expiration() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;

    // This coin really would expire the transaction, but only the sender path asserts that it's spent.
    let expiration_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_before_seconds_absolute(1000)
    ))?;
    let expiration_puzzle_hash: Bytes32 = ctx.tree_hash(expiration_puzzle).into();

    let actions = [Action::send(
        Id::Xch,
        expiration_puzzle_hash,
        1,
        Memos::None,
    )];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let parent = spends.xch.items[0].asset.coin_id();
    let expiration_coin = Coin::new(parent, expiration_puzzle_hash, 1);

    let sender_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_concurrent_spend(expiration_coin.coin_id())
    ))?;
    let (receiver, _) = decoy_clawback(&mut ctx, Conditions::new(), 1000)?;
    let clawback = ClawbackV2::new(
        ctx.tree_hash(sender_puzzle).into(),
        receiver.receiver_puzzle_hash,
        1000,
        1,
        false,
    );

    // The clawback is created last, so that it's spent first by the traversal.
    let actions = [
        actions[0].clone(),
        Action::send(Id::Xch, clawback.tree_hash().into(), 1, Memos::None),
    ];
    let clawback_coin = Coin::new(parent, clawback.tree_hash().into(), 1);

    let vault_conditions = Conditions::new().assert_concurrent_spend(clawback_coin.coin_id());

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let spend = clawback.sender_spend(&mut ctx, Spend::new(sender_puzzle, NodePtr::NIL))?;
    ctx.spend(clawback_coin, spend)?;
    ctx.spend(expiration_coin, Spend::new(expiration_puzzle, NodePtr::NIL))?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    assert!(matches!(tx, Err(DriverError::UnguaranteedClawBack)));

    Ok(())
}

#[test]
fn test_clear_signing_sender_path_facts_with_vault_expiration() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;

    let sender_puzzle = ctx.alloc(&clvm_quote!(Conditions::new().reserve_fee(1)))?;
    let (receiver, _) = decoy_clawback(&mut ctx, Conditions::new(), 1000)?;
    let clawback = ClawbackV2::new(
        ctx.tree_hash(sender_puzzle).into(),
        receiver.receiver_puzzle_hash,
        1000,
        1,
        false,
    );

    let actions = [Action::send(
        Id::Xch,
        clawback.tree_hash().into(),
        1,
        Memos::None,
    )];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let clawback_coin = Coin::new(
        spends.xch.items[0].asset.coin_id(),
        clawback.tree_hash().into(),
        1,
    );

    // The vault rules out the other paths, so the sender path's conditions are guaranteed.
    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_before_seconds_absolute(clawback.seconds);

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let spend = clawback.sender_spend(&mut ctx, Spend::new(sender_puzzle, NodePtr::NIL))?;
    ctx.spend(clawback_coin, spend)?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.reserved_fee, 1);

    Ok(())
}

#[rstest]
#[test]
fn test_clear_signing_sender_path_facts_with_later_expiration(
    #[values(false, true)] clawback_first: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 3)?;

    // The expiration coin's conditions are committed to by its puzzle hash, but it's only verified once the
    // traversal reaches it as a child, which can be after the sender path is verified.
    let expiration_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_before_seconds_absolute(1000)
    ))?;
    let expiration_puzzle_hash: Bytes32 = ctx.tree_hash(expiration_puzzle).into();

    // Only the sender path asserts that this coin is spent.
    let asserted_puzzle = ctx.alloc(&clvm_quote!(Conditions::new()))?;
    let asserted_puzzle_hash: Bytes32 = ctx.tree_hash(asserted_puzzle).into();

    let actions = [Action::send(Id::Xch, asserted_puzzle_hash, 1, Memos::None)];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let parent = spends.xch.items[0].asset.coin_id();
    let asserted_coin = Coin::new(parent, asserted_puzzle_hash, 1);

    let sender_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new()
            .reserve_fee(1)
            .assert_concurrent_spend(asserted_coin.coin_id())
    ))?;
    let (receiver, _) = decoy_clawback(&mut ctx, Conditions::new(), 1000)?;
    let clawback = ClawbackV2::new(
        ctx.tree_hash(sender_puzzle).into(),
        receiver.receiver_puzzle_hash,
        1000,
        1,
        false,
    );

    let expiration_action = Action::send(Id::Xch, expiration_puzzle_hash, 1, Memos::None);
    let clawback_action = Action::send(Id::Xch, clawback.tree_hash().into(), 1, Memos::None);

    // The last child created is the first one spent by the traversal, so the asserted coin is reached before the
    // sender path spend is trusted.
    let [expiration_action, clawback_action] = if clawback_first {
        [expiration_action, clawback_action]
    } else {
        [clawback_action, expiration_action]
    };
    let actions = [expiration_action, clawback_action, actions[0].clone()];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    assert_eq!(spends.xch.items[0].asset.coin_id(), parent);
    let expiration_coin = Coin::new(parent, expiration_puzzle_hash, 1);
    let clawback_coin = Coin::new(parent, clawback.tree_hash().into(), 1);

    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(expiration_coin.coin_id());

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let spend = clawback.sender_spend(&mut ctx, Spend::new(sender_puzzle, NodePtr::NIL))?;
    ctx.spend(clawback_coin, spend)?;
    ctx.spend(expiration_coin, Spend::new(expiration_puzzle, NodePtr::NIL))?;
    ctx.spend(asserted_coin, Spend::new(asserted_puzzle, NodePtr::NIL))?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // The vault-asserted expiration rules out the other paths, regardless of when it's verified.
    assert_eq!(tx.reserved_fee, 1);
    assert!(
        tx.spends
            .iter()
            .any(|spend| spend.asset.coin().coin_id() == asserted_coin.coin_id())
    );

    Ok(())
}

#[rstest]
#[test]
fn test_clear_signing_asserted_after_visited(
    #[values(false, true)] asserted_first: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let asserted_puzzle = ctx.alloc(&clvm_quote!(Conditions::new()))?;
    let asserted_puzzle_hash: Bytes32 = ctx.tree_hash(asserted_puzzle).into();

    let actions = [Action::send(Id::Xch, asserted_puzzle_hash, 1, Memos::None)];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let parent = spends.xch.items[0].asset.coin_id();
    let asserted_coin = Coin::new(parent, asserted_puzzle_hash, 1);

    // Only this coin asserts that the other one is spent, and only the vault asserts that this one is spent.
    let asserting_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_concurrent_spend(asserted_coin.coin_id())
    ))?;
    let asserting_puzzle_hash: Bytes32 = ctx.tree_hash(asserting_puzzle).into();
    let asserting_coin = Coin::new(parent, asserting_puzzle_hash, 1);

    let asserting_action = Action::send(Id::Xch, asserting_puzzle_hash, 1, Memos::None);

    // The last child created is the first one visited by the traversal.
    let actions = if asserted_first {
        [asserting_action, actions[0].clone()]
    } else {
        [actions[0].clone(), asserting_action]
    };

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    assert_eq!(spends.xch.items[0].asset.coin_id(), parent);

    let vault_conditions = Conditions::new().assert_concurrent_spend(asserting_coin.coin_id());
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    ctx.spend(asserting_coin, Spend::new(asserting_puzzle, NodePtr::NIL))?;
    ctx.spend(asserted_coin, Spend::new(asserted_puzzle, NodePtr::NIL))?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(
        tx.spends
            .iter()
            .any(|spend| spend.asset.coin().coin_id() == asserted_coin.coin_id())
    );

    Ok(())
}

#[rstest]
#[test]
fn test_clear_signing_asserted_after_visited_claw_back_unguaranteed(
    #[values(false, true)] clawback_first: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    let sender_puzzle = ctx.alloc(&clvm_quote!(Conditions::new()))?;
    let (receiver, _) = decoy_clawback(&mut ctx, Conditions::new(), 1000)?;
    let clawback = ClawbackV2::new(
        ctx.tree_hash(sender_puzzle).into(),
        receiver.receiver_puzzle_hash,
        1000,
        1,
        false,
    );

    let clawback_action = Action::send(Id::Xch, clawback.tree_hash().into(), 1, Memos::None);
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(
        &sim,
        &mut spends,
        &Deltas::from_actions(std::slice::from_ref(&clawback_action)),
    )?;
    let parent = spends.xch.items[0].asset.coin_id();
    let clawback_coin = Coin::new(parent, clawback.tree_hash().into(), 1);

    // The claw back is asserted, but nothing guarantees that the transaction expires before the clawback does.
    let asserting_puzzle = ctx.alloc(&clvm_quote!(
        Conditions::new().assert_concurrent_spend(clawback_coin.coin_id())
    ))?;
    let asserting_puzzle_hash: Bytes32 = ctx.tree_hash(asserting_puzzle).into();
    let asserting_coin = Coin::new(parent, asserting_puzzle_hash, 1);

    let asserting_action = Action::send(Id::Xch, asserting_puzzle_hash, 1, Memos::None);

    // The last child created is the first one visited by the traversal.
    let actions = if clawback_first {
        [asserting_action, clawback_action]
    } else {
        [clawback_action, asserting_action]
    };

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    assert_eq!(spends.xch.items[0].asset.coin_id(), parent);

    let vault_conditions = Conditions::new().assert_concurrent_spend(asserting_coin.coin_id());
    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    let spend = clawback.sender_spend(&mut ctx, Spend::new(sender_puzzle, NodePtr::NIL))?;
    ctx.spend(clawback_coin, spend)?;
    ctx.spend(asserting_coin, Spend::new(asserting_puzzle, NodePtr::NIL))?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    // This doesn't depend on whether the clawback coin is visited before it's asserted.
    assert!(matches!(tx, Err(DriverError::UnguaranteedClawBack)));

    Ok(())
}

#[test]
fn test_clear_signing_push_through_message_bound_expiry() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let (alice, clawback, clawback_coin) = push_through_setup(&mut sim, &mut ctx)?;

    sim.set_next_timestamp(2000)?;

    let actions = [Action::Fee(FeeAction {
        amount: 1,
        reserved: true,
    })];

    let vault_conditions = Conditions::new().assert_concurrent_spend(clawback_coin.coin_id());

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    // The expiry is asserted by a spend that's bound to a vault message, rather than the vault itself.
    let SpendKind::Conditions(spend) = &mut spends.xch.items[0].kind else {
        unreachable!("the vault's coin is spent with conditions");
    };
    spend.add_conditions(Conditions::new().assert_seconds_absolute(clawback.seconds));

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());
    sim.new_transaction(result.spend_bundle.clone())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // Expiry permits the receiver path too. No assertion requires this child.
    if cfg!(feature = "clear-signing-core") {
        assert_eq!(tx.spends.len(), 1);
        assert!(tx.spends[0].clawback.is_none());
        return Ok(());
    }
    assert_eq!(tx.spends.len(), 2);
    assert_eq!(tx.spends[1].asset.coin(), clawback_coin);

    Ok(())
}

#[rstest]
#[case(Bytes32::default(), TransferType::Sent)]
#[case(BURN_PUZZLE_HASH, TransferType::Burned)]
#[case(SETTLEMENT_PAYMENT_HASH.into(), TransferType::Offered)]
fn test_clear_signing_transfer_type(
    #[case] p2_puzzle_hash: Bytes32,
    #[case] transfer_type: TransferType,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, p2_puzzle_hash, 1, Memos::None)],
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.memos.p2_puzzle_hash, p2_puzzle_hash);
    assert_eq!(child.transfer_type, transfer_type);

    Ok(())
}

/// Issues a revocable CAT with the hidden puzzle hash to the vault.
pub(super) fn issue_revocable_cat(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &TestVault,
    hidden_puzzle_hash: Bytes32,
    amount: u64,
) -> Result<Cat> {
    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;

    let result = alice.spend(
        sim,
        ctx,
        &[Action::issue_cat(
            Spend::new(tail_puzzle, tail_solution),
            Some(hidden_puzzle_hash),
            amount,
        )],
    )?;

    Ok(result.outputs.cats[0][0])
}

/// A revocable CAT can be spent with its p2 puzzle or with the issuer's hidden puzzle, and either one can receive the
/// vault's message, since it's sent to the coin rather than to a path. So whichever path is revealed, the other path
/// could consume the message while outputting other conditions, and nothing the revealed conditions assert or reserve
/// can vouch for the rest of the transaction.
#[rstest]
#[case::issuer_revokes_instead(false)]
#[case::owner_spends_instead(true)]
fn test_clear_signing_revocable_cat_conditions_arent_trusted(#[case] revoke: bool) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    // A puzzle that outputs its solution, which stands in for whoever controls the other path.
    let other_puzzle = ctx.alloc(&1)?;
    let other_puzzle_hash: Bytes32 = ctx.tree_hash(other_puzzle).into();

    let cat = if revoke {
        // The vault is the issuer, and revokes a coin that someone else owns.
        let cat = issue_revocable_cat(&mut sim, &mut ctx, &alice, alice.p2_puzzle_hash, 1)?;
        let actions = [Action::send(
            Id::Existing(cat.info.asset_id),
            other_puzzle_hash,
            1,
            Memos::None,
        )];
        let mut spends = Spends::new(alice.p2_puzzle_hash);
        spends.add(cat);
        let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
        result.outputs.cats[0][0]
    } else {
        // Someone else is the issuer, and the vault owns the coin.
        issue_revocable_cat(&mut sim, &mut ctx, &alice, other_puzzle_hash, 1)?
    };

    let id = Id::Existing(cat.info.asset_id);
    let actions = [Action::send(id, alice.p2_puzzle_hash, 1, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);

    if revoke {
        spends.add_for_revocation(cat)?;
    } else {
        spends.add(cat);
    }

    // The revealed path reserves a fee, which the other path doesn't have to.
    let SpendKind::Conditions(spend) = &mut spends.cats[&id].items[0].kind else {
        unreachable!("the CAT is spent with conditions");
    };
    spend.add_conditions(Conditions::new().reserve_fee(1));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // The spend is still shown, but its fee isn't trusted.
    let spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == cat.coin)
        .expect("the CAT spend is verified");
    assert_eq!(spend.revoked, revoke);
    assert_eq!(tx.reserved_fee, 0);

    if cfg!(feature = "clear-signing-core") {
        let flow = cat_asset_flow(&tx.asset_flows);
        assert_eq!(
            (
                flow.input_amount,
                flow.output_amount,
                flow.unaccounted_amount
            ),
            (1, 0, 1)
        );
        assert!(iter_final_children(&tx.spends).next().is_none());
    }
    // The other path receives the vault's message instead, and outputs other conditions.
    let messages: Vec<Bytes> = parse_delegated_spend(&ctx, result.delegated_spend)?
        .into_iter()
        .filter_map(|condition| match condition {
            Condition::SendMessage(message) => Some(message.message),
            _ => None,
        })
        .collect();
    assert_eq!(messages.len(), 1);

    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let sender_puzzle_hash = ctx.alloc(&result.vault_spend.coin.puzzle_hash)?;
    let mut conditions = Conditions::new().create_coin(Bytes32::new([1; 32]), 1, Memos::None);
    conditions.push(ReceiveMessage::new(
        mode,
        messages[0].clone(),
        vec![sender_puzzle_hash],
    ));
    let solution = ctx.alloc(&conditions)?;
    let other_spend = Spend::new(other_puzzle, solution);

    Cat::spend_all(
        &mut ctx,
        &[if revoke {
            CatSpend::new(cat, other_spend)
        } else {
            CatSpend::revoke(cat, other_spend)
        }],
    )?;

    let coin_spends = result
        .spend_bundle
        .coin_spends
        .into_iter()
        .filter(|coin_spend| coin_spend.coin != cat.coin)
        .chain(ctx.take())
        .collect();
    sim.new_transaction(SpendBundle::new(coin_spends, result.signature))?;

    Ok(())
}

/// The time bounds that decide whether a clawback can be trusted can't come from a revocable CAT's spend, since the
/// issuer could revoke the coin instead, which consumes the vault's message without asserting them. Unless the vault is
/// the issuer as well as the holder, since then both of the coin's paths only output what the vault's message commits
/// to.
#[rstest]
#[case::other_issuer(false)]
#[case::vault_issuer(true)]
fn test_clear_signing_revocable_cat_asserts_expiry(#[case] vault_issuer: bool) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let (alice, clawback, clawback_coin) = push_through_setup(&mut sim, &mut ctx)?;
    let hidden_puzzle_hash = if vault_issuer {
        alice.p2_puzzle_hash
    } else {
        Bytes32::default()
    };
    let cat = issue_revocable_cat(&mut sim, &mut ctx, &alice, hidden_puzzle_hash, 1)?;

    let id = Id::Existing(cat.info.asset_id);
    let actions = [Action::send(id, alice.p2_puzzle_hash, 1, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(cat);

    // Only the revocable CAT's spend asserts that the clawback has expired.
    let SpendKind::Conditions(spend) = &mut spends.cats[&id].items[0].kind else {
        unreachable!("the CAT is spent with conditions");
    };
    spend.add_conditions(Conditions::new().assert_seconds_absolute(clawback.seconds));

    // Require the receiver coin independently so only the issuer's
    // authority to establish the deadline varies between the two cases.
    let receiver = Coin::new(
        clawback_coin.coin_id(),
        clawback.receiver_puzzle_hash,
        clawback.amount,
    );
    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(receiver.coin_id());

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(tx.spends.iter().any(|spend| spend.asset.coin() == cat.coin));
    assert_eq!(
        tx.spends
            .iter()
            .any(|spend| spend.asset.coin() == clawback_coin),
        vault_issuer
    );

    Ok(())
}

#[test]
fn test_clear_signing_revocable_cat_child_uses_unwrapped_p2_puzzle_hash() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let child_p2_puzzle_hash = SETTLEMENT_PAYMENT_HASH.into();

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::issue_cat(
            Spend::new(tail_puzzle, tail_solution),
            Some(alice.p2_puzzle_hash),
            1,
        )],
    )?;
    let cat = result.outputs.cats[0][0];

    let revocable_child_puzzle_hash =
        RevocationArgs::new(alice.p2_puzzle_hash, child_p2_puzzle_hash)
            .curry_tree_hash()
            .into();
    let conditions = Conditions::new().create_coin(
        revocable_child_puzzle_hash,
        1,
        ctx.hint(child_p2_puzzle_hash)?,
    );
    let delegated_spend = ctx.delegated_spend(conditions)?;
    let delegated_puzzle_hash = ctx.tree_hash(delegated_spend.puzzle);

    let TestP2Puzzle::P2Singleton(p2_singleton) = alice.p2_puzzles[&alice.p2_puzzle_hash.into()]
    else {
        panic!("expected p2 singleton");
    };
    let p2_spend =
        p2_singleton.spend(&mut ctx, alice.info.custody_hash.into(), 1, delegated_spend)?;

    Cat::spend_all(&mut ctx, &[CatSpend::revoke(cat, p2_spend)])?;

    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let coin_id = ctx.alloc(&cat.coin.coin_id())?;
    let vault_conditions =
        Conditions::new().send_message(mode, delegated_puzzle_hash.to_vec().into(), vec![coin_id]);

    let result = alice.custom_spend(
        &mut sim,
        &mut ctx,
        &[],
        Spends::new(alice.p2_puzzle_hash),
        vault_conditions,
    )?;

    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    check_asset(
        &spend.asset,
        Some(cat.info.asset_id),
        Some(alice.p2_puzzle_hash),
        1,
    );
    assert_eq!(spend.children.len(), 1);
    assert!(spend.revoked);

    let child = &spend.children[0];
    let expected_child_info = CatInfo::new(
        cat.info.asset_id,
        Some(alice.p2_puzzle_hash),
        child_p2_puzzle_hash,
    );

    check_asset(
        &child.asset,
        Some(cat.info.asset_id),
        Some(alice.p2_puzzle_hash),
        1,
    );
    assert_eq!(
        child.asset.coin().puzzle_hash,
        expected_child_info.puzzle_hash().into()
    );
    assert_eq!(child.memos.p2_puzzle_hash, child_p2_puzzle_hash);
    assert_eq!(child.transfer_type, TransferType::Offered);

    Ok(())
}

#[rstest]
fn test_clear_signing_create_p2_conditions_or_singleton(
    #[values(false, true)] revealed_up_front: bool,
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 750, Memos::None)
        .reserve_fee(250);
    let delegated_spend = ctx.delegated_spend(conditions.clone())?;
    let conditions_hash = ctx.tree_hash(delegated_spend.puzzle).into();
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        conditions_hash,
        version,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &conditions))?;

    alice
        .p2_puzzles
        .insert(p2.tree_hash(), TestP2Puzzle::P2ConditionsOrSingleton(p2));

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, p2.tree_hash().into(), 1000, memos)],
    )?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;

    if revealed_up_front {
        reveals.reveal_p2_conditions_or_singleton(p2);
    }

    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.memos.p2_puzzle_hash, p2.tree_hash().into());

    if revealed_up_front {
        assert_eq!(
            child.transfer_type,
            TransferType::OfferPreSplit(OfferPreSplitInfo {
                launcher_id: p2.launcher_id,
                nonce: p2.nonce,
                fixed_conditions: conditions.into_vec(),
                settlement_amount: 750,
            })
        );

        assert_eq!(
            tx.linked_offer,
            Some(LinkedOffer {
                received_payments: vec![],
                external_payments: vec![],
                reserved_fee: 250,
            })
        );
    } else {
        assert_eq!(child.transfer_type, TransferType::Sent);

        assert_eq!(tx.linked_offer, None);
    }

    Ok(())
}

#[rstest]
fn test_clear_signing_spend_p2_conditions_or_singleton_fixed(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 750, Memos::None)
        .reserve_fee(250);
    let delegated_spend = ctx.delegated_spend(conditions.clone())?;
    let conditions_hash = ctx.tree_hash(delegated_spend.puzzle).into();
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        conditions_hash,
        version,
    );

    alice
        .p2_puzzles
        .insert(p2.tree_hash(), TestP2Puzzle::P2ConditionsOrSingleton(p2));

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            Id::Xch,
            p2.tree_hash().into(),
            1000,
            Memos::None,
        )],
    )?;

    let coin = result.outputs.xch[0];

    let mut spends = Spends::new(bob.p2_puzzle_hash);

    let fixed_spend = p2.fixed_spend(&mut ctx, delegated_spend)?;
    ctx.spend(coin, fixed_spend)?;

    spends.add(Coin::new(
        coin.coin_id(),
        SETTLEMENT_PAYMENT_HASH.into(),
        750,
    ));

    let result = bob.custom_spend(&mut sim, &mut ctx, &[], spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).map(|flow| flow.unaccounted_amount),
        Some(1)
    );
    assert_eq!(tx.reserved_fee, 0);

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 0);

    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.external_payments.len(), 0);

    let payment = &tx.asserted_payments[0];
    assert_eq!(payment.asset, ClearSigningAsset::Xch);
    assert_eq!(payment.notarized_payment.payments.len(), 1);

    let payment = &payment.notarized_payment.payments[0];
    assert_eq!(payment.puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(payment.amount, 750);

    Ok(())
}

/// How a [`P2ConditionsOrSingleton`] is revealed to clear signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum P2ConditionsOrSingletonReveal {
    /// Only the puzzle, whose fixed path is an unknown hash.
    Puzzle,
    /// The puzzle along with the conditions hash of its fixed path.
    FixedPath,
}

impl P2ConditionsOrSingletonReveal {
    pub(super) fn reveal(
        self,
        reveals: &mut Reveals,
        p2: P2ConditionsOrSingleton,
        conditions_hash: Bytes32,
    ) -> Result<()> {
        match self {
            Self::Puzzle => reveals.reveal_p2_conditions_or_singleton(p2),
            Self::FixedPath => {
                reveals.reveal_p2_conditions_or_singleton_fixed_path(p2, conditions_hash)?;
            }
        }

        Ok(())
    }

    /// Only a revealed fixed puzzle member fixed path can't receive the vault's message instead.
    pub(super) fn is_message_bound(self, version: P2ConditionsOrSingletonVersion) -> bool {
        self == Self::FixedPath && version == P2ConditionsOrSingletonVersion::FixedPuzzleMember
    }
}

/// Sends the asset to a new [`P2ConditionsOrSingleton`] of the vault, whose fixed path pays it to the settlement
/// puzzle, and returns it with the tree hash of its fixed conditions. The vault can then spend it with its singleton
/// path.
fn send_to_p2_conditions_or_singleton(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &mut TestVault,
    id: Id,
    amount: u64,
    version: P2ConditionsOrSingletonVersion,
) -> Result<(P2ConditionsOrSingleton, Bytes32)> {
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    let deltas = Deltas::from_actions(&[Action::send(id, Bytes32::default(), amount, Memos::None)]);
    alice.select_coins(sim, &mut spends, &deltas)?;
    send_to_p2_conditions_or_singleton_with(sim, ctx, alice, id, amount, version, spends)
}

/// Like [`send_to_p2_conditions_or_singleton`], but spends the given coins.
fn send_to_p2_conditions_or_singleton_with(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &mut TestVault,
    id: Id,
    amount: u64,
    version: P2ConditionsOrSingletonVersion,
    spends: Spends,
) -> Result<(P2ConditionsOrSingleton, Bytes32)> {
    let conditions =
        Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), amount, Memos::None);
    let delegated_spend = ctx.delegated_spend(conditions.clone())?;
    let quoted_conditions_hash = ctx.tree_hash(delegated_spend.puzzle).into();
    let conditions_ptr = ctx.alloc(&conditions)?;
    let conditions_hash = ctx.tree_hash(conditions_ptr).into();
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        quoted_conditions_hash,
        version,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &conditions))?;

    alice
        .p2_puzzles
        .insert(p2.tree_hash(), TestP2Puzzle::P2ConditionsOrSingleton(p2));

    let actions = [Action::send(id, p2.tree_hash().into(), amount, memos)];
    let _ = alice.custom_spend(sim, ctx, &actions, spends, Conditions::new())?;

    Ok((p2, conditions_hash))
}

#[rstest]
fn test_clear_signing_spend_p2_conditions_or_singleton_vault(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
    #[values(true, false)] allow_unbound: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let (p2, conditions_hash) =
        send_to_p2_conditions_or_singleton(&mut sim, &mut ctx, &mut alice, Id::Xch, 1000, version)?;

    // The fee is reserved by the spend of the p2 conditions or singleton coin, which is the only coin spent.
    let actions = [
        Action::send(Id::Xch, alice.p2_puzzle_hash, 900, Memos::None),
        Action::fee(100),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    spends
        .conditions
        .required
        .push(Condition::assert_my_coin_id(
            spends.xch.items[0].asset.coin_id(),
        ));
    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveal.reveal(&mut reveals, p2, conditions_hash)?;

    let result = parse_vault_transaction_with_options(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
        ClearSigningOptions {
            allow_unbound_p2_conditions_or_singleton_spends: allow_unbound,
        },
    );

    let is_message_bound = reveal.is_message_bound(version);

    if !is_message_bound && !allow_unbound {
        assert!(matches!(
            result.unwrap_err(),
            DriverError::UnboundP2ConditionsOrSingletonSpend
        ));
        return Ok(());
    }

    let tx = result?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.asset.coin().amount, 1000);
    assert_eq!(spend.asset.coin().puzzle_hash, p2.tree_hash().into());
    assert_eq!(spend.children.len(), 1);

    let CustodyInfo::P2ConditionsOrSingleton(info) = &spend.custody else {
        panic!("expected a p2 conditions or singleton spend");
    };
    assert_eq!(
        info.fixed_path_version,
        (reveal == P2ConditionsOrSingletonReveal::FixedPath).then_some(version)
    );
    assert_eq!(info.is_message_bound(), is_message_bound);
    assert_eq!(spend.custody.is_message_bound(), is_message_bound);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 900);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    // The reserved fee and the child are only guaranteed if the spend is bound to the vault's message. Otherwise,
    // the fixed path could receive the message without outputting them, so the whole coin is left unaccounted for.
    let (reserved_fee, output_amount, unaccounted_amount) = if is_message_bound {
        (100, 900, 0)
    } else {
        (0, 0, 1000)
    };
    assert_eq!(tx.reserved_fee, reserved_fee);

    let flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).expect("xch flow");
    assert_eq!(flow.input_amount, 1000);
    assert_eq!(flow.output_amount, output_amount);
    assert_eq!(flow.unaccounted_amount, unaccounted_amount);

    // Nor is the child one of the coins that remain at the end of the transaction.
    assert_eq!(
        iter_final_children(&tx.spends).count(),
        usize::from(is_message_bound)
    );

    Ok(())
}

/// The vault's spend of a pre-split coin can't receive another message, which could come from another vault
/// transaction, whether or not the spend is bound to the vault's message.
#[rstest]
fn test_clear_signing_p2_conditions_or_singleton_vault_spend_cant_receive_another_message(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let (p2, conditions_hash) =
        send_to_p2_conditions_or_singleton(&mut sim, &mut ctx, &mut alice, Id::Xch, 1000, version)?;

    let actions = [
        Action::send(Id::Xch, alice.p2_puzzle_hash, 900, Memos::None),
        Action::fee(100),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    spends
        .conditions
        .required
        .push(Condition::assert_my_coin_id(
            spends.xch.items[0].asset.coin_id(),
        ));

    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let sender = ctx.alloc(&alice.info.launcher_id)?;
    spends
        .conditions
        .required
        .push(Condition::ReceiveMessage(ReceiveMessage::new(
            mode,
            Bytes::new(vec![1; 32]),
            vec![sender],
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveal.reveal(&mut reveals, p2, conditions_hash)?;

    assert!(matches!(
        parse_vault_transaction_with_options(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
            ClearSigningOptions {
                allow_unbound_p2_conditions_or_singleton_spends: true,
            },
        ),
        Err(DriverError::UnexpectedReceiveMessage)
    ));

    Ok(())
}

/// A pre-split coin that the vault spends with its singleton path only binds a nonce, and only offers its settlement
/// coin as part of the trade's value, if the spend is bound to the vault's message. Otherwise, its fixed path could
/// receive the message instead (and the messages of any number of other vault transactions), and the settlement coin
/// may not be created.
#[rstest]
fn test_clear_signing_unbound_p2_conditions_or_singleton_doesnt_bind_nonce(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let (p2, conditions_hash) =
        send_to_p2_conditions_or_singleton(&mut sim, &mut ctx, &mut alice, Id::Xch, 1000, version)?;

    // The vault offers the pre-split coin's value with its singleton path
    let actions = [Action::send(
        Id::Xch,
        SETTLEMENT_PAYMENT_HASH.into(),
        1000,
        Memos::None,
    )];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let pre_split_coin_id = spends.xch.items[0].asset.coin_id();
    spends
        .conditions
        .required
        .push(Condition::assert_my_coin_id(pre_split_coin_id));

    // The vault requests a payment notarized with the pre-split coin's id, and an NFT with a 50% royalty, whose
    // royalty is half of the offered value. Both are asserted by the vault itself, so they're trusted either way.
    let payment = NotarizedPayment::new(
        pre_split_coin_id,
        vec![Payment::new(alice.p2_puzzle_hash, 1, Memos::None)],
    );

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = NftInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        None,
        Bytes32::new([2; 32]),
        5000,
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let nft_puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;
    let nft_puzzle_hash: Bytes32 = ctx.tree_hash(nft_puzzle).into();
    let nft_payment = NotarizedPayment::new(
        pre_split_coin_id,
        vec![Payment::new(alice.p2_puzzle_hash, 1, Memos::None)],
    );
    let nft_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![nft_payment.clone()]))?;
    let royalty_payment = NotarizedPayment::new(
        info.launcher_id,
        vec![Payment::new(info.royalty_puzzle_hash, 500, Memos::None)],
    );

    let vault_conditions = Conditions::new()
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &payment),
        ))
        .assert_puzzle_announcement(announcement_id(
            nft_puzzle_hash,
            tree_hash_notarized_payment(&ctx, &nft_payment),
        ))
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &royalty_payment),
        ));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    let coin_spends = [
        result.spend_bundle.coin_spends,
        vec![
            requested_payment_spend(&mut ctx, Bytes32::default(), &payment)?,
            requested_payment_spend(&mut ctx, Bytes32::default(), &royalty_payment)?,
            CoinSpend::new(
                Coin::new(Bytes32::default(), nft_puzzle_hash, 1),
                ctx.serialize(&nft_puzzle)?,
                ctx.serialize(&nft_solution)?,
            ),
        ],
    ]
    .concat();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    reveal.reveal(&mut reveals, p2, conditions_hash)?;

    let tx = parse_vault_transaction_with_options(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
        ClearSigningOptions {
            allow_unbound_p2_conditions_or_singleton_spends: true,
        },
    )?;

    let is_message_bound = reveal.is_message_bound(version);

    let received = tx
        .received_payments
        .iter()
        .find(|received| received.asset == ClearSigningAsset::Xch)
        .expect("xch payment");
    assert_eq!(received.nonce, pre_split_coin_id);
    assert_eq!(received.nonce_bound, is_message_bound);

    let royalty = tx
        .external_payments
        .iter()
        .find(|payment| payment.nonce == info.launcher_id)
        .expect("royalty payment");
    assert_eq!(
        royalty.royalty_basis_points,
        is_message_bound.then_some(5000)
    );

    Ok(())
}

/// The time bounds that decide whether a clawback can be trusted can't come from a spend that isn't bound to the
/// vault's message, since its fixed path could receive the message instead without asserting them.
#[rstest]
fn test_clear_signing_unbound_p2_conditions_or_singleton_cant_assert_expiry(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
    #[values(false, true)] require_receiver: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let (mut alice, clawback, clawback_coin) = push_through_setup(&mut sim, &mut ctx)?;
    let (p2, conditions_hash) =
        send_to_p2_conditions_or_singleton(&mut sim, &mut ctx, &mut alice, Id::Xch, 2, version)?;

    let actions = [Action::send(Id::Xch, alice.p2_puzzle_hash, 2, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let coin = spends.xch.items[0].asset;
    assert_eq!(coin.puzzle_hash, p2.tree_hash().into());

    // Only the p2 conditions or singleton spend asserts that the clawback has expired.
    spends
        .conditions
        .required
        .push(Condition::assert_my_coin_id(coin.coin_id()));
    spends
        .conditions
        .required
        .push(Condition::assert_seconds_absolute(clawback.seconds));

    let mut vault_conditions = Conditions::new().assert_concurrent_spend(clawback_coin.coin_id());
    // Even a trusted expiry permits both the receiver and push-through
    // paths. Only the extra assertion requires this particular output.
    if require_receiver {
        let receiver = Coin::new(
            clawback_coin.coin_id(),
            clawback.receiver_puzzle_hash,
            clawback.amount,
        );
        vault_conditions = vault_conditions.assert_concurrent_spend(receiver.coin_id());
    }

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;

    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_clawback(clawback);
    reveal.reveal(&mut reveals, p2, conditions_hash)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(tx.spends.iter().any(|spend| spend.asset.coin() == coin));
    assert_eq!(
        tx.spends
            .iter()
            .any(|spend| spend.asset.coin() == clawback_coin),
        reveal.is_message_bound(version)
            && (require_receiver || !cfg!(feature = "clear-signing-core"))
    );

    Ok(())
}

/// The vault's TAIL message is sent to the coin, so a fixed path that can receive the vault's message instead can
/// receive it too, without running the TAIL. Then the issuance isn't verified, and the melted value isn't counted.
#[rstest]
fn test_clear_signing_unbound_p2_conditions_or_singleton_issuance(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1001)?;

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let tail_spend = Spend::new(tail_puzzle, tail_solution);

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::issue_cat(tail_spend, None, 1000)],
    )?;
    let id = Id::Existing(result.outputs.cats[0][0].info.asset_id);

    let (p2, conditions_hash) =
        send_to_p2_conditions_or_singleton(&mut sim, &mut ctx, &mut alice, id, 1000, version)?;

    // Melt 100 of the CAT.
    let actions = [
        Action::run_tail(id, tail_spend, Delta::new(0, 100)),
        Action::send(id, alice.p2_puzzle_hash, 900, Memos::None),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let cat = spends.cats[&id].items[0].asset;
    assert_eq!(cat.info.p2_puzzle_hash, p2.tree_hash().into());

    let SpendKind::Conditions(spend) = &mut spends.cats[&id].items[0].kind else {
        unreachable!("the CAT is spent with conditions");
    };
    spend.add_conditions(Conditions::new().assert_my_coin_id(cat.coin.coin_id()));

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveal.reveal(&mut reveals, p2, conditions_hash)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let is_message_bound = reveal.is_message_bound(version);

    assert_eq!(tx.issuances.len(), 1);
    assert_eq!(tx.issuances[0].coin_id, cat.coin.coin_id());
    assert_eq!(tx.issuances[0].extra_delta, -100);
    assert_eq!(tx.issuances[0].verified, is_message_bound);

    let flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).expect("xch flow");
    assert_eq!(flow.issued_amount, if is_message_bound { 100 } else { 0 });

    Ok(())
}

/// A revocable CAT held by a [`P2ConditionsOrSingleton`] of the vault isn't trusted, even though its hidden puzzle is
/// the vault's, and even if the spend is bound to the vault's message. Only a revocable CAT whose paths are both a
/// [`P2Singleton`](crate::P2Singleton) of the vault is trusted. This case would be safe too, but it's deliberately
/// excluded, so that the unbound rule can't be sidestepped through the revocable exception.
#[rstest]
fn test_clear_signing_revocable_cat_in_p2_conditions_or_singleton_issuance(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1001)?;

    let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
        alice.info.launcher_id,
        Bytes::default(),
    ))?;
    let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
        alice.info.custody_hash.into(),
    ))?;
    let tail_spend = Spend::new(tail_puzzle, tail_solution);

    let cat = issue_revocable_cat(&mut sim, &mut ctx, &alice, alice.p2_puzzle_hash, 1000)?;
    let id = Id::Existing(cat.info.asset_id);

    // The test wallet can't find revocable coins whose hidden puzzle is the vault's, so they're spent directly.
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(cat);
    let (p2, conditions_hash) = send_to_p2_conditions_or_singleton_with(
        &mut sim, &mut ctx, &mut alice, id, 1000, version, spends,
    )?;

    // Melt the CAT, and reserve a fee that only the CAT's spend pays.
    let actions = [Action::run_tail(id, tail_spend, Delta::new(0, 1000))];

    let cat = cat.child(p2.tree_hash().into(), 1000);
    assert_eq!(cat.info.hidden_puzzle_hash, Some(alice.p2_puzzle_hash));
    assert_eq!(
        sim.coin_state(cat.coin.coin_id())
            .map(|state| state.spent_height),
        Some(None)
    );

    // The vault's XCH receives the melted value as change.
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    spends.add(cat);
    spends.add(sim.unspent_coins(alice.p2_puzzle_hash, false)[0]);

    let SpendKind::Conditions(spend) = &mut spends.cats[&id].items[0].kind else {
        unreachable!("the CAT is spent with conditions");
    };
    spend.add_conditions(
        Conditions::new()
            .assert_my_coin_id(cat.coin.coin_id())
            .reserve_fee(1),
    );

    // The fee is only reserved, so the transaction isn't valid on its own, but it's only parsed.
    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveal.reveal(&mut reveals, p2, conditions_hash)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin().coin_id() == cat.coin.coin_id())
        .expect("the CAT is spent");
    assert_eq!(
        spend.custody.is_message_bound(),
        reveal.is_message_bound(version)
    );

    assert_eq!(tx.issuances.len(), 1);
    assert_eq!(tx.issuances[0].coin_id, cat.coin.coin_id());
    assert_eq!(tx.issuances[0].extra_delta, -1000);
    assert!(!tx.issuances[0].verified);
    assert_eq!(tx.reserved_fee, 0);

    let flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).expect("xch flow");
    assert_eq!(flow.issued_amount, 0);

    Ok(())
}

/// The children of a spend that isn't bound to the vault's message may not be created, so they can't make up a linked
/// offer.
#[rstest]
fn test_clear_signing_unbound_p2_conditions_or_singleton_linked_offer(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
    #[values(
        P2ConditionsOrSingletonReveal::Puzzle,
        P2ConditionsOrSingletonReveal::FixedPath
    )]
    reveal: P2ConditionsOrSingletonReveal,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let (p2, conditions_hash) =
        send_to_p2_conditions_or_singleton(&mut sim, &mut ctx, &mut alice, Id::Xch, 1000, version)?;

    // The spend makes an offer, by pre-splitting the coin into another p2 conditions or singleton.
    let offer_conditions =
        Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None);
    let offer_delegated_spend = ctx.delegated_spend(offer_conditions.clone())?;
    let offer_p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        1,
        ctx.tree_hash(offer_delegated_spend.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &offer_conditions))?;

    let actions = [Action::send(
        Id::Xch,
        offer_p2.tree_hash().into(),
        1000,
        memos,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let coin = spends.xch.items[0].asset;
    assert_eq!(coin.puzzle_hash, p2.tree_hash().into());
    spends
        .conditions
        .required
        .push(Condition::assert_my_coin_id(coin.coin_id()));

    let result = alice.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveal.reveal(&mut reveals, p2, conditions_hash)?;
    reveals.reveal_p2_conditions_or_singleton(offer_p2);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let spend = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == coin)
        .expect("the p2 conditions or singleton spend is verified");
    assert!(matches!(
        spend.children[0].transfer_type,
        TransferType::OfferPreSplit(_)
    ));

    assert_eq!(tx.linked_offer.is_some(), reveal.is_message_bound(version));

    Ok(())
}

#[rstest]
fn test_clear_signing_reveal_p2_conditions_or_singleton_wrong_fixed_path(
    #[values(
        P2ConditionsOrSingletonVersion::Legacy,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember
    )]
    version: P2ConditionsOrSingletonVersion,
) {
    let conditions_hash = Bytes32::new([2; 32]);
    let quoted_conditions_hash = clvm_quote!(TreeHash::from(conditions_hash))
        .tree_hash()
        .into();

    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        Bytes32::new([1; 32]),
        0,
        quoted_conditions_hash,
        version,
    );

    let mut reveals = Reveals::default();

    // The quoted conditions hash isn't accepted in place of the conditions hash, since it's quoted again.
    for wrong_hash in [Bytes32::new([3; 32]), quoted_conditions_hash] {
        assert!(matches!(
            reveals
                .reveal_p2_conditions_or_singleton_fixed_path(p2, wrong_hash)
                .unwrap_err(),
            DriverError::WrongP2ConditionsOrSingletonFixedPath
        ));
    }

    // A fixed path that doesn't match isn't revealed, not even as the puzzle alone.
    assert!(reveals.p2_puzzle(p2.tree_hash()).is_none());

    let fixed_path_version = |reveals: &Reveals| match reveals.p2_puzzle(p2.tree_hash()) {
        Some(RevealedP2Puzzle::P2ConditionsOrSingleton {
            p2: revealed,
            fixed_path_version,
        }) => {
            assert_eq!(revealed.tree_hash(), p2.tree_hash());
            *fixed_path_version
        }
        other => panic!("expected a revealed p2 conditions or singleton, got {other:?}"),
    };

    reveals.reveal_p2_conditions_or_singleton(p2);
    assert_eq!(fixed_path_version(&reveals), None);

    reveals
        .reveal_p2_conditions_or_singleton_fixed_path(p2, conditions_hash)
        .unwrap();
    assert_eq!(fixed_path_version(&reveals), Some(version));

    // Revealing the puzzle alone again doesn't forget the fixed path.
    reveals.reveal_p2_conditions_or_singleton(p2);
    assert_eq!(fixed_path_version(&reveals), Some(version));
}

/// A fixed puzzle member only fixes the hash of its delegated puzzle. If that puzzle isn't a quote, the fixed path
/// can output whatever its solution says, so it can't be revealed as a fixed path that is bound to the vault's message.
#[test]
fn test_clear_signing_reveal_p2_conditions_or_singleton_unquoted_fixed_puzzle() -> Result<()> {
    let mut ctx = SpendContext::new();

    // A puzzle that outputs its solution as conditions.
    let echo = ctx.alloc(&1)?;
    let echo_hash: Bytes32 = ctx.tree_hash(echo).into();

    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        Bytes32::new([1; 32]),
        0,
        echo_hash,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );

    let mut reveals = Reveals::default();

    assert!(matches!(
        reveals
            .reveal_p2_conditions_or_singleton_fixed_path(p2, echo_hash)
            .unwrap_err(),
        DriverError::WrongP2ConditionsOrSingletonFixedPath
    ));

    Ok(())
}

#[rstest]
fn test_clear_signing_offer() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let IssuedAsset { id, asset_id, .. } =
        issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 1000)?;

    let notarized_payment = NotarizedPayment::new(
        Bytes32::default(),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );

    let notarized_payment_hash = tree_hash_notarized_payment(&ctx, &notarized_payment);

    let settlement_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
        notarized_payment.clone(),
    ]))?;

    let requested_payment = CoinSpend::new(
        Coin::new(Bytes32::default(), SETTLEMENT_PAYMENT_HASH.into(), 1000),
        SETTLEMENT_PAYMENT.to_vec().into(),
        ctx.serialize(&settlement_solution)?,
    );

    // Make the offer
    let actions = [Action::send(
        id,
        SETTLEMENT_PAYMENT_HASH.into(),
        1000,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            notarized_payment_hash,
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let coin_spends = [
        result.spend_bundle.coin_spends.clone(),
        vec![requested_payment.clone(), requested_payment],
    ]
    .concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 1000);
    assert_eq!(child.memos.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());

    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.external_payments.len(), 0);

    let payment = &tx.asserted_payments[0];
    assert_eq!(payment.asset, ClearSigningAsset::Xch);
    assert_eq!(payment.notarized_payment, notarized_payment);

    // The maker's asset flows. The offered coin is sent to the settlement payments puzzle, which is left out of the
    // output amount, so it's counted as unaccounted for, the same as a fee would be. This pins the current behaviour.
    assert_eq!(
        tx.asset_flows,
        [
            AssetFlow {
                asset: ClearSigningAsset::Cat {
                    asset_id: asset_id.unwrap(),
                    hidden_puzzle_hash: None,
                },
                input_amount: 1000,
                output_amount: 0,
                issued_amount: 0,
                melted_amount: 0,
                received_amount: 0,
                paid_amount: 0,
                unaccounted_amount: 1000,
            },
            AssetFlow {
                asset: ClearSigningAsset::Xch,
                input_amount: 0,
                output_amount: 0,
                issued_amount: 0,
                melted_amount: 0,
                received_amount: 1000,
                paid_amount: 0,
                unaccounted_amount: 0,
            },
        ]
    );

    // Take the offer
    let settlement_cat = result.outputs.cats[0][0];
    let maker_bundle = result.spend_bundle;

    let actions = [Action::settle(Id::Xch, notarized_payment.clone())];

    let mut spends = Spends::new(bob.p2_puzzle_hash);
    spends.add(settlement_cat);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let result =
        bob.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    sim.new_transaction(SpendBundle::new(
        [maker_bundle.coin_spends, result.spend_bundle.coin_spends].concat(),
        maker_bundle.aggregated_signature + &result.spend_bundle.aggregated_signature,
    ))?;

    let xch_flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).unwrap();
    assert_eq!(xch_flow.paid_amount, 1000);
    assert_eq!(xch_flow.unaccounted_amount, 0);
    assert_eq!(tx.reserved_fee, 0);
    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 0);
    assert_eq!(child.memos.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());

    assert_eq!(tx.asserted_payments.len(), 2);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.external_payments.len(), 1);

    let xch_payment = &tx.asserted_payments[0];
    assert_eq!(xch_payment.asset, ClearSigningAsset::Xch);
    assert_eq!(xch_payment.notarized_payment, notarized_payment);

    let cat_payment = &tx.asserted_payments[1];
    assert_eq!(
        cat_payment.asset,
        ClearSigningAsset::Cat {
            asset_id: asset_id.unwrap(),
            hidden_puzzle_hash: None,
        }
    );
    assert_eq!(cat_payment.notarized_payment.payments.len(), 1);

    let cat_payment = &cat_payment.notarized_payment.payments[0];
    assert_eq!(cat_payment.puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(cat_payment.amount, 1000);

    assert_eq!(tx.external_payments[0].payment.amount, 1000);
    assert_eq!(tx.received_payments[0].payment.amount, 1000);

    Ok(())
}

#[rstest]
fn test_clear_signing_nft_offer() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1030)?;

    // Mint an NFT
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_nft(
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            alice.p2_puzzle_hash,
            300,
            1,
        )],
    )?;
    let nft = result.outputs.nfts[0];

    let notarized_payment = NotarizedPayment::new(
        Bytes32::default(),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );

    let notarized_payment_hash = tree_hash_notarized_payment(&ctx, &notarized_payment);

    let settlement_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
        notarized_payment.clone(),
    ]))?;

    let requested_payment = CoinSpend::new(
        Coin::new(Bytes32::default(), SETTLEMENT_PAYMENT_HASH.into(), 1000),
        SETTLEMENT_PAYMENT.to_vec().into(),
        ctx.serialize(&settlement_solution)?,
    );

    let royalty_payment = NotarizedPayment::new(
        nft.info.launcher_id,
        vec![Payment::new(
            nft.info.royalty_puzzle_hash,
            30,
            ctx.hint(nft.info.royalty_puzzle_hash)?,
        )],
    );

    let royalty_payment_hash = tree_hash_notarized_payment(&ctx, &royalty_payment);

    // Make the offer
    let actions = [
        Action::update_nft(
            Id::Existing(nft.info.launcher_id),
            vec![],
            Some(TransferNftById::new(
                None,
                vec![TradePrice::new(1000, SETTLEMENT_PAYMENT_HASH.into())],
            )),
        ),
        Action::send(
            Id::Existing(nft.info.launcher_id),
            SETTLEMENT_PAYMENT_HASH.into(),
            1,
            Memos::None,
        ),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            notarized_payment_hash,
        )));
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            royalty_payment_hash,
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let coin_spends = [
        result.spend_bundle.coin_spends.clone(),
        vec![
            requested_payment,
            requested_payment_spend(&mut ctx, Bytes32::default(), &royalty_payment)?,
        ],
    ]
    .concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.memos.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());

    // The royalty is paid to the vault, since it minted the NFT
    assert_eq!(tx.asserted_payments.len(), 2);
    assert_eq!(tx.received_payments.len(), 2);
    assert_eq!(tx.external_payments.len(), 0);

    // The NFT is spent by the vault, so it's part of the trade, and the royalty is 3% of the price
    let royalty = tx
        .received_payments
        .iter()
        .find(|payment| payment.nonce == nft.info.launcher_id)
        .unwrap();
    assert_eq!(royalty.payment.amount, 30);
    assert_eq!(
        royalty.royalty_basis_points,
        Some(nft.info.royalty_basis_points)
    );

    let xch_payment = &tx.asserted_payments[0];
    assert_eq!(xch_payment.asset, ClearSigningAsset::Xch);
    assert_eq!(xch_payment.notarized_payment, notarized_payment);

    // The maker's asset flows. The offered coin is sent to the settlement payments puzzle, which is left out of the
    // output amount, so it's counted as unaccounted for, the same as a fee would be. This pins the current behaviour.
    assert_eq!(
        tx.asset_flows,
        [
            AssetFlow {
                asset: ClearSigningAsset::Nft {
                    launcher_id: nft.info.launcher_id,
                    metadata: nft.info.metadata,
                    metadata_updater_puzzle_hash: nft.info.metadata_updater_puzzle_hash,
                    royalty_puzzle_hash: nft.info.royalty_puzzle_hash,
                    royalty_basis_points: nft.info.royalty_basis_points,
                },
                input_amount: 1,
                output_amount: 0,
                issued_amount: 0,
                melted_amount: 0,
                received_amount: 0,
                paid_amount: 0,
                unaccounted_amount: 1,
            },
            AssetFlow {
                asset: ClearSigningAsset::Xch,
                input_amount: 0,
                output_amount: 0,
                issued_amount: 0,
                melted_amount: 0,
                // The price and the royalty, which is paid to the vault.
                received_amount: 1030,
                paid_amount: 0,
                unaccounted_amount: 0,
            },
        ]
    );

    // Take the offer
    let settlement_nft = result.outputs.nfts[0];
    let maker_bundle = result.spend_bundle;

    // The royalty is paid with `settle_royalty`, which makes the same payment as the maker asserted.
    let actions = [
        Action::settle(Id::Xch, notarized_payment.clone()),
        Action::settle_royalty(
            &mut ctx,
            Id::Xch,
            nft.info.launcher_id,
            nft.info.royalty_puzzle_hash,
            30,
        )?,
    ];
    let Action::Settle(royalty_settlement) = &actions[1] else {
        unreachable!("settle_royalty settles a payment");
    };
    assert_eq!(
        tree_hash_notarized_payment(&ctx, &royalty_settlement.notarized_payment),
        royalty_payment_hash
    );

    let mut spends = Spends::new(bob.p2_puzzle_hash);
    spends.add(settlement_nft);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let result =
        bob.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    sim.new_transaction(SpendBundle::new(
        [maker_bundle.coin_spends, result.spend_bundle.coin_spends].concat(),
        maker_bundle.aggregated_signature + &result.spend_bundle.aggregated_signature,
    ))?;

    let xch_flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).unwrap();
    assert_eq!(xch_flow.paid_amount, 1030);
    assert_eq!(xch_flow.unaccounted_amount, 0);
    assert_eq!(tx.reserved_fee, 0);
    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 0);
    assert_eq!(child.memos.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());

    assert_eq!(tx.asserted_payments.len(), 3);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.external_payments.len(), 2);

    let xch_payment = &tx.asserted_payments[0];
    assert_eq!(xch_payment.asset, ClearSigningAsset::Xch);
    assert_eq!(xch_payment.notarized_payment, notarized_payment);

    let xch_royalty_payment = &tx.asserted_payments[1];
    assert_eq!(xch_royalty_payment.asset, ClearSigningAsset::Xch);
    assert_eq!(
        xch_royalty_payment.notarized_payment.nonce,
        nft.info.launcher_id
    );

    let xch_royalty_payment = &xch_royalty_payment.notarized_payment.payments[0];
    assert_eq!(
        xch_royalty_payment.puzzle_hash,
        nft.info.royalty_puzzle_hash
    );
    assert_eq!(xch_royalty_payment.amount, 30);

    let nft_payment = &tx.asserted_payments[2];
    assert_eq!(
        nft_payment.asset,
        ClearSigningAsset::Nft {
            launcher_id: nft.info.launcher_id,
            metadata: nft.info.metadata,
            metadata_updater_puzzle_hash: nft.info.metadata_updater_puzzle_hash,
            royalty_puzzle_hash: nft.info.royalty_puzzle_hash,
            royalty_basis_points: nft.info.royalty_basis_points,
        }
    );
    assert_eq!(nft_payment.notarized_payment.payments.len(), 1);

    let nft_payment = &nft_payment.notarized_payment.payments[0];
    assert_eq!(nft_payment.puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(nft_payment.amount, 1);

    assert_eq!(tx.external_payments[0].payment.amount, 1000);
    assert_eq!(tx.external_payments[0].royalty_basis_points, None);
    assert_eq!(tx.external_payments[1].payment.amount, 30);
    assert_eq!(
        tx.external_payments[1].royalty_basis_points,
        Some(nft.info.royalty_basis_points)
    );
    assert_eq!(tx.received_payments[0].payment.amount, 1);
    assert_eq!(tx.received_payments[0].royalty_basis_points, None);

    Ok(())
}

/// Reveals a requested payment to the vault from a settlement coin with the given puzzle, and has the vault assert
/// its announcement.
fn parse_asserted_settlement_payment(
    ctx: &mut SpendContext,
    vault: &TestVault,
    settlement_puzzle: NodePtr,
) -> Result<Result<VaultTransaction, DriverError>> {
    parse_asserted_settlement_payments(ctx, vault, &[settlement_puzzle])
}

/// Reveals the same requested payment to the vault for each settlement puzzle, and asserts each of their
/// announcements from the vault.
fn parse_asserted_settlement_payments(
    ctx: &mut SpendContext,
    vault: &TestVault,
    settlement_puzzles: &[NodePtr],
) -> Result<Result<VaultTransaction, DriverError>> {
    let notarized_payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(vault.p2_puzzle_hash, 1, Memos::None)],
    );
    let settlement_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
        notarized_payment.clone(),
    ]))?;
    let payment_hash = tree_hash_notarized_payment(ctx, &notarized_payment);

    parse_revealed_payments(
        ctx,
        vault,
        settlement_puzzles,
        settlement_solution,
        Some(payment_hash),
    )
}

fn parse_revealed_payments(
    ctx: &mut SpendContext,
    vault: &TestVault,
    settlement_puzzles: &[NodePtr],
    settlement_solution: NodePtr,
    asserted_hash: Option<TreeHash>,
) -> Result<Result<VaultTransaction, DriverError>> {
    let mut coin_spends = Vec::new();
    let mut conditions = Conditions::new();

    for &settlement_puzzle in settlement_puzzles {
        let settlement_puzzle_hash: Bytes32 = ctx.tree_hash(settlement_puzzle).into();

        // Requested payments are revealed as coin spends with a default parent coin id.
        coin_spends.push(CoinSpend::new(
            Coin::new(Bytes32::default(), settlement_puzzle_hash, 1),
            ctx.serialize(&settlement_puzzle)?,
            ctx.serialize(&settlement_solution)?,
        ));

        if let Some(hash) = asserted_hash {
            conditions = conditions
                .assert_puzzle_announcement(announcement_id(settlement_puzzle_hash, hash));
        }
    }

    let delegated_spend = ctx.delegated_spend(conditions.create_coin(
        vault.info.custody_hash.into(),
        1,
        Memos::None,
    ))?;

    let reveals = Reveals::from_coin_spends(ctx, &coin_spends)?;

    Ok(parse_vault_transaction(
        reveals,
        ctx,
        vault.info.launcher_id,
        delegated_spend,
    ))
}

#[rstest]
fn test_clear_signing_asserted_nft_payment_with_owner(
    #[values(None, Some(Bytes32::new([8; 32])))] owner: Option<Bytes32>,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = NftInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        owner,
        Bytes32::new([2; 32]),
        300,
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;

    // The settlement coin's puzzle hash commits to the NFT's owner, so the announcement is matched for the owner that
    // the requested payment is revealed with.
    let tx = parse_asserted_settlement_payment(&mut ctx, &alice, puzzle)??;

    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(
        tx.asserted_payments[0].asset,
        ClearSigningAsset::Nft {
            launcher_id: info.launcher_id,
            metadata: info.metadata,
            metadata_updater_puzzle_hash: info.metadata_updater_puzzle_hash,
            royalty_puzzle_hash: info.royalty_puzzle_hash,
            royalty_basis_points: info.royalty_basis_points,
        }
    );
    assert_eq!(tx.received_payments.len(), 1);

    Ok(())
}

/// A settlement coin of an NFT only pays the NFT itself with an odd amount. An even amount is paid in XCH, so it can't
/// be reported as a payment of the NFT, even if another payment of the same coin has an odd amount.
#[rstest]
fn test_clear_signing_nft_payment_amounts(
    #[values(&[], &[1], &[3], &[0], &[2], &[1, 2], &[2, 1], &[1, 1])] amounts: &[u64],
    #[values(false, true)] asserted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = NftInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        None,
        Bytes32::new([2; 32]),
        300,
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;

    let payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        amounts
            .iter()
            .map(|&amount| Payment::new(alice.p2_puzzle_hash, amount, Memos::None))
            .collect(),
    );
    let hash = tree_hash_notarized_payment(&ctx, &payment);
    let solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![payment]))?;

    let result = parse_revealed_payments(
        &mut ctx,
        &alice,
        &[puzzle],
        solution,
        asserted.then_some(hash),
    )?;

    if !asserted {
        // The transaction doesn't depend on the payment, so it isn't reported
        assert!(result?.asserted_payments.is_empty());
    } else if matches!(amounts, [1 | 3]) {
        let tx = result?;
        assert_eq!(tx.received_payments.len(), 1);
        assert!(matches!(
            tx.received_payments[0].asset,
            ClearSigningAsset::Nft { launcher_id, .. } if launcher_id == info.launcher_id
        ));
    } else {
        assert!(matches!(
            result,
            Err(DriverError::UnsupportedSingletonPayment)
        ));
    }

    Ok(())
}

/// The same as [`test_clear_signing_nft_payment_amounts`], for a settlement spend that's valid on chain. The even
/// payment to Alice is an XCH coin, and the NFT is paid to Bob.
#[test]
fn test_clear_signing_spent_nft_even_payment() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1)?;

    let minted = bob.spend(&mut sim, &mut ctx, &[Action::mint_empty_nft()])?;
    let id = Id::Existing(minted.outputs.nfts[&Id::New(0)].info.launcher_id);
    let offered = bob.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            id,
            SETTLEMENT_PAYMENT_HASH.into(),
            1,
            Memos::None,
        )],
    )?;
    let nft = offered.outputs.nfts[&id];

    let even_payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(alice.p2_puzzle_hash, 2, Memos::None)],
    );
    let nft_payment = NotarizedPayment::new(
        Bytes32::default(),
        vec![Payment::new(bob.p2_puzzle_hash, 1, Memos::None)],
    );
    let hash = tree_hash_notarized_payment(&ctx, &even_payment);
    let paid_nft = nft.unlock_settlement(&mut ctx, vec![even_payment, nft_payment])?;
    assert_eq!(paid_nft.info.p2_puzzle_hash, bob.p2_puzzle_hash);

    // The settlement coin only has the NFT's own mojo, so the even payment is funded by another coin
    let funding = sim.new_coin(SETTLEMENT_PAYMENT_HASH.into(), 2);
    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let solution = ctx.alloc(&SettlementPaymentsSolution::new(Vec::new()))?;
    ctx.spend(funding, Spend::new(settlement, solution))?;

    let coin_spends = ctx.take();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    sim.spend_coins(coin_spends, &[])?;

    assert!(sim.coin_state(paid_nft.coin.coin_id()).is_some());
    let even_coin = Coin::new(nft.coin.coin_id(), alice.p2_puzzle_hash, 2);
    assert!(sim.coin_state(even_coin.coin_id()).is_some());

    let delegated_spend = ctx.delegated_spend(
        Conditions::new()
            .create_coin(alice.info.custody_hash.into(), 1, Memos::None)
            .assert_puzzle_announcement(announcement_id(nft.coin.puzzle_hash, hash)),
    )?;
    let result =
        parse_vault_transaction(reveals, &mut ctx, alice.info.launcher_id, delegated_spend);
    assert!(matches!(
        result,
        Err(DriverError::UnsupportedSingletonPayment)
    ));

    Ok(())
}

/// A linked offer's asserted payments follow the same rule as those of the transaction.
#[rstest]
fn test_clear_signing_linked_offer_nft_payment_amounts(#[values(1, 2)] amount: u64) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = NftInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        None,
        Bytes32::new([2; 32]),
        300,
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let nft_puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;
    let nft_puzzle_hash: Bytes32 = ctx.tree_hash(nft_puzzle).into();

    let payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(alice.p2_puzzle_hash, amount, Memos::None)],
    );
    let hash = tree_hash_notarized_payment(&ctx, &payment);
    let nft_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![payment]))?;

    let fixed_conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None)
        .assert_puzzle_announcement(announcement_id(nft_puzzle_hash, hash));
    let fixed_spend = ctx.delegated_spend(fixed_conditions.clone())?;
    let pre_split = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        ctx.tree_hash(fixed_spend.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &fixed_conditions))?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            Id::Xch,
            pre_split.tree_hash().into(),
            1000,
            memos,
        )],
    )?;

    let mut coin_spends = result.spend_bundle.coin_spends;
    coin_spends.push(CoinSpend::new(
        Coin::new(Bytes32::default(), nft_puzzle_hash, 1),
        ctx.serialize(&nft_puzzle)?,
        ctx.serialize(&nft_solution)?,
    ));
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(pre_split);
    let result = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    );

    if amount % 2 == 1 {
        let received = result?
            .linked_offer
            .expect("linked offer")
            .received_payments;
        assert_eq!(received.len(), 1);
        assert!(matches!(received[0].asset, ClearSigningAsset::Nft { .. }));
    } else {
        assert!(matches!(
            result,
            Err(DriverError::UnsupportedSingletonPayment)
        ));
    }

    Ok(())
}

/// Where the vault sends an NFT it spends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NftDestination {
    /// Somewhere other than an offer, so the NFT isn't traded.
    Elsewhere,
    /// The settlement puzzle, so the transaction offers it.
    Settlement,
    /// A pre-split coin whose fixed conditions offer it and assert the payments, so the linked offer trades it.
    PreSplit,
}

/// An NFT that the vault spends is only part of the trade if the spend offers it (to the settlement puzzle or a
/// pre-split coin). An NFT that's only sent elsewhere in the same transaction isn't traded, so a payment to its royalty
/// puzzle hash isn't labelled as its royalty, even though the transaction offers enough to cover it. Nor is it if the
/// NFT's spend offers an XCH child (an even output) rather than the NFT.
#[rstest]
fn test_clear_signing_royalty_of_spent_nft(
    #[values(
        NftDestination::Elsewhere,
        NftDestination::Settlement,
        NftDestination::PreSplit
    )]
    destination: NftDestination,
    #[values(false, true)] offers_xch_child: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1001)?;

    let royalty_puzzle_hash = Bytes32::new([5; 32]);
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_nft(
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            royalty_puzzle_hash,
            5000,
            1,
        )],
    )?;
    let nft = result.outputs.nfts[0];

    // A 50% royalty of the 1000 mojo price
    let royalty_payment = NotarizedPayment::new(
        nft.info.launcher_id,
        vec![Payment::new(royalty_puzzle_hash, 500, Memos::None)],
    );
    let price_payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    let assertions = Conditions::new()
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &royalty_payment),
        ))
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &price_payment),
        ));

    let mut p2 = None;

    let (nft_destination, nft_memos, vault_conditions) = match destination {
        NftDestination::Elsewhere => (Bytes32::new([6; 32]), Memos::None, assertions),
        NftDestination::Settlement => (SETTLEMENT_PAYMENT_HASH.into(), Memos::None, assertions),
        NftDestination::PreSplit => {
            let fixed_conditions =
                assertions.create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1, Memos::None);
            let fixed_spend = ctx.delegated_spend(fixed_conditions.clone())?;
            let pre_split = P2ConditionsOrSingleton::from_quoted_conditions_hash(
                alice.info.launcher_id,
                0,
                ctx.tree_hash(fixed_spend.puzzle).into(),
                P2ConditionsOrSingletonVersion::FixedPuzzleMember,
            );
            p2 = Some(pre_split);
            let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &fixed_conditions))?;
            (pre_split.tree_hash().into(), memos, Conditions::new())
        }
    };

    let actions = [
        Action::send(
            Id::Existing(nft.info.launcher_id),
            nft_destination,
            1,
            nft_memos,
        ),
        Action::send(Id::Xch, SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let deltas = spends.apply(&mut ctx, &actions)?;

    if offers_xch_child {
        let SpendKind::Conditions(spend) = &mut spends.nfts[&Id::Existing(nft.info.launcher_id)]
            .lineage
            .last_mut()
            .expect("the NFT is spent")
            .kind
        else {
            unreachable!("the NFT is spent with conditions");
        };
        spend.add_conditions(Conditions::new().create_coin(
            SETTLEMENT_PAYMENT_HASH.into(),
            0,
            Memos::None,
        ));
    }

    let result =
        alice.partial_applied_spend(&mut sim, &mut ctx, spends, &deltas, vault_conditions)?;
    let coin_spends = [
        result.spend_bundle.coin_spends,
        vec![
            requested_payment_spend(&mut ctx, Bytes32::default(), &royalty_payment)?,
            requested_payment_spend(&mut ctx, Bytes32::default(), &price_payment)?,
        ],
    ]
    .concat();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    if let Some(p2) = p2 {
        reveals.reveal_p2_conditions_or_singleton(p2);
    }
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert!(tx.spends.iter().any(|spend| matches!(
        &spend.asset,
        ParsedAsset::Nft(spent) if spent.info.launcher_id == nft.info.launcher_id
    )));

    let external_payments = if destination == NftDestination::PreSplit {
        assert!(tx.external_payments.is_empty());
        tx.linked_offer.expect("linked offer").external_payments
    } else {
        tx.external_payments
    };
    assert_eq!(external_payments.len(), 1);
    assert_eq!(
        external_payments[0].royalty_basis_points,
        (destination != NftDestination::Elsewhere).then_some(5000)
    );

    Ok(())
}

/// The transaction and its linked offer are separate trades, so an NFT that one of them offers isn't part of the other.
/// A payment to its royalty puzzle hash that the other trade asserts isn't labelled as its royalty, even though that
/// trade's value would cover it.
#[rstest]
fn test_clear_signing_royalty_of_nft_offered_by_other_trade(
    #[values(false, true)] nft_in_linked_offer: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1001)?;

    let royalty_puzzle_hash = Bytes32::new([5; 32]);
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::mint_nft(
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            royalty_puzzle_hash,
            5000,
            1,
        )],
    )?;
    let nft = result.outputs.nfts[0];

    // A 50% royalty of the 1000 mojo price, which the trade that doesn't offer the NFT asserts
    let royalty_payment = NotarizedPayment::new(
        nft.info.launcher_id,
        vec![Payment::new(royalty_puzzle_hash, 500, Memos::None)],
    );
    let price_payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    let assertions = Conditions::new()
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &royalty_payment),
        ))
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &price_payment),
        ));

    // The linked offer settles either the NFT or 1000 XCH, and the transaction offers the other one
    let (fixed_conditions, vault_conditions) = if nft_in_linked_offer {
        (
            Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1, Memos::None),
            assertions,
        )
    } else {
        (
            assertions.create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None),
            Conditions::new(),
        )
    };
    let fixed_spend = ctx.delegated_spend(fixed_conditions.clone())?;
    let pre_split = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        ctx.tree_hash(fixed_spend.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &fixed_conditions))?;

    let (nft_destination, nft_memos, xch_destination, xch_memos) = if nft_in_linked_offer {
        (
            pre_split.tree_hash().into(),
            memos,
            SETTLEMENT_PAYMENT_HASH.into(),
            Memos::None,
        )
    } else {
        (
            SETTLEMENT_PAYMENT_HASH.into(),
            Memos::None,
            pre_split.tree_hash().into(),
            memos,
        )
    };
    let actions = [
        Action::send(
            Id::Existing(nft.info.launcher_id),
            nft_destination,
            1,
            nft_memos,
        ),
        Action::send(Id::Xch, xch_destination, 1000, xch_memos),
    ];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    let coin_spends = [
        result.spend_bundle.coin_spends,
        vec![
            requested_payment_spend(&mut ctx, Bytes32::default(), &royalty_payment)?,
            requested_payment_spend(&mut ctx, Bytes32::default(), &price_payment)?,
        ],
    ]
    .concat();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(pre_split);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // The royalty is asserted by the trade that doesn't offer the NFT
    let linked_offer = tx.linked_offer.expect("linked offer");
    let external_payments = if nft_in_linked_offer {
        assert!(linked_offer.external_payments.is_empty());
        tx.external_payments
    } else {
        assert!(tx.external_payments.is_empty());
        linked_offer.external_payments
    };
    assert_eq!(external_payments.len(), 1);
    assert_eq!(external_payments[0].nonce, nft.info.launcher_id);
    assert_eq!(external_payments[0].royalty_basis_points, None);

    Ok(())
}

/// How an NFT's royalty payment relates to the trade it's asserted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoyaltyCase {
    /// The NFT's payment is asserted, and the royalty is 50% of the 1000 mojo trade value.
    Royalty,
    /// The royalty is more than 50% of the trade value.
    TooLarge,
    /// The NFT's info is revealed, but its payment isn't asserted, so it isn't part of the trade.
    NftNotInTrade,
    /// The payment isn't to the NFT's royalty puzzle hash.
    WrongPuzzleHash,
    /// The royalty is split into two payments, which add up to more than 50% of the trade value.
    SplitTooLarge,
    /// The royalty is split into two payments, which add up to at most 50% of the trade value.
    Split,
    /// The NFT's royalty is more than 100%, which isn't a share of the trade price.
    OverOneHundredPercent,
    /// The NFT has no royalty, and the payment is zero.
    NoRoyalty,
}

impl RoyaltyCase {
    fn basis_points(self) -> u16 {
        match self {
            Self::OverOneHundredPercent => 20_000,
            Self::NoRoyalty => 0,
            _ => 5000,
        }
    }

    fn amounts(self) -> &'static [u64] {
        match self {
            Self::TooLarge => &[501],
            Self::SplitTooLarge => &[300, 201],
            Self::Split => &[300, 200],
            Self::NoRoyalty => &[0],
            _ => &[500],
        }
    }

    fn is_royalty(self) -> bool {
        matches!(self, Self::Royalty | Self::Split)
    }
}

/// Where the value of the trade, which the royalty is checked against, comes from.
#[derive(Debug, Clone, Copy)]
enum TradeValue {
    /// The vault asserts a payment of the price to the seller.
    PricePayment,
    /// The vault sends the price to the settlement puzzle.
    Offered,
    /// The vault sends the price to a pre-split coin, whose fixed conditions assert the payments.
    PreSplit,
    /// The vault sends the price to the settlement puzzle, but the payments are asserted by a pre-split coin that
    /// settles nothing. The linked offer is a separate trade, so the price isn't part of its value.
    OfferedOutsidePreSplit,
}

#[rstest]
fn test_clear_signing_royalty_payment(
    #[values(
        TradeValue::PricePayment,
        TradeValue::Offered,
        TradeValue::PreSplit,
        TradeValue::OfferedOutsidePreSplit
    )]
    trade_value: TradeValue,
    #[values(
        RoyaltyCase::Royalty,
        RoyaltyCase::TooLarge,
        RoyaltyCase::NftNotInTrade,
        RoyaltyCase::WrongPuzzleHash,
        RoyaltyCase::SplitTooLarge,
        RoyaltyCase::Split,
        RoyaltyCase::OverOneHundredPercent,
        RoyaltyCase::NoRoyalty
    )]
    case: RoyaltyCase,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;
    let coin = vault_coin(&alice, 1000);

    // An NFT with a 50% royalty, which the vault requests. It's high enough that counting the royalty itself as part
    // of the trade value would make the TooLarge royalty fit.
    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = NftInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        None,
        Bytes32::new([2; 32]),
        case.basis_points(),
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let nft_puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;
    let nft_puzzle_hash: Bytes32 = ctx.tree_hash(nft_puzzle).into();

    let nonce = Bytes32::new([9; 32]);
    let nft_payment = NotarizedPayment::new(
        nonce,
        vec![Payment::new(alice.p2_puzzle_hash, 1, Memos::None)],
    );
    let royalty_puzzle_hash = if case == RoyaltyCase::WrongPuzzleHash {
        Bytes32::new([4; 32])
    } else {
        info.royalty_puzzle_hash
    };

    let nft_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![nft_payment.clone()]))?;
    let mut coin_spends = vec![CoinSpend::new(
        Coin::new(Bytes32::default(), nft_puzzle_hash, 1),
        ctx.serialize(&nft_puzzle)?,
        ctx.serialize(&nft_solution)?,
    )];
    let mut assertions = Conditions::new();

    // Each royalty payment is a separate notarized payment, so each has its own announcement
    for &amount in case.amounts() {
        let royalty_payment = NotarizedPayment::new(
            info.launcher_id,
            vec![Payment::new(royalty_puzzle_hash, amount, Memos::None)],
        );
        coin_spends.push(requested_payment_spend(
            &mut ctx,
            Bytes32::default(),
            &royalty_payment,
        )?);
        assertions = assertions.assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &royalty_payment),
        ));
    }

    if case != RoyaltyCase::NftNotInTrade {
        assertions = assertions.assert_puzzle_announcement(announcement_id(
            nft_puzzle_hash,
            tree_hash_notarized_payment(&ctx, &nft_payment),
        ));
    }

    let mut p2 = None;

    let (coin_conditions, vault_conditions) = match trade_value {
        TradeValue::PricePayment => {
            let price_payment = NotarizedPayment::new(
                nonce,
                vec![Payment::new(Bytes32::new([3; 32]), 1000, Memos::None)],
            );
            coin_spends.push(requested_payment_spend(
                &mut ctx,
                Bytes32::default(),
                &price_payment,
            )?);
            let assertions = assertions.assert_puzzle_announcement(announcement_id(
                SETTLEMENT_PAYMENT_HASH.into(),
                tree_hash_notarized_payment(&ctx, &price_payment),
            ));

            (
                Conditions::new().create_coin(alice.p2_puzzle_hash, 1000, Memos::None),
                assertions,
            )
        }
        TradeValue::Offered => (
            Conditions::new().create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None),
            assertions,
        ),
        TradeValue::PreSplit | TradeValue::OfferedOutsidePreSplit => {
            let outside = matches!(trade_value, TradeValue::OfferedOutsidePreSplit);
            let settlement_amount = if outside { 0 } else { 1000 };
            let fixed_conditions = assertions.create_coin(
                SETTLEMENT_PAYMENT_HASH.into(),
                settlement_amount,
                Memos::None,
            );
            let fixed_spend = ctx.delegated_spend(fixed_conditions.clone())?;
            let pre_split = P2ConditionsOrSingleton::from_quoted_conditions_hash(
                alice.info.launcher_id,
                0,
                ctx.tree_hash(fixed_spend.puzzle).into(),
                P2ConditionsOrSingletonVersion::FixedPuzzleMember,
            );
            let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &fixed_conditions))?;
            p2 = Some(pre_split);

            let mut coin_conditions = Conditions::new().create_coin(
                pre_split.tree_hash().into(),
                settlement_amount,
                memos,
            );

            if outside {
                coin_conditions =
                    coin_conditions.create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None);
            }

            (coin_conditions, Conditions::new())
        }
    };

    let delegated_spend = ctx.delegated_spend(coin_conditions)?;
    let tx = parse_linked_spend_with_reveals(
        &mut ctx,
        &alice,
        coin,
        delegated_spend,
        vault_conditions,
        &coin_spends,
        |reveals| {
            if let Some(p2) = p2 {
                reveals.reveal_p2_conditions_or_singleton(p2);
            }
        },
    )??;

    // The royalty payment is reported either way, but only labeled when it's a royalty of the trade
    let external_payments =
        if let TradeValue::PreSplit | TradeValue::OfferedOutsidePreSplit = trade_value {
            assert!(tx.external_payments.is_empty());
            tx.linked_offer.unwrap().external_payments
        } else {
            tx.external_payments
        };

    let royalties: Vec<_> = external_payments
        .iter()
        .filter(|payment| payment.nonce == info.launcher_id)
        .collect();
    assert_eq!(royalties.len(), case.amounts().len());

    for royalty in royalties {
        assert_eq!(
            royalty.royalty_basis_points,
            (case.is_royalty() && !matches!(trade_value, TradeValue::OfferedOutsidePreSplit))
                .then_some(case.basis_points())
        );
    }

    for payment in &external_payments {
        if payment.nonce != info.launcher_id {
            assert_eq!(payment.royalty_basis_points, None);
        }
    }

    Ok(())
}

#[test]
fn test_clear_signing_asserted_nft_payment_with_two_owners() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let puzzles = [None, Some(Bytes32::new([8; 32]))]
        .into_iter()
        .map(|owner| {
            NftInfo::new(
                Bytes32::new([1; 32]),
                HashedPtr::NIL,
                NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
                owner,
                Bytes32::new([2; 32]),
                300,
                SETTLEMENT_PAYMENT_HASH.into(),
            )
            .into_layers(settlement)
            .construct_puzzle(&mut ctx)
        })
        .collect::<Result<Vec<_>, _>>()?;

    // The same payment is asserted for settlement coins of the NFT with two different owners. Only one coin of the NFT
    // can exist, so the payment is only reported once.
    let tx = parse_asserted_settlement_payments(&mut ctx, &alice, &puzzles)??;

    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(tx.received_payments.len(), 1);

    Ok(())
}

#[test]
fn test_clear_signing_asserted_metadata_singleton_payment() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = MetadataSingletonInfo::new(
        Bytes32::new([1; 32]),
        HashedPtr::NIL,
        NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;

    // Metadata singletons (such as NFT0s and DataLayer stores) can't be represented as a clear
    // signing asset, so an asserted payment of one can't be reported, and isn't silently left out
    assert!(matches!(
        parse_asserted_settlement_payment(&mut ctx, &alice, puzzle)?,
        Err(DriverError::UnsupportedAssertedMetadataSingletonPayment)
    ));

    // The settlement announcement commits to the entire payment, including
    // fields beyond the memos that are ignored by the typed payment decoder.
    let raw = ctx.alloc(&clvm_list!(
        Bytes32::new([9; 32]),
        clvm_list!(alice.p2_puzzle_hash, 1, (), 42)
    ))?;
    let solution = ctx.alloc(&clvm_list!(raw))?;
    let hash = ctx.tree_hash(raw);
    assert!(matches!(
        parse_revealed_payments(&mut ctx, &alice, &[puzzle], solution, Some(hash))?,
        Err(DriverError::UnsupportedAssertedMetadataSingletonPayment)
    ));
    let unasserted = parse_revealed_payments(&mut ctx, &alice, &[puzzle], solution, None)??;
    assert!(unasserted.asserted_payments.is_empty());

    Ok(())
}

#[rstest]
fn test_clear_signing_spent_metadata_singleton_payment(
    #[values(false, true)] asserted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let ctx = &mut SpendContext::new();
    let alice = TestVault::mint(&mut sim, ctx, 0)?;
    let minter = sim.bls(1);
    let (launch, eve) = crate::Launcher::new(minter.coin.coin_id(), 1)
        .create_eve_metadata_singleton(
            ctx,
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            SETTLEMENT_PAYMENT_HASH.into(),
        )?;
    crate::StandardLayer::new(minter.pk).spend(ctx, minter.coin, launch)?;
    sim.spend_coins(ctx.take(), &[minter.sk])?;

    let payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(alice.p2_puzzle_hash, 1, Memos::None)],
    );
    let hash = tree_hash_notarized_payment(ctx, &payment);
    let child = eve.unlock_settlement(ctx, vec![payment])?;
    assert_eq!(child.info.p2_puzzle_hash, alice.p2_puzzle_hash);
    let spends = ctx.take();
    let reveals = Reveals::from_coin_spends(ctx, &spends)?;
    sim.spend_coins(spends, &[])?;
    let mut conditions =
        Conditions::new().create_coin(alice.info.custody_hash.into(), 1, Memos::None);
    if asserted {
        conditions =
            conditions.assert_puzzle_announcement(announcement_id(eve.coin.puzzle_hash, hash));
    }
    let delegated = ctx.delegated_spend(conditions)?;
    let tx = parse_vault_transaction(reveals, ctx, alice.info.launcher_id, delegated);
    if asserted {
        assert!(matches!(
            tx,
            Err(DriverError::UnsupportedAssertedMetadataSingletonPayment)
        ));
    } else {
        assert!(tx?.asserted_payments.is_empty());
    }
    Ok(())
}

#[test]
fn test_clear_signing_asserted_option_payment() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let settlement = ctx.alloc_mod::<SettlementPayment>()?;
    let info = OptionInfo::new(
        Bytes32::new([1; 32]),
        Bytes32::new([2; 32]),
        Bytes32::new([3; 32]),
        SETTLEMENT_PAYMENT_HASH.into(),
    );
    let puzzle = info.into_layers(settlement).construct_puzzle(&mut ctx)?;

    // Option contracts can't be represented as a clear signing asset, so an asserted payment of one can't be reported,
    // and isn't silently left out either.
    assert!(matches!(
        parse_asserted_settlement_payment(&mut ctx, &alice, puzzle)?,
        Err(DriverError::UnsupportedAssertedOptionPayment)
    ));

    Ok(())
}

#[rstest]
fn test_clear_signing_single_sided_offer() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 0)?;

    let IssuedAsset { id, asset_id, .. } =
        issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 1000)?;

    // Make the offer
    let result = alice.partial_spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            id,
            SETTLEMENT_PAYMENT_HASH.into(),
            1000,
            Memos::None,
        )],
    )?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 1000);
    assert_eq!(child.memos.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());

    assert_eq!(tx.asserted_payments.len(), 0);
    assert_eq!(tx.received_payments.len(), 0);
    assert_eq!(tx.external_payments.len(), 0);

    // The maker's asset flows. The offered coin is sent to the settlement payments puzzle, which is left out of the
    // output amount, so it's counted as unaccounted for, the same as a fee would be. Nothing is requested in return. This pins the current behaviour.
    assert_eq!(
        tx.asset_flows,
        [AssetFlow {
            asset: ClearSigningAsset::Cat {
                asset_id: asset_id.unwrap(),
                hidden_puzzle_hash: None,
            },
            input_amount: 1000,
            output_amount: 0,
            issued_amount: 0,
            melted_amount: 0,
            received_amount: 0,
            paid_amount: 0,
            unaccounted_amount: 1000,
        }]
    );

    // Take the offer
    let settlement_cat = result.outputs.cats[0][0];
    let maker_bundle = result.spend_bundle;

    let actions = [];

    let mut spends = Spends::new(bob.p2_puzzle_hash);
    spends.add(settlement_cat);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let result =
        bob.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    sim.new_transaction(SpendBundle::new(
        [maker_bundle.coin_spends, result.spend_bundle.coin_spends].concat(),
        maker_bundle.aggregated_signature + &result.spend_bundle.aggregated_signature,
    ))?;

    let cat_asset = ClearSigningAsset::Cat {
        asset_id: asset_id.unwrap(),
        hidden_puzzle_hash: None,
    };
    assert_eq!(
        asset_flow(&tx.asset_flows, cat_asset).map(|flow| flow.unaccounted_amount),
        Some(1)
    );
    assert_eq!(tx.reserved_fee, 0);
    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 0);

    assert_eq!(tx.asserted_payments.len(), 1);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.external_payments.len(), 0);

    let cat_payment = &tx.asserted_payments[0];
    assert_eq!(
        cat_payment.asset,
        ClearSigningAsset::Cat {
            asset_id: asset_id.unwrap(),
            hidden_puzzle_hash: None,
        }
    );
    assert_eq!(cat_payment.notarized_payment.payments.len(), 1);

    let cat_payment = &cat_payment.notarized_payment.payments[0];
    assert_eq!(cat_payment.puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(cat_payment.amount, 1000);

    Ok(())
}

#[rstest]
fn test_clear_signing_pre_split_offer() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let IssuedAsset { id, asset_id, .. } =
        issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 1000)?;

    let notarized_payment = NotarizedPayment::new(
        Bytes32::default(),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );

    let notarized_payment_hash = tree_hash_notarized_payment(&ctx, &notarized_payment);

    let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;
    let settlement_puzzle = Puzzle::parse(&ctx, settlement_puzzle);
    let settlement_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
        notarized_payment.clone(),
    ]))?;

    let conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 750, Memos::None)
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            notarized_payment_hash,
        ));
    let delegated_spend = ctx.delegated_spend(conditions.clone())?;
    let delegated_puzzle_hash = ctx.tree_hash(delegated_spend.puzzle).into();

    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        delegated_puzzle_hash,
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &conditions))?;

    // Make the offer
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, p2.tree_hash().into(), 750, memos)],
    )?;
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(p2);
    reveals.reveal_settlement_payment(&mut ctx, settlement_puzzle, settlement_solution)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 2);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 750);
    assert_eq!(child.memos.p2_puzzle_hash, p2.tree_hash().into());
    assert_eq!(
        child.transfer_type,
        TransferType::OfferPreSplit(OfferPreSplitInfo {
            launcher_id: p2.launcher_id,
            nonce: p2.nonce,
            fixed_conditions: conditions.into_vec(),
            settlement_amount: 750,
        })
    );

    let child = &spend.children[1];
    assert_eq!(child.asset.coin().amount, 250);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    assert_eq!(tx.asserted_payments.len(), 0);
    assert_eq!(tx.received_payments.len(), 0);
    assert_eq!(tx.external_payments.len(), 0);

    assert_eq!(tx.linked_offer.as_ref().unwrap().reserved_fee, 0);
    assert_eq!(tx.linked_offer.as_ref().unwrap().received_payments.len(), 1);
    assert_eq!(
        tx.linked_offer.as_ref().unwrap().received_payments[0].asset,
        ClearSigningAsset::Xch
    );
    assert_eq!(
        tx.linked_offer.as_ref().unwrap().received_payments[0]
            .payment
            .amount,
        1000
    );
    assert_eq!(
        tx.linked_offer.as_ref().unwrap().received_payments[0]
            .payment
            .puzzle_hash,
        alice.p2_puzzle_hash
    );

    // Take the offer
    let pre_split_cat = result.outputs.cats[0][0];

    let fixed_spend = p2.fixed_spend(&mut ctx, delegated_spend)?;
    let settlement_cats = Cat::spend_all(&mut ctx, &[CatSpend::new(pre_split_cat, fixed_spend)])?;

    let actions = [Action::settle(Id::Xch, notarized_payment.clone())];

    let mut spends = Spends::new(bob.p2_puzzle_hash);

    for settlement_cat in settlement_cats {
        spends.add(settlement_cat);
    }

    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let result = bob.custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    let xch_flow = asset_flow(&tx.asset_flows, ClearSigningAsset::Xch).unwrap();
    assert_eq!(xch_flow.paid_amount, 1000);
    assert_eq!(xch_flow.unaccounted_amount, 0);
    assert_eq!(tx.reserved_fee, 0);
    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 0);
    assert_eq!(child.memos.p2_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());

    assert_eq!(tx.asserted_payments.len(), 2);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.external_payments.len(), 1);

    let xch_payment = &tx.asserted_payments[0];
    assert_eq!(xch_payment.asset, ClearSigningAsset::Xch);
    assert_eq!(xch_payment.notarized_payment, notarized_payment);

    let cat_payment = &tx.asserted_payments[1];
    assert_eq!(
        cat_payment.asset,
        ClearSigningAsset::Cat {
            asset_id: asset_id.unwrap(),
            hidden_puzzle_hash: None,
        }
    );
    assert_eq!(cat_payment.notarized_payment.payments.len(), 1);

    let cat_payment = &cat_payment.notarized_payment.payments[0];
    assert_eq!(cat_payment.puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(cat_payment.amount, 750);

    assert_eq!(tx.external_payments[0].payment.amount, 1000);
    assert_eq!(tx.received_payments[0].payment.amount, 750);

    Ok(())
}

/// The coins selected for the spends, which are the coins an offer made from them offers.
fn selected_coins(spends: &Spends) -> Vec<Coin> {
    spends
        .xch
        .items
        .iter()
        .map(|item| item.asset)
        .chain(
            spends
                .cats
                .values()
                .flat_map(|cats| &cats.items)
                .map(|item| item.asset.coin),
        )
        .collect()
}

/// The coin ids of the verified spends that aren't created by another verified spend.
fn input_coin_ids(tx: &VaultTransaction) -> HashSet<Bytes32> {
    let child_coin_ids: HashSet<Bytes32> = tx
        .spends
        .iter()
        .flat_map(|spend| &spend.children)
        .map(|child| child.asset.coin().coin_id())
        .collect();

    tx.spends
        .iter()
        .map(|spend| spend.asset.coin().coin_id())
        .filter(|coin_id| !child_coin_ids.contains(coin_id))
        .collect()
}

/// Reveals the requested payment as a settlement spend of an XCH coin.
fn requested_payment_spend(
    ctx: &mut SpendContext,
    parent_coin_id: Bytes32,
    notarized_payment: &NotarizedPayment,
) -> Result<CoinSpend> {
    let settlement_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
        notarized_payment.clone(),
    ]))?;

    Ok(CoinSpend::new(
        Coin::new(
            parent_coin_id,
            SETTLEMENT_PAYMENT_HASH.into(),
            notarized_payment
                .payments
                .iter()
                .map(|payment| payment.amount)
                .sum(),
        ),
        SETTLEMENT_PAYMENT.to_vec().into(),
        ctx.serialize(&settlement_solution)?,
    ))
}

/// The nonce chia-blockchain notarizes requested payments with: the tree hash of the coins sorted by id, each as a
/// `(parent_coin_info puzzle_hash amount)` list. It's allocated here, rather than hashed directly like the
/// implementation does, so that the two are computed independently.
fn coin_list_nonce(ctx: &mut SpendContext, coins: &[Coin]) -> Result<Bytes32> {
    let mut coins = coins.to_vec();
    coins.sort_by_key(Coin::coin_id);
    let coins: Vec<_> = coins
        .iter()
        .map(|coin| (coin.parent_coin_info, (coin.puzzle_hash, (coin.amount, ()))))
        .collect();
    let coins = ctx.alloc(&coins)?;
    Ok(ctx.tree_hash(coins).into())
}

/// How the nonce of a requested payment is chosen, given the coins that the offer spends.
#[derive(Debug, Clone, Copy)]
enum NonceKind {
    /// `Offer::nonce` of every offered coin, which is how the SDK notarizes offers.
    OfferedCoins,
    /// The tree hash of every offered coin as a `(parent_coin_info puzzle_hash amount)` list, sorted by coin id, which
    /// is how chia-blockchain and Cloud Wallet notarize offers.
    OfferedCoinList,
    /// `Offer::nonce` of one of the offered coins.
    OneOfferedCoin,
    /// The chia-blockchain form of the nonce for one of the offered coins.
    OneOfferedCoinList,
    /// The id of one of the offered coins.
    OfferedCoinId,
    /// `Offer::nonce` of a coin that the transaction doesn't spend.
    OtherCoin,
    /// A nonce that isn't derived from a coin.
    Default,
}

impl NonceKind {
    fn nonce(self, ctx: &mut SpendContext, offered_coins: &[Coin]) -> Result<Bytes32> {
        let coin_ids: Vec<Bytes32> = offered_coins.iter().map(Coin::coin_id).collect();

        Ok(match self {
            Self::OfferedCoins => Offer::nonce(coin_ids),
            Self::OfferedCoinList => coin_list_nonce(ctx, offered_coins)?,
            Self::OneOfferedCoinList => coin_list_nonce(ctx, &offered_coins[1..])?,
            Self::OneOfferedCoin => Offer::nonce(vec![coin_ids[1]]),
            Self::OfferedCoinId => coin_ids[0],
            Self::OtherCoin => Offer::nonce(vec![Bytes32::new([7; 32])]),
            Self::Default => Bytes32::default(),
        })
    }

    fn is_bound(self) -> bool {
        matches!(
            self,
            Self::OfferedCoins
                | Self::OfferedCoinList
                | Self::OneOfferedCoin
                | Self::OneOfferedCoinList
                | Self::OfferedCoinId
        )
    }
}

#[rstest]
fn test_clear_signing_offer_nonce_bound(
    #[values(
        NonceKind::OfferedCoins,
        NonceKind::OfferedCoinList,
        NonceKind::OneOfferedCoin,
        NonceKind::OneOfferedCoinList,
        NonceKind::OfferedCoinId,
        NonceKind::OtherCoin,
        NonceKind::Default
    )]
    nonce_kind: NonceKind,
    #[values(false, true)] issues_cat: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let IssuedAsset { id, .. } = issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 400)?;

    // Offer XCH and a CAT, so that two coins are offered
    let mut actions = vec![
        Action::send(Id::Xch, SETTLEMENT_PAYMENT_HASH.into(), 100, Memos::None),
        Action::send(id, SETTLEMENT_PAYMENT_HASH.into(), 400, Memos::None),
    ];

    // Issuing a CAT in the same transaction creates and spends an eve coin, which isn't offered since it doesn't
    // exist before the transaction.
    if issues_cat {
        let tail_puzzle = ctx.curry(EverythingWithSingletonTailArgs::new(
            alice.info.launcher_id,
            Bytes::new(vec![1]),
        ))?;
        let tail_solution = ctx.alloc(&EverythingWithSingletonTailSolution::new(
            alice.info.custody_hash.into(),
        ))?;
        actions.push(Action::issue_cat(
            Spend::new(tail_puzzle, tail_solution),
            None,
            10,
        ));
    }

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let offered_coins = selected_coins(&spends);
    let offered_coin_ids: Vec<Bytes32> = offered_coins.iter().map(Coin::coin_id).collect();
    assert_eq!(offered_coins.len(), 2);

    let notarized_payment = NotarizedPayment::new(
        nonce_kind.nonce(&mut ctx, &offered_coins)?,
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    let notarized_payment_hash = tree_hash_notarized_payment(&ctx, &notarized_payment);

    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            notarized_payment_hash,
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        input_coin_ids(&tx),
        offered_coin_ids.iter().copied().collect()
    );
    assert_eq!(tx.spends.len() > offered_coins.len(), issues_cat);
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.received_payments[0].nonce, notarized_payment.nonce);
    assert_eq!(tx.received_payments[0].nonce_bound, nonce_kind.is_bound());

    Ok(())
}

/// A spend that's only verified because the vault asserts it doesn't bind a nonce unless it descends from a spend that
/// does, since any number of transactions confirmed together can assert the same spend. Here the asserted spend is of
/// the child of a clawback push-through, which anyone can make, and its p2 puzzle is a quoted list of conditions, so it
/// doesn't receive a message from the vault.
#[test]
fn test_clear_signing_asserted_spend_doesnt_bind_nonce() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1)?;

    sim.set_next_timestamp(2000)?;

    let child_spend =
        ctx.delegated_spend(Conditions::new().create_coin(alice.p2_puzzle_hash, 1, Memos::None))?;
    let child_puzzle_hash: Bytes32 = ctx.tree_hash(child_spend.puzzle).into();

    // An expired clawback whose receiver is the quoted conditions, so its push-through creates the child
    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, child_puzzle_hash, 1000, 1, false);
    let actions = [Action::send(
        Id::Xch,
        clawback.tree_hash().into(),
        1,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let clawback_coin = Coin::new(
        spends.xch.items[0].asset.coin_id(),
        clawback.tree_hash().into(),
        1,
    );
    let child_coin = Coin::new(clawback_coin.coin_id(), child_puzzle_hash, 1);

    let notarized_payment = NotarizedPayment::new(
        Offer::nonce(vec![child_coin.coin_id()]),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    let vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_concurrent_spend(child_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds)
        .assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &notarized_payment),
        ));

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    ctx.spend(child_coin, child_spend)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    // The child's spend is verified, with no clawback of its own and no vault message
    let child = tx
        .spends
        .iter()
        .find(|spend| spend.asset.coin() == child_coin)
        .expect("the asserted spend is verified");
    assert!(child.clawback.is_none());
    assert!(!child.custody.receives_message());

    assert_eq!(tx.received_payments.len(), 1);
    assert!(!tx.received_payments[0].nonce_bound);

    Ok(())
}

#[rstest]
fn test_clear_signing_descendant_binds_nonce(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
    #[values(false, true)] asserted: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;
    let IssuedAsset { id, .. } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 2)?;

    // The vault creates an intermediate coin, whose conditions are fixed by its puzzle. If the vault asserts its
    // spend, it's verified as a descendant of the vault's own spend, so only this transaction can spend it. That
    // isn't true of a revocable CAT, since its issuer could spend it with the hidden puzzle instead.
    let delegated_spend =
        ctx.delegated_spend(Conditions::new().create_coin(alice.p2_puzzle_hash, 1, Memos::None))?;
    let puzzle_hash = tree_hash(&ctx, delegated_spend.puzzle).into();

    let actions = [Action::send(id, puzzle_hash, 1, Memos::None)];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let intermediate_coin = if let AssetKind::Xch = asset_kind {
        let intermediate_coin = Coin::new(spends.xch.items[0].asset.coin_id(), puzzle_hash, 1);
        ctx.spend(intermediate_coin, delegated_spend)?;
        intermediate_coin
    } else {
        let intermediate_cat = spends.cats[&id].items[0].asset.child(puzzle_hash, 1);
        Cat::spend_all(
            &mut ctx,
            &[CatSpend::new(intermediate_cat, delegated_spend)],
        )?;
        intermediate_cat.coin
    };

    // The vault asserts these itself, since a revocable CAT's conditions aren't trusted
    let mut vault_conditions = Conditions::new();

    if asserted {
        vault_conditions = vault_conditions.assert_concurrent_spend(intermediate_coin.coin_id());
    }

    let notarized_payment = NotarizedPayment::new(
        Offer::nonce(vec![intermediate_coin.coin_id()]),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    vault_conditions = vault_conditions.assert_puzzle_announcement(announcement_id(
        SETTLEMENT_PAYMENT_HASH.into(),
        tree_hash_notarized_payment(&ctx, &notarized_payment),
    ));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        tx.spends
            .iter()
            .any(|spend| spend.asset.coin() == intermediate_coin),
        asserted
            && !(cfg!(feature = "clear-signing-core") && asset_kind == AssetKind::RevocableCat)
    );
    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(
        tx.received_payments[0].nonce_bound,
        asserted && asset_kind != AssetKind::RevocableCat
    );

    Ok(())
}

#[rstest]
fn test_clear_signing_descendant_push_through_doesnt_bind_nonce() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 2)?;

    sim.set_next_timestamp(2000)?;

    // The vault creates an expired clawback to itself and asserts its push-through. The push-through is verified, but
    // anyone can leave it out, and another of the vault's transactions could spend the clawback by its receiver path
    // instead, which would satisfy the assertion as well.
    let clawback = ClawbackV2::new(alice.p2_puzzle_hash, alice.p2_puzzle_hash, 1000, 1, true);
    let actions = [Action::send(
        Id::Xch,
        clawback.tree_hash().into(),
        1,
        Memos::None,
    )];

    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let input_coin_id = spends.xch.items[0].asset.coin_id();
    let clawback_coin = Coin::new(input_coin_id, clawback.tree_hash().into(), 1);

    let input_coin_payment = NotarizedPayment::new(
        Offer::nonce(vec![input_coin_id]),
        vec![Payment::new(alice.p2_puzzle_hash, 1, Memos::None)],
    );
    let clawback_payment = NotarizedPayment::new(
        Offer::nonce(vec![clawback_coin.coin_id()]),
        vec![Payment::new(alice.p2_puzzle_hash, 2, Memos::None)],
    );

    let mut vault_conditions = Conditions::new()
        .assert_concurrent_spend(clawback_coin.coin_id())
        .assert_seconds_absolute(clawback.seconds);
    let mut requested_payments = Vec::new();

    for payment in [&input_coin_payment, &clawback_payment] {
        vault_conditions = vault_conditions.assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, payment),
        ));
        requested_payments.push(requested_payment_spend(
            &mut ctx,
            Bytes32::default(),
            payment,
        )?);
    }

    let mut result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    clawback.push_through_coin_spend(&mut ctx, clawback_coin)?;
    result.spend_bundle.coin_spends.extend(ctx.take());

    let coin_spends = [result.spend_bundle.coin_spends, requested_payments].concat();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    reveals.reveal_clawback(clawback);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(
        tx.spends
            .iter()
            .any(|spend| spend.asset.coin() == clawback_coin
                && spend.clawback == Some(ClawbackInfo::new(clawback, ClawbackPath::PushThrough))),
        !cfg!(feature = "clear-signing-core")
    );
    assert_eq!(tx.received_payments.len(), 2);

    for payment in &tx.received_payments {
        assert_eq!(payment.nonce_bound, payment.payment.amount == 1);
    }

    Ok(())
}

#[rstest]
fn test_clear_signing_linked_offer_nonce_bound(
    #[values(false, true)] bound: bool,
    #[values(false, true)] asserted_by_vault: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    // The pre-split coin can't commit to its own coin id, so it's bound to the coins that the transaction creating it
    // spends.
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(
        &sim,
        &mut spends,
        &Deltas::from_actions(&[Action::send(
            Id::Xch,
            SETTLEMENT_PAYMENT_HASH.into(),
            750,
            Memos::None,
        )]),
    )?;

    let nonce = if bound {
        Offer::nonce(spends.non_settlement_coin_ids())
    } else {
        Bytes32::default()
    };

    let notarized_payment = NotarizedPayment::new(
        nonce,
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    let announcement_id = announcement_id(
        SETTLEMENT_PAYMENT_HASH.into(),
        tree_hash_notarized_payment(&ctx, &notarized_payment),
    );

    let fixed_conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 750, Memos::None)
        .assert_puzzle_announcement(announcement_id);
    let delegated_spend = ctx.delegated_spend(fixed_conditions.clone())?;
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        ctx.tree_hash(delegated_spend.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, &fixed_conditions))?;

    // If the vault also asserts the payment, it can be made once for both the transaction and the linked offer, by
    // spending the pre-split coin in the same bundle.
    if asserted_by_vault {
        spends
            .conditions
            .required
            .push(Condition::assert_puzzle_announcement(announcement_id));
    }

    let actions = [Action::send(Id::Xch, p2.tree_hash().into(), 750, memos)];
    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let mut reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(p2);
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    let linked_offer = tx.linked_offer.unwrap();
    assert_eq!(linked_offer.received_payments.len(), 1);
    assert_eq!(
        linked_offer.received_payments[0].nonce_bound,
        bound && !asserted_by_vault
    );

    if asserted_by_vault {
        assert_eq!(tx.received_payments.len(), 1);
        assert_eq!(tx.received_payments[0].nonce_bound, bound);
    } else {
        assert!(tx.received_payments.is_empty());
    }

    Ok(())
}

/// Sends `amount` of the asset from a new vault to an offer pre-split coin with the fixed conditions, and parses the
/// transaction (which is valid on chain whatever the fixed conditions are).
fn parse_pre_split(
    asset_kind: Option<AssetKind>,
    amount: u64,
    fixed_conditions: &Conditions,
) -> Result<Result<VaultTransaction, DriverError>> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    // `None` is an NFT.
    let id = if let Some(asset_kind) = asset_kind {
        issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1000)?.id
    } else {
        let result = alice.spend(
            &mut sim,
            &mut ctx,
            &[Action::mint_nft(
                HashedPtr::NIL,
                NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
                alice.p2_puzzle_hash,
                300,
                1,
            )],
        )?;
        Id::Existing(result.outputs.nfts[0].info.launcher_id)
    };

    let delegated_spend = ctx.delegated_spend(fixed_conditions.clone())?;
    let p2 = P2ConditionsOrSingleton::from_quoted_conditions_hash(
        alice.info.launcher_id,
        0,
        ctx.tree_hash(delegated_spend.puzzle).into(),
        P2ConditionsOrSingletonVersion::FixedPuzzleMember,
    );
    let memos = ctx.memos(&clvm_list!(alice.p2_puzzle_hash, fixed_conditions))?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(id, p2.tree_hash().into(), amount, memos)],
    )?;

    let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    reveals.reveal_p2_conditions_or_singleton(p2);

    Ok(parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    ))
}

fn pre_split_info(tx: &VaultTransaction) -> &OfferPreSplitInfo {
    tx.spends
        .iter()
        .flat_map(|spend| &spend.children)
        .find_map(|child| match &child.transfer_type {
            TransferType::OfferPreSplit(info) => Some(info),
            _ => None,
        })
        .unwrap()
}

#[rstest]
fn test_clear_signing_pre_split_settlement_amount(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
) -> Result<()> {
    // The settlement amount is what the fixed conditions send to the settlement puzzle, not the coin amount minus the
    // fee. A zero amount settlement coin, which Cloud Wallet uses to pay royalties, adds nothing to it, and the rest of
    // the coin is left for the bundle.
    let fixed_conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 600, Memos::None)
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 0, Memos::None)
        .reserve_fee(100)
        .assert_puzzle_announcement(Bytes32::new([1; 32]));

    let tx = parse_pre_split(Some(asset_kind), 1000, &fixed_conditions)??;

    let info = pre_split_info(&tx);
    assert_eq!(info.settlement_amount, 600);
    assert_eq!(info.fixed_conditions, fixed_conditions.into_vec());
    if cfg!(feature = "clear-signing-core") && asset_kind == AssetKind::RevocableCat {
        assert!(tx.linked_offer.is_none());
    } else {
        assert_eq!(tx.linked_offer.unwrap().reserved_fee, 100);
    }

    Ok(())
}

#[rstest]
fn test_clear_signing_pre_split_without_settlement_coin(
    #[values(false, true)] reserves_fee: bool,
) -> Result<()> {
    // When Cloud Wallet offers a CAT or NFT for XCH, the XCH coin it sets aside only pays the fee, and its fixed
    // conditions only assert the payments (and reserve the fee, if there is one).
    let mut fixed_conditions = Conditions::new().assert_puzzle_announcement(Bytes32::new([1; 32]));

    if reserves_fee {
        fixed_conditions = fixed_conditions.reserve_fee(100);
    }

    let tx = parse_pre_split(Some(AssetKind::Xch), 100, &fixed_conditions)??;

    assert_eq!(pre_split_info(&tx).settlement_amount, 0);
    assert_eq!(
        tx.linked_offer.unwrap().reserved_fee,
        if reserves_fee { 100 } else { 0 }
    );

    Ok(())
}

#[rstest]
fn test_clear_signing_pre_split_settlement_amount_overflow() -> Result<()> {
    let fixed_conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), u64::MAX, Memos::None)
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1, Memos::None);

    assert!(matches!(
        parse_pre_split(Some(AssetKind::Xch), 1000, &fixed_conditions)?,
        Err(DriverError::InvalidOfferPreSplitConditions)
    ));

    Ok(())
}

/// Fixed conditions that let anyone take some of the coin without settling it.
#[derive(Debug, Clone, Copy)]
enum InvalidFixedConditions {
    /// Part of the coin is sent to another puzzle hash.
    OtherDestination,
    /// The whole coin is sent to another puzzle hash.
    OnlyOtherDestination,
    /// The coin is melted with a `-113` output.
    Melt,
    /// A TAIL is run with a `-113` output.
    RunTail,
    /// The settlement coins add up to more than the coin, so the offer can't be settled with them unless the bundle
    /// adds the rest.
    MoreThanCoin,
}

#[rstest]
fn test_clear_signing_pre_split_invalid_fixed_conditions(
    #[values(AssetKind::Xch, AssetKind::Cat)] asset_kind: AssetKind,
    #[values(
        InvalidFixedConditions::OtherDestination,
        InvalidFixedConditions::OnlyOtherDestination,
        InvalidFixedConditions::Melt,
        InvalidFixedConditions::RunTail,
        InvalidFixedConditions::MoreThanCoin
    )]
    invalid: InvalidFixedConditions,
) -> Result<()> {
    let fixed_conditions = match invalid {
        InvalidFixedConditions::OtherDestination => Conditions::new()
            .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 500, Memos::None)
            .create_coin(Bytes32::new([2; 32]), 500, Memos::None),
        InvalidFixedConditions::OnlyOtherDestination => {
            Conditions::new().create_coin(Bytes32::new([2; 32]), 1000, Memos::None)
        }
        InvalidFixedConditions::Melt => Conditions::new()
            .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None)
            .with(MeltSingleton::default()),
        InvalidFixedConditions::RunTail => Conditions::new()
            .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1000, Memos::None)
            .with(RunCatTail::new(None, NodePtr::NIL, NodePtr::NIL)),
        InvalidFixedConditions::MoreThanCoin => Conditions::new()
            .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 600, Memos::None)
            .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 401, Memos::None),
    };

    assert!(matches!(
        parse_pre_split(Some(asset_kind), 1000, &fixed_conditions)?,
        Err(DriverError::InvalidOfferPreSplitConditions)
    ));

    Ok(())
}

#[rstest]
fn test_clear_signing_nft_pre_split(#[values(false, true)] creates_xch: bool) -> Result<()> {
    // An NFT pre-split may only recreate the NFT at the settlement puzzle. An even output would be an XCH coin, which
    // the NFT doesn't hold.
    let mut fixed_conditions = Conditions::new()
        .create_coin(SETTLEMENT_PAYMENT_HASH.into(), 1, Memos::None)
        .with(TransferNft::new(None, vec![], None));

    if creates_xch {
        fixed_conditions =
            fixed_conditions.create_coin(SETTLEMENT_PAYMENT_HASH.into(), 2, Memos::None);
    }

    let result = parse_pre_split(None, 1, &fixed_conditions)?;

    if creates_xch {
        assert!(matches!(
            result,
            Err(DriverError::InvalidOfferPreSplitConditions)
        ));
    } else {
        assert_eq!(pre_split_info(&result?).settlement_amount, 1);
    }

    Ok(())
}

#[rstest]
fn test_clear_signing_wrong_launcher_id() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, bob.p2_puzzle_hash, 1000, Memos::None)],
    )?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.asset.coin().amount, 1000);
    assert_eq!(spend.asset.coin().puzzle_hash, alice.p2_puzzle_hash);
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 1000);
    assert_eq!(child.memos.p2_puzzle_hash, bob.p2_puzzle_hash);

    let alice_coin_spends = result.spend_bundle.coin_spends;

    let result = bob.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            Id::Xch,
            alice.p2_puzzle_hash,
            1000,
            Memos::None,
        )],
    )?;
    let coin_spends = [alice_coin_spends, result.spend_bundle.coin_spends].concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);

    let spend = &tx.spends[0];
    assert_eq!(spend.asset.coin().amount, 1000);
    assert_eq!(spend.asset.coin().puzzle_hash, bob.p2_puzzle_hash);
    assert_eq!(spend.children.len(), 1);

    let child = &spend.children[0];
    assert_eq!(child.asset.coin().amount, 1000);
    assert_eq!(child.memos.p2_puzzle_hash, alice.p2_puzzle_hash);

    Ok(())
}

/// A coin offered by a one-sided offer, which is spent as a settlement coin by the taker.
#[derive(Debug, Clone, Copy)]
enum OfferedCoin {
    Xch(Coin),
    Cat(Cat),
}

struct OneSidedOffer {
    offered: OfferedCoin,
    id: Id,
    asset: ClearSigningAsset,
    maker_bundle: SpendBundle,
}

/// Makes an offer of the amount of the asset from a new vault, which requests nothing in return.
fn make_one_sided_offer(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    asset_kind: AssetKind,
    amount: u64,
) -> Result<OneSidedOffer> {
    let alice = TestVault::mint(sim, ctx, 1000)?;

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(sim, ctx, &alice, asset_kind, 1000)?;

    let result = alice.partial_spend(
        sim,
        ctx,
        &[Action::send(
            id,
            SETTLEMENT_PAYMENT_HASH.into(),
            amount,
            Memos::None,
        )],
    )?;

    let (offered, asset) = if let Some(asset_id) = asset_id {
        let cat = result.outputs.cats[0]
            .iter()
            .find(|cat| cat.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into())
            .copied()
            .unwrap();

        (
            OfferedCoin::Cat(cat),
            ClearSigningAsset::Cat {
                asset_id,
                hidden_puzzle_hash,
            },
        )
    } else {
        let coin = result
            .outputs
            .xch
            .iter()
            .find(|coin| coin.puzzle_hash == SETTLEMENT_PAYMENT_HASH.into())
            .copied()
            .unwrap();

        (OfferedCoin::Xch(coin), ClearSigningAsset::Xch)
    };

    Ok(OneSidedOffer {
        offered,
        id,
        asset,
        maker_bundle: result.spend_bundle,
    })
}

/// Takes the offer with the vault, selecting enough of its XCH for the fee, and makes sure that the
/// combined transaction is valid.
fn take_one_sided_offer(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    bob: &TestVault,
    offer: OneSidedOffer,
    actions: &[Action],
    fee: u64,
    return_unplaced_conditions: bool,
) -> Result<VaultTransaction> {
    let mut spends = Spends::new(bob.p2_puzzle_hash);

    match offer.offered {
        OfferedCoin::Xch(coin) => spends.add(coin),
        OfferedCoin::Cat(cat) => spends.add(cat),
    }

    spends.conditions.return_unplaced_conditions = return_unplaced_conditions;
    bob.select_coins(sim, &mut spends, &Deltas::from_actions(&[Action::fee(fee)]))?;

    let result = bob.partial_custom_spend(sim, ctx, actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(reveals, ctx, bob.info.launcher_id, result.delegated_spend)?;

    sim.new_transaction(SpendBundle::new(
        [
            offer.maker_bundle.coin_spends,
            result.spend_bundle.coin_spends,
        ]
        .concat(),
        offer.maker_bundle.aggregated_signature + &result.spend_bundle.aggregated_signature,
    ))?;

    Ok(tx)
}

fn received_payment_amount(tx: &VaultTransaction, asset: ClearSigningAsset) -> u128 {
    tx.received_payments
        .iter()
        .filter(|payment| payment.asset == asset)
        .map(|payment| u128::from(payment.payment.amount))
        .sum()
}

#[rstest]
fn test_clear_signing_vault_take_one_sided_offer(
    #[values(AssetKind::Xch, AssetKind::Cat)] asset_kind: AssetKind,
    #[values(0, 10)] fee: u64,
    #[values(false, true)] send_offered: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let offer = make_one_sided_offer(&mut sim, &mut ctx, asset_kind, 1)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let asset = offer.asset;

    // The taker either sends the offered amount to itself, or receives it as change
    let mut actions = Vec::new();

    if send_offered {
        let memos = if matches!(asset_kind, AssetKind::Xch) {
            Memos::None
        } else {
            ctx.hint(bob.p2_puzzle_hash)?
        };
        actions.push(Action::send(offer.id, bob.p2_puzzle_hash, 1, memos));
    }

    if fee > 0 {
        actions.push(Action::fee(fee));
    }

    let tx = take_one_sided_offer(&mut sim, &mut ctx, &bob, offer, &actions, fee, true)?;

    // Without a fee, the vault doesn't spend any coins, and asserts the payment itself.
    assert_eq!(tx.spends.len(), usize::from(fee > 0));
    assert_eq!(tx.reserved_fee, fee);

    // Nothing is unaccounted for, and the received amount is exactly what's asserted.
    for flow in &tx.asset_flows {
        assert_eq!(flow.unaccounted_amount, 0);
    }

    let flow = asset_flow(&tx.asset_flows, asset).unwrap();
    assert_eq!(flow.received_amount, 1);
    assert_eq!(received_payment_amount(&tx, asset), 1);
    assert_eq!(tx.received_payments.len(), 1);

    if fee > 0 {
        let xch = xch_asset_flow(&tx.asset_flows);
        assert_eq!(xch.input_amount, 1000);
        assert_eq!(xch.output_amount, 1000 - u128::from(fee));
    }

    Ok(())
}

/// The vault takes an offer of XCH while spending only a revocable CAT, so the CAT spend is the first spend that can
/// emit the transaction-wide conditions, and the fee comes from the offered XCH. The CAT spend's conditions can't be
/// trusted, since the issuer could revoke the coin instead, so the received payment and the fee are only shown if
/// the vault emits them itself, with `return_transaction_conditions`.
#[rstest]
fn test_clear_signing_take_paid_with_revocable_cat(
    #[values(false, true)] return_transaction_conditions: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let offer = make_one_sided_offer(&mut sim, &mut ctx, AssetKind::Xch, 10)?;
    // The vault's only XCH is used to issue the CAT, which someone else can revoke.
    let bob = TestVault::mint(&mut sim, &mut ctx, 1)?;
    let cat = issue_revocable_cat(&mut sim, &mut ctx, &bob, Bytes32::new([1; 32]), 1)?;
    let hint = ctx.hint(bob.p2_puzzle_hash)?;

    let OfferedCoin::Xch(offered) = offer.offered else {
        unreachable!("the offer is of XCH");
    };

    let mut spends = Spends::new(bob.p2_puzzle_hash);
    spends.add(offered);
    spends.add(cat);
    spends.conditions.return_transaction_conditions = return_transaction_conditions;

    let actions = [
        Action::send(Id::Existing(cat.info.asset_id), bob.p2_puzzle_hash, 1, hint),
        Action::fee(1),
    ];

    let result =
        bob.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        result.delegated_spend,
    )?;

    sim.new_transaction(SpendBundle::new(
        [
            offer.maker_bundle.coin_spends,
            result.spend_bundle.coin_spends,
        ]
        .concat(),
        offer.maker_bundle.aggregated_signature + &result.spend_bundle.aggregated_signature,
    ))?;

    // The XCH spend isn't the vault's, so only the CAT spend is verified either way.
    assert_eq!(tx.spends.len(), 1);
    assert_eq!(tx.spends[0].asset.coin(), cat.coin);

    if return_transaction_conditions {
        assert_eq!(received_payment_amount(&tx, ClearSigningAsset::Xch), 9);
        assert_eq!(tx.received_payments.len(), 1);
        assert_eq!(tx.reserved_fee, 1);
    } else {
        assert!(tx.received_payments.is_empty());
        assert_eq!(tx.reserved_fee, 0);
    }

    Ok(())
}

fn bag_asset(asset_id: Option<Bytes32>, hidden_puzzle_hash: Option<Bytes32>) -> BagAsset {
    match (asset_id, hidden_puzzle_hash) {
        (None, _) => BagAsset::Xch,
        (Some(asset_id), None) => BagAsset::Cat { asset_id },
        (Some(asset_id), Some(hidden_puzzle_hash)) => BagAsset::RevocableCat {
            asset_id,
            hidden_puzzle_hash,
        },
    }
}

/// Sends the amount to the p2 puzzle hash from the vault, and parses the transaction with the bags revealed.
fn fund_bag(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    alice: &TestVault,
    id: Id,
    p2_puzzle_hash: Bytes32,
    amount: u64,
    bags: Vec<SecureTheBag>,
) -> Result<VaultTransaction> {
    let memos = ctx.hint(p2_puzzle_hash)?;

    let result = alice.spend(sim, ctx, &[Action::send(id, p2_puzzle_hash, amount, memos)])?;

    let mut reveals = Reveals::from_coin_spends(ctx, &result.spend_bundle.coin_spends)?;

    for bag in bags {
        reveals.reveal_bag(bag);
    }

    Ok(parse_vault_transaction(
        reveals,
        ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?)
}

/// The child that the vault sent to the p2 puzzle hash, rather than the change.
fn sent_child(tx: &VaultTransaction, p2_puzzle_hash: Bytes32) -> &ParsedChild {
    let mut children = tx.spends.iter().flat_map(|s| &s.children).filter(|child| {
        child.memos.p2_puzzle_hash == p2_puzzle_hash
            || child
                .memos
                .clawback
                .is_some_and(|clawback| clawback.tree_hash() == p2_puzzle_hash.into())
    });
    let child = children.next().expect("missing child");
    assert!(children.next().is_none());
    child
}

#[rstest]
fn test_clear_signing_secure_the_bag(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob: Bytes32 = "bob".tree_hash().into();
    let carol: Bytes32 = "carol".tree_hash().into();
    let dave: Bytes32 = "dave".tree_hash().into();

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1000)?;

    let hinted = asset_id.is_some();

    // We can claw back the payment to dave until it expires, and receive the one from bob once it expires
    let our_clawback = ClawbackV2::new(alice.p2_puzzle_hash, dave, 1000, 100, hinted);
    let their_clawback = ClawbackV2::new(bob, alice.p2_puzzle_hash, 1000, 50, hinted);

    let bag = SecureTheBag::build(
        BagFormat::Legacy {
            leaf_width: Some(2),
            sorted: true,
        },
        bag_asset(asset_id, hidden_puzzle_hash),
        [
            BagPayment::new(bob, 300),
            BagPayment::new(carol, 200),
            BagPayment::from_clawback(our_clawback),
            BagPayment::from_clawback(their_clawback),
            BagPayment::new(alice.p2_puzzle_hash, 250),
            BagPayment::new(BURN_PUZZLE_HASH, 50),
            BagPayment::new(SETTLEMENT_PAYMENT_HASH.into(), 50),
        ],
    )?;
    assert!(bag.depth() > 1);

    let tx = fund_bag(
        &mut sim,
        &mut ctx,
        &alice,
        id,
        bag.root_hash(),
        bag.total_amount(),
        vec![bag.clone()],
    )?;

    let child = sent_child(&tx, bag.root_hash());
    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 1000);
    assert_eq!(child.asset.coin().puzzle_hash, bag.root_puzzle_hash());

    let expected_payments = bag
        .payments()
        .iter()
        .map(|&payment| ParsedBagPayment {
            payment,
            transfer_type: if payment.puzzle_hash == BURN_PUZZLE_HASH {
                TransferType::Burned
            } else {
                TransferType::Sent
            },
        })
        .collect::<Vec<_>>();

    assert_eq!(
        child.transfer_type,
        TransferType::SecureTheBag(SecureTheBagInfo {
            format: bag.format(),
            payments: expected_payments,
        })
    );

    let TransferType::SecureTheBag(info) = &child.transfer_type else {
        unreachable!();
    };

    // The display can tell the payments back to the vault apart from the others
    let ours = info
        .payments
        .iter()
        .filter(|payment| tx.p2_puzzle_hashes.contains(&payment.payment.puzzle_hash))
        .map(|payment| payment.payment)
        .collect::<Vec<_>>();
    assert_eq!(ours.len(), 2);
    assert!(ours.contains(&BagPayment::new(alice.p2_puzzle_hash, 250)));
    assert!(ours.contains(&BagPayment::from_clawback(their_clawback)));

    let clawbacks = info
        .payments
        .iter()
        .filter_map(|payment| payment.payment.clawback)
        .collect::<Vec<_>>();
    assert_eq!(clawbacks.len(), 2);
    assert!(clawbacks.contains(&our_clawback));
    assert!(clawbacks.contains(&their_clawback));

    // The root is only counted once, rather than also counting its payments
    let flow = asset_flow(&tx.asset_flows, asset_from_bag(bag.asset())).unwrap();
    assert_eq!(flow.input_amount, 1000);
    let conditional = cfg!(feature = "clear-signing-core") && hidden_puzzle_hash.is_some();
    assert_eq!(flow.output_amount, if conditional { 0 } else { 1000 });
    assert_eq!(flow.paid_amount, 0);
    assert_eq!(flow.unaccounted_amount, if conditional { 1000 } else { 0 });
    assert_eq!(
        iter_final_children(&tx.spends).count(),
        usize::from(!conditional)
    );

    // The root can be unrolled to every payment
    let root = match &child.asset {
        ParsedAsset::Xch(coin) => BagCoin::Xch(*coin),
        ParsedAsset::Cat(cat) => BagCoin::Cat(*cat),
        _ => unreachable!(),
    };
    let coins = bag.unroll(&mut ctx, root)?;
    sim.spend_coins(ctx.take(), &[])?;

    assert_eq!(coins.len(), 7);
    for coin in coins {
        assert!(sim.coin_state(coin.coin().coin_id()).is_some());
    }

    Ok(())
}

fn asset_from_bag(asset: BagAsset) -> ClearSigningAsset {
    match asset {
        BagAsset::Xch => ClearSigningAsset::Xch,
        BagAsset::Cat { asset_id } => ClearSigningAsset::Cat {
            asset_id,
            hidden_puzzle_hash: None,
        },
        BagAsset::RevocableCat {
            asset_id,
            hidden_puzzle_hash,
        } => ClearSigningAsset::Cat {
            asset_id,
            hidden_puzzle_hash: Some(hidden_puzzle_hash),
        },
    }
}

#[derive(Debug, Clone, Copy)]
enum BagMismatch {
    Unrevealed,
    WrongPayment,
    AmountTooLow,
    AmountTooHigh,
    WrongAsset,
    WrongAssetId,
    WrongHiddenPuzzleHash,
}

#[rstest]
fn test_clear_signing_secure_the_bag_mismatch(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
    #[values(
        BagMismatch::Unrevealed,
        BagMismatch::WrongPayment,
        BagMismatch::AmountTooLow,
        BagMismatch::AmountTooHigh,
        BagMismatch::WrongAsset,
        BagMismatch::WrongAssetId,
        BagMismatch::WrongHiddenPuzzleHash
    )]
    mismatch: BagMismatch,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1001)?;
    let bob: Bytes32 = "bob".tree_hash().into();
    let carol: Bytes32 = "carol".tree_hash().into();

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1001)?;

    let asset = bag_asset(asset_id, hidden_puzzle_hash);
    let other = Bytes32::new([1; 32]);

    let bag = SecureTheBag::build(
        BagFormat::legacy(),
        asset,
        [BagPayment::new(bob, 600), BagPayment::new(carol, 400)],
    )?;

    let revealed_asset = match mismatch {
        BagMismatch::WrongAsset => match asset {
            BagAsset::Xch => BagAsset::Cat { asset_id: other },
            BagAsset::Cat { .. } => BagAsset::Xch,
            BagAsset::RevocableCat { asset_id, .. } => BagAsset::Cat { asset_id },
        },
        BagMismatch::WrongAssetId => match asset {
            BagAsset::Xch | BagAsset::Cat { .. } => BagAsset::Cat { asset_id: other },
            BagAsset::RevocableCat {
                hidden_puzzle_hash, ..
            } => BagAsset::RevocableCat {
                asset_id: other,
                hidden_puzzle_hash,
            },
        },
        BagMismatch::WrongHiddenPuzzleHash => match asset {
            BagAsset::Xch => BagAsset::RevocableCat {
                asset_id: other,
                hidden_puzzle_hash: other,
            },
            BagAsset::Cat { asset_id } | BagAsset::RevocableCat { asset_id, .. } => {
                BagAsset::RevocableCat {
                    asset_id,
                    hidden_puzzle_hash: other,
                }
            }
        },
        _ => asset,
    };

    // The same total, but paid to bob and carol differently, which changes the root
    let revealed_payments = match mismatch {
        BagMismatch::WrongPayment => vec![BagPayment::new(bob, 601), BagPayment::new(carol, 399)],
        _ => bag.payments().to_vec(),
    };

    let revealed = SecureTheBag::build(BagFormat::legacy(), revealed_asset, revealed_payments)?;

    let amount = match mismatch {
        BagMismatch::AmountTooLow => 999,
        BagMismatch::AmountTooHigh => 1001,
        _ => 1000,
    };

    let bags = match mismatch {
        BagMismatch::Unrevealed => vec![],
        _ => vec![revealed],
    };

    let tx = fund_bag(
        &mut sim,
        &mut ctx,
        &alice,
        id,
        bag.root_hash(),
        amount,
        bags,
    )?;

    // Without a matching reveal, the root is an ordinary send to an unknown puzzle hash
    let child = sent_child(&tx, bag.root_hash());
    check_asset(&child.asset, asset_id, hidden_puzzle_hash, amount);
    assert_eq!(child.memos.p2_puzzle_hash, bag.root_hash());
    assert_eq!(child.memos.clawback, None);
    assert_eq!(child.transfer_type, TransferType::Sent);

    Ok(())
}

#[rstest]
fn test_clear_signing_secure_the_bag_single_payment(
    #[values(AssetKind::Xch, AssetKind::Cat, AssetKind::RevocableCat)] asset_kind: AssetKind,
    #[values(false, true)] clawback: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob: Bytes32 = "bob".tree_hash().into();

    let IssuedAsset {
        id,
        asset_id,
        hidden_puzzle_hash,
    } = issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 1000)?;

    let payment = if clawback {
        BagPayment::from_clawback(ClawbackV2::new(
            alice.p2_puzzle_hash,
            bob,
            1000,
            1000,
            asset_id.is_some(),
        ))
    } else {
        BagPayment::new(bob, 1000)
    };

    let bag = SecureTheBag::build(
        BagFormat::legacy(),
        bag_asset(asset_id, hidden_puzzle_hash),
        [payment],
    )?;

    // A single payment isn't bagged unless it needs a node to create its clawback
    assert_eq!(bag.root_hash() == bob, !clawback);

    let tx = fund_bag(
        &mut sim,
        &mut ctx,
        &alice,
        id,
        bag.root_hash(),
        1000,
        vec![bag.clone()],
    )?;

    let child = sent_child(&tx, bag.root_hash());
    check_asset(&child.asset, asset_id, hidden_puzzle_hash, 1000);

    if clawback {
        assert_eq!(child.memos.p2_puzzle_hash, bag.root_hash());
        assert_eq!(
            child.transfer_type,
            TransferType::SecureTheBag(SecureTheBagInfo {
                format: bag.format(),
                payments: vec![ParsedBagPayment {
                    payment,
                    transfer_type: TransferType::Sent,
                }],
            })
        );
    } else {
        assert_eq!(child.memos.p2_puzzle_hash, bob);
        assert_eq!(child.transfer_type, TransferType::Sent);
    }

    Ok(())
}

/// Measures how long it takes a signer to rebuild a revealed bag and verify that a vault transaction funds it.
///
/// Run in release mode with `BAG_PAYMENTS` (a comma separated list of sizes), `BAG_CLAWBACKS` (every nth payment
/// is a clawback, 0 for none) and optionally `BAG_LEAF_WIDTH`, for example:
/// `BAG_PAYMENTS=1000000 cargo test --release -p chia-sdk-driver bench_clear_signing_secure_the_bag -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_clear_signing_secure_the_bag() -> Result<()> {
    use std::time::Instant;

    let sizes: Vec<usize> = std::env::var("BAG_PAYMENTS")
        .unwrap_or_else(|_| "10000,100000,1000000".to_string())
        .split(',')
        .map(|size| size.trim().parse())
        .collect::<Result<_, _>>()?;
    let clawbacks: usize =
        std::env::var("BAG_CLAWBACKS").map_or(Ok(0), |clawbacks| clawbacks.parse())?;
    let leaf_width: Option<usize> = std::env::var("BAG_LEAF_WIDTH")
        .ok()
        .map(|width| width.parse())
        .transpose()?;
    let format = BagFormat::Legacy {
        leaf_width,
        sorted: true,
    };

    for size in sizes {
        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();

        let alice = TestVault::mint(&mut sim, &mut ctx, size as u64)?;

        let payments: Vec<BagPayment> = (0..size)
            .map(|i| {
                let puzzle_hash: Bytes32 = (i as u64).tree_hash().into();

                if clawbacks > 0 && i % clawbacks == 0 {
                    BagPayment::from_clawback(ClawbackV2::new(
                        alice.p2_puzzle_hash,
                        puzzle_hash,
                        1000,
                        1,
                        false,
                    ))
                } else {
                    BagPayment::new(puzzle_hash, 1)
                }
            })
            .collect();

        // The funding bag is dropped before measuring, so that only the revealed bag counts towards peak memory
        let root_hash = SecureTheBag::build(format, BagAsset::Xch, payments.clone())?.root_hash();
        let memos = ctx.hint(root_hash)?;

        let result = alice.spend(
            &mut sim,
            &mut ctx,
            &[Action::send(Id::Xch, root_hash, size as u64, memos)],
        )?;

        let start = Instant::now();
        let bag = SecureTheBag::build(format, BagAsset::Xch, payments)?;
        let build_time = start.elapsed();

        let start = Instant::now();
        let mut reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
        reveals.reveal_bag(bag);
        let tx = parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend,
        )?;
        let parse_time = start.elapsed();

        let child = sent_child(&tx, root_hash);
        let TransferType::SecureTheBag(info) = &child.transfer_type else {
            panic!("expected a bag");
        };
        assert_eq!(info.payments.len(), size);

        println!(
            "{size} payments (clawbacks every {clawbacks}, width {}): rebuild {build_time:?}, parse {parse_time:?}, total {:?}",
            format.width(size),
            build_time + parse_time
        );
    }

    Ok(())
}

/// Spends a coin owned by the vault's default p2 puzzle hash with the given delegated spend,
/// and sends it a message from the vault (which includes the given vault conditions).
fn parse_linked_spend(
    ctx: &mut SpendContext,
    vault: &TestVault,
    coin: Coin,
    delegated_spend: Spend,
    vault_conditions: Conditions,
    extra_coin_spends: &[CoinSpend],
) -> Result<Result<VaultTransaction, DriverError>> {
    parse_linked_spend_with_reveals(
        ctx,
        vault,
        coin,
        delegated_spend,
        vault_conditions,
        extra_coin_spends,
        |_| {},
    )
}

/// Like [`parse_linked_spend`], but reveals more to clear signing before parsing.
fn parse_linked_spend_with_reveals(
    ctx: &mut SpendContext,
    vault: &TestVault,
    coin: Coin,
    delegated_spend: Spend,
    vault_conditions: Conditions,
    extra_coin_spends: &[CoinSpend],
    reveal: impl FnOnce(&mut Reveals),
) -> Result<Result<VaultTransaction, DriverError>> {
    let delegated_puzzle_hash = ctx.tree_hash(delegated_spend.puzzle);

    let TestP2Puzzle::P2Singleton(p2_singleton) = vault.p2_puzzles[&vault.p2_puzzle_hash.into()]
    else {
        panic!("expected p2 singleton");
    };
    let spend = p2_singleton.spend(ctx, vault.info.custody_hash.into(), 1, delegated_spend)?;
    ctx.spend(coin, spend)?;

    let mut coin_spends = ctx.take();
    coin_spends.extend_from_slice(extra_coin_spends);

    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let coin_id = ctx.alloc(&coin.coin_id())?;
    let vault_delegated_spend = ctx.delegated_spend(
        vault_conditions
            .send_message(mode, delegated_puzzle_hash.to_vec().into(), vec![coin_id])
            .create_coin(vault.info.custody_hash.into(), 1, Memos::None),
    )?;

    let mut reveals = Reveals::from_coin_spends(ctx, &coin_spends)?;
    reveal(&mut reveals);

    Ok(parse_vault_transaction(
        reveals,
        ctx,
        vault.info.launcher_id,
        vault_delegated_spend,
    ))
}

fn vault_coin(vault: &TestVault, amount: u64) -> Coin {
    Coin::new(Bytes32::new([42; 32]), vault.p2_puzzle_hash, amount)
}

/// A vault offer and a vault take built the way Cloud Wallet builds them. The maker notarizes its
/// requested payment with `Offer::nonce` of the coins it spends, so it's bound. If the taker lets the
/// action system send the offered coins to its change, the payment is notarized with the settlement
/// coin's id, which any transaction can assert, so it isn't bound. If the taker claims them with its
/// own settle action notarized like the maker's, it is.
#[rstest]
fn test_clear_signing_take_nonce_bound(#[values(false, true)] taker_claims: bool) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let IssuedAsset { id, .. } = issue_asset(&mut sim, &mut ctx, &alice, AssetKind::Cat, 400)?;

    // Offer 400 CAT for 300 XCH
    let actions = [Action::send(
        id,
        SETTLEMENT_PAYMENT_HASH.into(),
        400,
        Memos::None,
    )];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let maker_nonce = Offer::nonce(spends.non_settlement_coin_ids());
    let hint = ctx.hint(alice.p2_puzzle_hash)?;
    let requested = NotarizedPayment::new(
        maker_nonce,
        vec![Payment::new(alice.p2_puzzle_hash, 300, hint)],
    );
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &requested),
        )));

    let maker =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    // The offer file's requested payments, as `Offer::from_input_spend_bundle` adds them
    let requested_spend = requested_payment_spend(&mut ctx, Bytes32::default(), &requested)?;
    let coin_spends = [
        maker.spend_bundle.coin_spends.clone(),
        vec![requested_spend],
    ]
    .concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        maker.delegated_spend,
    )?;
    assert_eq!(tx.received_payments.len(), 1);
    assert!(
        tx.received_payments[0].nonce_bound,
        "maker's received payment"
    );

    // Take the offer
    let settlement_cat = maker.outputs.cats[&id][0];
    let mut actions = vec![Action::settle(Id::Xch, requested.clone())];
    let mut spends = Spends::new(bob.p2_puzzle_hash);
    spends.conditions.return_unplaced_conditions = true;
    spends.add(settlement_cat);
    bob.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    if taker_claims {
        let taker_nonce = Offer::nonce(spends.non_settlement_coin_ids());
        let hint = ctx.hint(bob.p2_puzzle_hash)?;
        actions.push(Action::settle(
            id,
            NotarizedPayment::new(
                taker_nonce,
                vec![Payment::new(bob.p2_puzzle_hash, 400, hint)],
            ),
        ));
    }

    let taker =
        bob.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &taker.spend_bundle.coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        bob.info.launcher_id,
        taker.delegated_spend,
    )?;

    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(tx.received_payments[0].payment.amount, 400);
    assert_eq!(
        tx.received_payments[0].nonce_bound, taker_claims,
        "taker's received payment"
    );

    // Both sides still confirm together
    sim.new_transaction(SpendBundle::new(
        [
            maker.spend_bundle.coin_spends,
            taker.spend_bundle.coin_spends,
        ]
        .concat(),
        maker.spend_bundle.aggregated_signature + &taker.spend_bundle.aggregated_signature,
    ))?;

    Ok(())
}

/// A coin spend that the vault authorizes by message can't receive another message. The vault's
/// message is the same in every transaction that approves the spend, so a second `RECEIVE_MESSAGE`
/// could take it from another vault transaction, and one spend would satisfy both.
#[rstest]
fn test_clear_signing_extra_receive_message() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let actions = [Action::send(Id::Xch, Bytes32::default(), 1000, Memos::None)];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let mode = MessageFlags::PUZZLE.encode(MessageSide::Sender)
        | MessageFlags::COIN.encode(MessageSide::Receiver);
    let sender = ctx.alloc(&alice.info.launcher_id)?;
    spends
        .conditions
        .required
        .push(Condition::ReceiveMessage(ReceiveMessage::new(
            mode,
            Bytes::new(vec![1; 32]),
            vec![sender],
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;

    assert!(matches!(
        parse_vault_transaction(
            reveals,
            &mut ctx,
            alice.info.launcher_id,
            result.delegated_spend
        ),
        Err(DriverError::UnexpectedReceiveMessage)
    ));

    Ok(())
}

/// A CAT the vault spends binds a nonce, unless it's revocable, since its issuer could spend it with the hidden puzzle
/// instead, and that spend could receive the messages of more than one vault transaction. This holds even when the
/// vault is the issuer, so both paths are the vault's and the spend's conditions are trusted, since the two paths'
/// children can differ.
#[rstest]
#[case::cat(AssetKind::Cat, false)]
#[case::revocable_cat(AssetKind::RevocableCat, false)]
#[case::revocable_cat_issued_by_vault(AssetKind::RevocableCat, true)]
fn test_clear_signing_revocable_cat_doesnt_bind_nonce(
    #[case] asset_kind: AssetKind,
    #[case] vault_is_issuer: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let mut spends = Spends::new(alice.p2_puzzle_hash);

    let id = if vault_is_issuer {
        let cat = issue_revocable_cat(&mut sim, &mut ctx, &alice, alice.p2_puzzle_hash, 400)?;
        spends.add(cat);
        Id::Existing(cat.info.asset_id)
    } else {
        issue_asset(&mut sim, &mut ctx, &alice, asset_kind, 400)?.id
    };

    let actions = [Action::send(
        id,
        SETTLEMENT_PAYMENT_HASH.into(),
        400,
        Memos::None,
    )];

    if !vault_is_issuer {
        alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;
    }

    let cat_coin_id = spends.cats[&id].items[0].asset.coin.coin_id();
    let notarized_payment = NotarizedPayment::new(
        Offer::nonce(vec![cat_coin_id]),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    // The vault asserts the payment itself, since a revocable CAT's conditions aren't trusted
    let vault_conditions = Conditions::new().assert_puzzle_announcement(announcement_id(
        SETTLEMENT_PAYMENT_HASH.into(),
        tree_hash_notarized_payment(&ctx, &notarized_payment),
    ));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, vault_conditions)?;
    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.received_payments.len(), 1);
    assert_eq!(
        tx.received_payments[0].nonce_bound,
        asset_kind == AssetKind::Cat
    );

    Ok(())
}

/// A CAT spend that the vault authorizes by message doesn't bind a nonce if it runs a TAIL that isn't recognized,
/// since the TAIL's conditions are added to the spend's, and could receive the same message from another vault
/// transaction without the spend's own conditions showing it.
#[test]
fn test_clear_signing_unknown_tail_spend_doesnt_bind_nonce() -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let tail_puzzle = ctx.alloc(&clvm_quote!(()))?;
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::issue_cat(
            Spend::new(tail_puzzle, NodePtr::NIL),
            None,
            400,
        )],
    )?;
    let id = Id::Existing(result.outputs.cats[0][0].info.asset_id);

    let actions = [Action::send(
        id,
        SETTLEMENT_PAYMENT_HASH.into(),
        400,
        Memos::None,
    )];
    let mut spends = Spends::new(alice.p2_puzzle_hash);
    alice.select_coins(&sim, &mut spends, &Deltas::from_actions(&actions))?;

    let cat_coin_id = spends.cats[&id].items[0].asset.coin.coin_id();
    let tail_puzzle = ctx.alloc(&clvm_quote!(()))?;
    spends
        .conditions
        .required
        .push(Condition::RunCatTail(RunCatTail::new(
            None,
            tail_puzzle,
            NodePtr::NIL,
        )));

    let notarized_payment = NotarizedPayment::new(
        Offer::nonce(vec![cat_coin_id]),
        vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
    );
    spends
        .conditions
        .required
        .push(Condition::assert_puzzle_announcement(announcement_id(
            SETTLEMENT_PAYMENT_HASH.into(),
            tree_hash_notarized_payment(&ctx, &notarized_payment),
        )));

    let result =
        alice.partial_custom_spend(&mut sim, &mut ctx, &actions, spends, Conditions::new())?;
    let requested_payment =
        requested_payment_spend(&mut ctx, Bytes32::default(), &notarized_payment)?;
    let coin_spends = [result.spend_bundle.coin_spends, vec![requested_payment]].concat();
    let reveals = Reveals::from_coin_spends(&mut ctx, &coin_spends)?;
    let tx = parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    assert_eq!(tx.issuances.len(), 1);
    assert_eq!(tx.issuances[0].coin_id, cat_coin_id);
    assert_eq!(tx.issuances[0].kind, IssuanceKind::Unknown);
    assert_eq!(tx.received_payments.len(), 1);
    assert!(!tx.received_payments[0].nonce_bound);

    Ok(())
}
