use std::collections::{HashSet, VecDeque};

use super::{Authorization, Guard, SpendGraph, Step};

/// A node is reconsidered only when an incoming edge becomes available. Time
/// guards are opened once, after closing the entire time-independent stratum.
pub(super) fn solve(graph: &SpendGraph) -> Vec<Step> {
    let mut window = graph.root.clone();
    let mut proof = Vec::new();
    let mut seen = HashSet::new();
    let mut created = HashSet::new();
    let mut asserted = HashSet::new();
    let mut pending = VecDeque::new();

    for timed in [false, true] {
        pending.extend(graph.nodes.keys().copied());
        while let Some(id) = pending.pop_front() {
            let Some(node) = graph.nodes.get(&id) else {
                continue;
            };
            if seen.contains(&id) {
                continue;
            }
            let required = graph.root.is_spend_asserted(id) || asserted.contains(&id);
            let eligible = match node.authorization {
                Authorization::Signed => true,
                Authorization::FixedChild => required && created.contains(&id),
                Authorization::PushThrough => required,
            };
            let open = match node.guard {
                Guard::Always => true,
                Guard::Before(t) => {
                    timed && window.actual_expiration_time().is_some_and(|v| v <= t)
                }
                Guard::After(t) => timed && window.actual_earliest_time().is_some_and(|v| v >= t),
            };
            if !eligible || !open {
                continue;
            }
            seen.insert(id);
            proof.push(Step {
                id,
                authorization: node.authorization,
                depends_on_time: timed,
            });
            if !timed {
                if let Some(t) = node.after {
                    window.update_actual_earliest_time(t);
                }
                if let Some(t) = node.before {
                    window.update_actual_expiration_time(t);
                }
            }
            for &child in &node.creates {
                if created.insert(child) {
                    pending.push_back(child);
                }
            }
            for &other in &node.requires {
                if asserted.insert(other) {
                    pending.push_back(other);
                }
            }
        }
    }
    proof
}
