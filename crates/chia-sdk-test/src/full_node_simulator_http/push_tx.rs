use chia_consensus::validation_error::ErrorCode;
use chia_protocol::Bytes32;

use crate::{FullNodeSimulatorPushTxResponse, SimulatorError};

pub(super) fn push_tx_response_body(
    spend_name: Bytes32,
    result: &FullNodeSimulatorPushTxResponse,
) -> serde_json::Value {
    if result.response.success {
        return serde_json::json!({
            "status": result.response.status,
            "error": null,
            "success": true,
        });
    }

    let error_name = result.error.as_ref().map_or("UNKNOWN", push_tx_error_name);
    if error_name == "MEMPOOL_CONFLICT" {
        return serde_json::json!({
            "status": "PENDING",
            "error": null,
            "success": true,
        });
    }

    let message = format!("Failed to include transaction {spend_name}, error {error_name}");

    serde_json::json!({
        "success": false,
        "error": message,
        "structuredError": {
            "code": "TRANSACTION_FAILED",
            "message": "Failed to include transaction",
            "data": {
                "spend_name": spend_name.to_string(),
                "error": error_name,
            },
        },
    })
}

fn push_tx_error_name(error: &SimulatorError) -> &'static str {
    let SimulatorError::Validation(error_code) = error else {
        return "UNKNOWN";
    };

    match error_code {
        ErrorCode::CostExceeded => "BLOCK_COST_EXCEEDS_MAX",
        ErrorCode::MempoolConflict => "MEMPOOL_CONFLICT",
        ErrorCode::InvalidSpendBundle => "INVALID_SPEND_BUNDLE",
        ErrorCode::DoubleSpend => "DOUBLE_SPEND",
        ErrorCode::UnknownUnspent => "UNKNOWN_UNSPENT",
        ErrorCode::BadAggregateSignature => "BAD_AGGREGATE_SIGNATURE",
        ErrorCode::InvalidCoinAnnouncement => "INVALID_COIN_ANNOUNCEMENT",
        ErrorCode::InvalidPuzzleAnnouncement => "INVALID_PUZZLE_ANNOUNCEMENT",
        ErrorCode::AssertCoinAnnouncementFailed => "ASSERT_COIN_ANNOUNCEMENT_FAILED",
        ErrorCode::AssertPuzzleAnnouncementFailed => "ASSERT_ANNOUNCE_CONSUMED_FAILED",
        ErrorCode::ReserveFeeConditionFailed => "RESERVE_FEE_CONDITION_FAILED",
        ErrorCode::AssertHeightAbsoluteFailed => "ASSERT_HEIGHT_ABSOLUTE_FAILED",
        ErrorCode::AssertSecondsAbsoluteFailed => "ASSERT_SECONDS_ABSOLUTE_FAILED",
        ErrorCode::AssertBeforeHeightAbsoluteFailed => "ASSERT_BEFORE_HEIGHT_ABSOLUTE_FAILED",
        ErrorCode::AssertBeforeSecondsAbsoluteFailed => "ASSERT_BEFORE_SECONDS_ABSOLUTE_FAILED",
        ErrorCode::AssertHeightRelativeFailed => "ASSERT_HEIGHT_RELATIVE_FAILED",
        ErrorCode::AssertSecondsRelativeFailed => "ASSERT_SECONDS_RELATIVE_FAILED",
        ErrorCode::AssertBeforeHeightRelativeFailed => "ASSERT_BEFORE_HEIGHT_RELATIVE_FAILED",
        ErrorCode::AssertBeforeSecondsRelativeFailed => "ASSERT_BEFORE_SECONDS_RELATIVE_FAILED",
        ErrorCode::AssertMyBirthHeightFailed => "ASSERT_MY_BIRTH_HEIGHT_FAILED",
        ErrorCode::AssertMyBirthSecondsFailed => "ASSERT_MY_BIRTH_SECONDS_FAILED",
        ErrorCode::EphemeralRelativeCondition => "EPHEMERAL_RELATIVE_CONDITION",
        _ => "UNKNOWN",
    }
}

#[test]
fn maps_birth_and_ephemeral_errors() {
    for (code, expected) in [
        (
            ErrorCode::AssertMyBirthHeightFailed,
            "ASSERT_MY_BIRTH_HEIGHT_FAILED",
        ),
        (
            ErrorCode::AssertMyBirthSecondsFailed,
            "ASSERT_MY_BIRTH_SECONDS_FAILED",
        ),
        (
            ErrorCode::EphemeralRelativeCondition,
            "EPHEMERAL_RELATIVE_CONDITION",
        ),
    ] {
        assert_eq!(
            push_tx_error_name(&SimulatorError::Validation(code)),
            expected
        );
    }
}
