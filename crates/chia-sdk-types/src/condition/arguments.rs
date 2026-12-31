use clvm_traits::{ClvmDecoder, FromClvm, FromClvmError};

/// Every remaining argument of a condition, whatever the list ends in.
///
/// Consensus reads the arguments that a condition needs and ignores the rest, so `(67 mode message sender . 1)` is
/// enforced just like `(67 mode message sender)` in a block (though the mempool rejects it by default). But a [`Vec`]
/// can only be decoded from a list that ends in nil. The `conditions!` macro decodes a [`Vec`] of arguments with this
/// type so that parsing agrees with consensus.
///
/// The ending isn't kept, so serializing the condition again always ends the list in nil.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arguments<T>(pub T);

impl<D: ClvmDecoder, T: FromClvm<D>> FromClvm<D> for Arguments<Vec<T>> {
    fn from_clvm(decoder: &D, mut node: D::Node) -> Result<Self, FromClvmError> {
        let mut arguments = Vec::new();

        while let Ok((argument, rest)) = decoder.decode_pair(&node) {
            arguments.push(T::from_clvm(decoder, argument)?);
            node = rest;
        }

        Ok(Self(arguments))
    }
}
