use super::FromUrl;
use crate::tunnel::common::bind;
use crate::{proto::common::TunnelInfo, socket::tcp::RuntimeTcpSocket};
use bytes::BytesMut;
use cidr::IpCidr;
use easytier_core::{
    packet::{ZCPacket, ZCPacketType},
    socket::tcp::VirtualTcpSocket,
    tunnel::{IpVersion, Tunnel, TunnelError, wrapper::TunnelWrapper},
};
use forwarded_header_value::ForwardedHeaderValue;
use futures::{Sink, StreamExt};
use std::{
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, LazyLock},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet, time::timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::either::Either;
use tokio_websockets::{ClientBuilder, Limits, MaybeTlsStream, Message, ServerBuilder};
use zerocopy::AsBytes as _;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const SERVER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PENDING_WS_UPGRADES: usize = 64;

static TRUSTED_PROXIES: LazyLock<Vec<IpCidr>> = LazyLock::new(|| {
    [
        "127.0.0.0/8",
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "::1/128",
        "fc00::/7",
    ]
    .into_iter()
    .map(|cidr| cidr.parse().unwrap())
    .collect()
});

fn trusted_proxy_contains(ip: IpAddr) -> bool {
    TRUSTED_PROXIES.iter().any(|cidr| match (cidr, ip) {
        (IpCidr::V4(cidr), IpAddr::V4(ip)) => cidr.contains(&ip),
        (IpCidr::V6(cidr), IpAddr::V6(ip)) => cidr.contains(&ip),
        _ => false,
    })
}

fn websocket_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::ProtocolError(format!("websocket error: {error}"))
}

fn is_wss(url: &url::Url) -> Result<bool, TunnelError> {
    match url.scheme() {
        "ws" => Ok(false),
        "wss" => Ok(true),
        scheme => Err(TunnelError::InvalidProtocol(scheme.to_owned())),
    }
}

struct WebSocketPacketSink<S> {
    inner: S,
}

impl<S> WebSocketPacketSink<S> {
    fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S, E> Sink<ZCPacket> for WebSocketPacketSink<S>
where
    S: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    type Error = TunnelError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_ready(cx)
            .map(|result| result.map_err(websocket_error))
    }

    fn start_send(mut self: Pin<&mut Self>, packet: ZCPacket) -> Result<(), Self::Error> {
        Pin::new(&mut self.inner)
            .start_send(Message::binary(packet.tunnel_payload_bytes().freeze()))
            .map_err(websocket_error)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_flush(cx)
            .map(|result| result.map_err(websocket_error))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_close(cx)
            .map(|result| result.map_err(websocket_error))
    }
}

async fn map_from_ws_message(
    message: Result<Message, tokio_websockets::Error>,
) -> Option<Result<ZCPacket, TunnelError>> {
    let message = match message {
        Ok(message) => message,
        Err(error) => {
            tracing::error!(?error, "recv from websocket error");
            return Some(Err(websocket_error(error)));
        }
    };
    if message.is_close() {
        tracing::warn!("recv close message from websocket");
        return None;
    }
    if message.is_ping() || message.is_pong() {
        return None;
    }
    if !message.is_binary() {
        let message = format!("{message:?}");
        tracing::error!(?message, "Invalid packet");
        return Some(Err(TunnelError::InvalidPacket(message)));
    }
    Some(Ok(ZCPacket::new_from_buf(
        BytesMut::from(message.into_payload().as_bytes()),
        ZCPacketType::DummyTunnel,
    )))
}

#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl SkipServerVerification {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Arc<Self> {
        Arc::new(Self(provider))
    }
}

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn get_insecure_tls_client_config() -> rustls::ClientConfig {
    // Library callers may not have initialized a process-wide provider.
    // Use the same explicit backend for TLS and signature verification.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(SkipServerVerification::new(provider))
        .with_no_client_auth();
    config.enable_sni = true;
    config.enable_early_data = false;
    config
}

fn get_insecure_tls_cert<'a>() -> (
    Vec<rustls::pki_types::CertificateDer<'a>>,
    rustls::pki_types::PrivateKeyDer<'a>,
) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_der = cert.cert.der().clone();
    let private_key = cert.signing_key.serialize_der();
    let private_key = rustls::pki_types::PrivatePkcs8KeyDer::from(private_key);
    (vec![cert_der], private_key.into())
}

static INSECURE_WSS_SERVER_CONFIG: LazyLock<Arc<rustls::ServerConfig>> = LazyLock::new(|| {
    let (certificates, private_key) = get_insecure_tls_cert();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports default TLS protocol versions")
    .with_no_client_auth()
    .with_single_cert(certificates, private_key)
    .expect("self-signed TLS certificate should be valid");
    Arc::new(config)
});

