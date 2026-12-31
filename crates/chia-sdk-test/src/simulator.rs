use chia_bls::SecretKey;
use chia_consensus::consensus_constants::ConsensusConstants;
use chia_consensus::validation_error::ErrorCode;
use chia_protocol::{Bytes32, Coin, CoinSpend, CoinState, Program, SpendBundle};
use chia_sdk_signer::AggSigConstants;
use chia_sdk_types::consensus_flags;
use indexmap::{IndexMap, IndexSet, indexset};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::HashMap;

use crate::{
    BlsPair, BlsPairWithCoin, SimulatorError, sign_transaction_with_constants,
    spend_bundle_validation::{
        ValidationClock, ValidationSettings, coin_record, ephemeral_coin_record,
        validate_conditions, validate_time_locks,
    },
};

mod config;
mod data;

pub use config::*;

use data::SimulatorData;

/// An in-memory blockchain for testing spends quickly and deterministically.
///
/// The simulator tracks coin states, hints, and (optionally) coin spends. Coins can be created
/// directly with [`Simulator::new_coin`] or [`Simulator::bls`], without a parent spend. Each call
/// to [`Simulator::new_transaction`] (or [`Simulator::spend_coins`]) validates a spend bundle
/// with the [`SimulatorConfig::constants`] (testnet11 by default), including the CLVM cost,
/// aggregate signature, and timelock conditions. If it is valid, the result is added to a new
/// block immediately. There is no mempool.
///
/// By default the chain starts at height 0 with a timestamp of 0. Each new block increments the height by
/// one and the next timestamp by one second. You can move time forward with
/// [`Simulator::pass_time`] and [`Simulator::set_next_timestamp`], and create an empty block with
/// [`Simulator::create_block`].
///
/// For a simulator with a mempool, farming, and reorgs, see
/// [`FullNodeSimulator`](crate::FullNodeSimulator).
///
/// # Example
///
/// ```
/// use chia_protocol::CoinSpend;
/// use chia_sdk_test::{Simulator, to_program, to_puzzle};
/// use chia_sdk_types::conditions::{AssertSecondsRelative, CreateCoin, Memos};
/// use clvmr::NodePtr;
///
/// let mut sim = Simulator::new();
///
/// // The puzzle `1` returns its solution as its conditions.
/// let (puzzle_hash, puzzle_reveal) = to_puzzle(1)?;
/// let coin = sim.new_coin(puzzle_hash, 1_000);
///
/// // This spend can't be confirmed until 60 seconds after the coin was created.
/// let solution = to_program((
///     AssertSecondsRelative::new(60),
///     (CreateCoin::<NodePtr>::new(puzzle_hash, 1_000, Memos::None), ()),
/// ))?;
/// let coin_spend = CoinSpend::new(coin, puzzle_reveal, solution);
///
/// assert!(sim.spend_coins(vec![coin_spend.clone()], &[]).is_err());
///
/// sim.set_next_timestamp(60)?;
/// sim.create_block();
/// let updates = sim.spend_coins(vec![coin_spend], &[])?;
///
/// // The updates include the spent coin and the newly created coin.
/// assert_eq!(updates.len(), 2);
/// assert_eq!(sim.coin_state(coin.coin_id()).unwrap().spent_height, Some(2));
/// assert_eq!(sim.children(coin.coin_id()).len(), 1);
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulator {
    config: SimulatorConfig,
    data: SimulatorData,
}

impl Default for Simulator {
    fn default() -> Self {
        Self::new()
    }
}

impl Simulator {
    /// Creates a simulator with the default [`SimulatorConfig`].
    pub fn new() -> Self {
        Self::with_config(SimulatorConfig::default())
    }

    /// Creates a simulator with the given [`SimulatorConfig`].
    ///
    /// The [`SimulatorConfig::seed`] seeds the random number generator used for new coin parent
    /// ids, key pairs from [`Simulator::bls`], and header hashes.
    pub fn with_config(config: SimulatorConfig) -> Self {
        Self {
            data: SimulatorData::new(
                ChaCha8Rng::seed_from_u64(config.seed),
                config.timestamp_mode,
            ),
            config,
        }
    }

