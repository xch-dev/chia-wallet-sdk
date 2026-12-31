mod restore;

use chia_protocol::{BlockRecord, Bytes32, CoinSpend, MempoolRemoveReason, SpendBundle};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::{SimulatorError, StateDumpError};

use super::{FullNodeSimulator, SIMULATOR_GENESIS_CHALLENGE, SimBlock, SimCoinRecord};

const FORMAT: &str = "chia-wallet-sdk/full-node-simulator-state";
const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SimulatorStateDump {
    format: String,
    version: u32,
    rng: rand_chacha::ChaCha8Rng,
    height: u32,
    next_timestamp: u64,
    header_hashes: Vec<Bytes32>,
    blocks: Vec<DumpBlock>,
    coins: Vec<(Bytes32, SimCoinRecord)>,
    coin_spends: Vec<(Bytes32, CoinSpend)>,
    coin_hints: Vec<(Bytes32, Bytes32)>,
    farming_puzzle_hash: Bytes32,
    master_secret_key: [u8; 32],
    prefarm_puzzle_hash: Bytes32,
    node_id: Bytes32,
    /// Left out when it's the default, so dumps stay readable by older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    genesis_challenge: Option<Bytes32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpBlock {
    header_hash: Bytes32,
    record: BlockRecord,
    additions: Vec<Bytes32>,
    removals: Vec<Bytes32>,
    spends: Vec<CoinSpend>,
    transactions: Vec<SpendBundle>,
    previous_coin_records: Vec<(Bytes32, SimCoinRecord)>,
    added_hints: Vec<Bytes32>,
}

impl FullNodeSimulator {
    /// Serializes the chain to a JSON string that can be loaded with
    /// [`FullNodeSimulator::restore_state`].
    ///
    /// The dump includes the canonical blocks and their transactions, the coins they created, and
    /// the simulator's keys and random number generator state. It doesn't include the mempool,
    /// orphaned blocks, pending events, or coins added with [`FullNodeSimulator::insert_coin`]
    /// or [`FullNodeSimulator::new_coin`].
    ///
    /// # Errors
    ///
    /// Returns [`StateDumpError::UnsupportedManualCoinSpend`] if a block spends a coin that was
    /// added manually, since that spend couldn't be replayed. Returns another
    /// [`StateDumpError`] if the state can't be serialized.
    ///
    /// # Example
    ///
    /// ```
    /// use chia_sdk_test::FullNodeSimulator;
    ///
    /// let mut sim = FullNodeSimulator::new();
    /// sim.farm_block(2);
    /// let json = sim.dump_state()?;
    ///
    /// let mut restored = FullNodeSimulator::with_seed(0);
    /// restored.restore_state(&json)?;
    /// assert_eq!(restored.height(), sim.height());
    /// assert_eq!(restored.header_hash(), sim.header_hash());
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn dump_state(&self) -> Result<String, SimulatorError> {
        let canonical_coin_ids = self.canonical_coin_ids()?;
        let blocks = self
            .state
            .header_hashes
            .iter()
            .map(|header_hash| {
                let block = self
                    .state
                    .blocks
                    .get(header_hash)
                    .ok_or(StateDumpError::MissingCanonicalBlock(*header_hash))?;
                Ok(DumpBlock::from_block(*header_hash, block))
            })
            .collect::<Result<Vec<_>, SimulatorError>>()?;

        let coins = self
            .state
            .coins
            .iter()
            .filter(|(coin_id, _)| canonical_coin_ids.contains_key(*coin_id))
            .map(|(coin_id, record)| (*coin_id, *record))
            .collect();
        let coin_spends = self
            .state
            .coin_spends
            .iter()
            .filter(|(coin_id, _)| canonical_coin_ids.contains_key(*coin_id))
            .map(|(coin_id, spend)| (*coin_id, spend.clone()))
            .collect();
        let coin_hints = self
            .state
            .coin_hints
            .iter()
            .filter(|(coin_id, _)| canonical_coin_ids.contains_key(*coin_id))
            .map(|(coin_id, hint)| (*coin_id, *hint))
            .collect();

        let dump = SimulatorStateDump {
            format: FORMAT.to_string(),
            version: VERSION,
            rng: self.rng.clone(),
            height: self.state.height,
            next_timestamp: self.state.next_timestamp,
            header_hashes: self.state.header_hashes.clone(),
            blocks,
            coins,
            coin_spends,
            coin_hints,
            farming_puzzle_hash: self.farming_puzzle_hash,
            master_secret_key: self.master_secret_key.to_bytes(),
            prefarm_puzzle_hash: self.prefarm_puzzle_hash,
            node_id: self.node_id,
            genesis_challenge: (self.genesis_challenge != SIMULATOR_GENESIS_CHALLENGE)
                .then_some(self.genesis_challenge),
        };

        serde_json::to_string_pretty(&dump)
            .map_err(|error| StateDumpError::Serialize(error.to_string()).into())
    }

    /// Replaces this simulator with the state from a JSON string created by
    /// [`FullNodeSimulator::dump_state`].
    ///
    /// Every block is replayed and checked against the dumped coins, spends, and hints. The
    /// mempool and pending events are cleared. A `PeerSimulator` serving
    /// this simulator tells its peers that the mempool items were removed, with the reason
    /// `Conflict`, but doesn't send coin state updates for the new chain.
    ///
    /// # Errors
    ///
    /// Returns a [`StateDumpError`] if the JSON can't be parsed, has an unsupported format or
    /// version, or is inconsistent. In that case this simulator is unchanged.
    pub fn restore_state(&mut self, state_json: &str) -> Result<(), SimulatorError> {
        let dump: SimulatorStateDump = serde_json::from_str(state_json)
            .map_err(|error| StateDumpError::Deserialize(error.to_string()))?;
        let mut restored = FullNodeSimulator::try_from(dump)?;
        for (tx_id, item) in std::mem::take(&mut self.mempool) {
            self.record_mempool_removed(tx_id, &item, MempoolRemoveReason::Conflict);
        }
        restored.mempool_mode = self.mempool_mode;
        restored.peer_events = std::mem::take(&mut self.peer_events);
        *self = restored;
        Ok(())
    }

    fn canonical_coin_ids(&self) -> Result<IndexMap<Bytes32, ()>, SimulatorError> {
        let mut coin_ids = IndexMap::new();
        for header_hash in &self.state.header_hashes {
            let Some(block) = self.state.blocks.get(header_hash) else {
                return Err(StateDumpError::MissingCanonicalBlock(*header_hash).into());
            };
            let mut block_coin_ids = coin_ids.clone();
            for addition in &block.additions {
                block_coin_ids.insert(*addition, ());
            }
            for removal in &block.removals {
                if !block_coin_ids.contains_key(removal) {
                    return Err(StateDumpError::UnsupportedManualCoinSpend(*removal).into());
                }
            }
            coin_ids = block_coin_ids;
        }
        Ok(coin_ids)
    }
}

impl DumpBlock {
    fn from_block(header_hash: Bytes32, block: &SimBlock) -> Self {
        Self {
            header_hash,
            record: block.record.clone(),
            additions: block.additions.clone(),
            removals: block.removals.clone(),
            spends: block.spends.clone(),
            transactions: block.transactions.clone(),
            previous_coin_records: block
                .delta
                .coins
                .iter()
                .filter_map(|change| change.before.map(|record| (change.coin_id, record)))
                .collect(),
            added_hints: block
                .delta
                .hints
                .iter()
                .filter(|change| change.before.is_none() && change.after.is_some())
                .map(|change| change.coin_id)
                .collect(),
        }
    }
}