pub(crate) async fn upgrade_accepted<S>(
    stream: S,
    local_url: url::Url,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let peer_addr = stream.peer_addr()?;
    let mut remote_url = socket_url(local_url.scheme(), peer_addr);
    let stream = if is_wss(&local_url)? {
        Either::Left(
            TlsAcceptor::from(INSECURE_WSS_SERVER_CONFIG.clone())
                .accept(stream)
                .await?,
        )
    } else {
        Either::Right(stream)
    };

    let (request, stream) = ServerBuilder::new()
        .limits(Limits::unlimited())
        .max_headers(128)
        .accept(stream)
        .await
        .map_err(websocket_error)?;

    if trusted_proxy_contains(peer_addr.ip())
        && let Some(forwarded) = request
            .headers()
            .get("Forwarded")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ForwardedHeaderValue::from_forwarded(value).ok())
            .or_else(|| {
                request
                    .headers()
                    .get("X-Forwarded-For")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| ForwardedHeaderValue::from_x_forwarded_for(value).ok())
            })
        && let Some(ip) = forwarded.remotest_forwarded_for_ip()
    {
        remote_url
            .set_ip_host(ip)
            .map_err(|_| TunnelError::InvalidAddr(format!("invalid forwarded ip {ip}")))?;
        remote_url
            .query_pairs_mut()
            .append_pair("proxy", &peer_addr.to_string());
    }

    let (write, read) = stream.split();
    let remote_url: crate::proto::common::Url = remote_url.into();
    let info = TunnelInfo {
        tunnel_type: local_url.scheme().to_owned(),
        local_addr: Some(local_url.into()),
        remote_addr: Some(remote_url.clone()),
        resolved_remote_addr: Some(remote_url),
    };
    Ok(Box::new(TunnelWrapper::new(
        read.filter_map(map_from_ws_message),
        WebSocketPacketSink::new(write),
        Some(info),
    )))
}

fn socket_url(scheme: &str, addr: SocketAddr) -> url::Url {
    let mut url = url::Url::parse(&format!("{scheme}://0.0.0.0"))
        .expect("WebSocket transport scheme should be a valid URL scheme");
    url.set_ip_host(addr.ip()).unwrap();
    url.set_port(Some(addr.port())).unwrap();
    url
}

#[derive(Debug)]
pub struct WsTunnelListener {
    addr: url::Url,
    listener: Option<TcpListener>,
    socket_mark: Option<u32>,
    pending_upgrades: JoinSet<Result<Box<dyn Tunnel>, TunnelError>>,
}

impl WsTunnelListener {
    pub fn new(addr: url::Url) -> Self {
        WsTunnelListener {
            addr,
            listener: None,
            socket_mark: None,
            pending_upgrades: JoinSet::new(),
        }
    }

    pub fn set_socket_mark(&mut self, socket_mark: Option<u32>) {
        self.socket_mark = socket_mark;
    }

    async fn listen_tunnel(&mut self) -> Result<(), TunnelError> {
        self.listener = None;
        self.pending_upgrades.abort_all();
        while self.pending_upgrades.try_join_next().is_some() {}

        let addr = SocketAddr::from_url(self.addr.clone(), IpVersion::Both).await?;
        let listener = bind::<TcpListener>()
            .addr(addr)
            .only_v6(true)
            .maybe_socket_mark(self.socket_mark)
            .call()
            .await?;

        self.addr
            .set_port(Some(listener.local_addr()?.port()))
            .map_err(|_| TunnelError::InvalidAddr(format!("cannot set port on {}", self.addr)))?;
        self.listener = Some(listener);

        Ok(())
    }