    /// Serializes the simulator's chain state with `bincode`.
    ///
    /// The [`SimulatorConfig`] is not included. Pass it to
    /// [`Simulator::deserialize_with_config`] when restoring if it isn't the default.
    ///
    /// # Errors
    ///
    /// Returns an error if `bincode` fails to encode the state.
    ///
    /// # Example
    ///
    /// ```
    /// use chia_protocol::Bytes32;
    /// use chia_sdk_test::Simulator;
    ///
    /// let mut sim = Simulator::new();
    /// let coin = sim.new_coin(Bytes32::default(), 1);
    ///
    /// let bytes = sim.serialize()?;
    /// let restored = Simulator::deserialize(&bytes)?;
    /// assert_eq!(restored, sim);
    /// assert!(restored.coin_state(coin.coin_id()).is_some());
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    #[cfg(feature = "serde")]
    pub fn serialize(&self) -> Result<Vec<u8>, bincode::error::EncodeError> {
        bincode::serde::encode_to_vec(&self.data, bincode::config::standard())
    }

    /// Restores a simulator from bytes created by [`Simulator::serialize`], using the given
    /// [`SimulatorConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error for invalid bytes or legacy snapshots with timestamps indexed one block early.
    #[cfg(feature = "serde")]
    pub fn deserialize_with_config(
        data: &[u8],
        config: SimulatorConfig,
    ) -> Result<Self, bincode::error::DecodeError> {
        let data: SimulatorData =
            bincode::serde::decode_from_slice(data, bincode::config::standard())?.0;
        // Old snapshots recorded block N at N-1 and mixed inserted coins with transaction
        // outputs at the same height. Their birth times cannot be reconstructed reliably.
        if data.block_timestamps.len() != data.header_hashes.len()
            || data.height as usize != data.header_hashes.len().saturating_sub(1)
            || !data.block_timestamps.keys().copied().eq(0..=data.height)
            || data.next_timestamp < data.block_timestamps[&data.height]
        {
            return Err(bincode::error::DecodeError::Other(
                "missing or inconsistent simulator block timestamps (legacy snapshots are unsupported)",
            ));
        }
        Ok(Self { config, data })
    }

    /// Restores a simulator from bytes created by [`Simulator::serialize`], using the default
    /// [`SimulatorConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error for invalid bytes or legacy snapshots with timestamps indexed one block early.
    #[cfg(feature = "serde")]
    pub fn deserialize(data: &[u8]) -> Result<Self, bincode::error::DecodeError> {
        Self::deserialize_with_config(data, SimulatorConfig::default())
    }

    /// Returns the consensus constants that spend bundles are validated with. See
    /// [`SimulatorConfig::constants`].
    pub fn constants(&self) -> &ConsensusConstants {
        &self.config.constants
    }

    /// Returns the `AGG_SIG_*` additional data of the [`Simulator::constants`], which BLS
    /// signatures for this simulator must be made with.
    pub fn agg_sig_constants(&self) -> AggSigConstants {
        AggSigConstants::from(&self.config.constants)
    }

    /// Returns the current height, which is the number of blocks created so far.
    ///
    /// Transactions are included at the following height.
    pub fn height(&self) -> u32 {
        self.data.height
    }

    /// Returns the peak timestamp used to validate absolute and relative time conditions.
    pub fn timestamp(&self) -> u64 {
        self.data.block_timestamps[&self.height()]
    }

    /// Returns the timestamp that the next block will have, in seconds.
    ///
    /// Create a block to make this time effective for subsequent spends.
    pub fn next_timestamp(&self) -> u64 {
        self.config
            .timestamp_mode
            .pending_timestamp(self.data.next_timestamp)
    }

