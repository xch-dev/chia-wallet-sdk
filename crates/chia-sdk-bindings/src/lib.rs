#![allow(clippy::needless_pass_by_value)]
#![allow(missing_debug_implementations)]
#![allow(missing_copy_implementations)]
#![allow(clippy::inherent_to_string)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::unnecessary_wraps)]
#![allow(clippy::return_self_not_must_use)]

mod action_layer;
mod action_system;
mod address;
mod auction;
mod bls;
mod clear_signing;
mod clvm;
mod clvm_types;
mod coin;
mod compact_representation;
mod conditions;
mod consensus_constants;
mod constants;
mod convert;
mod eip712;
mod full_node_simulator;
mod fusion;
mod key_pairs;
mod merkle_tree;
mod mips;
mod mnemonic;
mod offer;
mod parse_limit;
mod partial_offer;
mod plot_nft;
mod program;
mod puzzle;
mod rpc;
mod secp;
mod secure_the_bag;
mod signer;
mod simulator;
mod splitter;
mod utils;

pub use action_layer::*;
pub use action_system::*;
pub use address::*;
pub use auction::*;
pub use bls::*;
pub use clear_signing::*;
pub use clvm::*;
pub use clvm_types::*;
pub use coin::*;
pub use compact_representation::*;
pub use conditions::*;
pub use consensus_constants::*;
pub use constants::*;
pub use eip712::*;
pub use full_node_simulator::*;
pub use fusion::*;
pub use key_pairs::*;
pub use merkle_tree::*;
pub use mips::*;
pub use mnemonic::*;
pub use offer::*;
pub use partial_offer::*;
pub use plot_nft::*;
pub use program::*;
pub use puzzle::*;
pub use rpc::*;
pub use secp::*;
pub use secure_the_bag::*;
pub use signer::*;
pub use simulator::*;
pub use splitter::*;
pub use utils::*;

#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
mod daemon;
#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
mod peer;

#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
pub use daemon::*;
#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
pub use peer::*;

#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
mod peer_simulator;

#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
pub use peer_simulator::*;

pub use chia_bls::{PublicKey, SecretKey, Signature};
pub use chia_protocol::{
    BlockRecord, Bytes, Bytes32, ChallengeChainSubSlot, Coin, CoinSpend, CoinState,
    EndOfSubSlotBundle, Foliage, FoliageBlockData, FoliageTransactionBlock, FullBlock,
    InfusedChallengeChainSubSlot, PoolTarget, Program as SerializedProgram, ProofOfSpace,
    RewardChainBlock, RewardChainSubSlot, SpendBundle, SubEpochSummary, SubSlotProofs,
    TransactionsInfo, VDFInfo, VDFProof,
};
pub use chia_puzzle_types::{LineageProof, nft::NftMetadata};
pub use chia_sdk_coinset::{
    AdditionsAndRemovalsResponse, BlockchainState, BlockchainStateResponse, CoinRecord,
    GetBlockRecordByHeightResponse, GetBlockRecordResponse, GetBlockRecordsResponse,
    GetBlockResponse, GetBlockSpendsResponse, GetBlocksResponse, GetCoinRecordResponse,
    GetCoinRecordsResponse, GetFeeEstimateResponse, GetMempoolItemResponse,
    GetMempoolItemsResponse, GetNetworkInfoResponse, GetPuzzleAndSolutionResponse, MempoolItem,
    MempoolMinFees, PushTxResponse, SyncState,
};
pub use chia_sdk_driver::{
    AuctionBidVerifier, AuctionInfo, AuctionLaunch, AuctionReserve, AuctionSettings, BagAsset,
    BagChild, BagCoin, BagFormat, BagNode, BagPayment, Bulletin, BulletinMessage, Cat,
    CatAssetInfo, CatInfo, CatalogDelegatedStateActionLog, CatalogRefundActionLog,
    CatalogRegisterActionLog, CatalogRegistryConstants, CatalogRegistryState,
    CatalogUnparsedActionLog, Clawback, ClawbackPath, ClawbackV2, ClearSigningLimits,
    ClearSigningOptions, ControlledVaultRecovery, DatastoreMetadata, DelegatedPuzzle, Delta,
    DidNftMint, DropCoin, FusionDirection, MedievalVaultHint, MedievalVaultInfo, MetadataUpdate,
    OptionAssetInfo, OptionBacking, OptionInfo, OptionMetadata, OptionType, OptionUnderlying,
    P2ConditionsOrSingleton, P2ConditionsOrSingletonVersion, P2ParentCoin, PartialOfferAsset,
    PlotNftInfo, PoolSingletonState, PoolState, RewardDistributorAddEntryActionLog,
    RewardDistributorAddIncentivesActionLog, RewardDistributorCommitIncentivesActionLog,
    RewardDistributorConstants, RewardDistributorInitiatePayoutActionLog,
    RewardDistributorNewEpochActionLog, RewardDistributorNftStakeEntry,
    RewardDistributorRefreshNftsFromDlActionLog, RewardDistributorRemoveEntryActionLog,
    RewardDistributorStakeActionLog, RewardDistributorState, RewardDistributorStateTransition,
    RewardDistributorSyncActionLog, RewardDistributorUnparsedActionLog,
    RewardDistributorUnstakeActionLog, RewardDistributorWithdrawIncentivesActionLog,
    RoundRewardInfo, RoundTimeInfo, RoyaltyInfo, SigningVault, SplitterPayout, StreamedAsset,
    StreamingPuzzleInfo, UriKind, VaultAuthorization, VaultInfo, VaultMessageProof, VaultOutput,
    VaultVersion, XchandlesConstants, XchandlesDelegatedStateActionLog,
    XchandlesExecuteUpdateActionLog, XchandlesExpireActionLog, XchandlesExtendActionLog,
    XchandlesInitiateUpdateActionLog, XchandlesOracleActionLog, XchandlesPrecommitValueLog,
    XchandlesRefundActionLog, XchandlesRegisterActionLog, XchandlesRegistryState,
    XchandlesUnparsedActionLog,
};
pub use chia_sdk_types::puzzles::HandleNftMetadata;
pub use chia_sdk_types::puzzles::{CompactCoinProof, CompactLineageProof};
pub use chia_sdk_types::{
    MerkleProof,
    conditions::TradePrice,
    puzzles::{
        AuctionBid, AuctionBpsPayment, AuctionPayments, AuctionState, AuctionTimings,
        CatalogSlotValue, IntermediaryCoinProof, NftLauncherProof,
        RewardDistributorCommitmentSlotValue, RewardDistributorDepositSlotValue,
        RewardDistributorEntrySlotValue, RewardDistributorRewardSlotValue, SlotNeigborsInfo,
        SplitterShare, XchandlesHandleSlotValue, XchandlesPricingSolution,
        XchandlesUpdateSlotValue,
    },
};

#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
pub use chia_protocol::{
    CoinStateUpdate, MempoolItemsAdded, MempoolItemsRemoved, NewPeakWallet, PuzzleSolutionResponse,
    RemovedMempoolItem, RespondChildren, RespondCoinState, RespondPeers, RespondPuzzleState,
    RespondToCoinUpdates, RespondToPhUpdates, RespondTransaction, TimestampedPeerInfo,
    TransactionAck,
};

pub use chia_protocol::MempoolRemoveReason;

pub(crate) use convert::{AsProgram, AsPtr, conditions_to_programs};
