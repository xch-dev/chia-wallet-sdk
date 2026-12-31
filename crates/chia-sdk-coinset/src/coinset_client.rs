use std::time::Duration;

use reqwest::Client;
use serde::{Serialize, de::DeserializeOwned};

use crate::ChiaRpcClient;

pub(crate) const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(60);

/// A [`ChiaRpcClient`] for the [coinset.org](https://coinset.org) API, or any other server
/// that accepts full node RPC requests without client authentication.
///
/// Outside of `wasm32`, the `native-tls` or `rustls` feature must be enabled to connect to
/// an `https://` URL such as coinset.org.
///
/// # Example
///
/// This example is `no_run` because it connects to the live coinset.org API.
///
/// ```no_run
/// use chia_sdk_coinset::{ChiaRpcClient, CoinsetClient};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), reqwest::Error> {
/// let client = CoinsetClient::mainnet();
/// let response = client.get_blockchain_state().await?;
///
/// if let Some(state) = response.blockchain_state {
///     println!("Peak height: {}", state.peak.height);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct CoinsetClient {
    base_url: String,
    client: Client,
    timeout: Duration,
}

impl CoinsetClient {
    /// Creates a client that sends requests to `{base_url}/{endpoint}`.
    ///
    /// The `base_url` shouldn't have a trailing slash.
    pub fn new(base_url: String) -> Self {
        Self {
            base_url,
            timeout: DEFAULT_RPC_TIMEOUT,
            client: Client::new(),
        }
    }

    /// Creates a client for the coinset.org testnet11 API, `https://testnet11.api.coinset.org`.
    pub fn testnet11() -> Self {
        Self::new("https://testnet11.api.coinset.org".to_string())
    }

    /// Creates a client for the coinset.org mainnet API, `https://api.coinset.org`.
    pub fn mainnet() -> Self {
        Self::new("https://api.coinset.org".to_string())
    }

    /// Sets the per-request deadline including reading the response (default 60 seconds).
    /// On WASM the maximum is 2,147,483,647 milliseconds.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl ChiaRpcClient for CoinsetClient {
    type Error = reqwest::Error;

    fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn make_post_request<R, B>(&self, endpoint: &str, body: B) -> Result<R, Self::Error>
    where
        B: Serialize + Send,
        R: DeserializeOwned + Send,
    {
        post_json(&self.client, self.base_url(), endpoint, self.timeout, body).await
    }
}

pub(crate) async fn post_json<R: DeserializeOwned, B: Serialize>(
    client: &Client,
    base_url: &str,
    endpoint: &str,
    timeout: Duration,
    body: B,
) -> reqwest::Result<R> {
    // Browser timers take signed 32-bit milliseconds.
    #[cfg(target_arch = "wasm32")]
    let timeout = timeout.min(Duration::from_millis(i32::MAX as u64));
    let response = client
        .post(format!("{base_url}/{endpoint}"))
        .timeout(timeout)
        .json(&body)
        .send()
        .await?;
    // RPC servers can return a typed error even on a non-success HTTP status.
    if let Some(status) = response.error_for_status_ref().err() {
        let bytes = response.bytes().await?;
        return serde_json::from_slice(&bytes).map_err(|_| status);
    }
    response.json().await
}