    /// Returns the header hash of the most recent block.
    ///
    /// Before any block is created, this is the all-zero genesis hash. Header hashes of later
    /// blocks are random.
    pub fn header_hash(&self) -> Bytes32 {
        self.data.header_hashes.last().copied().unwrap()
    }

    /// Returns the header hash at the given height, or [`None`] if the height is above the
    /// current [`Simulator::height`].
    ///
    /// Height 0 is the all-zero genesis hash, and height `n` is the hash of the `n`th block.
    pub fn header_hash_of(&self, height: u32) -> Option<Bytes32> {
        self.data.header_hashes.get(height as usize).copied()
    }

    /// Adds an unspent coin to the coin set, created at the current height.
    ///
    /// The coin doesn't need a parent spend. If a coin with the same id already exists, it is
    /// replaced with an unspent coin state.
    pub fn insert_coin(&mut self, coin: Coin) {
        let coin_state = CoinState::new(coin, None, Some(self.data.height));
        self.data.coin_states.insert(coin.coin_id(), coin_state);
    }

    /// Creates an unspent coin with a random parent coin id and adds it to the coin set.
    ///
    /// See [`Simulator::insert_coin`].
    pub fn new_coin(&mut self, puzzle_hash: Bytes32, amount: u64) -> Coin {
        let mut parent_coin_info = [0; 32];
        self.data.rng.fill(&mut parent_coin_info);
        let coin = Coin::new(parent_coin_info.into(), puzzle_hash, amount);
        self.insert_coin(coin);
        coin
    }

    /// Creates a random [`BlsPair`] and a coin of `amount` mojos locked to its standard puzzle
    /// hash.
    ///
    /// # Example
    ///
    /// ```
    /// use chia_sdk_test::Simulator;
    ///
    /// let mut sim = Simulator::new();
    /// let alice = sim.bls(1_000);
    ///
    /// assert_eq!(alice.coin.puzzle_hash, alice.puzzle_hash);
    /// assert_eq!(sim.unspent_coins(alice.puzzle_hash, false), vec![alice.coin]);
    /// ```
    pub fn bls(&mut self, amount: u64) -> BlsPairWithCoin {
        let pair = BlsPair::new(self.data.rng.random());
        let coin = self.new_coin(pair.puzzle_hash, amount);
        BlsPairWithCoin::new(pair, coin)
    }

    /// Sets the timestamp of the next block, in seconds.
    ///
    /// # Errors
    ///
    /// Returns [`SimulatorError::Validation`] with [`ErrorCode::TimestampTooFarInPast`] if `time`
    /// is earlier than the timestamp of the most recent block.
    pub fn set_next_timestamp(&mut self, time: u64) -> Result<(), SimulatorError> {
        if time < self.timestamp() {
            return Err(SimulatorError::Validation(ErrorCode::TimestampTooFarInPast));
        }
        self.data.next_timestamp = time;

        Ok(())
    }

    /// Moves the timestamp of the next block forward by `time` seconds, saturating at [`u64::MAX`].
    pub fn pass_time(&mut self, time: u64) {
        self.data.next_timestamp = self.next_timestamp().saturating_add(time);
    }

    /// Hints the coin with id `coin_id` with `hint`, as if it had been created with that memo.
    ///
    /// This is done even if [`SimulatorConfig::save_hints`] is `false`.
    /// Lookups ignore hinted coins until they exist in the coin set.
    pub fn hint_coin(&mut self, coin_id: Bytes32, hint: Bytes32) {
        self.data
            .hinted_coins
            .entry(hint)
            .or_default()
            .insert(coin_id);
    }

    /// Returns the current state of a coin, or [`None`] if the coin doesn't exist.
    pub fn coin_state(&self, coin_id: Bytes32) -> Option<CoinState> {
        self.data.coin_states.get(&coin_id).copied()
    }

    /// Returns the states of all coins whose parent coin id is `coin_id`.
    pub fn children(&self, coin_id: Bytes32) -> Vec<CoinState> {
        self.data
            .coin_states
            .values()
            .filter(move |cs| cs.coin.parent_coin_info == coin_id)
            .copied()
            .collect()
    }

