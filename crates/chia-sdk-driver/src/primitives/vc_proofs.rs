use std::collections::BTreeMap;

use chia_protocol::Bytes32;
use clvm_utils::{TreeHash, tree_hash_atom, tree_hash_pair};
use clvmr::NodePtr;

use crate::{DriverError, SpendContext};

/// The proofs of a verifiable credential (VC), which are a set of key/value pairs.
///
/// A VC only stores the tree hash of its proofs (its proof hash), so the owner keeps the proofs
/// themselves. To spend a credential-restricted CAT (CR-CAT), the owner reveals the pairs that
/// the CR-CAT's proofs checker requires with [`VcProofs::prove_keys`], and the rest of the tree
/// stays hidden behind its hashes.
///
/// The tree is built the same way as chia-blockchain's `VCProofs`: the pairs are sorted by key in
/// descending byte order, and split into a balanced binary tree whose leaves are `(key . value)`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VcProofs {
    key_value_pairs: BTreeMap<String, String>,
}

enum ProofTree<'a> {
    Leaf(&'a str, &'a str),
    Node(Box<ProofTree<'a>>, Box<ProofTree<'a>>),
}

#[derive(Clone, Copy)]
enum Revealed {
    Hash(TreeHash),
    Tree(NodePtr),
}

impl VcProofs {
    /// Creates [`VcProofs`] from key/value pairs.
    pub fn new(key_value_pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            key_value_pairs: key_value_pairs.into_iter().collect(),
        }
    }

    /// Creates [`VcProofs`] with each of the flags set to `"1"`, which is what a
    /// [`ProofsChecker`](crate::ProofsChecker) requires.
    pub fn from_flags(flags: impl IntoIterator<Item = String>) -> Self {
        Self::new(flags.into_iter().map(|flag| (flag, "1".to_string())))
    }

    /// The key/value pairs.
    pub fn key_value_pairs(&self) -> &BTreeMap<String, String> {
        &self.key_value_pairs
    }

    fn tree(&self) -> Result<ProofTree<'_>, DriverError> {
        // Descending byte order, which is the reverse of the map's order
        let pairs: Vec<(&str, &str)> = self
            .key_value_pairs
            .iter()
            .rev()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();

        if pairs.is_empty() {
            return Err(DriverError::EmptyVcProofs);
        }

        Ok(build_tree(&pairs))
    }

    /// The tree hash of the proofs, which is the VC's proof hash.
    pub fn tree_hash(&self) -> Result<TreeHash, DriverError> {
        Ok(hash_tree(&self.tree()?))
    }

    /// Allocates the full tree of proofs.
    pub fn construct(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let tree = self.tree()?;
        alloc_tree(ctx, &tree)
    }

    /// Allocates the tree of proofs with only the pairs with the given keys revealed, and the
    /// rest replaced by their tree hashes. This is the `proof_of_inclusions` of a CR-CAT spend.
    pub fn prove_keys(
        &self,
        ctx: &mut SpendContext,
        keys: &[String],
    ) -> Result<NodePtr, DriverError> {
        let tree = self.tree()?;

        Ok(match prove(ctx, &tree, keys)? {
            Revealed::Hash(hash) => ctx.alloc(&Bytes32::from(hash))?,
            Revealed::Tree(ptr) => ptr,
        })
    }
}

fn build_tree<'a>(pairs: &[(&'a str, &'a str)]) -> ProofTree<'a> {
    if let [(key, value)] = pairs {
        return ProofTree::Leaf(key, value);
    }

    let midpoint = pairs.len().div_ceil(2);
    ProofTree::Node(
        Box::new(build_tree(&pairs[..midpoint])),
        Box::new(build_tree(&pairs[midpoint..])),
    )
}

fn hash_tree(tree: &ProofTree<'_>) -> TreeHash {
    match tree {
        ProofTree::Leaf(key, value) => tree_hash_pair(
            tree_hash_atom(key.as_bytes()),
            tree_hash_atom(value.as_bytes()),
        ),
        ProofTree::Node(first, rest) => tree_hash_pair(hash_tree(first), hash_tree(rest)),
    }
}

fn alloc_tree(ctx: &mut SpendContext, tree: &ProofTree<'_>) -> Result<NodePtr, DriverError> {
    match tree {
        ProofTree::Leaf(key, value) => ctx.alloc(&(key, value)),
        ProofTree::Node(first, rest) => {
            let first = alloc_tree(ctx, first)?;
            let rest = alloc_tree(ctx, rest)?;
            ctx.alloc(&(first, rest))
        }
    }
}

