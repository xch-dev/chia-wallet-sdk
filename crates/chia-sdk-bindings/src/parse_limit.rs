use std::cell::Cell;

use bindy::{Error, Result};
use chia_sdk_driver::SpendContext;
use clvm_traits::{ClvmDecoder, FromClvm, FromClvmError};
use clvmr::{Allocator, Atom, NodePtr, serde::node_to_bytes};

/// Whether the full tree of a value is small enough to be serialized. Values can share nodes, so parsing one into a type
/// that copies what's in it could otherwise take far more memory than the value does.
pub(crate) fn is_serializable(ctx: &SpendContext, node: NodePtr) -> bool {
    node_to_bytes(ctx, node).is_ok()
}

/// The error for a value that isn't [`is_serializable`]. The subject is the start of the message, such as
/// "The NFT metadata is".
pub(crate) fn too_large_error(subject: &str) -> Error {
    Error::Custom(format!(
        "{subject} too large to parse (more than 2 MB when serialized)"
    ))
}

/// Checks a value before it's parsed as a type that copies what's in it.
///
/// Returns true if the value [`is_serializable`], so it can be parsed. If it isn't, returns false if the value isn't a
/// `T`, and an error if it is, or if it's too large to tell.
pub(crate) fn check_size<T>(ctx: &SpendContext, node: NodePtr, subject: &str) -> Result<bool>
where
    T: for<'a> FromClvm<LimitedDecoder<'a>>,
{
    if is_serializable(ctx, node) {
        return Ok(true);
    }

    let decoder = LimitedDecoder {
        allocator: ctx,
        remaining: Cell::new(MAX_DECODED_SIZE),
        refused: Cell::new(false),
    };
    let is_match = T::from_clvm(&decoder, LimitedNode(node)).is_ok();

    if is_match || decoder.refused.get() {
        Err(too_large_error(subject))
    } else {
        Ok(false)
    }
}

/// How much of a value that's too large is decoded to find out whether it's something else.
const MAX_DECODED_SIZE: usize = 2_000_000;

/// Decodes values until they add up to a limit, and refuses to decode more after that.
///
/// The atom that reaches the limit is still decoded, since its length alone can show that it's the wrong type.
pub(crate) struct LimitedDecoder<'a> {
    allocator: &'a Allocator,
    /// How many more bytes and pairs can be decoded.
    remaining: Cell<usize>,
    /// Whether something wasn't decoded because of the limit.
    refused: Cell<bool>,
}

impl LimitedDecoder<'_> {
    fn use_up(&self, size: usize) -> std::result::Result<(), FromClvmError> {
        if self.remaining.get() == 0 {
            self.refused.set(true);
            return Err(FromClvmError::Custom("the value is too large".to_string()));
        }

        self.remaining
            .set(self.remaining.get().saturating_sub(size));
        Ok(())
    }
}

/// A node for a [`LimitedDecoder`]. It's a separate type because `FromClvm` for a [`NodePtr`] being implemented by more
/// than one decoder would make the decoder ambiguous elsewhere.
#[derive(Clone, Copy)]
pub(crate) struct LimitedNode(NodePtr);

impl ClvmDecoder for LimitedDecoder<'_> {
    type Node = LimitedNode;

    fn decode_atom(&self, node: &LimitedNode) -> std::result::Result<Atom<'_>, FromClvmError> {
        let atom = self.allocator.decode_atom(&node.0)?;
        self.use_up(atom.as_ref().len())?;
        Ok(atom)
    }

    fn decode_pair(
        &self,
        node: &LimitedNode,
    ) -> std::result::Result<(LimitedNode, LimitedNode), FromClvmError> {
        let (first, rest) = self.allocator.decode_pair(&node.0)?;
        self.use_up(1)?;
        Ok((LimitedNode(first), LimitedNode(rest)))
    }
}

impl FromClvm<LimitedDecoder<'_>> for LimitedNode {
    fn from_clvm(
        _decoder: &LimitedDecoder<'_>,
        node: LimitedNode,
    ) -> std::result::Result<Self, FromClvmError> {
        Ok(node)
    }
}
