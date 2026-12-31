use std::{net::SocketAddr, sync::Arc, time::Duration};

use chia_protocol::{
    Bytes32, ChiaProtocolMessage, CoinStateFilters, Message, PuzzleSolutionResponse,
    RegisterForCoinUpdates, RegisterForPhUpdates, RejectCoinState, RejectPuzzleSolution,
    RejectPuzzleState, RequestChildren, RequestCoinState, RequestPeers, RequestPuzzleSolution,
    RequestPuzzleState, RequestRemoveCoinSubscriptions, RequestRemovePuzzleSubscriptions,
    RequestTransaction, RespondChildren, RespondCoinState, RespondPeers, RespondPuzzleSolution,
    RespondPuzzleState, RespondRemoveCoinSubscriptions, RespondRemovePuzzleSubscriptions,
    RespondToCoinUpdates, RespondToPhUpdates, RespondTransaction, SendTransaction, SpendBundle,
    TransactionAck,
};
use chia_traits::Streamable;
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    net::TcpStream,
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, warn};

use crate::{ClientError, RateLimiter, V2_RATE_LIMITS, request_map::RequestMap};

#[cfg(any(feature = "native-tls", feature = "rustls"))]
use tokio_tungstenite::Connector;

pub(crate) type WebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Sink = SplitSink<WebSocket, tungstenite::Message>;
type Stream = SplitStream<WebSocket>;
type Response<T, E> = std::result::Result<T, E>;

/// Options for a [`Peer`] connection.
///
/// # Example
///
/// ```
/// use chia_sdk_client::PeerOptions;
///
/// assert_eq!(PeerOptions::default().rate_limit_factor, 0.6);
/// assert!(!PeerOptions::default().mempool_updates);
///
/// // Use up to 90% of the full node's rate limits, and receive mempool updates.
/// let options = PeerOptions {
///     rate_limit_factor: 0.9,
///     mempool_updates: true,
///     ..PeerOptions::default()
/// };
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Copy)]
pub struct PeerOptions {
    /// The fraction of the full node's rate limits ([`V2_RATE_LIMITS`]) that outgoing messages
    /// are allowed to use. Defaults to `0.6`, which leaves room so the full node doesn't
    /// disconnect the wallet for sending too many messages.
    pub rate_limit_factor: f64,

    /// Whether to advertise [`Capability::MempoolUpdates`](crate::Capability::MempoolUpdates)
    /// in the handshake, as defined in
    /// [CHIP-26](https://github.com/Chia-Network/chips/blob/main/CHIPs/chip-0026.md).
    /// Defaults to `false`.
    ///
    /// If the full node also supports it, it sends `MempoolItemsAdded` and
    /// `MempoolItemsRemoved` messages to the receiver for mempool transactions that match the
    /// wallet's puzzle hash and coin subscriptions. That includes the transactions already in
    /// the mempool when a subscription is added.
    ///
    /// This only affects the handshake sent by `connect_peer` and `Client::connect`.
    /// `Peer::connect` and [`Peer::from_websocket`] don't send a handshake, so they ignore it.
    pub mempool_updates: bool,

    /// Time to wait for a reply after sending a request. Defaults to 60 seconds.
    pub request_timeout: Duration,

    /// Time allowed separately for connection setup and the wallet handshake.
    /// Defaults to 30 seconds per stage.
    pub handshake_timeout: Duration,

    /// Maximum queued notifications, from 1 to Tokio's semaphore permit limit.
    /// Defaults to 1024. Overflow disconnects the peer.
    pub notification_capacity: usize,
}

impl PeerOptions {
    fn validate(&self) -> Result<(), ClientError> {
        if !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.notification_capacity) {
            return Err(ClientError::InvalidNotificationCapacity);
        }
        Ok(())
    }
}

impl Default for PeerOptions {
    fn default() -> Self {
        Self {
            rate_limit_factor: 0.6,
            mempool_updates: false,
            request_timeout: Duration::from_mins(1),
            handshake_timeout: Duration::from_secs(30),
            notification_capacity: 1024,
        }
    }
}

