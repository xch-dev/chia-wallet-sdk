use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, connect_async};

use super::*;

#[tokio::test]
async fn closed_peers_are_hidden_even_while_retained() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (ws, server) = tokio::join!(connect_async(format!("ws://{addr}")), async {
        let (stream, _) = listener.accept().await?;
        anyhow::Ok(accept_async(stream).await?)
    });
    let _server = server?;
    let (peer, _) = Peer::from_websocket(ws?.0, PeerOptions::default())?;
    let mut state = ClientState::default();
    state.peers.insert(addr.ip(), peer.clone());
    assert_eq!(state.peers().count(), 1);
    peer.close().await?;
    assert_eq!(state.peers().count(), 0);
    assert!(state.disconnect(&addr.ip()));
    Ok(())
}
