use std::collections::HashSet;

use indexmap::IndexSet;

use super::{Authorization, Checked, DriverError, Guard, SpendGraph, Step};

/// Replay a certificate against the recognizers' edges, independently of the
/// worklist and its cached sets. Only checked steps can contribute facts.
pub(super) fn check(graph: &SpendGraph, proof: &[Step]) -> Result<Checked, DriverError> {
    let invalid = || DriverError::Custom("invalid clear signing proof".into());
    let mut facts = graph.root.clone();
    let mut order = IndexSet::new();
    let mut created = HashSet::new();
    let mut announcements = IndexSet::new();
    let mut timed = false;
    for step in proof {
        let id = step.id;
        let node = graph.nodes.get(&id).ok_or_else(invalid)?;
        if node.authorization != step.authorization || !order.insert(id) {
            return Err(invalid());
        }
        if timed && !step.depends_on_time {
            return Err(invalid());
        }
        timed = step.depends_on_time;
        if !timed && node.guard != Guard::Always {
            return Err(invalid());
        }
        match node.guard {
            Guard::Before(t) if facts.actual_expiration_time().is_none_or(|v| v > t) => {
                return Err(invalid());
            }
            Guard::After(t) if facts.actual_earliest_time().is_none_or(|v| v < t) => {
                return Err(invalid());
            }
            _ => {}
        }
        if node.authorization != Authorization::Signed && !facts.is_spend_asserted(id) {
            return Err(invalid());
        }
        match node.authorization {
            Authorization::FixedChild if !created.contains(&id) => return Err(invalid()),
            Authorization::PushThrough
                if !matches!(node.guard, Guard::After(_))
                    || !matches!(node.creates.as_slice(), [child] if facts.is_spend_asserted(*child)) =>
            {
                return Err(invalid());
            }
            _ => {}
        }
        if node.unknown {
            return Err(DriverError::InvalidDelegatedSpendFormat);
        }
        if node.unresolved_message {
            return Err(DriverError::Custom(format!(
                "cannot verify outgoing SEND_MESSAGE from coin {id:?}"
            )));
        }

        created.extend(node.creates.iter().copied());
        for &id in &node.requires {
            facts.assert_spend(id);
        }
        for &payment in &node.payments {
            announcements.insert(payment);
        }
        for &amount in &node.fees {
            facts.add_reserved_fees(amount);
        }
        if !timed {
            if let Some(t) = node.before {
                facts.update_actual_expiration_time(t);
            }
            if let Some(t) = node.after {
                facts.update_actual_earliest_time(t);
            }
        }
    }

    // Require closure as well as soundness. In particular, omitting a spend
    // cannot silently drop its outgoing payments from a valid proof.
    for (&id, node) in &graph.nodes {
        if order.contains(&id) {
            continue;
        }
        if node.authorization != Authorization::Signed
            && (!facts.is_spend_asserted(id)
                || (node.authorization == Authorization::FixedChild && !created.contains(&id)))
        {
            continue;
        }
        if node.authorization == Authorization::PushThrough
            && !matches!(node.creates.as_slice(), [child] if facts.is_spend_asserted(*child))
        {
            continue;
        }
        match node.guard {
            Guard::Before(t) if facts.actual_expiration_time().is_none_or(|v| v > t) => {
                return Err(DriverError::UnguaranteedClawBack);
            }
            Guard::After(t) if facts.actual_earliest_time().is_none_or(|v| v < t) => {
                if node.authorization == Authorization::PushThrough {
                    continue;
                }
                return Err(DriverError::UnguaranteedClawbackExpiry);
            }
            _ => return Err(invalid()),
        }
    }
    let reserved_fee = facts.reserved_fees().try_into()?;
    Ok(Checked {
        facts,
        order,
        announcements,
        reserved_fee,
    })
}