fn prove(
    ctx: &mut SpendContext,
    tree: &ProofTree<'_>,
    keys: &[String],
) -> Result<Revealed, DriverError> {
    match tree {
        ProofTree::Leaf(key, value) => {
            if keys.iter().any(|k| k == key) {
                Ok(Revealed::Tree(ctx.alloc(&(key, value))?))
            } else {
                Ok(Revealed::Hash(hash_tree(tree)))
            }
        }
        ProofTree::Node(first, rest) => {
            let first = prove(ctx, first, keys)?;
            let rest = prove(ctx, rest, keys)?;

            match (first, rest) {
                // A pair of two atoms would look like a revealed key/value pair, so hidden
                // subtrees are combined into a single hash
                (Revealed::Hash(first), Revealed::Hash(rest)) => {
                    Ok(Revealed::Hash(tree_hash_pair(first, rest)))
                }
                (first, rest) => {
                    let first = alloc_revealed(ctx, first)?;
                    let rest = alloc_revealed(ctx, rest)?;
                    Ok(Revealed::Tree(ctx.alloc(&(first, rest))?))
                }
            }
        }
    }
}

fn alloc_revealed(ctx: &mut SpendContext, revealed: Revealed) -> Result<NodePtr, DriverError> {
    match revealed {
        Revealed::Hash(hash) => ctx.alloc(&Bytes32::from(hash)),
        Revealed::Tree(ptr) => Ok(ptr),
    }
}

#[cfg(test)]
mod tests {
    use hex_literal::hex;

    use super::*;

    fn proofs() -> VcProofs {
        VcProofs::new(
            [
                ("foo", "1"),
                ("bar", "1"),
                ("zap", "1"),
                ("a", "b"),
                ("c", "2"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        )
    }

    /// The root of a tree with revealed keys, treating hidden subtrees (atoms) as their hashes,
    /// like the credential restriction layer does.
    fn collapse(ctx: &SpendContext, ptr: NodePtr) -> TreeHash {
        match ctx.sexp(ptr) {
            clvmr::SExp::Atom => {
                let atom = ctx.atom(ptr);
                TreeHash::new(
                    atom.as_ref()
                        .try_into()
                        .expect("hidden subtrees are hashes"),
                )
            }
            clvmr::SExp::Pair(first, rest) => {
                // A pair of atoms is a revealed key/value pair
                if let (clvmr::SExp::Atom, clvmr::SExp::Atom) = (ctx.sexp(first), ctx.sexp(rest)) {
                    return ctx.tree_hash(ptr);
                }
                tree_hash_pair(collapse(ctx, first), collapse(ctx, rest))
            }
        }
    }

    /// The vectors were generated with chia-blockchain's `VCProofs`.
    #[test]
    fn test_vc_proofs_match_reference() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();
        let proofs = proofs();

        let root = TreeHash::new(hex!(
            "e3cdabe05e0c3fc58871273416bed875f4b95fc84127be9da252ef0f174bc612"
        ));
        assert_eq!(proofs.tree_hash()?, root);

        let tree = proofs.construct(&mut ctx)?;
        assert_eq!(ctx.tree_hash(tree), root);

        // Revealing some of the keys keeps the same root
        for keys in [
            vec![],
            vec!["foo".to_string()],
            vec!["foo".to_string(), "bar".to_string()],
            vec!["zap".to_string(), "a".to_string(), "c".to_string()],
            vec!["missing".to_string()],
        ] {
            let proof = proofs.prove_keys(&mut ctx, &keys)?;
            assert_eq!(collapse(&ctx, proof), root);
        }

        let proof = proofs.prove_keys(&mut ctx, &["foo".to_string(), "bar".to_string()])?;
        assert_eq!(
            hex::encode(ctx.serialize(&proof)?),
            "ffffffa06135f147a991fa00226b78abb1a996e6d1d3e0b9effdc2b07927d81dd3c3a946ff83666f6f31a0a72aa328c91b51a59e8fa90a3905427f4666d0ab7468736282f8b5259ab83779ffff8362617231a0ddf7d5e743e693e9a9bde3c22082fc8776c215616943488c9ae75affcd91dbca"
        );

        // Revealing nothing is just the root hash
        let proof = proofs.prove_keys(&mut ctx, &[])?;
        assert_eq!(
            hex::encode(ctx.serialize(&proof)?),
            "a0e3cdabe05e0c3fc58871273416bed875f4b95fc84127be9da252ef0f174bc612"
        );

        assert!(matches!(
            VcProofs::default().tree_hash(),
            Err(DriverError::EmptyVcProofs)
        ));

        Ok(())
    }
}
