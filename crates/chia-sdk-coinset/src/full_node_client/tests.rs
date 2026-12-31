use super::{FullNodeClient, is_loopback};
use crate::ChiaRpcClient;
use chia_ssl::ChiaCertificate;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::Arc,
    time::Duration,
};

fn server(response: &'static str) -> (String, String) {
    let mut params = CertificateParams::default();
    // OpenSSL treats a leaf with the same subject and issuer as self-signed.
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "RPC test CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    let ca = params.self_signed(&key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["chia.net".into()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &key)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let conn = ServerConnection::new(Arc::new(config)).unwrap();
        let mut tls = StreamOwned::new(conn, stream);
        if let Ok(1..) = tls.read(&mut [0; 4096]) {
            let _ = tls.write_all(response.as_bytes());
            let _ = tls.flush();
        }
    });
    (url, ca.pem())
}

#[tokio::test]
async fn full_node_trust_modes() {
    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n{\"success\":true}";
    let identity = ChiaCertificate::generate().unwrap();
    let cert = identity.cert_pem.as_bytes();
    let key = identity.key_pem.as_bytes();

    // Resolve a remote hostname to the fixture without changing the TLS policy.
    for trusted in [false, true] {
        let (url, ca) = server(OK);
        let addr = url.strip_prefix("https://").unwrap().parse().unwrap();
        let builder = reqwest::Client::builder()
            .no_proxy()
            .resolve("node.example", addr);
        let client = FullNodeClient::build(
            builder,
            url.replace("127.0.0.1", "node.example"),
            cert,
            key,
            trusted.then(|| reqwest::Certificate::from_pem(ca.as_bytes()).unwrap()),
        )
        .unwrap();
        let result = client.get_network_info().await;
        if trusted {
            assert!(result.unwrap().success);
        } else {
            assert!(result.unwrap_err().is_connect());
        }
    }

    let (url, ca) = server(OK);
    let client = FullNodeClient::with_ca_cert(url, cert, key, ca.as_bytes()).unwrap();
    assert!(client.get_network_info().await.unwrap().success);

    let (url, _) = server(OK);
    let client = FullNodeClient::with_ca_cert(url, cert, key, ca.as_bytes()).unwrap();
    assert!(client.get_network_info().await.unwrap_err().is_connect());

    let (url, _) = server(OK);
    let client = FullNodeClient::with_base_url(url, cert, key).unwrap();
    assert!(client.get_network_info().await.unwrap().success);

    let (url, _) = server(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n",
    );
    let client = FullNodeClient::with_base_url(url, cert, key).unwrap();
    assert!(client.get_network_info().await.unwrap_err().is_redirect());

    let client = FullNodeClient::with_base_url("http://localhost:8555".into(), cert, key).unwrap();
    assert!(client.get_network_info().await.unwrap_err().is_builder());
}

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
