use anyhow::Result;
use chia_protocol::Coin;

use super::*;
use crate::{AssetFlow, ClearSigningAsset, ParsedAsset, ParsedMemos, TransferType};

fn id(value: u8) -> Bytes32 {
    Bytes32::new([value; 32])
}

fn child(parent: Bytes32, destination: Bytes32) -> ParsedChild {
    ParsedChild {
        asset: ParsedAsset::Xch(Coin::new(parent, destination, 10)),
        memos: ParsedMemos {
            p2_puzzle_hash: destination,
            clawback: None,
            human_readable_memos: Vec::new(),
            fixed_conditions: None,
        },
        transfer_type: TransferType::Sent,
    }
}

#[test]
fn fixed_spend_requires_both_edges_in_any_order() -> Result<()> {
    let output = child(id(1), id(2));
    let coin = output.asset.coin().coin_id();
    for order in [[1, 2, 3], [2, 3, 1], [3, 1, 2], [3, 2, 1]] {
        for omit in 0..=3 {
            let mut graph = SpendGraph::default();
            for n in order {
                if omit == n {
                    continue;
                }
                match n {
                    1 => graph.signed(id(1), &[], std::slice::from_ref(&output))?,
                    2 => graph.signed(id(2), &[Condition::assert_concurrent_spend(coin)], &[])?,
                    _ => graph.insert(
                        coin,
                        Authorization::FixedChild,
                        Guard::Always,
                        &[
                            Condition::reserve_fee(4),
                            Condition::assert_puzzle_announcement(id(8)),
                        ],
                        &[],
                    )?,
                }
            }
            let checked = graph.verify(&mut Reveals::default())?;
            assert_eq!(checked.order.contains(&coin), omit == 0);
            assert_eq!(
                checked.facts.is_puzzle_announcement_asserted(id(8)),
                omit == 0
            );
            assert_eq!(checked.reserved_fee, if omit == 0 { 4 } else { 0 });
        }
    }
    Ok(())
}

#[test]
fn rejects_forged_incomplete_duplicate_or_circular_proofs() -> Result<()> {
    let mut graph = SpendGraph::default();
    let output = child(id(1), id(2));
    let coin = output.asset.coin().coin_id();
    graph.signed(id(1), &[], &[output])?;
    graph.insert(
        coin,
        Authorization::FixedChild,
        Guard::Always,
        &[Condition::assert_concurrent_spend(coin)],
        &[],
    )?;
    let mut proof = solver::solve(&graph);
    assert_eq!(proof.len(), 1);
    checker::check(&graph, &proof)?;
    assert!(checker::check(&graph, &[]).is_err());
    proof.push(proof[0]);
    assert!(checker::check(&graph, &proof).is_err());
    proof[1].id = coin;
    assert!(checker::check(&graph, &proof).is_err());
    proof[1].authorization = Authorization::FixedChild;
    assert!(checker::check(&graph, &proof).is_err());
    Ok(())
}

#[test]
fn deadlines_cannot_be_derived_from_a_time_dependent_chain() -> Result<()> {
    let mut graph = SpendGraph::default();
    let output = child(id(1), id(3));
    let coin = output.asset.coin().coin_id();
    graph.signed(id(2), &[Condition::assert_seconds_absolute(10)], &[])?;
    graph.insert(
        id(1),
        Authorization::Signed,
        Guard::After(10),
        &[Condition::assert_concurrent_spend(coin)],
        &[output],
    )?;
    graph.insert(
        coin,
        Authorization::FixedChild,
        Guard::Always,
        &[Condition::assert_before_seconds_absolute(20)],
        &[],
    )?;
    graph.insert(id(4), Authorization::Signed, Guard::Before(20), &[], &[])?;
    let mut proof = solver::solve(&graph);
    assert_eq!(proof.len(), 3);
    assert!(matches!(
        checker::check(&graph, &proof),
        Err(DriverError::UnguaranteedClawBack)
    ));
    proof[2].depends_on_time = false;
    assert!(checker::check(&graph, &proof).is_err());
    graph.signed(id(5), &[Condition::assert_before_seconds_absolute(20)], &[])?;
    assert_eq!(graph.verify(&mut Reveals::default())?.order.len(), 5);
    Ok(())
}

