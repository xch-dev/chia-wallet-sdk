use std::time::Duration;

use reqwest::{Client, Identity};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    ChiaRpcClient,
    coinset_client::{DEFAULT_RPC_TIMEOUT, post_json},
};

/// A [`ChiaRpcClient`] for the RPC server of a Chia full node, which requires a client
/// certificate.
///
/// Use the full node's private RPC certificate and key, which are found at
/// `config/ssl/full_node/private_full_node.crt` and `.key` in the Chia root directory.
/// The server's certificate is not verified, since full nodes use self-signed certificates.
///
/// This is only available with the `native-tls` or `rustls` feature, and not on `wasm32`.
///
/// # Example
///
/// This example is `no_run` because it needs a full node running locally.
///
/// ```no_run
/// use chia_sdk_coinset::{ChiaRpcClient, FullNodeClient};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let cert = std::fs::read("private_full_node.crt")?;
/// let key = std::fs::read("private_full_node.key")?;
///
/// let client = FullNodeClient::new(&cert, &key)?;
/// let response = client.get_network_info().await?;
/// println!("Connected to {:?}", response.network_name);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct FullNodeClient {
    base_url: String,
    client: Client,
    timeout: Duration,
}

impl FullNodeClient {
    /// Creates a client for a full node at the default local address, `https://localhost:8555`.
    ///
    /// The certificate and key must be PEM encoded. With the `native-tls` feature, the key must
    /// be in PKCS #8 format, which is the format Chia generates.
    pub fn new(cert_bytes: &[u8], key_bytes: &[u8]) -> reqwest::Result<Self> {
        Self::with_base_url("https://localhost:8555".to_string(), cert_bytes, key_bytes)
    }

    /// Creates a client for a full node at `base_url`, which shouldn't have a trailing slash.
    ///
    /// The certificate and key must be PEM encoded. With the `native-tls` feature, the key must
    /// be in PKCS #8 format, which is the format Chia generates.
    pub fn with_base_url(
        base_url: String,
        cert_bytes: &[u8],
        key_bytes: &[u8],
    ) -> reqwest::Result<Self> {
        #[cfg(feature = "native-tls")]
        let identity = Identity::from_pkcs8_pem(cert_bytes, key_bytes)?;

        #[cfg(not(feature = "native-tls"))] // rustls
        let identity = Identity::from_pem(&[key_bytes, cert_bytes].concat())?;

        Ok(Self {
            base_url,
            timeout: DEFAULT_RPC_TIMEOUT,
            client: Client::builder()
                .danger_accept_invalid_certs(true)
                .connect_timeout(Duration::from_secs(10))
                .identity(identity)
                .build()?,
        })
    }

    /// Sets the per-request deadline including reading the response (default 60 seconds).
    /// Connecting is also limited to 10 seconds.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl ChiaRpcClient for FullNodeClient {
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
