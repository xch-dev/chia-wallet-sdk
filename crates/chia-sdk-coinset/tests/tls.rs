#![cfg(all(
    any(feature = "native-tls", feature = "rustls"),
    not(target_arch = "wasm32")
))]

use chia_sdk_coinset::{ChiaRpcClient, FullNodeClient};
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
    assert!(client.get_network_info().await.unwrap_err().is_decode());

    let client = FullNodeClient::with_base_url("http://localhost:8555".into(), cert, key).unwrap();
    assert!(client.get_network_info().await.unwrap_err().is_builder());
}
