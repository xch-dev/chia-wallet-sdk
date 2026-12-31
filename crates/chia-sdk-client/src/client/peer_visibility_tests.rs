use super::*;

#[tokio::test]
async fn closed_peers_are_hidden_even_while_retained() -> anyhow::Result<()> {
    let (peer, _, _node) = crate::peer::tests::connect(PeerOptions::default()).await?;
    let addr = peer.socket_addr();
    let mut state = ClientState::default();
    state.peers.insert(addr.ip(), peer.clone());
    assert_eq!(state.peers().count(), 1);
    peer.close().await?;
    assert_eq!(state.peers().count(), 0);
    assert!(state.disconnect(&addr.ip()));
    Ok(())
}