/// A connection to a Chia full node using the wallet protocol over a websocket.
///
/// A background task reads incoming messages. Responses to requests made with methods
/// like [`Peer::request_coin_state`] are returned from those methods, and every other message
/// (such as `CoinStateUpdate` or `NewPeakWallet`) is sent to the [`mpsc::Receiver`] that's
/// returned when the peer is created.
///
/// Keep reading from that receiver, or drop it to ignore notifications. A notification
/// arriving when the queue is full disconnects the peer. Reconnect and refresh subscriptions
/// after a disconnect. See [`PeerOptions::notification_capacity`].
///
/// Outgoing messages are rate limited according to [`PeerOptions::rate_limit_factor`]. If a
/// message would exceed the limits, sending it waits until the next rate limit period.
///
/// The response deadline ([`PeerOptions::request_timeout`]) starts after sending. A timeout
/// returns [`ClientError::RequestTimeout`]. Late replies to abandoned requests are discarded.
///
/// [`Peer`] is cheap to clone, and clones share the same connection. The background task is
/// stopped when the last clone is dropped.
///
/// # Example
///
/// This example is `no_run` because it connects to a live testnet11 peer.
///
/// ```no_run
/// # #[cfg(feature = "rustls")]
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use chia_protocol::{Bytes32, CoinStateFilters};
/// use chia_sdk_client::{Peer, PeerOptions, connect_peer, create_rustls_connector, load_ssl_cert};
/// use chia_sdk_types::TESTNET11_CONSTANTS;
///
/// let cert = load_ssl_cert("wallet.crt", "wallet.key")?;
/// let connector = create_rustls_connector(&cert)?;
///
/// // Performs the wallet protocol handshake after connecting.
/// let (peer, mut receiver) = connect_peer(
///     "testnet11".to_string(),
///     connector,
///     "127.0.0.1:58444".parse()?,
///     PeerOptions::default(),
/// )
/// .await?;
///
/// let puzzle_hash = Bytes32::new([0; 32]);
/// let response = peer
///     .request_puzzle_state(
///         vec![puzzle_hash],
///         None,
///         TESTNET11_CONSTANTS.genesis_challenge,
///         CoinStateFilters::new(true, true, true, 0),
///         true,
///     )
///     .await?;
///
/// match response {
///     Ok(state) => println!("Found {} coins", state.coin_states.len()),
///     Err(rejection) => println!("Rejected: {:?}", rejection.reason),
/// }
///
/// // Since `subscribe_when_finished` was true, updates are sent to the receiver.
/// while let Some(message) = receiver.recv().await {
///     println!("Received {:?}", message.msg_type);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Peer(Arc<PeerInner>);

#[derive(Debug)]
struct PeerInner {
    sink: Arc<Mutex<Option<Sink>>>,
    request_timeout: Duration,
    inbound_handle: JoinHandle<()>,
    requests: Arc<RequestMap>,
    socket_addr: SocketAddr,
    outbound_rate_limiter: Mutex<RateLimiter>,
}

impl Peer {
    /// Opens a websocket connection to a peer at `wss://{socket_addr}/ws`.
    ///
    /// This doesn't perform the wallet protocol handshake, so most callers should use
    /// [`connect_peer`](crate::connect_peer) instead, or send a
    /// [`Handshake`](chia_protocol::Handshake) before making requests.
    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    pub async fn connect(
        socket_addr: SocketAddr,
        connector: Connector,
        options: PeerOptions,
    ) -> Result<(Self, mpsc::Receiver<Message>), ClientError> {
        Self::connect_full_uri(&format!("wss://{socket_addr}/ws"), connector, options).await
    }

    /// Opens a websocket connection to a peer using its full websocket URI, for example
    /// `wss://127.0.0.1:8444/ws`.
    ///
    /// Like [`Peer::connect`], this doesn't perform the wallet protocol handshake.
    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    pub async fn connect_full_uri(
        uri: &str,
        connector: Connector,
        options: PeerOptions,
    ) -> Result<(Self, mpsc::Receiver<Message>), ClientError> {
        let ws = Self::open_websocket(uri, connector, options).await?;
        Self::from_websocket(ws, options)
    }

    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    pub(crate) async fn open_websocket(
        uri: &str,
        connector: Connector,
        options: PeerOptions,
    ) -> Result<WebSocket, ClientError> {
        options.validate()?;
        let (ws, _) = tokio::time::timeout(
            options.handshake_timeout,
            tokio_tungstenite::connect_async_tls_with_config(uri, None, false, Some(connector)),
        )
        .await
        .map_err(|_| ClientError::HandshakeTimeout)??;
        Ok(ws)
    }

    /// Creates a peer from an existing websocket connection, and returns it with the receiver
    /// for messages that aren't responses to requests.
    ///
    /// The underlying stream can be plain TCP, or TLS from an enabled TLS feature. Otherwise,
    /// [`ClientError::UnsupportedTls`] is returned. Full nodes only accept TLS connections.
    ///
    /// # Panics
    ///
    /// Panics if called outside of a Tokio runtime, since it spawns the background task.
    pub fn from_websocket(
        ws: WebSocket,
        options: PeerOptions,
    ) -> Result<(Self, mpsc::Receiver<Message>), ClientError> {
        Self::start(ws, options, None)
    }