    async fn accept_tunnel(&mut self) -> Result<Box<dyn Tunnel>, TunnelError> {
        loop {
            let listener = self
                .listener
                .as_ref()
                .ok_or_else(|| TunnelError::ProtocolError("ws listener is not listening".into()))?;
            tokio::select! {
                Some(joined) = self.pending_upgrades.join_next(), if !self.pending_upgrades.is_empty() => {
                    match joined {
                        Ok(Ok(tunnel)) => return Ok(tunnel),
                        Ok(Err(error)) => {
                            tracing::debug!(?error, local_url = %self.addr, "Failed to accept ws/wss tunnel");
                        }
                        Err(error) => {
                            tracing::debug!(?error, local_url = %self.addr, "ws/wss upgrade task failed");
                        }
                    }
                }
                accepted = listener.accept(), if self.pending_upgrades.len() < MAX_PENDING_WS_UPGRADES => {
                    let (stream, _) = accepted?;
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::debug!(?error, "Failed to set TCP_NODELAY on accepted ws/wss stream");
                    }
                    let local_url = self.addr.clone();
                    self.pending_upgrades.spawn(async move {
                        match timeout(
                            SERVER_HANDSHAKE_TIMEOUT,
                            upgrade_accepted(RuntimeTcpSocket::new(stream), local_url),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(_) => Err(TunnelError::ProtocolError(
                                "websocket handshake timed out".into(),
                            )),
                        }
                    });
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl easytier_core::socket::SocketListener for WsTunnelListener {
    type Accepted = Box<dyn Tunnel>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        Ok(self.listen_tunnel().await?)
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        Ok(self.accept_tunnel().await?)
    }

    fn local_url(&self) -> url::Url {
        self.addr.clone()
    }
}

pub(crate) async fn upgrade_connected<S>(
    stream: S,
    remote_url: url::Url,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let is_wss = is_wss(&remote_url)?;
    let local_addr = stream.local_addr()?;
    let resolved_remote_addr = stream.peer_addr()?;
    let info = TunnelInfo {
        tunnel_type: remote_url.scheme().to_owned(),
        local_addr: Some(
            super::build_url_from_socket_addr(&local_addr.to_string(), remote_url.scheme()).into(),
        ),
        remote_addr: Some(remote_url.clone().into()),
        resolved_remote_addr: Some(
            super::build_url_from_socket_addr(
                &resolved_remote_addr.to_string(),
                remote_url.scheme(),
            )
            .into(),
        ),
    };

    let uri = http::Uri::try_from(remote_url.to_string())
        .map_err(|error| TunnelError::InvalidAddr(format!("invalid websocket uri: {error}")))?;
    let client = ClientBuilder::from_uri(uri).max_headers(128);
    let stream: MaybeTlsStream<S> = if is_wss {
        let tls = tokio_rustls::TlsConnector::from(Arc::new(get_insecure_tls_client_config()));
        let sni = remote_url.domain().unwrap_or("localhost").to_owned();
        let server_name = rustls::pki_types::ServerName::try_from(sni)
            .map_err(|_| TunnelError::InvalidProtocol("Invalid SNI".to_owned()))?;
        MaybeTlsStream::Rustls(tls.connect(server_name, stream).await?)
    } else {
        MaybeTlsStream::Plain(stream)
    };

    let (client, _) = client.connect_on(stream).await.map_err(websocket_error)?;
    let (write, read) = client.split();
    Ok(Box::new(TunnelWrapper::new(
        read.filter_map(map_from_ws_message),
        WebSocketPacketSink::new(write),
        Some(info),
    )))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use easytier_core::socket::SocketListener;
    use futures::SinkExt;
    use std::io;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpSocket,
    };

    struct FailingWebSocketSink {
        close_called: bool,
    }

    impl Sink<Message> for FailingWebSocketSink {
        type Error = io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "send failed",
            )))
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.close_called = true;
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "close failed",
            )))
        }
    }

    #[tokio::test]
    async fn packet_sink_maps_send_and_close_errors_independently() {
        let mut sink = WebSocketPacketSink::new(FailingWebSocketSink {
            close_called: false,
        });

        sink.send(ZCPacket::new_with_payload(b"packet"))
            .await
            .expect_err("send should fail");
        sink.close().await.expect_err("close should fail");
        assert!(sink.inner.close_called);
    }

    #[rstest::rstest]
    #[case::xff_ipv4("X-Forwarded-For: 203.0.113.5, 192.168.1.1", "203.0.113.5")]
    #[case::xff_ipv6("X-Forwarded-For: 2409:8a21:0:1::e87b", "2409:8a21:0:1::e87b")]
    #[case::xff_ipv6_private("X-Forwarded-For: fd00::1", "fd00::1")]
    #[case::xff_ipv6_loopback("X-Forwarded-For: ::1", "::1")]
    #[case::forwarded_ipv4("Forwarded: for=203.0.113.5", "203.0.113.5")]
    #[case::forwarded_ipv6(
        "Forwarded: for=\"[2409:8a21:0:1::e87b]\";proto=https",
        "2409:8a21:0:1::e87b"
    )]
    #[case::forwarded_ipv6_loopback("Forwarded: for=\"[::1]\"", "::1")]
    #[case::forwarded_preferred(
        "Forwarded: for=\"[2409:8a21:0:1::e87b]\"\r\nX-Forwarded-For: 203.0.113.5",
        "2409:8a21:0:1::e87b"
    )]
    #[case::invalid_forwarded_falls_back(
        "Forwarded: for=invalid\r\nX-Forwarded-For: 2409:8a21:0:1::e87b",
        "2409:8a21:0:1::e87b"
    )]
    #[tokio::test]
    async fn ws_forwarded(#[case] forwarded_headers: &str, #[case] expected_ip: &str) {
        let mut listener = WsTunnelListener::new("ws://127.0.0.1:0".parse().unwrap());
        listener.listen().await.unwrap();
        let listener_addr =
            SocketAddr::from(([127, 0, 0, 1], listener.local_url().port().unwrap()));
        let server_task = tokio::spawn(async move { listener.accept().await.unwrap() });

        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut stream = socket.connect(listener_addr).await.unwrap();
        let peer_addr = stream.local_addr().unwrap();

        let handshake = format!(
            "GET / HTTP/1.1\r\n\
                         Host: {listener_addr}\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                         Sec-WebSocket-Version: 13\r\n\
                         {forwarded_headers}\r\n\
                         \r\n"
        );

        stream.write_all(handshake.as_bytes()).await.unwrap();

        let mut buf = [0u8; 1024];
        let bytes_read = stream.read(&mut buf).await.unwrap();
        let response = String::from_utf8_lossy(&buf[..bytes_read]);

        assert!(response.contains("101 Switching Protocols"));

        let tunnel = timeout(Duration::from_secs(3), server_task)
            .await
            .expect("forwarded WebSocket connection should be accepted")
            .unwrap();
        let info = tunnel.info().unwrap();
        assert_eq!(info.remote_addr, info.resolved_remote_addr);
        let remote_addr: url::Url = info.remote_addr.unwrap().into();
        let expected_host = match expected_ip.parse::<IpAddr>().unwrap() {
            IpAddr::V4(ip) => url::Host::Ipv4(ip),
            IpAddr::V6(ip) => url::Host::Ipv6(ip),
        };
        assert_eq!(remote_addr.host(), Some(expected_host));
        assert_eq!(remote_addr.port(), Some(peer_addr.port()));
        let proxy_addr = remote_addr
            .query_pairs()
            .find(|(k, _)| k == "proxy")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        assert_eq!(proxy_addr, peer_addr.to_string());
    }

    #[tokio::test]
    async fn ping_and_pong_frames_do_not_close_websocket_tunnel() {
        assert!(map_from_ws_message(Ok(Message::ping("hb"))).await.is_none());
        assert!(map_from_ws_message(Ok(Message::pong("hb"))).await.is_none());
        let binary = map_from_ws_message(Ok(Message::binary(b"hello".as_slice())))
            .await
            .expect("binary frame must yield packet")
            .expect("binary frame must succeed");
        assert_eq!(binary.tunnel_payload(), b"hello");
    }

    #[tokio::test]
    async fn stalled_client_handshake_does_not_block_concurrent_ws_accept() {
        let mut listener = WsTunnelListener::new("ws://127.0.0.1:0".parse().unwrap());
        listener.listen().await.unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], listener.local_url().port().unwrap()));
        let url = listener.local_url();

        let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });

        // Open 3 stalled TCP connections that never send an HTTP Upgrade request.
        let mut stalled = Vec::new();
        for _ in 0..3 {
            stalled.push(tokio::net::TcpStream::connect(addr).await.unwrap());
        }

        // A valid WS client must complete well before SERVER_HANDSHAKE_TIMEOUT (3s).
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let client_tunnel = timeout(
            Duration::from_millis(1200),
            upgrade_connected(RuntimeTcpSocket::new(stream), url),
        )
        .await
        .expect("normal client must not be head-of-line blocked by stalled sockets")
        .unwrap();
        let server_tunnel = timeout(Duration::from_millis(1200), accept_task)
            .await
            .expect("server must accept normal client while stalled sockets wait")
            .unwrap();

        let (mut server_rx, _) = server_tunnel.split();
        let (_, mut client_tx) = client_tunnel.split();
        client_tx
            .send(ZCPacket::new_from_buf(
                BytesMut::from(b"fast-path".as_slice()),
                ZCPacketType::DummyTunnel,
            ))
            .await
            .unwrap();
        let received = timeout(Duration::from_secs(1), server_rx.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(received.tunnel_payload(), b"fast-path");
        drop(stalled);
    }

    #[tokio::test]
    async fn wss_listener_completes_dual_stack_loopback_handshake() {
        for bind_url in ["wss://127.0.0.1:0", "wss://[::1]:0"] {
            let mut listener = WsTunnelListener::new(bind_url.parse().unwrap());
            if listener.listen().await.is_err() && bind_url.contains("::1") {
                continue;
            }
            let url = listener.local_url();
            let addr = SocketAddr::from_url(url.clone(), IpVersion::Both)
                .await
                .unwrap();
            let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let client_tunnel = upgrade_connected(RuntimeTcpSocket::new(stream), url)
                .await
                .unwrap();
            let server_tunnel = accept_task.await.unwrap();
            let (mut server_rx, _) = server_tunnel.split();
            let (_, mut client_tx) = client_tunnel.split();
            client_tx
                .send(ZCPacket::new_from_buf(
                    BytesMut::from(b"wss-ok".as_slice()),
                    ZCPacketType::DummyTunnel,
                ))
                .await
                .unwrap();
            let pkt = server_rx.next().await.unwrap().unwrap();
            assert_eq!(pkt.tunnel_payload(), b"wss-ok");
        }
    }
}