    /// Returns the hints of the coin with id `coin_id`.
    #[cfg(feature = "peer-simulator")]
    pub(crate) fn hints_of(&self, coin_id: Bytes32) -> Vec<Bytes32> {
        self.data
            .hinted_coins
            .iter()
            .filter(|(_, coin_ids)| coin_ids.contains(&coin_id))
            .map(|(hint, _)| *hint)
            .collect()
    }

    /// Returns the ids of all coins that have been hinted with `hint`.
    pub fn hinted_coins(&self, hint: Bytes32) -> Vec<Bytes32> {
        self.data
            .hinted_coins
            .get(&hint)
            .into_iter()
            .flatten()
            .copied()
            .collect()
    }

    /// Returns the puzzle reveal used to spend a coin, or [`None`] if it wasn't saved.
    ///
    /// Spends are only saved if [`SimulatorConfig::save_spends`] is `true`.
    pub fn puzzle_reveal(&self, coin_id: Bytes32) -> Option<Program> {
        self.data
            .coin_spends
            .get(&coin_id)
            .map(|spend| spend.puzzle_reveal.clone())
    }

    /// Returns the solution used to spend a coin, or [`None`] if it wasn't saved.
    ///
    /// Spends are only saved if [`SimulatorConfig::save_spends`] is `true`.
    pub fn solution(&self, coin_id: Bytes32) -> Option<Program> {
        self.data
            .coin_spends
            .get(&coin_id)
            .map(|spend| spend.solution.clone())
    }

    /// Returns the puzzle reveal and solution used to spend a coin, or [`None`] if they weren't
    /// saved.
    ///
    /// Spends are only saved if [`SimulatorConfig::save_spends`] is `true`.
    pub fn puzzle_and_solution(&self, coin_id: Bytes32) -> Option<(Program, Program)> {
        self.data
            .coin_spends
            .get(&coin_id)
            .map(|spend| (spend.puzzle_reveal.clone(), spend.solution.clone()))
    }

    /// Returns the [`CoinSpend`] used to spend a coin, or [`None`] if it wasn't saved.
    ///
    /// Spends are only saved if [`SimulatorConfig::save_spends`] is `true`.
    pub fn coin_spend(&self, coin_id: Bytes32) -> Option<CoinSpend> {
        self.data.coin_spends.get(&coin_id).cloned()
    }

    /// Signs the coin spends with the given secret keys, then processes them as a spend bundle
    /// with [`Simulator::new_transaction`].
    ///
    /// Signatures are created with [`sign_transaction_with_constants`] and the
    /// [`Simulator::agg_sig_constants`], so only BLS signatures are supported.
    /// Pass an empty slice if no signatures are required.
    ///
    /// # Errors
    ///
    /// Returns [`SimulatorError::MissingKey`] if a required BLS signature uses a public key that
    /// doesn't match any of `secret_keys`, [`SimulatorError::Signer`] if the required signatures
    /// can't be calculated, or any error from [`Simulator::new_transaction`].
    pub fn spend_coins(
        &mut self,
        coin_spends: Vec<CoinSpend>,
        secret_keys: &[SecretKey],
    ) -> Result<IndexMap<Bytes32, CoinState>, SimulatorError> {
        let signature =
            sign_transaction_with_constants(&coin_spends, secret_keys, &self.agg_sig_constants())?;
        self.new_transaction(SpendBundle::new(coin_spends, signature))
    }

