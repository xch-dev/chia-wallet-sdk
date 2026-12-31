use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::{Certificate, Client, Identity, Url, redirect::Policy};
use serde::{Serialize, de::DeserializeOwned};

use crate::ChiaRpcClient;

/// A [`ChiaRpcClient`] for the RPC server of a Chia full node, which requires a client
/// certificate.
///
/// Use the full node's private RPC certificate and key, which are found at
/// `config/ssl/full_node/private_full_node.crt` and `.key` in the Chia root directory.
/// Remote HTTPS servers must present a trusted certificate matching the URL host.
/// Use [`Self::with_ca_cert`] for a node with a private CA. Requests never follow redirects.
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
#[derive(Debug)]
pub struct FullNodeClient {
    base_url: String,
    client: Client,
}

impl FullNodeClient {
    /// Creates a client for a full node at the default local address, `https://localhost:8555`.
    ///
    /// The certificate and key must be PEM encoded. With the `native-tls` feature, the key must
    /// be in PKCS #8 format, which is the format Chia generates.
    pub fn new(cert_bytes: &[u8], key_bytes: &[u8]) -> reqwest::Result<Self> {
        Self::with_base_url("https://localhost:8555".to_string(), cert_bytes, key_bytes)
    }

    /// Creates a client for an HTTPS full node at `base_url` without a trailing slash.
    ///
    /// Only localhost and loopback IPs skip server certificate verification. Use
    /// [`Self::with_ca_cert`] to authenticate even local servers.
    ///
    /// The certificate and key must be PEM encoded. With the `native-tls` feature, the key must
    /// be in PKCS #8 format, which is the format Chia generates.
    pub fn with_base_url(
        base_url: String,
        cert_bytes: &[u8],
        key_bytes: &[u8],
    ) -> reqwest::Result<Self> {
        Self::build(base_url, cert_bytes, key_bytes, None)
    }

    /// Verifies the server against only the specified private CA, even on loopback.
    ///
    /// Supply the PEM certificate from `config/ssl/ca/private_ca.crt`, never the shared
    /// network CA. Chia certificates do not name the host, so hostname matching is
    /// disabled and every valid server certificate issued by this CA is trusted.
    pub fn with_ca_cert(
        base_url: String,
        cert_bytes: &[u8],
        key_bytes: &[u8],
        ca_cert_bytes: &[u8],
    ) -> reqwest::Result<Self> {
        Self::build(
            base_url,
            cert_bytes,
            key_bytes,
            Some(Certificate::from_pem(ca_cert_bytes)?),
        )
    }

    fn build(
        base_url: String,
        cert_bytes: &[u8],
        key_bytes: &[u8],
        ca: Option<Certificate>,
    ) -> reqwest::Result<Self> {
        #[cfg(feature = "native-tls")]
        let identity = Identity::from_pkcs8_pem(cert_bytes, key_bytes)?;

        #[cfg(not(feature = "native-tls"))] // rustls
        let identity = Identity::from_pem(&[key_bytes, cert_bytes].concat())?;

        let builder = Client::builder().https_only(true).redirect(Policy::none());
        // Select the backend matching the identity even when Cargo enables both.
        #[cfg(feature = "native-tls")]
        let builder = builder.tls_backend_native();
        #[cfg(not(feature = "native-tls"))]
        let builder = builder.tls_backend_rustls();

        let builder = if let Some(ca) = ca {
            builder
                .tls_certs_only([ca])
                .tls_danger_accept_invalid_hostnames(true)
        } else if is_loopback(&base_url) {
            // Keep the unverified connection on this machine regardless of DNS or proxies.
            builder
                .no_proxy()
                .resolve_to_addrs(
                    "localhost",
                    &[
                        (Ipv4Addr::LOCALHOST, 0).into(),
                        (Ipv6Addr::LOCALHOST, 0).into(),
                    ],
                )
                .tls_danger_accept_invalid_certs(true)
        } else {
            builder
        };
        Ok(Self {
            base_url,
            client: builder.identity(identity).build()?,
        })
    }
}

fn is_loopback(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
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
        let url = format!("{}/{}", self.base_url(), endpoint);
        let res = self.client.post(&url).json(&body).send().await?;
        res.json::<R>().await
    }
}

#[cfg(test)]
mod tests {
    use super::is_loopback;

    #[test]
    fn only_https_loopback_hosts_skip_verification() {
        for host in ["localhost", "LOCALHOST", "127.1.2.3", "[::1]"] {
            assert!(is_loopback(&format!("https://{host}:8555")));
        }
        for url in [
            "invalid",
            "http://localhost",
            "https://localhost.example.org",
            "https://localhost@node.example",
            "https://192.168.1.1",
            "https://[::2]",
        ] {
            assert!(!is_loopback(url));
        }
    }
}