    pub(crate) fn start(
        ws: WebSocket,
        options: PeerOptions,
        handshake: Option<oneshot::Sender<Message>>,
    ) -> Result<(Self, mpsc::Receiver<Message>), ClientError> {
        options.validate()?;
        let socket_addr = match ws.get_ref() {
            #[cfg(feature = "native-tls")]
            MaybeTlsStream::NativeTls(tls) => {
                let tls_stream = tls.get_ref();
                let tcp_stream = tls_stream.get_ref().get_ref();
                tcp_stream.peer_addr()?
            }
            #[cfg(feature = "rustls")]
            MaybeTlsStream::Rustls(tls) => {
                let (tcp_stream, _) = tls.get_ref();
                tcp_stream.peer_addr()?
            }
            MaybeTlsStream::Plain(plain) => plain.peer_addr()?,
            _ => return Err(ClientError::UnsupportedTls),
        };

        let (sink, stream) = ws.split();
        let sink = Arc::new(Mutex::new(Some(sink)));
        let inbound_sink = sink.clone();
        let (sender, receiver) = mpsc::channel(options.notification_capacity);

        let requests = Arc::new(RequestMap::new());
        let requests_clone = requests.clone();

        let inbound_handle = tokio::spawn(async move {
            tokio::select! {
                () = requests_clone.closed() => {}
                result = handle_inbound_messages(stream, &sender, &requests_clone, handshake) => {
                    if let Err(error) = result {
                        debug!("Error handling message: {error}");
                    }
                }
            }
            requests_clone.close().await;
            drop(sender);
            close_sink(&inbound_sink).await.ok();
        });

        let peer = Self(Arc::new(PeerInner {
            sink,
            request_timeout: options.request_timeout,
            inbound_handle,
            requests,
            socket_addr,
            outbound_rate_limiter: Mutex::new(RateLimiter::new(
                false,
                60,
                options.rate_limit_factor,
                V2_RATE_LIMITS.clone(),
            )),
        }));

        Ok((peer, receiver))
    }

    /// Whether the connection has closed, including a local close by another clone.
    pub fn is_closed(&self) -> bool {
        self.0.requests.is_closed()
    }

    /// The IP address and port of the peer.
    pub fn socket_addr(&self) -> SocketAddr {
        self.0.socket_addr
    }

    /// Submits a spend bundle to the peer's mempool with `SendTransaction`.
    ///
    /// The [`TransactionAck`] says whether the transaction was accepted, and the error if
    /// it wasn't. Acceptance doesn't mean that the transaction has been confirmed.
    pub async fn send_transaction(
        &self,
        spend_bundle: SpendBundle,
    ) -> Result<TransactionAck, ClientError> {
        self.request_infallible(SendTransaction::new(spend_bundle))
            .await
    }

    /// Requests the state of coins with the given puzzle hashes with `RequestPuzzleState`.
    ///
    /// Only coins that changed after `previous_height` are returned, or all coins if it's
    /// [`None`]. The `header_hash` must be the header hash of the block at `previous_height`,
    /// or the genesis challenge if it's [`None`], so the peer can detect reorgs. The `filters`
    /// choose which coins are included.
    ///
    /// Large results are split into pages. If the response's `is_finished` is `false`, request
    /// the next page with the response's `height` and `header_hash`. If
    /// `subscribe_when_finished` is `true`, the peer subscribes to updates for the puzzle
    /// hashes once the last page is sent, and sends them to the receiver.
    pub async fn request_puzzle_state(
        &self,
        puzzle_hashes: Vec<Bytes32>,
        previous_height: Option<u32>,
        header_hash: Bytes32,
        filters: CoinStateFilters,
        subscribe_when_finished: bool,
    ) -> Result<Response<RespondPuzzleState, RejectPuzzleState>, ClientError> {
        self.request_fallible(RequestPuzzleState::new(
            puzzle_hashes,
            previous_height,
            header_hash,
            filters,
            subscribe_when_finished,
        ))
        .await
    }

    /// Requests the state of the given coins with `RequestCoinState`.
    ///
    /// Only coins that changed after `previous_height` are returned, or all of them if it's
    /// [`None`]. The `header_hash` must be the header hash of the block at `previous_height`,
    /// or the genesis challenge if it's [`None`]. If `subscribe` is `true`, the peer also
    /// sends updates for the coins to the receiver.
    pub async fn request_coin_state(
        &self,
        coin_ids: Vec<Bytes32>,
        previous_height: Option<u32>,
        header_hash: Bytes32,
        subscribe: bool,
    ) -> Result<Response<RespondCoinState, RejectCoinState>, ClientError> {
        self.request_fallible(RequestCoinState::new(
            coin_ids,
            previous_height,
            header_hash,
            subscribe,
        ))
        .await
    }

