use clvm_utils::{TreeCache, TreeHash, tree_hash_cached};
use clvmr::{Allocator, NodePtr, SExp};

/// The size of the values that [`tree_hash_ptr`] always hashes without a cache, as measured by [`is_at_most_size`].
const MIN_CACHED_SIZE: usize = 4096;

/// The number of pairs in the allocator that take about as long to allocate a cache for as it does to hash one node.
const CACHED_PAIRS_PER_NODE: usize = 1024;

/// The number of bytes of an atom that take about as long to hash as a node does.
const BYTES_PER_NODE: usize = 64;

/// Calculates the tree hash of a value in an [`Allocator`].
///
/// This is the same hash as [`clvm_utils::tree_hash`], but nodes that are used more than once in the
/// value are only hashed once, so the time it takes depends on the number of nodes and the total
/// length of their atoms, rather than the size of the tree they stand for. The output of a puzzle, or
/// a value that's deserialized with back references, can share nodes like this.
///
/// Different atoms in the output of a puzzle can also refer to the same bytes, since that's how the
/// `substr` operator works. Those are hashed separately, so the total length can be larger than the
/// size of the allocator.
///
/// ## Example
///
/// ```rust
/// # use chia_sdk_types::tree_hash_ptr;
/// # use clvm_utils::tree_hash_pair;
/// # use clvmr::{Allocator, NodePtr};
/// let mut allocator = Allocator::new();
///
/// // Each pair contains the previous one twice, so this stands for a tree with 2^100 leaves.
/// let mut ptr = NodePtr::NIL;
/// let mut hash = tree_hash_ptr(&allocator, ptr);
///
/// for _ in 0..100 {
///     ptr = allocator.new_pair(ptr, ptr)?;
///     hash = tree_hash_pair(hash, hash);
/// }
///
/// assert_eq!(tree_hash_ptr(&allocator, ptr), hash);
/// # Ok::<(), clvmr::error::EvalErr>(())
/// ```
#[allow(clippy::disallowed_methods)]
pub fn tree_hash_ptr(allocator: &Allocator, ptr: NodePtr) -> TreeHash {
    // The cache takes memory in proportion to the entire allocator, no matter how small the value is, so it's only
    // worth using for values that take longer than that to hash without it.
    let max_uncached_size = MIN_CACHED_SIZE.max(allocator.pair_count() / CACHED_PAIRS_PER_NODE);

    if is_at_most_size(allocator, ptr, max_uncached_size) {
        clvm_utils::tree_hash(allocator, ptr)
    } else {
        tree_hash_cached(allocator, ptr, &mut TreeCache::default())
    }
}

/// Whether the size of the tree is at most `limit`. Each node counts as one, plus one for every [`BYTES_PER_NODE`]
/// bytes of an atom, and is counted once for each time it's reached.
fn is_at_most_size(allocator: &Allocator, ptr: NodePtr, limit: usize) -> bool {
    let mut stack = vec![ptr];
    let mut size = 0;

    while let Some(ptr) = stack.pop() {
        size += 1;

        match allocator.sexp(ptr) {
            SExp::Pair(first, rest) => {
                stack.push(rest);
                stack.push(first);
            }
            SExp::Atom => size += allocator.atom_len(ptr) / BYTES_PER_NODE,
        }

        if size > limit {
            return false;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use clvm_traits::ToClvm;
    use clvm_utils::{tree_hash, tree_hash_atom, tree_hash_pair};
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    use super::*;

    /// Hashes the value with and without the cache, regardless of its size.
    fn assert_matches_uncached(allocator: &Allocator, ptr: NodePtr) {
        let expected = tree_hash(allocator, ptr);
        assert_eq!(tree_hash_ptr(allocator, ptr), expected);
        assert_eq!(
            tree_hash_cached(allocator, ptr, &mut TreeCache::default()),
            expected
        );
    }

    #[test]
    fn test_atoms() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        // Atoms are stored inline or on the heap depending on their encoding, the hashes of the smallest numbers are
        // precomputed, and only heap atoms of at least 55 bytes are cached.
        let mut atoms: Vec<Vec<u8>> = vec![
            vec![],
            vec![0, 0],
            vec![0, 1],
            vec![0, 23],
            vec![0, 0x7f],
            vec![0, 0x80],
            vec![0, 0, 0x80],
            vec![0xff, 0xff],
            vec![0x03, 0xff, 0xff, 0xff],
            vec![0x04, 0, 0, 0],
            vec![0x7f, 0xff, 0xff, 0xff],
            vec![0, 0xff, 0xff, 0xff, 0xff],
        ];
        atoms.extend((0..=u8::MAX).map(|byte| vec![byte]));
        atoms.extend([31, 32, 33, 48, 54, 55, 56, 63, 64, 65, 1000].map(|len| vec![0xab; len]));

        for atom in atoms {
            let ptr = allocator.new_atom(&atom)?;
            assert_matches_uncached(&allocator, ptr);

            // The same atom reached twice, so that it's cached if it can be.
            let pair = allocator.new_pair(ptr, ptr)?;
            assert_matches_uncached(&allocator, pair);
        }

        Ok(())
    }

    #[test]
    fn test_random_shared_values() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        // Pairs of random earlier nodes, so nodes are shared unevenly and at different depths.
        for seed in 0..200 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let mut nodes = vec![NodePtr::NIL];

            for _ in 0..8 {
                let atom = vec![rng.random::<u8>(); rng.random_range(0..80)];
                nodes.push(allocator.new_atom(&atom)?);
            }

            for _ in 0..24 {
                let first = nodes[rng.random_range(0..nodes.len())];
                let rest = nodes[rng.random_range(0..nodes.len())];
                nodes.push(allocator.new_pair(first, rest)?);
            }

            for ptr in nodes {
                assert_matches_uncached(&allocator, ptr);
            }
        }

        Ok(())
    }

    #[test]
    fn test_around_min_cached_size() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        // A list has a pair and an item for each item, and the nil at the end.
        for len in [2046, 2047, 2048, 2049] {
            let list = (0..len).collect::<Vec<u32>>().to_clvm(&mut allocator)?;
            assert_eq!(
                is_at_most_size(&allocator, list, MIN_CACHED_SIZE),
                len <= 2047
            );
            assert_matches_uncached(&allocator, list);
        }

        // The bytes of an atom count each time it's reached.
        let atom = allocator.new_atom(&vec![1; 2047 * BYTES_PER_NODE])?;
        let pair = allocator.new_pair(atom, atom)?;
        assert!(is_at_most_size(&allocator, atom, 2048));
        assert!(!is_at_most_size(&allocator, atom, 2047));
        assert!(is_at_most_size(&allocator, pair, 4097));
        assert!(!is_at_most_size(&allocator, pair, 4096));
        assert_matches_uncached(&allocator, pair);

        Ok(())
    }

    #[test]
    fn test_heavily_shared() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let mut ptr = NodePtr::NIL;
        let mut expected = tree_hash_atom(&[]);

        // The tree has 2^1000 leaves, so this relies on each node only being hashed once.
        for _ in 0..1000 {
            ptr = allocator.new_pair(ptr, ptr)?;
            expected = tree_hash_pair(expected, expected);
        }

        assert_eq!(tree_hash_ptr(&allocator, ptr), expected);

        Ok(())
    }
}
