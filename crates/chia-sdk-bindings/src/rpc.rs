use std::sync::Arc;

use bindy::Result;
use chia_protocol::{Bytes32, SpendBundle};
use chia_sdk_coinset::{
    AdditionsAndRemovalsResponse, BlockchainStateResponse, ChiaRpcClient,
    GetBlockRecordByHeightResponse, GetBlockRecordResponse, GetBlockRecordsResponse,
    GetBlockResponse, GetBlockSpendsResponse, GetBlocksResponse, GetCoinRecordResponse,
    GetCoinRecordsResponse, GetFeeEstimateResponse, GetMempoolItemResponse,
    GetMempoolItemsResponse, GetNetworkInfoResponse, GetPuzzleAndSolutionResponse, PushTxResponse,
};
use serde::{Serialize, de::DeserializeOwned};

#[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
use chia_protocol::Bytes;

enum RpcClientImpl {
    Coinset(chia_sdk_coinset::CoinsetClient),
    #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
    FullNode(chia_sdk_coinset::FullNodeClient),
    #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
    Daemon(chia_sdk_daemon::DaemonClient),
}

impl ChiaRpcClient for RpcClientImpl {
    type Error = bindy::Error;

    fn base_url(&self) -> &str {
        match self {
            RpcClientImpl::Coinset(client) => client.base_url(),
            #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
            RpcClientImpl::FullNode(client) => client.base_url(),
            #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
            RpcClientImpl::Daemon(client) => client.base_url(),
        }
    }

    async fn make_post_request<R, B>(
        &self,
        endpoint: &str,
        body: B,
    ) -> std::result::Result<R, Self::Error>
    where
        B: Serialize + Send,
        R: DeserializeOwned + Send,
    {
        let result = match self {
            RpcClientImpl::Coinset(client) => client.make_post_request(endpoint, body).await,
            #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
            RpcClientImpl::FullNode(client) => client.make_post_request(endpoint, body).await,
            #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
            RpcClientImpl::Daemon(client) => {
                return Ok(client.make_post_request(endpoint, body).await?);
            }
        };
        result.map_err(|error| {
            let timed_out = error.is_timeout();
            // Fetch abort reasons are strings in reqwest's WASM backend.
            #[cfg(target_arch = "wasm32")]
            let timed_out = timed_out
                || std::error::Error::source(&error).is_some_and(|cause| {
                    cause.to_string() == r#"JsValue("reqwest::errors::TimedOut")"#
                });
            if timed_out {
                bindy::Error::Custom("HTTP RPC request timed out".into())
            } else {
                error.into()
            }
        })
    }
}

#[derive(Clone)]
pub struct RpcClient(Arc<RpcClientImpl>);

impl RpcClient {
    pub fn new(base_url: String) -> Result<Self> {
        Ok(Self(Arc::new(RpcClientImpl::Coinset(
            chia_sdk_coinset::CoinsetClient::new(base_url),
        ))))
    }

    pub fn testnet11() -> Result<Self> {
        Ok(Self(Arc::new(RpcClientImpl::Coinset(
            chia_sdk_coinset::CoinsetClient::testnet11(),
        ))))
    }

    pub fn mainnet() -> Result<Self> {
        Ok(Self(Arc::new(RpcClientImpl::Coinset(
            chia_sdk_coinset::CoinsetClient::mainnet(),
        ))))
    }

    #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
    pub fn local(cert_bytes: Bytes, key_bytes: Bytes) -> Result<Self> {
        Ok(Self(Arc::new(RpcClientImpl::FullNode(
            chia_sdk_coinset::FullNodeClient::new(&cert_bytes, &key_bytes)?,
        ))))
    }

    #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
    pub fn local_with_url(base_url: String, cert_bytes: Bytes, key_bytes: Bytes) -> Result<Self> {
        Ok(Self(Arc::new(RpcClientImpl::FullNode(
            chia_sdk_coinset::FullNodeClient::with_base_url(base_url, &cert_bytes, &key_bytes)?,
        ))))
    }