    /// Subscribes to updates for coins with the given puzzle hashes with `RegisterForPhUpdates`,
    /// and returns the state of those coins that changed since `min_height`.
    ///
    /// Later updates are sent to the receiver as `CoinStateUpdate` messages. Prefer
    /// [`Peer::request_puzzle_state`], which supports paging.
    pub async fn register_for_ph_updates(
        &self,
        puzzle_hashes: Vec<Bytes32>,
        min_height: u32,
    ) -> Result<RespondToPhUpdates, ClientError> {
        self.request_infallible(RegisterForPhUpdates::new(puzzle_hashes, min_height))
            .await
    }

    /// Subscribes to updates for the given coins with `RegisterForCoinUpdates`, and returns
    /// the state of those coins that changed since `min_height`.
    ///
    /// Later updates are sent to the receiver as `CoinStateUpdate` messages.
    pub async fn register_for_coin_updates(
        &self,
        coin_ids: Vec<Bytes32>,
        min_height: u32,
    ) -> Result<RespondToCoinUpdates, ClientError> {
        self.request_infallible(RegisterForCoinUpdates::new(coin_ids, min_height))
            .await
    }

    /// Unsubscribes from updates for the given puzzle hashes, or from all puzzle hashes if
    /// `puzzle_hashes` is [`None`].
    pub async fn remove_puzzle_subscriptions(
        &self,
        puzzle_hashes: Option<Vec<Bytes32>>,
    ) -> Result<RespondRemovePuzzleSubscriptions, ClientError> {
        self.request_infallible(RequestRemovePuzzleSubscriptions::new(puzzle_hashes))
            .await
    }

    /// Unsubscribes from updates for the given coins, or from all coins if `coin_ids` is
    /// [`None`].
    pub async fn remove_coin_subscriptions(
        &self,
        coin_ids: Option<Vec<Bytes32>>,
    ) -> Result<RespondRemoveCoinSubscriptions, ClientError> {
        self.request_infallible(RequestRemoveCoinSubscriptions::new(coin_ids))
            .await
    }

    /// Requests the spend bundle with the given transaction id from the peer's mempool with
    /// `RequestTransaction`.
    pub async fn request_transaction(
        &self,
        transaction_id: Bytes32,
    ) -> Result<RespondTransaction, ClientError> {
        self.request_infallible(RequestTransaction::new(transaction_id))
            .await
    }

    /// Requests the puzzle reveal and solution of a spent coin with `RequestPuzzleSolution`.
    ///
    /// The `height` must be the height of the block that spent the coin, otherwise the request
    /// is rejected.
    pub async fn request_puzzle_and_solution(
        &self,
        coin_id: Bytes32,
        height: u32,
    ) -> Result<Response<PuzzleSolutionResponse, RejectPuzzleSolution>, ClientError> {
        match self
            .request_fallible::<RespondPuzzleSolution, _, _>(RequestPuzzleSolution::new(
                coin_id, height,
            ))
            .await?
        {
            Ok(response) => Ok(Ok(response.response)),
            Err(rejection) => Ok(Err(rejection)),
        }
    }

    /// Requests the state of the coins created by spending the given coin with
    /// `RequestChildren`.
    pub async fn request_children(&self, coin_id: Bytes32) -> Result<RespondChildren, ClientError> {
        self.request_infallible(RequestChildren::new(coin_id)).await
    }

    /// Requests the addresses of other full nodes that the peer knows about with
    /// `RequestPeers`.
    pub async fn request_peers(&self) -> Result<RespondPeers, ClientError> {
        self.request_infallible(RequestPeers::new()).await
    }

    /// Sends a message to the peer without a request id, and doesn't wait for a response.
    pub async fn send<T>(&self, body: T) -> Result<(), ClientError>
    where
        T: Streamable + ChiaProtocolMessage,
    {
        self.send_raw(Message {
            msg_type: T::msg_type(),
            id: None,
            data: body.to_bytes()?.into(),
        })
        .await?;

        Ok(())
    }

    /// Sends a request to the peer and waits for a response of type `T` or a rejection of
    /// type `E`.
    ///
    /// Returns [`ClientError::InvalidResponse`] if the peer responds with any other message type.
    pub async fn request_fallible<T, E, B>(&self, body: B) -> Result<Response<T, E>, ClientError>
    where
        T: Streamable + ChiaProtocolMessage,
        E: Streamable + ChiaProtocolMessage,
        B: Streamable + ChiaProtocolMessage,
    {
        let message = self.request_raw(body).await?;
        if message.msg_type != T::msg_type() && message.msg_type != E::msg_type() {
            return Err(ClientError::InvalidResponse(
                vec![T::msg_type(), E::msg_type()],
                message.msg_type,
            ));
        }
        if message.msg_type == T::msg_type() {
            Ok(Ok(T::from_bytes(&message.data)?))
        } else {
            Ok(Err(E::from_bytes(&message.data)?))
        }
    }