    /// Validates a spend bundle and, if it's valid, adds its result to a new block.
    ///
    /// The bundle is validated with [`SimulatorConfig::constants`] against the current height and
    /// [`Simulator::timestamp`]. This checks the CLVM, cost, aggregate signature, puzzle
    /// hashes, and timelock conditions. Every spent coin must exist and be unspent, unless it is
    /// created in the same bundle. `RESERVE_FEE` conditions are not checked.
    ///
    /// Returns the new state of every coin created or spent by the bundle, keyed by coin id.
    /// Created coins are hinted if [`SimulatorConfig::save_hints`] is `true`, and the coin spends
    /// are saved if [`SimulatorConfig::save_spends`] is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`SimulatorError::Validation`] with the consensus [`ErrorCode`] if the bundle is
    /// invalid. In that case the simulator is not changed.
    pub fn new_transaction(
        &mut self,
        spend_bundle: SpendBundle,
    ) -> Result<IndexMap<Bytes32, CoinState>, SimulatorError> {
        let clock = ValidationClock {
            height: self.data.height,
            timestamp: self.timestamp(),
        };
        let validation = validate_conditions(
            &spend_bundle,
            ValidationSettings {
                constants: &self.config.constants,
                max_cost: self.config.constants.max_block_cost_clvm / 2,
                flags: consensus_flags(&self.config.constants, None),
            },
        )
        .map_err(SimulatorError::Validation)?;
        let conds = validation.conditions;

        let mut removed_coins = IndexMap::new();
        let mut added_coins = IndexMap::new();
        let mut added_hints = IndexMap::new();
        let mut coin_spends = IndexMap::new();

        for coin_spend in spend_bundle.coin_spends {
            coin_spends.insert(coin_spend.coin.coin_id(), coin_spend);
        }

        // Calculate additions and removals.
        for (spend, parsed) in conds.spends.iter().zip(validation.additions) {
            debug_assert_eq!(parsed.coin_id, spend.coin_id);
            for addition in parsed.additions {
                let coin = addition.coin;
                added_coins.insert(
                    coin.coin_id(),
                    CoinState::new(coin, None, Some(self.data.height + 1)),
                );

                let Some(hint) = addition.hint else {
                    continue;
                };

                added_hints
                    .entry(hint)
                    .or_insert_with(IndexSet::new)
                    .insert(coin.coin_id());
            }
        }
        let mut removal_records = HashMap::new();

        for spend in &conds.spends {
            let (coin_state, record) =
                if let Some(coin_state) = self.data.coin_states.get(&spend.coin_id) {
                    if coin_state.spent_height.is_some() {
                        return Err(SimulatorError::Validation(ErrorCode::DoubleSpend));
                    }
                    let created_height = coin_state
                        .created_height
                        .ok_or(SimulatorError::Validation(ErrorCode::UnknownUnspent))?;
                    let record = coin_record(
                        coin_state.coin,
                        created_height,
                        false,
                        *self
                            .data
                            .block_timestamps
                            .get(&created_height)
                            .ok_or(SimulatorError::Validation(ErrorCode::UnknownUnspent))?,
                    );
                    (*coin_state, record)
                } else if let Some(coin_state) = added_coins.get(&spend.coin_id) {
                    (*coin_state, ephemeral_coin_record(coin_state.coin, clock))
                } else {
                    return Err(SimulatorError::Validation(ErrorCode::UnknownUnspent));
                };

            removal_records.insert(spend.coin_id, record);
            removed_coins.insert(
                spend.coin_id,
                CoinState {
                    spent_height: Some(self.data.height + 1),
                    ..coin_state
                },
            );
        }

        validate_time_locks(&conds, &removal_records, clock).map_err(SimulatorError::Validation)?;

        // Update the coin data.
        let mut updates = added_coins;
        updates.extend(removed_coins);

        self.create_block();

        self.data.coin_states.extend(updates.clone());

        if self.config.save_hints {
            for (hint, coins) in added_hints {
                self.data
                    .hinted_coins
                    .entry(hint)
                    .or_default()
                    .extend(coins);
            }
        }

        if self.config.save_spends {
            self.data.coin_spends.extend(coin_spends);
        }

        Ok(updates)
    }

    /// Returns the states of the given coins. Coins that don't exist are skipped.
    pub fn lookup_coin_ids(&self, coin_ids: &IndexSet<Bytes32>) -> Vec<CoinState> {
        coin_ids
            .iter()
            .filter_map(|coin_id| self.data.coin_states.get(coin_id).copied())
            .collect()
    }

