//! Clear signing for ordinary wallets and vaults.
//!
//! For standard BLS wallets enable `wallet-clear-signing` and use `parse_wallet_transaction`. Only spends fixed by the requested
//! wallet signatures contribute to its committed totals. See `WalletTransaction` for previews and gaps.
//!
//! A vault's custody signs a delegated puzzle hash, which on its own says nothing about what the transaction does.
//! [`parse_vault_transaction`] takes the delegated spend, the vault's launcher id, and the untrusted [`Reveals`] of
//! the rest of the transaction, and returns a [`VaultTransaction`] describing the following effects and revealed paths.
//!
//! - The vault's own output ([`VaultOutput`]) and [`DropCoin`]s.
//! - The [`VerifiedSpend`]s that the vault authorizes with messages, and the coins they create ([`ParsedChild`]),
//!   including the payments of revealed Secure the Bag roots ([`SecureTheBagInfo`]) and, with the `chip-0052` feature,
//!   revealed partial offers (`TransferType::PartialOffer`).
//! - CAT [`Issuance`]s, asserted settlement payments ([`AssertedPayment`]), and future offers ([`LinkedOffer`]).
//! - The reserved fee, and an [`AssetFlow`] per asset that shows how much value is unaccounted for.
//! - The arbitrary messages that the vault signs, if its delegated spend is a vault message envelope.
//! - The [`VaultAuthorization`]s of controlled vaults, if the vault being signed for authorizes the spend of a vault
//!   that it controls, and the [`SigningVault`] that the message to sign should be calculated from.
//!
//! A required spend can have several possible paths. See [`parse_vault_transaction`] and [`VerifiedSpend`]
//! for the limits on treating the revealed children as guaranteed outputs.
//!
//! # Verification invariants
//!
//! A commitment is conditional on a valid transaction using the exact signing context. An effect is
//! bound only if it holds in every such transaction. A requirement to spend a coin says nothing about
//! its outputs unless its possible paths fix them. A required payment need not be funded by the signer.
//! Never derive a deadline from a spend that depends on that deadline, or let a preview justify a fee,
//! an announcement or the inclusion of another spend. Every vault authorization needs an explanation.
//!
//! The verified effects must survive reveal reordering and unrelated additions within the parsing
//! limits. Removing evidence can remove a claim or fail parsing, never establish a stronger claim.
//! A repeated reveal cannot change its coin's meaning. Each asset must balance, keeping unexplained
//! value separate from possible contributions by third parties. Work, space and arithmetic must be
//! bounded even for invalid inputs. The trusted keys, addresses, vault ownership and signing context
//! come from the caller. Labels, hints and bundle membership are never sources of authority.

mod children;
#[cfg(feature = "wallet-clear-signing")]
mod core;
mod delegated_spend;
mod facts;
mod inner_spend;
mod issuance;
mod limits;
mod linked_offer;
mod memos;
mod parsed_spend;
#[cfg(feature = "chip-0052")]
mod partial_offer;
mod requested_payments;
mod reveals;
mod revocable;
mod signing;
mod vault_message;
mod vault_spend;
mod vault_transaction;
#[cfg(feature = "wallet-clear-signing")]
mod wallet_transaction;

pub use children::*;
pub use delegated_spend::*;
pub use facts::*;
pub use inner_spend::*;
pub use issuance::*;
pub use limits::*;
pub use linked_offer::*;
pub use memos::*;
pub use parsed_spend::*;
pub use requested_payments::*;
pub use reveals::*;
pub use signing::*;
pub use vault_message::*;
pub use vault_spend::*;
pub use vault_transaction::*;
#[cfg(feature = "wallet-clear-signing")]
pub use wallet_transaction::*;

#[cfg(test)]
mod action_tests;
#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod controlled_vault_tests;
#[cfg(all(test, feature = "chip-0052"))]
mod partial_offer_tests;
#[cfg(test)]
mod revocable_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vault_spend_tests;
#[cfg(all(test, feature = "wallet-clear-signing"))]
mod wallet_tests;
