use std::time::Duration;

use chia_protocol::{Coin, CoinSpend, Program, SpendBundle};
use chia_sdk_coinset::{ChiaRpcClient, CoinsetClient, PushTxResponse};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

async fn server(
    status: u16,
    body: &'static str,
    stall: bool,
) -> (CoinsetClient, JoinHandle<serde_json::Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut len = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = value.trim().parse().unwrap();
            }
        }
        let mut request = vec![0; len];
        reader.read_exact(&mut request).await.unwrap();
        let headers = format!(
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        reader
            .get_mut()
            .write_all(headers.as_bytes())
            .await
            .unwrap();
        if stall {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        reader.get_mut().write_all(body.as_bytes()).await.unwrap();
        serde_json::from_slice(&request).unwrap()
    });
    (CoinsetClient::new(url), task)
}

#[tokio::test]
async fn push_tx_preserves_rpc_errors_and_program_prefixes() {
    let (client, request) = server(400, r#"{"success":false,"error":"rejected"}"#, false).await;
    let spend = CoinSpend::new(
        Coin::new([0; 32].into(), [1; 32].into(), 1),
        Program::from(vec![1]),
        Program::from(vec![128]),
    );
    let mut bundle = SpendBundle::aggregate(&[]);
    bundle.coin_spends.push(spend);
    let response = client.push_tx(bundle).await.unwrap();
    assert!(!response.success);
    assert_eq!(response.error.as_deref(), Some("rejected"));
    let json = request.await.unwrap();
    let spend = &json["spend_bundle"]["coin_spends"][0];
    assert_eq!(spend["puzzle_reveal"], "0x01");
    assert_eq!(spend["solution"], "0x80");
}

#[tokio::test]
async fn invalid_responses_preserve_status_or_decode_error() {
    for (status, body) in [(502, "bad gateway"), (429, "{}"), (200, "invalid")] {
        let (client, _) = server(status, body, false).await;
        let result: reqwest::Result<PushTxResponse> = client.make_post_request("test", ()).await;
        let error = result.unwrap_err();
        if status == 200 {
            assert!(error.is_decode());
        } else {
            assert_eq!(error.status().unwrap().as_u16(), status);
        }
    }
}

#[tokio::test]
async fn deadline_covers_response_body() {
    let (client, task) = server(200, r#"{"success":true}"#, true).await;
    let client = client.with_timeout(Duration::from_millis(200));
    assert!(client.get_network_info().await.unwrap_err().is_timeout());
    task.abort();
}