    /// Sends a request to the peer and waits for a response of type `T`.
    ///
    /// Returns [`ClientError::InvalidResponse`] if the peer responds with any other message type.
    pub async fn request_infallible<T, B>(&self, body: B) -> Result<T, ClientError>
    where
        T: Streamable + ChiaProtocolMessage,
        B: Streamable + ChiaProtocolMessage,
    {
        let message = self.request_raw(body).await?;
        if message.msg_type != T::msg_type() {
            return Err(ClientError::InvalidResponse(
                vec![T::msg_type()],
                message.msg_type,
            ));
        }
        Ok(T::from_bytes(&message.data)?)
    }

    /// Sends a request to the peer and returns the response message without parsing it.
    ///
    /// The request is assigned an unused request id, and the response is matched to it by id.
    pub async fn request_raw<T>(&self, body: T) -> Result<Message, ClientError>
    where
        T: Streamable + ChiaProtocolMessage,
    {
        let mut message = Message {
            msg_type: T::msg_type(),
            id: None,
            data: body.to_bytes()?.into(),
        };

        let receiver = tokio::select! {
            biased;
            () = self.0.requests.closed() => return Err(ClientError::ConnectionClosed),
            result = self.send_request(&mut message) => result?,
        };
        tokio::time::timeout(self.0.request_timeout, receiver)
            .await
            .map_err(|_| ClientError::RequestTimeout)?
            .map_err(|_| ClientError::ConnectionClosed)
    }

    async fn send_request(
        &self,
        message: &mut Message,
    ) -> Result<oneshot::Receiver<Message>, ClientError> {
        // Waiting for the rate limit comes after this, so that requests which had to wait for an id
        // aren't all sent at once.
        let permit = self.0.requests.reserve().await;
        self.wait_for_rate_limit(message).await;
        let mut guard = self.0.sink.lock().await;
        let sink = guard.as_mut().ok_or(ClientError::ConnectionClosed)?;

        // The id is assigned right before sending, since it stays reserved until there's a reply, and
        // there won't be one if the request is dropped before it's sent.
        let (sender, receiver) = oneshot::channel();
        let id = self
            .0
            .requests
            .insert(permit, sender)
            .await
            .ok_or(ClientError::ConnectionClosed)?;
        message.id = Some(id);
        let result = sink.send(message.to_bytes()?.into()).await;
        drop(guard);

        if let Err(error) = result {
            self.0.requests.remove(id).await;
            return Err(error.into());
        }

        Ok(receiver)
    }

    async fn send_raw(&self, message: Message) -> Result<(), ClientError> {
        tokio::select! {
            biased;
            () = self.0.requests.closed() => Err(ClientError::ConnectionClosed),
            result = async {
                self.wait_for_rate_limit(&message).await;
                self.0.sink.lock().await.as_mut().ok_or(ClientError::ConnectionClosed)?
                    .send(message.to_bytes()?.into()).await?;
                Ok(())
            } => result,
        }
    }