#[test]
fn reject_duplicate_authorizations_and_excess_fees() -> Result<()> {
    let mut graph = SpendGraph::default();
    graph.signed(id(1), &[], &[])?;
    assert!(graph.signed(id(1), &[], &[]).is_err());
    let mut graph = SpendGraph::default();
    graph.signed(id(1), &[Condition::reserve_fee(u64::MAX)], &[])?;
    graph.signed(id(2), &[Condition::reserve_fee(1)], &[])?;
    assert!(graph.verify(&mut Reveals::default()).is_err());
    Ok(())
}

#[test]
fn ledger_separates_possible_external_funding_from_wallet_value() -> Result<()> {
    let mut flow = AssetFlow {
        asset: ClearSigningAsset::Xch,
        input_amount: 100,
        output_amount: 50,
        issued_amount: 0,
        melted_amount: 10,
        received_amount: 1000,
        paid_amount: 15,
        unaccounted_amount: 20,
    };
    check_flows(&[flow], 5)?;
    assert!(check_flows(&[flow, flow], 5).is_err());
    let mut cat = AssetFlow {
        asset: ClearSigningAsset::Cat {
            asset_id: id(1),
            hidden_puzzle_hash: None,
        },
        input_amount: 0,
        issued_amount: 10,
        melted_amount: 0,
        output_amount: 10,
        received_amount: 0,
        paid_amount: 0,
        unaccounted_amount: 0,
    };
    check_flows(&[flow, cat], 5)?;
    assert!(check_flows(&[cat], 5).is_err());
    cat.melted_amount = 1;
    cat.output_amount = 9;
    assert!(check_flows(&[flow, cat], 5).is_err());
    flow.unaccounted_amount = 0;
    assert!(check_flows(&[flow], 5).is_err());
    flow.paid_amount = 200;
    check_flows(&[flow], 5)?;
    flow.issued_amount = u128::MAX;
    assert!(check_flows(&[flow], 5).is_err());
    Ok(())
}

#[test]
fn expiry_alone_cannot_prove_the_receiver_coin() -> Result<()> {
    let mut graph = SpendGraph::default();
    let output = child(id(1), id(3));
    let coin = output.asset.coin().coin_id();
    graph.insert(
        id(1),
        Authorization::PushThrough,
        Guard::After(10),
        &[],
        &[output],
    )?;
    graph.signed(
        id(2),
        &[
            Condition::assert_seconds_absolute(10),
            Condition::assert_concurrent_spend(id(1)),
        ],
        &[],
    )?;
    let mut proof = solver::solve(&graph);
    assert_eq!(proof.len(), 1);
    checker::check(&graph, &proof)?;
    proof.push(Step {
        id: id(1),
        authorization: Authorization::PushThrough,
        depends_on_time: true,
    });
    assert!(checker::check(&graph, &proof).is_err());
    graph.signed(id(4), &[Condition::assert_concurrent_spend(coin)], &[])?;
    assert_eq!(graph.verify(&mut Reveals::default())?.order.len(), 3);
    Ok(())
}

#[test]
fn nft_issuance_requires_exact_launcher_and_conversion() -> Result<()> {
    let xch = AssetFlow {
        asset: ClearSigningAsset::Xch,
        input_amount: 1,
        output_amount: 0,
        issued_amount: 0,
        melted_amount: 1,
        received_amount: 0,
        paid_amount: 0,
        unaccounted_amount: 0,
    };
    let nft = AssetFlow {
        asset: ClearSigningAsset::Nft {
            launcher_id: id(1),
            metadata: crate::HashedPtr::NIL,
            metadata_updater_puzzle_hash: id(2),
            royalty_puzzle_hash: id(3),
            royalty_basis_points: 250,
        },
        input_amount: 0,
        output_amount: 1,
        issued_amount: 1,
        melted_amount: 0,
        ..xch
    };
    check_flows_with_mints(&[xch, nft], 0, [id(1)].into())?;
    assert!(check_flows(&[xch, nft], 0).is_err());
    assert!(check_flows_with_mints(&[xch, nft], 0, [id(2)].into()).is_err());
    assert!(check_flows_with_mints(&[xch, nft], 0, [id(1), id(2)].into()).is_err());
    assert!(check_flows_with_mints(&[nft], 0, [id(1)].into()).is_err());
    Ok(())
}
