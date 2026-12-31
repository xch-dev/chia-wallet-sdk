#[cfg(any(feature = "native-tls", feature = "rustls"))]
mod inner {
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicU32, AtomicU64, Ordering},
        },
        time::Duration,
    };

    use chia_sdk_coinset::ChiaRpcClient;
    use futures_util::{
        SinkExt, StreamExt,
        stream::{SplitSink, SplitStream},
    };
    use serde::{Serialize, de::DeserializeOwned};
    use tokio::{
        net::TcpStream,
        sync::{Mutex, broadcast, oneshot, watch},
        task::JoinHandle,
    };
    use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
    use tracing::{debug, error, info, warn};

    use crate::{DaemonError, DaemonEvent, WebsocketRequest, WebsocketResponse};

    type WebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
    type Sink = SplitSink<WebSocket, tungstenite::Message>;
    type Stream = SplitStream<WebSocket>;

    type Pending = std::sync::Mutex<HashMap<String, oneshot::Sender<serde_json::Value>>>;

    struct PendingRequest<'a> {
        pending: &'a Pending,
        id: String,
    }

    impl Drop for PendingRequest<'_> {
        fn drop(&mut self) {
            self.pending.lock().unwrap().remove(&self.id);
        }
    }

    static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn next_request_id() -> String {
        REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed).to_string()
    }

    /// A websocket client for the Chia daemon, which routes requests to the services it runs.
    ///
    /// [`ChiaRpcClient`] is implemented by sending each RPC request to the `chia_full_node`
    /// service, so the full node RPC methods can be used through the daemon.
    ///
    /// A background task reads messages from the daemon. Responses are matched to requests by
    /// id, and every other message is broadcast to the receivers returned by
    /// [`DaemonClient::subscribe`].
    ///
    /// If the connection fails, the client reconnects with exponential backoff, from 1 second
    /// up to 30 seconds between attempts, and registers its services again. Pending requests
    /// fail with [`DaemonError::ReceiveFailed`], and new requests fail with
    /// [`DaemonError::ConnectionClosed`] until it reconnects. If the daemon closes the
    /// connection cleanly, the client doesn't reconnect.
    ///
    /// [`DaemonClient`] is cheap to clone, and clones share the same connection.
    ///
    /// # Example
    ///
    /// This example is `no_run` because it connects to a Chia daemon running locally.
    ///
    /// ```no_run
    /// # #[cfg(feature = "rustls")]
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// use std::time::Duration;
    ///
    /// use chia_sdk_client::{create_rustls_connector, load_ssl_cert};
    /// use chia_sdk_coinset::ChiaRpcClient;
    /// use chia_sdk_daemon::DaemonClient;
    ///
    /// // Use the daemon's existing certificate from `config/ssl/daemon` in the Chia root
    /// // directory. Note that `load_ssl_cert` generates new files if these can't be read.
    /// let cert = load_ssl_cert("private_daemon.crt", "private_daemon.key")?;
    /// let connector = create_rustls_connector(&cert)?;
    ///
    /// let client =
    ///     DaemonClient::connect("wss://localhost:55400", connector, Duration::from_secs(30)).await?;
    ///
    /// let response = client.get_blockchain_state().await?;
    /// if let Some(state) = response.blockchain_state {
    ///     println!("Peak height: {}", state.peak.height);
    /// }
    ///
    /// let mut events = client.subscribe("wallet_ui").await?;
    /// while let Ok(event) = events.recv().await {
    ///     println!("{} from {}", event.command, event.origin);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[derive(Debug)]
    pub struct DaemonClient(Arc<DaemonClientInner>, Arc<Reader>);

    impl Clone for DaemonClient {
        fn clone(&self) -> Self {
            Self(self.0.clone(), self.1.clone())
        }
    }

    // Only public handles own the task. The task itself owns just the shared state.
    #[derive(Debug)]
    struct Reader(JoinHandle<()>);

    impl Drop for Reader {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

    struct DaemonClientInner {
        base_url: String,
        origin: String,
        writer: Mutex<()>,
        sink: std::sync::Mutex<Option<Sink>>,
        pending: Arc<Pending>,
        event_tx: broadcast::Sender<DaemonEvent>,
        timeout: Duration,
        connector: Connector,
        subscriptions: Mutex<Vec<String>>,
        connected: watch::Sender<bool>,
        max_reconnect_attempts: AtomicU32,
        disconnect_tx: broadcast::Sender<()>,
        reconnect_tx: broadcast::Sender<()>,
        /// Set by [`DaemonClient::close`], so that the client doesn't reconnect afterwards.
        closing: watch::Sender<bool>,
        closed: watch::Sender<bool>,
    }

    impl std::fmt::Debug for DaemonClientInner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("DaemonClientInner")
                .field("base_url", &self.base_url)
                .field("origin", &self.origin)
                .field("timeout", &self.timeout)
                .finish_non_exhaustive()
        }
    }

    impl DaemonClient {
        /// Connects to the Chia daemon over WSS, such as `wss://localhost:55400`.
        ///
        /// The `connector` should be built from TLS helpers in `chia-sdk-client`
        /// (e.g. `create_native_tls_connector` or `create_rustls_connector`)
        /// using the daemon's SSL certificate and key.
        ///
        /// The `timeout` applies to each request. Once connected, the client registers itself
        /// with the daemon under a unique origin name, so that responses are routed to it.
        ///
        /// # Panics
        ///
        /// Panics if called outside of a Tokio runtime, since it spawns the background task.
        pub async fn connect(
            url: &str,
            connector: Connector,
            timeout: Duration,
        ) -> Result<Self, DaemonError> {
            let (ws, _) = tokio_tungstenite::connect_async_tls_with_config(
                url,
                None,
                false,
                Some(connector.clone()),
            )
            .await?;

            let (sink, stream) = ws.split();

            let pending: Arc<Pending> = Arc::default();
            let (event_tx, _) = broadcast::channel::<DaemonEvent>(256);

            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let origin = format!("chia-wallet-sdk-{nanos}");

            let (connected_tx, _) = watch::channel(true);
            let (disconnect_tx, _) = broadcast::channel::<()>(16);
            let (reconnect_tx, _) = broadcast::channel::<()>(16);
            let (closing_tx, _) = watch::channel(false);
            let (closed_tx, _) = watch::channel(false);

            let inner = Arc::new(DaemonClientInner {
                base_url: url.to_string(),
                origin,
                writer: Mutex::new(()),
                sink: std::sync::Mutex::new(Some(sink)),
                pending,
                event_tx,
                timeout,
                connector,
                subscriptions: Mutex::new(Vec::new()),
                connected: connected_tx,
                max_reconnect_attempts: AtomicU32::new(u32::MAX),
                disconnect_tx,
                reconnect_tx,
                closing: closing_tx,
                closed: closed_tx,
            });

            let client = Self(
                inner.clone(),
                Arc::new(Reader(tokio::spawn(Self::read(inner, stream)))),
            );
            client.subscribe(&client.0.origin).await?;

            Ok(client)
        }

        /// Returns a receiver for daemon events (e.g. metrics, state changes).
        ///
        /// Calling `subscribe` also sends a `register_service` command to the daemon
        /// for the given service name, so that the daemon will forward events for
        /// that service to this client. Each service is only registered once, and is
        /// registered again after reconnecting.
        ///
        /// Every receiver gets every event, regardless of which service it was subscribed
        /// with. The receiver lags and skips events if more than 256 are waiting in it.
        pub async fn subscribe(
            &self,
            service: &str,
        ) -> Result<broadcast::Receiver<DaemonEvent>, DaemonError> {
            let mut subs = self.lock_connected(&self.0.subscriptions).await?;
            if !self.is_usable() {
                return Err(DaemonError::ConnectionClosed);
            }
            if !subs.iter().any(|s| s == service) {
                self.register_service(service).await?;
                subs.push(service.to_string());
            }

            Ok(self.0.event_tx.subscribe())
        }

        async fn register_service(&self, service: &str) -> Result<(), DaemonError> {
            if !self.is_usable() {
                return Err(DaemonError::ConnectionClosed);
            }

            let request_id = next_request_id();

            let request = WebsocketRequest {
                command: "register_service".to_string(),
                ack: false,
                origin: self.0.origin.clone(),
                destination: "daemon".to_string(),
                request_id,
                data: serde_json::json!({ "service": service }),
            };

            let msg = serde_json::to_string(&request)?;
            let permit = self.lock_connected(&self.0.writer).await?;
            self.write(&permit, msg).await
        }

        async fn lock_connected<'a, T>(
            &self,
            lock: &'a Mutex<T>,
        ) -> Result<tokio::sync::MutexGuard<'a, T>, DaemonError> {
            let mut connected = self.0.connected.subscribe();
            if !self.is_usable() {
                return Err(DaemonError::ConnectionClosed);
            }
            tokio::select! {
                biased;
                _ = connected.changed() => Err(DaemonError::ConnectionClosed),
                guard = lock.lock() => Ok(guard),
            }
        }

        // Serialize writes, but hold the socket lock for only one poll at a
        // time. Shutdown can then take the socket even if the caller stops
        // polling a backpressured send while retaining its future.
        async fn write(
            &self,
            _permit: &tokio::sync::MutexGuard<'_, ()>,
            msg: String,
        ) -> Result<(), DaemonError> {
            let mut connected = self.0.connected.subscribe();
            if !self.is_usable() {
                return Err(DaemonError::ConnectionClosed);
            }
            let mut frame = Some(tungstenite::Message::Text(msg.into()));
            let send = std::future::poll_fn(|cx| {
                let mut socket = self.0.sink.lock().unwrap();
                let sink = socket.as_mut().ok_or(DaemonError::ConnectionClosed)?;
                if frame.is_some() {
                    std::task::ready!(sink.poll_ready_unpin(cx))
                        .map_err(|_| DaemonError::SendFailed)?;
                    sink.start_send_unpin(frame.take().unwrap())
                        .map_err(|_| DaemonError::SendFailed)?;
                }
                sink.poll_flush_unpin(cx)
                    .map_err(|_| DaemonError::SendFailed)
            });
            tokio::select! {
                _ = connected.changed() => Err(DaemonError::ReceiveFailed),
                result = send => result,
            }
        }

        /// Stops all clones, fails outstanding requests and attempts to flush a close
        /// frame for up to one second. No reply from the peer is required.
        ///
        /// Dropping the final client also stops the background task without a handshake.
        /// Raw broadcast receivers do not keep the connection alive.
        pub async fn close(&self) -> Result<(), DaemonError> {
            self.0.closing.send_replace(true);
            self.closed().await;
            Ok(())
        }

        /// Whether requests can be sent, because the client is connected and isn't closing.
        fn is_usable(&self) -> bool {
            let closing = *self.0.closing.borrow();
            !closing && *self.0.connected.borrow()
        }

        /// Returns a receiver that fires when the connection is lost unexpectedly, before the
        /// client tries to reconnect.
        pub fn on_disconnect(&self) -> broadcast::Receiver<()> {
            self.0.disconnect_tx.subscribe()
        }

        /// Returns a receiver that fires when the connection is re-established after a disconnect.
        pub fn on_reconnect(&self) -> broadcast::Receiver<()> {
            self.0.reconnect_tx.subscribe()
        }

        /// Waits until the client has stopped for good, because the connection was closed
        /// cleanly (by [`DaemonClient::close`] or by the daemon) or reconnecting gave up.
        ///
        /// Once this happens, requests fail with [`DaemonError::ConnectionClosed`], and no more
        /// events are received.
        pub async fn closed(&self) {
            let mut closed = self.0.closed.subscribe();
            closed.wait_for(|closed| *closed).await.ok();
        }

        /// Sets the maximum number of reconnection attempts before giving up.
        /// `None` means unlimited (the default).
        pub fn set_max_reconnect_attempts(&self, max: Option<u32>) {
            self.0
                .max_reconnect_attempts
                .store(max.unwrap_or(u32::MAX), Ordering::Relaxed);
        }

        async fn send_request<R>(
            &self,
            command: &str,
            destination: &str,
            data: serde_json::Value,
        ) -> Result<R, DaemonError>
        where
            R: DeserializeOwned + Send,
        {
            if !self.is_usable() {
                return Err(DaemonError::ConnectionClosed);
            }

            let request = WebsocketRequest {
                command: command.to_string(),
                ack: false,
                origin: self.0.origin.clone(),
                destination: destination.to_string(),
                request_id: next_request_id(),
                data,
            };

            let msg = serde_json::to_string(&request)?;
            let permit = self.lock_connected(&self.0.writer).await?;
            let (tx, rx) = oneshot::channel();
            {
                // Serialize insertion with the disconnect drain. Holding the sink
                // keeps a reconnect from swapping connections under this request.
                let mut pending = self.0.pending.lock().unwrap();
                if !self.is_usable() {
                    return Err(DaemonError::ConnectionClosed);
                }
                pending.insert(request.request_id.clone(), tx);
            }
            let _guard = PendingRequest {
                pending: &self.0.pending,
                id: request.request_id,
            };
            self.write(&permit, msg).await?;
            drop(permit);

            let value = tokio::time::timeout(self.0.timeout, rx)
                .await
                .map_err(|_| DaemonError::Timeout(self.0.timeout))?
                .map_err(|_| DaemonError::ReceiveFailed)?;

            Ok(serde_json::from_value(value)?)
        }

        async fn read(inner: Arc<DaemonClientInner>, mut stream: Stream) {
            let mut closing = inner.closing.subscribe();
            loop {
                let result = tokio::select! {
                    biased;
                    _ = closing.wait_for(|stop| *stop) => break,
                    result = handle_inbound_messages(stream, inner.pending.clone(), inner.event_tx.clone()) => result,
                };
                if result.is_ok() || *closing.borrow() {
                    break;
                }
                debug!("Daemon connection lost: {result:?}");
                let reconnect = tokio::select! {
                    biased;
                    _ = closing.wait_for(|stop| *stop) => break,
                    result = Self::reconnect(&inner) => result,
                };
                match reconnect {
                    Ok(next) => stream = next,
                    Err(DaemonError::ConnectionClosed) => break,
                    Err(e) => {
                        error!("Reconnection failed permanently: {e}");
                        break;
                    }
                }
            }

            inner.connected.send_replace(false);
            inner.pending.lock().unwrap().clear();
            // Flush a local close or tungstenite's queued reply, then drop both
            // halves even when the peer never responds.
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
                let sink = inner.sink.lock().unwrap().take();
                if let Some(mut sink) = sink {
                    sink.close().await.ok();
                }
            })
            .await;
            inner.closed.send_replace(true);
        }

        async fn reconnect(inner: &DaemonClientInner) -> Result<Stream, DaemonError> {
            inner.connected.send_replace(false);

            // Drain all pending requests so callers get immediate ReceiveFailed
            // instead of hanging until their individual timeouts expire.
            inner.pending.lock().unwrap().clear();

            inner.disconnect_tx.send(()).ok();

            let mut attempt = 0u32;
            let mut backoff = Duration::from_secs(1);
            let max_backoff = Duration::from_secs(30);
            loop {
                if *inner.closing.borrow() {
                    return Err(DaemonError::ConnectionClosed);
                }

                attempt += 1;
                let max = inner.max_reconnect_attempts.load(Ordering::Relaxed);
                if max != u32::MAX && attempt > max {
                    return Err(DaemonError::ReconnectFailed(max));
                }

                info!("Reconnecting to daemon (attempt {attempt})...");

                let connect = tokio_tungstenite::connect_async_tls_with_config(
                    &inner.base_url,
                    None,
                    false,
                    Some(inner.connector.clone()),
                );

                let result = connect.await;
                match result {
                    Ok((ws, _)) => {
                        let (mut new_sink, new_stream) = ws.split();

                        // The services are cloned first, since `subscribe` locks them before
                        // the sink. A service subscribed while reconnecting fails to register,
                        // so it isn't missed here.
                        let subs = inner.subscriptions.lock().await.clone();

                        {
                            let _permit = inner.writer.lock().await;

                            // Re-register all subscriptions (origin is first in the vec)
                            for service in &subs {
                                let request_id = next_request_id();
                                let request = WebsocketRequest {
                                    command: "register_service".to_string(),
                                    ack: false,
                                    origin: inner.origin.clone(),
                                    destination: "daemon".to_string(),
                                    request_id,
                                    data: serde_json::json!({ "service": service }),
                                };
                                if let Ok(msg) = serde_json::to_string(&request) {
                                    new_sink
                                        .send(tungstenite::Message::Text(msg.into()))
                                        .await
                                        .ok();
                                }
                            }

                            *inner.sink.lock().unwrap() = Some(new_sink);

                            // Serialize notification with close().
                            let closing = inner.closing.borrow();
                            if *closing {
                                return Err(DaemonError::ConnectionClosed);
                            }
                            inner.connected.send_replace(true);
                            inner.reconnect_tx.send(()).ok();
                        }

                        info!("Reconnected to daemon successfully");
                        return Ok(new_stream);
                    }
                    Err(e) => {
                        warn!("Reconnect attempt {attempt} failed: {e}");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(max_backoff);
                    }
                }
            }
        }
    }

    impl ChiaRpcClient for DaemonClient {
        type Error = DaemonError;

        fn base_url(&self) -> &str {
            &self.0.base_url
        }

        async fn make_post_request<R, B>(&self, endpoint: &str, body: B) -> Result<R, Self::Error>
        where
            B: Serialize + Send,
            R: DeserializeOwned + Send,
        {
            let data = serde_json::to_value(body)?;
            self.send_request(endpoint, "chia_full_node", data).await
        }
    }

    async fn handle_inbound_messages(
        mut stream: Stream,
        pending: Arc<Pending>,
        event_tx: broadcast::Sender<DaemonEvent>,
    ) -> Result<(), DaemonError> {
        while let Some(message) = stream.next().await {
            let message = message?;

            let text = match message {
                tungstenite::Message::Text(text) => text,
                tungstenite::Message::Binary(bin) => tungstenite::Utf8Bytes::try_from(bin)
                    .map_err(|_| DaemonError::ConnectionClosed)?,
                tungstenite::Message::Close(..) => break,
                tungstenite::Message::Ping(..)
                | tungstenite::Message::Pong(..)
                | tungstenite::Message::Frame(..) => continue,
            };

            let response: WebsocketResponse = match serde_json::from_str(&text) {
                Ok(resp) => resp,
                Err(e) => {
                    warn!("Failed to parse daemon message: {e}");
                    continue;
                }
            };

            let sender = pending.lock().unwrap().remove(&response.request_id);
            if let Some(sender) = sender {
                sender.send(response.data).ok();
            } else {
                let event = DaemonEvent {
                    command: response.command,
                    origin: response.origin,
                    data: response.data,
                };

                event_tx.send(event).ok();
            }
        }

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::net::TcpListener;

        async fn connect() -> (DaemonClient, WebSocketStream<TcpStream>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let (client, mut server) = tokio::join!(
                DaemonClient::connect(&url, Connector::Plain, Duration::from_millis(200)),
                async {
                    let (tcp, _) = listener.accept().await.unwrap();
                    tokio_tungstenite::accept_async(tcp).await.unwrap()
                }
            );
            let client = client.unwrap();
            server.next().await.unwrap().unwrap(); // origin registration
            (client, server)
        }

        #[tokio::test]
        async fn shutdown_does_not_need_the_writer_permit() {
            let (client, mut server) = connect().await;
            let permit = client.0.writer.lock().await;
            let subs = client.0.subscriptions.lock().await;
            let request = client.get_network_info();
            let subscription = client.subscribe("test");
            tokio::pin!(request, subscription);
            assert!(futures_util::poll!(&mut request).is_pending());
            assert!(futures_util::poll!(&mut subscription).is_pending());
            tokio::time::timeout(Duration::from_secs(3), client.close())
                .await
                .unwrap()
                .unwrap();
            assert!(client.0.sink.lock().unwrap().is_none());
            assert!(matches!(
                futures_util::poll!(&mut request),
                std::task::Poll::Ready(Err(DaemonError::ConnectionClosed))
            ));
            assert!(matches!(
                futures_util::poll!(&mut subscription),
                std::task::Poll::Ready(Err(DaemonError::ConnectionClosed))
            ));
            drop(subs);
            drop(permit);
            assert!(matches!(
                server.next().await,
                Some(Ok(tungstenite::Message::Close(_)))
            ));
            assert!(!client.is_usable());
        }

        #[tokio::test]
        async fn queued_request_cannot_miss_disconnect_drain() {
            let (client, server) = connect().await;
            client.set_max_reconnect_attempts(Some(0));
            let mut disconnect = client.on_disconnect();
            let sink = client.0.writer.lock().await;
            let request = client.get_network_info();
            tokio::pin!(request);
            assert!(futures_util::poll!(&mut request).is_pending());
            drop(server);
            tokio::time::timeout(Duration::from_secs(3), disconnect.recv())
                .await
                .unwrap()
                .unwrap();
            drop(sink);
            assert!(matches!(request.await, Err(DaemonError::ConnectionClosed)));
            assert!(client.0.pending.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn pending_entries_follow_the_request_lifetime() {
            let (client, mut server) = connect().await;
            {
                let request = client.get_network_info();
                tokio::pin!(request);
                tokio::select! {
                    result = &mut request => panic!("unexpected response: {result:?}"),
                    frame = server.next() => { frame.unwrap().unwrap(); }
                }
                assert_eq!(client.0.pending.lock().unwrap().len(), 1);
            }
            assert!(client.0.pending.lock().unwrap().is_empty());
            assert!(matches!(
                client.get_network_info().await,
                Err(DaemonError::Timeout(_))
            ));
            assert!(client.0.pending.lock().unwrap().is_empty());

            // Close only the writer so the reader hasn't marked the client disconnected.
            let mut sink = client.0.sink.lock().unwrap().take().unwrap();
            sink.close().await.unwrap();
            *client.0.sink.lock().unwrap() = Some(sink);
            assert!(matches!(
                client.get_network_info().await,
                Err(DaemonError::SendFailed)
            ));
            assert!(client.0.pending.lock().unwrap().is_empty());
        }
    }
}

#[cfg(any(feature = "native-tls", feature = "rustls"))]
pub use inner::DaemonClient;