    /// Returns the states of all coins (spent and unspent) with one of the given puzzle hashes.
    ///
    /// If `include_hints` is `true`, coins hinted with one of the puzzle hashes are included too.
    pub fn lookup_puzzle_hashes(
        &self,
        puzzle_hashes: IndexSet<Bytes32>,
        include_hints: bool,
    ) -> Vec<CoinState> {
        let mut coin_states = IndexMap::new();

        for (coin_id, coin_state) in &self.data.coin_states {
            if puzzle_hashes.contains(&coin_state.coin.puzzle_hash) {
                coin_states.insert(*coin_id, self.data.coin_states[coin_id]);
            }
        }

        if include_hints {
            for puzzle_hash in puzzle_hashes {
                if let Some(hinted_coins) = self.data.hinted_coins.get(&puzzle_hash) {
                    for coin_id in hinted_coins {
                        if let Some(state) = self.data.coin_states.get(coin_id) {
                            coin_states.insert(*coin_id, *state);
                        }
                    }
                }
            }
        }

        coin_states.into_values().collect()
    }

    /// Returns all unspent coins with the given puzzle hash.
    ///
    /// If `include_hints` is `true`, unspent coins hinted with the puzzle hash are included too.
    pub fn unspent_coins(&self, puzzle_hash: Bytes32, include_hints: bool) -> Vec<Coin> {
        self.lookup_puzzle_hashes(indexset![puzzle_hash], include_hints)
            .iter()
            .filter(|cs| cs.spent_height.is_none())
            .map(|cs| cs.coin)
            .collect()
    }

    /// Creates an empty block at the next height and [`Simulator::next_timestamp`].
    ///
    /// The following timestamp is scheduled according to [`TimestampMode`].
    pub fn create_block(&mut self) {
        let mut header_hash = [0; 32];
        self.data.rng.fill(&mut header_hash);
        self.data.header_hashes.push(header_hash.into());
        let timestamp = self.next_timestamp();
        self.data.height += 1;
        self.data
            .block_timestamps
            .insert(self.data.height, timestamp);
        self.data.next_timestamp = self.config.timestamp_mode.next_timestamp(timestamp);
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use chia_bls::Signature;
    use chia_protocol::Bytes;
    use chia_sdk_types::{TESTNET11_CONSTANTS, conditions::AggSigMe, default_constants};
    use hex_literal::hex;

    use crate::{sign_transaction, to_program, to_puzzle};

    use super::*;

    #[cfg(feature = "serde")]
    #[test]
    fn reject_legacy_timestamp_index() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        sim.set_next_timestamp(50)?;
        sim.create_block();
        assert_eq!(Simulator::deserialize(&sim.serialize()?)?.timestamp(), 50);
        sim.data.block_timestamps = IndexMap::from([(0, 50)]);
        assert!(Simulator::deserialize(&sim.serialize()?).is_err());
        Ok(())
    }

    #[test]
    fn advancing_time_saturates() {
        let mut sim = Simulator::new();
        sim.pass_time(u64::MAX);
        sim.pass_time(1);
        sim.create_block();
        assert_eq!(sim.timestamp(), u64::MAX);
        assert_eq!(sim.next_timestamp(), u64::MAX);
    }

    #[test]
    fn hint_lookup_skips_missing_coins() {
        let mut sim = Simulator::new();
        let hint = Bytes32::new([1; 32]);
        sim.hint_coin(Bytes32::default(), hint);
        let coin = sim.new_coin(Bytes32::default(), 1);
        sim.hint_coin(coin.coin_id(), hint);
        assert_eq!(sim.unspent_coins(hint, true), vec![coin]);
    }

