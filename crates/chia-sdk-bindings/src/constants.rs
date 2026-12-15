#![allow(clippy::wildcard_imports)]

use bindy::Result;
use chia_protocol::Program;
use chia_puzzles::*;
use chia_sdk_types::puzzles::*;
use clvm_utils::TreeHash;
use paste::paste;

use crate::{Clvm, Program as ClvmProgram};

#[derive(Clone)]
pub struct Constants;

macro_rules! puzzle_constants {
    ( $( $lower:ident => $upper:ident, )* ) => {
        paste! {
            impl Constants {
                $( pub fn $lower() -> Result<Program> {
                    Ok($upper.to_vec().into())
                } )*

                $( pub fn [<$lower _hash>]() -> Result<TreeHash> {
                    Ok([<$upper _HASH>].into())
                } )*
            }

            impl Clvm {
                $( pub fn $lower(&self) -> Result<ClvmProgram> {
                    let mut ctx = self.0.lock().unwrap();
                    let ptr = ctx.puzzle([<$upper _HASH>].into(), &$upper)?;
                    Ok(ClvmProgram(self.0.clone(), ptr))
                } )*
            }
        }

        pub const CONSTANTS: &[&str] = &[
            $(stringify!($lower), )*
        ];
    };
}

// Keep this as up to date as possible with chia-puzzles and chia-sdk-types
puzzle_constants! {
    // chia-puzzles
    acs_transfer_program => ACS_TRANSFER_PROGRAM,
    augmented_condition => AUGMENTED_CONDITION,
    block_program_zero => BLOCK_PROGRAM_ZERO,
    cat_puzzle => CAT_PUZZLE,
    chialisp_deserialisation => CHIALISP_DESERIALISATION,
    conditions_w_fee_announce => CONDITIONS_W_FEE_ANNOUNCE,
    covenant_layer => COVENANT_LAYER,
    create_nft_launcher_from_did => CREATE_NFT_LAUNCHER_FROM_DID,
    credential_restriction => CREDENTIAL_RESTRICTION,
    dao_cat_eve => DAO_CAT_EVE,
    dao_cat_launcher => DAO_CAT_LAUNCHER,
    dao_finished_state => DAO_FINISHED_STATE,
    dao_lockup => DAO_LOCKUP,
    dao_proposal => DAO_PROPOSAL,
    dao_proposal_timer => DAO_PROPOSAL_TIMER,
    dao_proposal_validator => DAO_PROPOSAL_VALIDATOR,
    dao_spend_p2_singleton => DAO_SPEND_P2_SINGLETON,
    dao_treasury => DAO_TREASURY,
    dao_update_proposal => DAO_UPDATE_PROPOSAL,
    decompress_coin_spend_entry => DECOMPRESS_COIN_SPEND_ENTRY,
    decompress_coin_spend_entry_with_prefix => DECOMPRESS_COIN_SPEND_ENTRY_WITH_PREFIX,
    decompress_puzzle => DECOMPRESS_PUZZLE,
    delegated_tail => DELEGATED_TAIL,
    did_innerpuzzle => DID_INNERPUZ,
    eml_covenant_morpher => EML_COVENANT_MORPHER,
    eml_transfer_program_covenant_adapter => EML_TRANSFER_PROGRAM_COVENANT_ADAPTER,
    eml_update_metadata_with_did => EML_UPDATE_METADATA_WITH_DID,
    everything_with_signature => EVERYTHING_WITH_SIGNATURE,
    exigent_metadata_layer => EXIGENT_METADATA_LAYER,
    flag_proofs_checker => FLAG_PROOFS_CHECKER,
    genesis_by_coin_id => GENESIS_BY_COIN_ID,
    genesis_by_coin_id_or_singleton => GENESIS_BY_COIN_ID_OR_SINGLETON,
    genesis_by_puzzle_hash => GENESIS_BY_PUZZLE_HASH,
    graftroot_dl_offers => GRAFTROOT_DL_OFFERS,
    nft_intermediate_launcher => NFT_INTERMEDIATE_LAUNCHER,
    nft_metadata_updater_default => NFT_METADATA_UPDATER_DEFAULT,
    nft_metadata_updater_updateable => NFT_METADATA_UPDATER_UPDATEABLE,
    nft_ownership_layer => NFT_OWNERSHIP_LAYER,
    nft_ownership_transfer_program_one_way_claim_with_royalties => NFT_OWNERSHIP_TRANSFER_PROGRAM_ONE_WAY_CLAIM_WITH_ROYALTIES,
    nft_state_layer => NFT_STATE_LAYER,
    notification => NOTIFICATION,
    p2_1_of_n => P2_1_OF_N,
    p2_announced_delegated_puzzle => P2_ANNOUNCED_DELEGATED_PUZZLE,
    p2_conditions => P2_CONDITIONS,
    p2_delegated_conditions => P2_DELEGATED_CONDITIONS,
    p2_delegated_puzzle => P2_DELEGATED_PUZZLE,
    p2_delegated_puzzle_or_hidden_puzzle => P2_DELEGATED_PUZZLE_OR_HIDDEN_PUZZLE,
    p2_m_of_n_delegate_direct => P2_M_OF_N_DELEGATE_DIRECT,
    p2_parent => P2_PARENT,
    p2_puzzle_hash => P2_PUZZLE_HASH,
    p2_singleton => P2_SINGLETON,
    p2_singleton_aggregator => P2_SINGLETON_AGGREGATOR,
    p2_singleton_or_delayed_puzzle_hash => P2_SINGLETON_OR_DELAYED_PUZHASH,
    p2_singleton_via_delegated_puzzle => P2_SINGLETON_VIA_DELEGATED_PUZZLE,
    pool_member_innerpuzzle => POOL_MEMBER_INNERPUZ,
    pool_waitingroom_innerpuzzle => POOL_WAITINGROOM_INNERPUZ,
    revocation_layer => REVOCATION_LAYER,
    rom_bootstrap_generator => ROM_BOOTSTRAP_GENERATOR,
    settlement_payment => SETTLEMENT_PAYMENT,
    singleton_launcher => SINGLETON_LAUNCHER,
    singleton_top_layer => SINGLETON_TOP_LAYER,
    singleton_top_layer_v1_1 => SINGLETON_TOP_LAYER_V1_1,
    standard_vc_revocation_puzzle => STANDARD_VC_REVOCATION_PUZZLE,
    std_parent_morpher => STD_PARENT_MORPHER,

    // chia-sdk-types
    option_contract => OPTION_CONTRACT,
    guaranteed_nil_transfer_program => GUARANTEED_NIL_TRANSFER_PROGRAM,
    p2_curried_puzzle => P2_CURRIED_PUZZLE,
    bls_member => BLS_MEMBER,
    bls_taproot_member => BLS_WITH_TAPROOT_MEMBER,
    fixed_puzzle_member => FIXED_PUZZLE_MEMBER,
    k1_member_puzzle_assert => SECP256K1_MEMBER_PUZZLE_ASSERT,
    k1_member => SECP256K1_MEMBER,
    passkey_member_puzzle_assert => PASSKEY_MEMBER_PUZZLE_ASSERT,
    passkey_member => PASSKEY_MEMBER,
    eip712_member => EIP712_MEMBER,
    r1_member_puzzle_assert => SECP256R1_MEMBER_PUZZLE_ASSERT,
    r1_member => SECP256R1_MEMBER,
    singleton_member => SINGLETON_MEMBER,
    enforce_delegated_puzzle_wrappers => ENFORCE_DPUZ_WRAPPERS,
    force_1_of_2_restricted_variable => FORCE_1_OF_2_W_RESTRICTED_VARIABLE,
    force_assert_coin_announcement => FORCE_ASSERT_COIN_ANNOUNCEMENT,
    force_coin_message => FORCE_COIN_MESSAGE,
    force_singleton_recreation => FORCE_SINGLETON_RECREATION,
    prevent_condition_opcode => PREVENT_CONDITION_OPCODE,
    prevent_multiple_create_coins => PREVENT_MULTIPLE_CREATE_COINS,
    timelock => TIMELOCK,
    add_delegated_puzzle_wrapper => ADD_DPUZ_WRAPPER,
    delegated_puzzle_feeder => DELEGATED_PUZZLE_FEEDER,
    restrictions => RESTRICTIONS,
    index_wrapper => INDEX_WRAPPER,
    m_of_n => M_OF_N,
    n_of_n => N_OF_N,
    one_of_n => ONE_OF_N,
    any_metadata_updater => ANY_METADATA_UPDATER,
    state_scheduler_puzzle => STATE_SCHEDULER_PUZZLE,
    default_cat_maker => DEFAULT_CAT_MAKER_PUZZLE,
    revocable_cat_maker => REVOCABLE_CAT_MAKER_PUZZLE,
    xch_cat_maker => XCH_CAT_MAKER_PUZZLE,
    partial_offer => PARTIAL_OFFER_PUZZLE,
    splitter => SPLITTER_PUZZLE,
    fusion_singleton => FUSION_SINGLETON_PUZZLE,
    p2_fusion => P2_FUSION_PUZZLE,
    auction_bid_action => AUCTION_BID_ACTION_PUZZLE,
    auction_end_action => AUCTION_END_ACTION_PUZZLE,
    auction_cancel_action => AUCTION_CANCEL_ACTION_PUZZLE,
    auction_nft_unlocker => AUCTION_NFT_UNLOCKER_PUZZLE,
    auction_flat_bid_verifier => AUCTION_FLAT_BID_VERIFIER_PUZZLE,
    auction_percent_bid_verifier => AUCTION_PERCENT_BID_VERIFIER_PUZZLE,
}