    /// Wraps a daemon client, so that the full node RPC methods are sent through the daemon.
    #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
    pub(crate) fn from_daemon(client: chia_sdk_daemon::DaemonClient) -> Self {
        Self(Arc::new(RpcClientImpl::Daemon(client)))
    }

    /// Returns an HTTP client with a new per-request timeout in seconds.
    pub fn with_timeout(&self, timeout_seconds: f64) -> Result<Self> {
        let timeout = std::time::Duration::try_from_secs_f64(timeout_seconds)
            .map_err(|error| bindy::Error::Custom(format!("Invalid timeout: {error}")))?;
        let client = match self.0.as_ref() {
            RpcClientImpl::Coinset(client) => {
                RpcClientImpl::Coinset(client.clone().with_timeout(timeout))
            }
            #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
            RpcClientImpl::FullNode(client) => {
                RpcClientImpl::FullNode(client.clone().with_timeout(timeout))
            }
            #[cfg(any(feature = "napi", feature = "pyo3", feature = "uniffi"))]
            RpcClientImpl::Daemon(_) => {
                return Err(bindy::Error::Custom(
                    "Set the timeout when connecting to the daemon".into(),
                ));
            }
        };
        Ok(Self(Arc::new(client)))
    }

    pub fn base_url(&self) -> Result<String> {
        Ok(self.0.base_url().to_string())
    }

    pub async fn get_blockchain_state(&self) -> Result<BlockchainStateResponse> {
        self.0.get_blockchain_state().await
    }

    pub async fn get_additions_and_removals(
        &self,
        header_hash: Bytes32,
    ) -> Result<AdditionsAndRemovalsResponse> {
        self.0.get_additions_and_removals(header_hash).await
    }

    pub async fn get_block(&self, header_hash: Bytes32) -> Result<GetBlockResponse> {
        self.0.get_block(header_hash).await
    }

    pub async fn get_block_record(&self, header_hash: Bytes32) -> Result<GetBlockRecordResponse> {
        self.0.get_block_record(header_hash).await
    }

    pub async fn get_block_record_by_height(
        &self,
        height: u32,
    ) -> Result<GetBlockRecordByHeightResponse> {
        self.0.get_block_record_by_height(height).await
    }

    pub async fn get_block_records(&self, start: u32, end: u32) -> Result<GetBlockRecordsResponse> {
        self.0.get_block_records(start, end).await
    }

    pub async fn get_blocks(
        &self,
        start: u32,
        end: u32,
        exclude_header_hash: bool,
        exclude_reorged: bool,
    ) -> Result<GetBlocksResponse> {
        self.0
            .get_blocks(start, end, exclude_header_hash, exclude_reorged)
            .await
    }

    pub async fn get_block_spends(&self, header_hash: Bytes32) -> Result<GetBlockSpendsResponse> {
        self.0.get_block_spends(header_hash).await
    }

    pub async fn get_coin_record_by_name(&self, name: Bytes32) -> Result<GetCoinRecordResponse> {
        self.0.get_coin_record_by_name(name).await
    }

    pub async fn get_coin_records_by_hint(
        &self,
        hint: Bytes32,
        start_height: Option<u32>,
        end_height: Option<u32>,
        include_spent_coins: Option<bool>,
        cursor: Option<String>,
    ) -> Result<GetCoinRecordsResponse> {
        self.0
            .get_coin_records_by_hint(hint, start_height, end_height, include_spent_coins, cursor)
            .await
    }

    pub async fn get_coin_records_by_hints(
        &self,
        hints: Vec<Bytes32>,
        start_height: Option<u32>,
        end_height: Option<u32>,
        include_spent_coins: Option<bool>,
        cursor: Option<String>,
    ) -> Result<GetCoinRecordsResponse> {
        self.0
            .get_coin_records_by_hints(hints, start_height, end_height, include_spent_coins, cursor)
            .await
    }

