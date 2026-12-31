use std::time::{SystemTime, UNIX_EPOCH};

use chia_consensus::consensus_constants::ConsensusConstants;
use chia_sdk_types::TESTNET11_CONSTANTS;

/// Options for creating a [`Simulator`](crate::Simulator).
///
/// # Example
///
/// ```
/// use chia_sdk_test::{Simulator, SimulatorConfig};
///
/// // Use a different seed and don't keep coin spends around.
/// let sim = Simulator::with_config(SimulatorConfig {
///     seed: 42,
///     save_spends: false,
///     ..Default::default()
/// });
/// assert_eq!(sim.height(), 0);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulatorConfig {
    /// The seed for the random number generator used for coin parent ids, key pairs, and header
    /// hashes. Defaults to `1337`.
    pub seed: u64,
    /// Block timestamps, starting at genesis. Defaults to 0 with a step of 1.
    pub timestamp_mode: TimestampMode,
    /// Whether to save the coin spends of each transaction, so they can be looked up with methods
    /// like [`Simulator::coin_spend`](crate::Simulator::coin_spend). Defaults to `true`.
    pub save_spends: bool,
    /// Whether to save hints from the memos of created coins, so coins can be found with
    /// [`Simulator::hinted_coins`](crate::Simulator::hinted_coins) and hint lookups. Defaults to
    /// `true`.
    pub save_hints: bool,
    /// The consensus constants that spend bundles are validated with, including the `AGG_SIG_*`
    /// additional data that [`Simulator::spend_coins`](crate::Simulator::spend_coins) signs
    /// with. Defaults to [`TESTNET11_CONSTANTS`]. Use
    /// [`default_constants`](chia_sdk_types::default_constants) to simulate another network.
    ///
    /// Puzzles run with the consensus rules of these constants just before hard fork 2 (see
    /// [`consensus_flags`](chia_sdk_types::consensus_flags)), which match mainnet until hard
    /// fork 2 activates, whatever the simulator's height. Set `hard_fork2_height` to `0` to
    /// simulate the rules from hard fork 2 instead, such as to use `keccak256` outside of the
    /// softfork guard:
    ///
    /// ```
    /// use chia_sdk_test::{Simulator, SimulatorConfig};
    /// use chia_sdk_types::TESTNET11_CONSTANTS;
    ///
    /// let mut constants = TESTNET11_CONSTANTS.clone();
    /// constants.hard_fork2_height = 0;
    ///
    /// let sim = Simulator::with_config(SimulatorConfig {
    ///     constants,
    ///     ..Default::default()
    /// });
    /// # let _ = sim;
    /// ```
    pub constants: ConsensusConstants,
}

impl Default for SimulatorConfig {
    fn default() -> Self {
        Self {
            seed: 1337,
            timestamp_mode: TimestampMode::default(),
            save_spends: true,
            save_hints: true,
            constants: TESTNET11_CONSTANTS.clone(),
        }
    }
}

/// How block timestamps should advance, as configured by [`SimulatorConfig::timestamp_mode`].
///
/// Manual time changes apply to the next block and subsequent increments start there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampMode {
    /// Time stays at this value until manually advanced.
    Fixed(u64),
    /// Timestamps start at a value and increase by a fixed amount each block. This is the default,
    /// with `start: 0` and `step: 1`.
    Increment {
        /// The timestamp of the first block, in seconds.
        start: u64,
        /// The number of seconds added for each block.
        step: u64,
    },
    /// Timestamps follow the system clock.
    RealTime,
}

impl Default for TimestampMode {
    fn default() -> Self {
        Self::Increment { start: 0, step: 1 }
    }
}

impl TimestampMode {
    pub(crate) fn genesis_timestamp(self) -> u64 {
        match self {
            Self::Fixed(timestamp) => timestamp,
            Self::Increment { start, .. } => start,
            Self::RealTime => now(),
        }
    }

    /// The timestamp a block created now would have, given the timestamp scheduled for it.
    pub(crate) fn pending_timestamp(self, scheduled: u64) -> u64 {
        match self {
            Self::Fixed(_) | Self::Increment { .. } => scheduled,
            Self::RealTime => now().max(scheduled),
        }
    }

    pub(crate) fn next_timestamp(self, previous: u64) -> u64 {
        match self {
            Self::Fixed(_) => previous,
            Self::Increment { step, .. } => previous.saturating_add(step),
            Self::RealTime => now().max(previous),
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