    /// Waits until the message is within the rate limits, and counts it towards them.
    async fn wait_for_rate_limit(&self, message: &Message) {
        while !self
            .0
            .outbound_rate_limiter
            .lock()
            .await
            .handle_message(message)
        {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Closes the websocket connection.
    ///
    /// This affects every clone of the peer, and messages can't be sent afterwards.
    pub async fn close(&self) -> Result<(), ClientError> {
        self.0.requests.close().await;
        close_sink(&self.0.sink).await
    }
}

async fn close_sink(sink: &Mutex<Option<Sink>>) -> Result<(), ClientError> {
    if let Some(mut sink) = sink.lock().await.take() {
        tokio::time::timeout(Duration::from_secs(2), sink.close())
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    }
    Ok(())
}

impl Drop for PeerInner {
    fn drop(&mut self) {
        self.inbound_handle.abort();
    }
}

async fn handle_inbound_messages(
    mut stream: Stream,
    sender: &mpsc::Sender<Message>,
    requests: &RequestMap,
    mut handshake: Option<oneshot::Sender<Message>>,
) -> Result<(), ClientError> {
    use tungstenite::Message::{Binary, Close, Frame, Ping, Pong, Text};

    while let Some(message) = stream.next().await {
        let message = message?;

        match message {
            Frame(..) => unreachable!(),
            Close(..) => break,
            Ping(..) | Pong(..) => {}
            Text(text) => {
                warn!("Received unexpected text message: {text}");
            }
            Binary(binary) => {
                let message = Message::from_bytes(&binary)?;

                let Some(id) = message.id else {
                    // The first message during connect_peer belongs to the handshake,
                    // so a following peak can use the entire notification queue.
                    if let Some(first) = handshake.take() {
                        first.send(message).ok();
                        continue;
                    }
                    if let Err(mpsc::error::TrySendError::Full(_)) = sender.try_send(message) {
                        warn!("Peer notification queue full, disconnecting");
                        break;
                    }
                    continue;
                };

                let Some(request) = requests.remove(id).await else {
                    warn!(
                        "Received {:?} message with untracked id {id}",
                        message.msg_type
                    );
                    return Err(ClientError::UnexpectedMessage(message.msg_type));
                };

                request.send(message);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use chia_protocol::ProtocolMessageTypes;
    use tokio::{net::TcpListener, time::timeout};
    use tokio_tungstenite::{accept_async, connect_async};

    use super::*;
    use crate::request_map::MAX_REQUESTS;

    /// The full node's side of a connection, which answers requests when it's told to.
    pub(crate) struct Node(WebSocketStream<TcpStream>);

    impl Node {
        /// Waits for the request with the given coin id, and returns its request id.
        async fn receive(&mut self, coin_id: Bytes32) -> anyhow::Result<u16> {
            let Some(tungstenite::Message::Binary(data)) = self.0.next().await.transpose()? else {
                anyhow::bail!("expected a binary message");
            };
            let message = Message::from_bytes(&data)?;
            assert_eq!(message.data.as_ref(), coin_id.as_ref());
            message
                .id
                .ok_or_else(|| anyhow::anyhow!("expected a request id"))
        }

        /// Replies with the coin id that was requested, so tests can tell replies apart.
        async fn reply(&mut self, id: u16, coin_id: Bytes32) -> anyhow::Result<()> {
            let message = Message {
                msg_type: ProtocolMessageTypes::RespondChildren,
                id: Some(id),
                data: coin_id.to_vec().into(),
            };
            self.0.send(message.to_bytes()?.into()).await?;
            Ok(())
        }
    }

    pub(crate) async fn connect(
        options: PeerOptions,
    ) -> anyhow::Result<(Peer, mpsc::Receiver<Message>, Node)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let uri = format!("ws://{}", listener.local_addr()?);
        let (client, server) = tokio::join!(connect_async(uri), async {
            let (stream, _) = listener.accept().await?;
            anyhow::Ok(accept_async(stream).await?)
        });
        let (peer, receiver) = Peer::from_websocket(client?.0, options)?;
        Ok((peer, receiver, Node(server?)))
    }

    fn coin_id(byte: u8) -> Bytes32 {
        Bytes32::new([byte; 32])
    }

    fn request(peer: &Peer, coin_id: Bytes32) -> JoinHandle<Result<Message, ClientError>> {
        let peer = peer.clone();
        tokio::spawn(async move { peer.request_raw(RequestChildren::new(coin_id)).await })
    }

    /// Sends a request, and stops waiting for it once the node has received it.
    async fn abandon(peer: &Peer, node: &mut Node, coin_id: Bytes32) -> anyhow::Result<u16> {
        let request = request(peer, coin_id);
        let id = node.receive(coin_id).await?;
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        Ok(id)
    }

    async fn assert_reply(
        request: JoinHandle<Result<Message, ClientError>>,
        coin_id: Bytes32,
    ) -> anyhow::Result<()> {
        let message = timeout(Duration::from_secs(10), request).await???;
        assert_eq!(message.data.as_ref(), coin_id.as_ref());
        Ok(())
    }

    /// The receiver is closed when the background task stops reading messages.
    async fn assert_disconnected(receiver: &mut mpsc::Receiver<Message>) -> anyhow::Result<()> {
        let message = timeout(Duration::from_secs(10), receiver.recv()).await?;
        assert!(message.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_notification_capacity_is_rejected() {
        for notification_capacity in [0, tokio::sync::Semaphore::MAX_PERMITS + 1] {
            let options = PeerOptions {
                notification_capacity,
                ..PeerOptions::default()
            };
            #[cfg(any(feature = "native-tls", feature = "rustls"))]
            assert!(matches!(
                Peer::connect_full_uri("invalid", Connector::Plain, options).await,
                Err(ClientError::InvalidNotificationCapacity)
            ));
            let Err(error) = connect(options).await else {
                panic!("expected invalid capacity")
            };
            assert!(matches!(
                error.downcast_ref::<ClientError>(),
                Some(ClientError::InvalidNotificationCapacity)
            ));
        }
    }

    async fn notify(node: &mut Node) -> anyhow::Result<()> {
        let message = Message {
            msg_type: ProtocolMessageTypes::NewPeakWallet,
            id: None,
            data: vec![1].into(),
        };
        node.0.send(message.to_bytes()?.into()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn notification_overflow_disconnects_and_releases_requests() -> anyhow::Result<()> {
        let options = PeerOptions {
            notification_capacity: 1,
            ..PeerOptions::default()
        };
        let (peer, mut receiver, mut node) = connect(options).await?;
        let first = request(&peer, coin_id(1));
        let id = node.receive(coin_id(1)).await?;
        notify(&mut node).await?;
        node.reply(id, coin_id(1)).await?;
        assert_reply(first, coin_id(1)).await?;
        let waiting = request(&peer, coin_id(2));
        node.receive(coin_id(2)).await?;
        notify(&mut node).await?;
        assert!(matches!(
            timeout(Duration::from_secs(3), waiting).await??,
            Err(ClientError::ConnectionClosed)
        ));
        assert!(peer.is_closed());
        assert!(receiver.recv().await.is_some());
        assert_disconnected(&mut receiver).await?;
        assert!(matches!(
            timeout(Duration::from_secs(3), node.0.next()).await?,
            Some(Ok(tungstenite::Message::Close(_))) | None
        ));
        Ok(())
    }

    #[tokio::test]
    async fn dropped_receiver_does_not_block_responses() -> anyhow::Result<()> {
        let (peer, receiver, mut node) = connect(PeerOptions::default()).await?;
        assert_eq!(receiver.max_capacity(), 1024);
        drop(receiver);
        notify(&mut node).await?;
        let waiting = request(&peer, coin_id(1));
        let id = node.receive(coin_id(1)).await?;
        node.reply(id, coin_id(1)).await?;
        assert_reply(waiting, coin_id(1)).await
    }

    #[tokio::test]
    async fn response_deadline_starts_after_send_and_keeps_late_id() -> anyhow::Result<()> {
        let options = PeerOptions {
            request_timeout: Duration::from_secs(1),
            ..PeerOptions::default()
        };
        let (peer, _, mut node) = connect(options).await?;
        tokio::time::pause();
        let guard = peer.0.sink.lock().await;
        let first = request(&peer, coin_id(1));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(!first.is_finished());
        drop(guard);
        tokio::time::resume();
        let id = timeout(Duration::from_secs(3), node.receive(coin_id(1))).await??;
        assert!(matches!(
            timeout(Duration::from_secs(3), first).await??,
            Err(ClientError::RequestTimeout)
        ));
        let next = request(&peer, coin_id(2));
        let next_id = node.receive(coin_id(2)).await?;
        assert_ne!(id, next_id);
        node.reply(id, coin_id(1)).await?;
        node.reply(next_id, coin_id(2)).await?;
        assert_reply(next, coin_id(2)).await
    }

    #[tokio::test]
    async fn test_late_reply_is_not_given_to_next_request() -> anyhow::Result<()> {
        let (peer, receiver, mut node) = connect(PeerOptions::default()).await?;

        let late = abandon(&peer, &mut node, coin_id(1)).await?;
        let next = request(&peer, coin_id(2));
        let next_id = node.receive(coin_id(2)).await?;

        node.reply(late, coin_id(1)).await?;
        node.reply(next_id, coin_id(2)).await?;
        assert_reply(next, coin_id(2)).await?;

        assert!(!receiver.is_closed());
        Ok(())
    }

    #[tokio::test]
    async fn test_late_replies_out_of_order() -> anyhow::Result<()> {
        let (peer, receiver, mut node) = connect(PeerOptions::default()).await?;

        let first = abandon(&peer, &mut node, coin_id(1)).await?;
        let second = abandon(&peer, &mut node, coin_id(2)).await?;
        let third = request(&peer, coin_id(3));
        let third_id = node.receive(coin_id(3)).await?;
        let fourth = request(&peer, coin_id(4));
        let fourth_id = node.receive(coin_id(4)).await?;

        node.reply(fourth_id, coin_id(4)).await?;
        node.reply(second, coin_id(2)).await?;
        node.reply(third_id, coin_id(3)).await?;
        node.reply(first, coin_id(1)).await?;
        assert_reply(third, coin_id(3)).await?;
        assert_reply(fourth, coin_id(4)).await?;

        // The connection still works after the last late reply.
        let fifth = request(&peer, coin_id(5));
        let fifth_id = node.receive(coin_id(5)).await?;
        node.reply(fifth_id, coin_id(5)).await?;
        assert_reply(fifth, coin_id(5)).await?;

        assert!(!receiver.is_closed());
        Ok(())
    }

    /// Makes a request that can't be sent yet, and stops waiting for it.
    async fn drop_unsent(peer: &Peer) {
        let request = peer.request_raw(RequestChildren::new(coin_id(1)));
        assert!(timeout(Duration::from_millis(50), request).await.is_err());
    }

    #[tokio::test]
    async fn test_request_dropped_before_sending_does_not_reserve_id() -> anyhow::Result<()> {
        // Nothing can be sent with these limits.
        let options = PeerOptions {
            rate_limit_factor: 0.0,
            ..PeerOptions::default()
        };
        let (peer, _receiver, _node) = connect(options).await?;
        drop_unsent(&peer).await;
        assert_eq!(peer.0.requests.len().await, 0);

        // Another message is still being sent.
        let (peer, _receiver, _node) = connect(PeerOptions::default()).await?;
        let sink = peer.0.sink.lock().await;
        drop_unsent(&peer).await;
        drop(sink);
        assert_eq!(peer.0.requests.len().await, 0);
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_wakes_id_waiters() -> anyhow::Result<()> {
        let (peer, mut receiver, mut node) = connect(PeerOptions::default()).await?;
        let mut permits = Vec::new();
        for _ in 0..MAX_REQUESTS {
            permits.push(peer.0.requests.reserve().await);
        }
        let waiting = request(&peer, coin_id(1));
        tokio::task::yield_now().await;
        node.0.close(None).await?;
        assert_disconnected(&mut receiver).await?;
        assert!(matches!(
            timeout(Duration::from_secs(2), waiting).await??,
            Err(ClientError::ConnectionClosed)
        ));
        assert!(matches!(
            peer.send(RequestPeers {}).await,
            Err(ClientError::ConnectionClosed)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn local_close_fails_pending_and_new_requests() -> anyhow::Result<()> {
        let (peer, mut receiver, mut node) = connect(PeerOptions::default()).await?;
        let waiting = request(&peer, coin_id(1));
        node.receive(coin_id(1)).await?;
        peer.clone().close().await?;
        assert!(matches!(
            timeout(Duration::from_secs(2), waiting).await??,
            Err(ClientError::ConnectionClosed)
        ));
        assert_disconnected(&mut receiver).await?;
        let result = peer.request_raw(RequestChildren::new(coin_id(2))).await;
        assert!(matches!(result, Err(ClientError::ConnectionClosed)));
        Ok(())
    }

    #[tokio::test]
    async fn test_request_that_fails_to_send_does_not_reserve_id() -> anyhow::Result<()> {
        let (peer, _receiver, _node) = connect(PeerOptions::default()).await?;
        peer.0.sink.lock().await.as_mut().unwrap().close().await?;
        let result = peer.request_raw(RequestChildren::new(coin_id(1))).await;
        assert!(matches!(result, Err(ClientError::WebSocket(..))));
        assert_eq!(peer.0.requests.len().await, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_request_waiting_for_id_does_not_count_towards_rate_limit() -> anyhow::Result<()> {
        // This is only enough for one request.
        let frequency = V2_RATE_LIMITS.tx[&ProtocolMessageTypes::RequestChildren].frequency;
        let options = PeerOptions {
            rate_limit_factor: 1.0 / frequency,
            ..PeerOptions::default()
        };
        let (peer, _receiver, _node) = connect(options).await?;

        let mut permits = Vec::new();
        for _ in 0..MAX_REQUESTS {
            permits.push(peer.0.requests.reserve().await);
        }
        drop_unsent(&peer).await;

        let message = Message {
            msg_type: ProtocolMessageTypes::RequestChildren,
            id: None,
            data: coin_id(1).to_vec().into(),
        };
        let mut rate_limiter = peer.0.outbound_rate_limiter.lock().await;
        assert!(rate_limiter.handle_message(&message));
        Ok(())
    }

    #[tokio::test]
    async fn test_reply_that_was_never_requested_disconnects() -> anyhow::Result<()> {
        let (peer, mut receiver, mut node) = connect(PeerOptions::default()).await?;

        let id = abandon(&peer, &mut node, coin_id(1)).await?;
        node.reply(id.wrapping_add(1), coin_id(1)).await?;

        assert_disconnected(&mut receiver).await
    }

    #[tokio::test]
    async fn test_second_reply_disconnects() -> anyhow::Result<()> {
        let (peer, mut receiver, mut node) = connect(PeerOptions::default()).await?;

        let first = request(&peer, coin_id(1));
        let id = node.receive(coin_id(1)).await?;
        node.reply(id, coin_id(1)).await?;
        assert_reply(first, coin_id(1)).await?;

        // The next request doesn't take over the id, so it can't get the extra reply.
        let next = request(&peer, coin_id(2));
        assert_ne!(node.receive(coin_id(2)).await?, id);
        node.reply(id, coin_id(1)).await?;

        assert_disconnected(&mut receiver).await?;
        assert!(matches!(
            timeout(Duration::from_secs(2), next).await??,
            Err(ClientError::ConnectionClosed)
        ));
        assert!(peer.is_closed());
        assert!(matches!(
            timeout(Duration::from_secs(2), node.0.next()).await?,
            Some(Ok(tungstenite::Message::Close(_))) | None
        ));
        Ok(())
    }
}
