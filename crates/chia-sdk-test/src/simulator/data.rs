use chia_protocol::{Bytes32, CoinSpend, CoinState};
use indexmap::{IndexMap, IndexSet};
use rand_chacha::ChaCha8Rng;

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SimulatorData {
    pub(crate) rng: ChaCha8Rng,
    pub(crate) height: u32,
    pub(crate) next_timestamp: u64,
    pub(crate) header_hashes: Vec<Bytes32>,
    pub(crate) coin_states: IndexMap<Bytes32, CoinState>,
    pub(crate) coin_spends: IndexMap<Bytes32, CoinSpend>,
    pub(crate) block_timestamps: IndexMap<u32, u64>,
    pub(crate) hinted_coins: IndexMap<Bytes32, IndexSet<Bytes32>>,
}

impl SimulatorData {
    pub(crate) fn new(rng: ChaCha8Rng, mode: super::TimestampMode) -> Self {
        let genesis = mode.genesis_timestamp();
        Self {
            rng,
            height: 0,
            next_timestamp: mode.next_timestamp(genesis),
            header_hashes: vec![Bytes32::default()],
            coin_states: IndexMap::new(),
            coin_spends: IndexMap::new(),
            block_timestamps: IndexMap::from([(0, genesis)]),
            hinted_coins: IndexMap::new(),
        }
    }
}
