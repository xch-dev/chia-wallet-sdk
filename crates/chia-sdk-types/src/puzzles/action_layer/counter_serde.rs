//! Serializes an integer of any size as a number if it fits in a [`u64`] or [`i64`], and otherwise as a
//! decimal string.
//!
//! Formats that aren't human-readable might not support reading either one, so they always use a string.

use std::fmt;

use num_bigint::BigInt;
use serde::{
    Deserialize, Deserializer, Serializer,
    de::{Error, Visitor},
};

pub fn serialize<S>(value: &BigInt, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if serializer.is_human_readable() {
        if let Ok(value) = u64::try_from(value) {
            return serializer.serialize_u64(value);
        }
        if let Ok(value) = i64::try_from(value) {
            return serializer.serialize_i64(value);
        }
    }

    serializer.collect_str(value)
}

pub fn deserialize<'de, D>(deserializer: D) -> Result<BigInt, D::Error>
where
    D: Deserializer<'de>,
{
    if deserializer.is_human_readable() {
        deserializer.deserialize_any(IntegerVisitor)
    } else {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

struct IntegerVisitor;

impl Visitor<'_> for IntegerVisitor {
    type Value = BigInt;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an integer or a decimal string")
    }

    fn visit_u64<E>(self, value: u64) -> Result<BigInt, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<BigInt, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<BigInt, E>
    where
        E: Error,
    {
        value.parse().map_err(E::custom)
    }
}

#[cfg(test)]
mod tests {
    use chia_protocol::Bytes32;
    use clvm_traits::{FromClvm, ToClvm};
    use clvm_utils::{ToTreeHash, tree_hash, tree_hash_atom};
    use clvmr::Allocator;
    use rstest::rstest;

    use crate::puzzles::RewardDistributorEntrySlotValue;

    use super::*;

    fn slot(counter: BigInt) -> RewardDistributorEntrySlotValue {
        RewardDistributorEntrySlotValue {
            counter,
            payout_puzzle_hash: Bytes32::new([1; 32]),
            initial_cumulative_payout: 2,
            shares: 3,
        }
    }

    #[rstest]
    #[case("0", "0", &[])]
    #[case("5", "5", &[5])]
    #[case("-1", "-1", &[0xff])]
    #[case("-128", "-128", &[0x80])]
    #[case("-129", "-129", &[0xff, 0x7f])]
    #[case("18446744073709551615", "18446744073709551615", &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])]
    #[case("18446744073709551616", "\"18446744073709551616\"", &[1, 0, 0, 0, 0, 0, 0, 0, 0])]
    #[case("-9223372036854775808", "-9223372036854775808", &[0x80, 0, 0, 0, 0, 0, 0, 0])]
    #[case("-9223372036854775809", "\"-9223372036854775809\"", &[0xff, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])]
    fn test_entry_counter_encoding(
        #[case] counter: BigInt,
        #[case] json: &str,
        #[case] atom: &[u8],
    ) -> anyhow::Result<()> {
        let slot = slot(counter);

        let value = serde_json::to_string(&slot)?;
        assert!(value.starts_with(&format!("{{\"counter\":{json},")));
        assert_eq!(
            serde_json::from_str::<RewardDistributorEntrySlotValue>(&value)?,
            slot
        );

        let mut allocator = Allocator::new();
        let ptr = slot.to_clvm(&mut allocator)?;
        assert_eq!(tree_hash(&allocator, ptr), slot.tree_hash());
        assert_eq!(slot.counter.tree_hash(), tree_hash_atom(atom));
        assert_eq!(
            RewardDistributorEntrySlotValue::from_clvm(&allocator, ptr)?,
            slot
        );

        Ok(())
    }

    /// Formats that aren't human-readable can't tell a number from a string when they're read.
    #[rstest]
    fn test_entry_counter_in_a_binary_format(
        #[values(0.into(), (-1).into(), u64::MAX.into(), BigInt::from(-1) << 200)] counter: BigInt,
    ) -> anyhow::Result<()> {
        let config = bincode::config::standard();
        let slot = slot(counter);
        let bytes = bincode::serde::encode_to_vec(&slot, config)?;
        let (decoded, length) = bincode::serde::decode_from_slice::<
            RewardDistributorEntrySlotValue,
            _,
        >(&bytes, config)?;
        assert_eq!(decoded, slot);
        assert_eq!(length, bytes.len());

        Ok(())
    }

    /// Any size is supported, and doesn't lose any digits.
    #[rstest]
    fn test_large_entry_counter(#[values(1, -1)] sign: i8, #[values(127, 128, 2000)] bits: usize) {
        for offset in [-1, 0, 1] {
            let slot = slot((BigInt::from(sign) << bits) + offset);

            let json = serde_json::to_string(&slot).expect("it can be serialized");
            assert_eq!(
                serde_json::from_str::<RewardDistributorEntrySlotValue>(&json)
                    .expect("it can be deserialized"),
                slot
            );

            let mut allocator = Allocator::new();
            let ptr = slot.to_clvm(&mut allocator).expect("it can be allocated");
            assert_eq!(tree_hash(&allocator, ptr), slot.tree_hash());
            assert_eq!(
                RewardDistributorEntrySlotValue::from_clvm(&allocator, ptr)
                    .expect("it can be parsed"),
                slot
            );
        }
    }

    #[test]
    fn test_invalid_entry_counter() {
        for counter in ["1.5", "\"\"", "\"abc\"", "null", "true"] {
            let mut value = serde_json::to_value(slot(0.into())).expect("it can be serialized");
            value["counter"] = serde_json::from_str(counter).expect("it's valid JSON");
            assert!(serde_json::from_value::<RewardDistributorEntrySlotValue>(value).is_err());
        }
    }
}