    pub async fn get_coin_records_by_names(
        &self,
        names: Vec<Bytes32>,
        start_height: Option<u32>,
        end_height: Option<u32>,
        include_spent_coins: Option<bool>,
        cursor: Option<String>,
    ) -> Result<GetCoinRecordsResponse> {
        self.0
            .get_coin_records_by_names(names, start_height, end_height, include_spent_coins, cursor)
            .await
    }

    pub async fn get_coin_records_by_parent_ids(
        &self,
        parent_ids: Vec<Bytes32>,
        start_height: Option<u32>,
        end_height: Option<u32>,
        include_spent_coins: Option<bool>,
        cursor: Option<String>,
    ) -> Result<GetCoinRecordsResponse> {
        self.0
            .get_coin_records_by_parent_ids(
                parent_ids,
                start_height,
                end_height,
                include_spent_coins,
                cursor,
            )
            .await
    }

    pub async fn get_coin_records_by_puzzle_hash(
        &self,
        puzzle_hash: Bytes32,
        start_height: Option<u32>,
        end_height: Option<u32>,
        include_spent_coins: Option<bool>,
        cursor: Option<String>,
    ) -> Result<GetCoinRecordsResponse> {
        self.0
            .get_coin_records_by_puzzle_hash(
                puzzle_hash,
                start_height,
                end_height,
                include_spent_coins,
                cursor,
            )
            .await
    }

    pub async fn get_coin_records_by_puzzle_hashes(
        &self,
        puzzle_hashes: Vec<Bytes32>,
        start_height: Option<u32>,
        end_height: Option<u32>,
        include_spent_coins: Option<bool>,
        cursor: Option<String>,
    ) -> Result<GetCoinRecordsResponse> {
        self.0
            .get_coin_records_by_puzzle_hashes(
                puzzle_hashes,
                start_height,
                end_height,
                include_spent_coins,
                cursor,
            )
            .await
    }

    pub async fn get_puzzle_and_solution(
        &self,
        coin_id: Bytes32,
        height: Option<u32>,
    ) -> Result<GetPuzzleAndSolutionResponse> {
        self.0.get_puzzle_and_solution(coin_id, height).await
    }

    pub async fn push_tx(&self, spend_bundle: SpendBundle) -> Result<PushTxResponse> {
        self.0.push_tx(spend_bundle).await
    }

    pub async fn get_network_info(&self) -> Result<GetNetworkInfoResponse> {
        self.0.get_network_info().await
    }

    pub async fn get_mempool_item_by_tx_id(
        &self,
        tx_id: Bytes32,
    ) -> Result<GetMempoolItemResponse> {
        self.0.get_mempool_item_by_tx_id(tx_id).await
    }

    pub async fn get_mempool_items_by_coin_name(
        &self,
        coin_name: Bytes32,
    ) -> Result<GetMempoolItemsResponse> {
        self.0.get_mempool_items_by_coin_name(coin_name).await
    }

    pub async fn get_fee_estimate(
        &self,
        cost: u64,
        target_times: Vec<u64>,
    ) -> Result<GetFeeEstimateResponse> {
        self.0.get_fee_estimate(cost, target_times).await
    }

    pub async fn get_fee_per_cost(&self, cost: u64, target_time: u64) -> Result<Option<f64>> {
        self.0.get_fee_per_cost(cost, target_time).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_returns_configured_url() {
        let client = RpcClient::new("https://example.com".into()).unwrap();
        assert_eq!(client.base_url().unwrap(), "https://example.com");
        assert_eq!(
            RpcClient::testnet11().unwrap().base_url().unwrap(),
            "https://testnet11.api.coinset.org"
        );
        assert_eq!(
            RpcClient::mainnet().unwrap().base_url().unwrap(),
            "https://api.coinset.org"
        );
    }
}
