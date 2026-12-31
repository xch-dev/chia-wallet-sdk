use std::net::SocketAddr;

use chia_protocol::{Handshake, Message, NodeType, ProtocolMessageTypes};
use chia_traits::Streamable;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::Connector;
use tracing::instrument;

use crate::{Capability, ClientError, Peer, PeerOptions};

/// Connects to a full node and performs the wallet protocol handshake.
///
/// The `network_id` is the name of the network, such as `mainnet` or `testnet11`. The
/// handshake identifies this side as a wallet, and fails with an error unless the first
/// message from the peer is a [`Handshake`] from a full node on the same network.
///
/// The handshake advertises [`Capability::Base`], [`Capability::BlockHeaders`],
/// [`Capability::RateLimitsV2`] and [`Capability::HardFork2`], and also
/// [`Capability::MempoolUpdates`] if [`PeerOptions::mempool_updates`] is enabled.
///
/// A full node that has upgraded for the second hard fork closes the connection of a peer
/// that doesn't advertise [`Capability::HardFork2`], so a wallet without it can only reach
/// nodes that haven't upgraded. Older full nodes ignore the capability.
///
/// Returns the [`Peer`] and the receiver for messages that aren't responses to requests.
/// See [`Peer`] for an example.
#[instrument(skip(connector))]
pub async fn connect_peer(
    network_id: String,
    connector: Connector,
    socket_addr: SocketAddr,
    options: PeerOptions,
) -> Result<(Peer, mpsc::Receiver<Message>), ClientError> {
    let ws = Peer::open_websocket(&format!("wss://{socket_addr}/ws"), connector, options).await?;
    handshake(ws, network_id, options).await
}

async fn handshake(
    ws: crate::peer::WebSocket,
    network_id: String,
    options: PeerOptions,
) -> Result<(Peer, mpsc::Receiver<Message>), ClientError> {
    let (sender, first) = oneshot::channel();
    let (peer, receiver) = Peer::start(ws, options, Some(sender))?;
    tokio::time::timeout(
        options.handshake_timeout,
        exchange_handshake(&peer, first, network_id, options),
    )
    .await
    .map_err(|_| ClientError::HandshakeTimeout)??;
    Ok((peer, receiver))
}

async fn exchange_handshake(
    peer: &Peer,
    first: oneshot::Receiver<Message>,
    network_id: String,
    options: PeerOptions,
) -> Result<(), ClientError> {
    let mut capabilities = vec![
        Capability::Base,
        Capability::BlockHeaders,
        Capability::RateLimitsV2,
        Capability::HardFork2,
    ];

    if options.mempool_updates {
        capabilities.push(Capability::MempoolUpdates);
    }

    peer.send(Handshake {
        network_id: network_id.clone(),
        protocol_version: "0.0.37".to_string(),
        software_version: "0.0.0".to_string(),
        server_port: 0,
        node_type: NodeType::Wallet,
        capabilities: capabilities
            .into_iter()
            .map(|capability| (capability.into(), "1".to_string()))
            .collect(),
    })
    .await?;

    let message = first.await.map_err(|_| ClientError::MissingHandshake)?;

    if message.msg_type != ProtocolMessageTypes::Handshake {
        return Err(ClientError::InvalidResponse(
            vec![ProtocolMessageTypes::Handshake],
            message.msg_type,
        ));
    }

    let handshake = Handshake::from_bytes(&message.data)?;

    if handshake.node_type != NodeType::FullNode {
        return Err(ClientError::WrongNodeType(
            NodeType::FullNode,
            handshake.node_type,
        ));
    }

    if handshake.network_id != network_id {
        return Err(ClientError::WrongNetwork(
            network_id.clone(),
            handshake.network_id,
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use chia_protocol::Bytes;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, connect_async, tungstenite};

    use super::*;

    /// Runs the handshake against a local websocket server that acts as a full node, and
    /// returns the capabilities the wallet advertised.
    async fn advertised_capabilities(options: PeerOptions) -> anyhow::Result<Vec<(u16, String)>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut ws = accept_async(stream).await?;

            let Some(tungstenite::Message::Binary(data)) = ws.next().await.transpose()? else {
                anyhow::bail!("expected a binary handshake message");
            };
            let message = Message::from_bytes(&data)?;
            assert_eq!(message.msg_type, ProtocolMessageTypes::Handshake);
            let handshake = Handshake::from_bytes(&message.data)?;
            assert_eq!(handshake.node_type, NodeType::Wallet);

            let response = Handshake {
                network_id: "testnet11".to_string(),
                protocol_version: "0.0.37".to_string(),
                software_version: "0.0.0".to_string(),
                server_port: 58444,
                node_type: NodeType::FullNode,
                capabilities: vec![(Capability::MempoolUpdates.into(), "1".to_string())],
            };
            let message = Message {
                msg_type: ProtocolMessageTypes::Handshake,
                id: None,
                data: Bytes::new(response.to_bytes()?),
            };
            ws.feed(tungstenite::Message::Binary(message.to_bytes()?.into()))
                .await?;
            let peak = Message {
                msg_type: ProtocolMessageTypes::NewPeakWallet,
                id: None,
                data: Bytes::new(vec![]),
            };
            ws.send(peak.to_bytes()?.into()).await?;

            anyhow::Ok(handshake.capabilities)
        });

        let (ws, _) = connect_async(format!("ws://{addr}")).await?;
        let (_peer, mut receiver) = handshake(ws, "testnet11".to_string(), options).await?;
        let peak = tokio::time::timeout(std::time::Duration::from_secs(3), receiver.recv())
            .await?
            .unwrap();
        assert_eq!(peak.msg_type, ProtocolMessageTypes::NewPeakWallet);

        server.await?
    }

    #[tokio::test]
    async fn stalled_connect_and_wallet_exchange_time_out() -> anyhow::Result<()> {
        let options = PeerOptions {
            handshake_timeout: std::time::Duration::from_millis(250),
            ..PeerOptions::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let uri = format!("ws://{addr}");
        let (result, accepted) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                Peer::connect_full_uri(&uri, Connector::Plain, options)
            ),
            listener.accept()
        );
        let _stalled = accepted?;
        let result = result?;
        assert!(matches!(result, Err(ClientError::HandshakeTimeout)));

        let (ws, server) = tokio::join!(connect_async(format!("ws://{addr}")), async {
            let (stream, _) = listener.accept().await?;
            anyhow::Ok(accept_async(stream).await?)
        });
        let _server = server?;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handshake(ws?.0, "testnet11".into(), options),
        )
        .await?;
        assert!(matches!(result, Err(ClientError::HandshakeTimeout)));
        Ok(())
    }

    fn base_capabilities() -> Vec<(u16, String)> {
        vec![
            (1, "1".to_string()),
            (2, "1".to_string()),
            (3, "1".to_string()),
            (6, "1".to_string()),
        ]
    }

    #[tokio::test]
    async fn test_handshake_without_mempool_updates() -> anyhow::Result<()> {
        let capabilities = advertised_capabilities(PeerOptions::default()).await?;
        assert_eq!(capabilities, base_capabilities());
        Ok(())
    }

    #[tokio::test]
    async fn test_handshake_with_mempool_updates() -> anyhow::Result<()> {
        let capabilities = advertised_capabilities(PeerOptions {
            mempool_updates: true,
            notification_capacity: 1,
            ..PeerOptions::default()
        })
        .await?;

        let mut expected = base_capabilities();
        expected.push((5, "1".to_string()));
        assert_eq!(capabilities, expected);
        Ok(())
    }
}