    #[test]
    fn test_custom_network_constants() -> anyhow::Result<()> {
        let genesis_challenge = Bytes32::new([42; 32]);

        let mut sim = Simulator::with_config(SimulatorConfig {
            constants: default_constants(genesis_challenge, genesis_challenge),
            ..Default::default()
        });

        assert_eq!(sim.constants().genesis_challenge, genesis_challenge);
        assert_eq!(sim.agg_sig_constants().me(), genesis_challenge);

        let alice = sim.bls(0);
        let (puzzle_hash, puzzle_reveal) = to_puzzle(1)?;
        let coin = sim.new_coin(puzzle_hash, 1);
        let solution = to_program([AggSigMe::new(alice.pk, Bytes::from(b"hello".to_vec()))])?;
        let coin_spends = vec![CoinSpend::new(coin, puzzle_reveal, solution)];

        // A signature made for testnet11 isn't valid on another network.
        let signature = sign_transaction(&coin_spends, slice::from_ref(&alice.sk))?;
        assert!(matches!(
            sim.new_transaction(SpendBundle::new(coin_spends.clone(), signature)),
            Err(SimulatorError::Validation(ErrorCode::BadAggregateSignature))
        ));

        // The simulator signs with its own network's additional data.
        sim.spend_coins(coin_spends, &[alice.sk])?;
        assert_eq!(
            sim.coin_state(coin.coin_id()).unwrap().spent_height,
            Some(1)
        );

        Ok(())
    }

    /// The simulator runs puzzles with mainnet's rules from before hard fork 2 by default, so
    /// `keccak256` can only be used inside the softfork guard, unless hard fork 2 is turned on.
    #[test]
    fn test_hard_fork2_rules() -> anyhow::Result<()> {
        // (a (i (= (keccak256 (q . "foobar")) (q . hash)) (q . ()) (q x)) ())
        let puzzle_reveal = Program::from(hex!(
            "ff02ffff03ffff09ffff3effff0186666f6f62617280ffff01a038d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e80ffff0180ffff01ff088080ff8080"
        ).to_vec());
        let puzzle_hash = clvm_utils::tree_hash_from_bytes(puzzle_reveal.as_ref())?.into();

        let spend = |coin: Coin| {
            let coin_spend = CoinSpend::new(coin, puzzle_reveal.clone(), Program::default());
            SpendBundle::new(vec![coin_spend], Signature::default())
        };

        let mut sim = Simulator::new();
        let coin = sim.new_coin(puzzle_hash, 1);
        assert!(matches!(
            sim.new_transaction(spend(coin)),
            Err(SimulatorError::Validation(_))
        ));

        let mut constants = TESTNET11_CONSTANTS.clone();
        constants.hard_fork2_height = 0;
        let mut sim = Simulator::with_config(SimulatorConfig {
            constants,
            ..Default::default()
        });
        let coin = sim.new_coin(puzzle_hash, 1);
        sim.new_transaction(spend(coin))?;
        assert_eq!(
            sim.coin_state(coin.coin_id()).unwrap().spent_height,
            Some(1)
        );

        Ok(())
    }

    #[test]
    fn test_max_cost_comes_from_constants() -> anyhow::Result<()> {
        let mut constants = TESTNET11_CONSTANTS.clone();
        constants.max_block_cost_clvm = 1_000;

        let (puzzle_hash, puzzle_reveal) = to_puzzle(1)?;
        let solution = to_program(())?;

        // The spend fits in half of a testnet11 block.
        let mut sim = Simulator::new();
        let coin = sim.new_coin(puzzle_hash, 1);
        sim.spend_coins(
            vec![CoinSpend::new(
                coin,
                puzzle_reveal.clone(),
                solution.clone(),
            )],
            &[],
        )?;

        // But not in half of a block with a maximum cost of 1,000.
        let mut sim = Simulator::with_config(SimulatorConfig {
            constants,
            ..Default::default()
        });
        let coin = sim.new_coin(puzzle_hash, 1);
        assert!(matches!(
            sim.spend_coins(vec![CoinSpend::new(coin, puzzle_reveal, solution)], &[]),
            Err(SimulatorError::Validation(ErrorCode::CostExceeded))
        ));

        Ok(())
    }
}
