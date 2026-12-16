use std::sync::{Arc, Mutex};

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use snow::{Builder, params::NoiseParams};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};

use crate::{
    foundation::time::{Duration, timeout},
    packet::{PacketType, ZCPacket, ZCPacketType},
    proto::common::TunnelInfo,
    tunnel::{
        SplitTunnel, StreamItem, Tunnel, TunnelError, ZCPacketSink, ZCPacketStream,
        filter::{TunnelFilter, TunnelWithFilter},
        secure_datagram::{SecureDatagramDirection, SecureDatagramSession},
    },
};

const NOISE_MAGIC: &[u8] = b"ET_WEB_NOISE_V1:";
const NOISE_PROLOGUE: &[u8] = b"easytier-webclient-noise-v1";
const NOISE_PATTERN: &str = "Noise_NN_25519_ChaChaPoly_SHA256";
const NOISE_NK_MAGIC: &[u8] = b"ET_WEB_NOISE_V2_NK:";
const NOISE_NK_PROLOGUE: &[u8] = b"easytier-webclient-noise-v2-nk";
const NOISE_NK_PATTERN: &str = "Noise_NK_25519_ChaChaPoly_SHA256";
const WEB_SECURE_CIPHER_ALGORITHM: &str = "aes-gcm";
const WEB_SESSION_GENERATION: u32 = 1;
const WEB_INITIAL_EPOCH: u32 = 0;
const WEB_SECURE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const WEB_SECURE_ACCEPT_TIMEOUT: Duration = WEB_SECURE_HANDSHAKE_TIMEOUT;

#[derive(Clone, PartialEq, Eq)]
pub struct WebServerStaticKeypair {
    private_key: [u8; 32],
    public_key: [u8; 32],
}

impl std::fmt::Debug for WebServerStaticKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebServerStaticKeypair")
            .field("public_key", &encode_key_b64(&self.public_key))
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl WebServerStaticKeypair {
    pub fn generate() -> Self {
        let mut private_key = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut private_key);
        let secret = X25519StaticSecret::from(private_key);
        let public = X25519PublicKey::from(&secret);
        Self {
            private_key: secret.to_bytes(),
            public_key: public.to_bytes(),
        }
    }

    pub fn from_private_key(private_key: [u8; 32]) -> anyhow::Result<Self> {
        anyhow::ensure!(
            private_key.iter().any(|&b| b != 0),
            "controller static private key must not be all zeros"
        );
        let secret = X25519StaticSecret::from(private_key);
        let public = X25519PublicKey::from(&secret);
        Ok(Self {
            private_key: secret.to_bytes(),
            public_key: public.to_bytes(),
        })
    }

    pub fn private_key(&self) -> &[u8; 32] {
        &self.private_key
    }

    pub fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    pub fn public_key_b64(&self) -> String {
        encode_key_b64(&self.public_key)
    }

    pub fn private_key_b64(&self) -> String {
        encode_key_b64(&self.private_key)
    }
}

pub fn encode_key_b64(key: &[u8; 32]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key)
}

pub fn parse_key_32(raw: &str) -> anyhow::Result<[u8; 32]> {
    let trimmed = raw.trim();
    anyhow::ensure!(!trimmed.is_empty(), "empty key material");
    let decoded = if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(32);
        for chunk in trimmed.as_bytes().chunks_exact(2) {
            let s = std::str::from_utf8(chunk)?;
            out.push(u8::from_str_radix(s, 16)?);
        }
        out
    } else {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
            .or_else(|_| base64::engine::general_purpose::STANDARD.decode(trimmed))
            .map_err(|_| anyhow::anyhow!("invalid key encoding; expected 32-byte base64 or hex"))?
    };
    let key: [u8; 32] = decoded
        .try_into()
        .map_err(|_| anyhow::anyhow!("key must decode to exactly 32 bytes"))?;
    anyhow::ensure!(key.iter().any(|&b| b != 0), "key must not be all zeros");
    Ok(key)
}

struct RawSplitTunnel {
    info: Option<TunnelInfo>,
    split: Mutex<Option<SplitTunnel>>,
}

impl RawSplitTunnel {
    fn new(
        info: Option<TunnelInfo>,
        stream: std::pin::Pin<Box<dyn ZCPacketStream>>,
        sink: std::pin::Pin<Box<dyn ZCPacketSink>>,
    ) -> Self {
        Self {
            info,
            split: Mutex::new(Some((stream, sink))),
        }
    }
}

impl Tunnel for RawSplitTunnel {
    fn split(&self) -> SplitTunnel {
        self.split
            .lock()
            .unwrap()
            .take()
            .expect("split can only be called once")
    }

    fn info(&self) -> Option<TunnelInfo> {
        self.info.clone()
    }
}

#[derive(Clone, Copy)]
enum SecureTunnelRole {
    Initiator,
    Responder,
}

impl SecureTunnelRole {
    fn send_dir(self) -> SecureDatagramDirection {
        match self {
            Self::Initiator => SecureDatagramDirection::AToB,
            Self::Responder => SecureDatagramDirection::BToA,
        }
    }

    fn recv_dir(self) -> SecureDatagramDirection {
        match self {
            Self::Initiator => SecureDatagramDirection::BToA,
            Self::Responder => SecureDatagramDirection::AToB,
        }
    }
}

struct SecureDatagramTunnelFilter {
    session: Arc<SecureDatagramSession>,
    role: SecureTunnelRole,
}

impl TunnelFilter for SecureDatagramTunnelFilter {
    type FilterOutput = ();

    fn before_send(&self, data: ZCPacket) -> Option<ZCPacket> {
        let mut packet = ZCPacket::new_with_payload(data.tunnel_payload());
        packet.fill_peer_manager_hdr(0, 0, PacketType::Data as u8);
        self.session
            .encrypt_payload(self.role.send_dir(), &mut packet)
            .ok()?;
        Some(packet)
    }

    fn after_received(&self, data: StreamItem) -> Option<StreamItem> {
        let packet = match data {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };

        let payload = match checked_payload(&packet, "secure packet") {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        let mut cipher = ZCPacket::new_with_payload(payload);
        cipher.fill_peer_manager_hdr(0, 0, PacketType::Data as u8);
        cipher
            .mut_peer_manager_header()
            .unwrap()
            .set_encrypted(true);
        if let Err(e) = self
            .session
            .decrypt_payload(self.role.recv_dir(), &mut cipher)
        {
            return Some(Err(TunnelError::InvalidPacket(format!(
                "secure datagram decrypt failed: {e}"
            ))));
        }

        let packet = ZCPacket::new_from_buf(cipher.payload_bytes(), ZCPacketType::DummyTunnel);
        if packet.peer_manager_header().is_none() {
            return Some(Err(TunnelError::InvalidPacket(
                "decrypted secure packet too short".to_string(),
            )));
        }

        Some(Ok(packet))
    }

    fn filter_output(&self) {}
}

fn checked_payload<'a>(packet: &'a ZCPacket, context: &str) -> Result<&'a [u8], TunnelError> {
    if packet.peer_manager_header().is_none() {
        return Err(TunnelError::InvalidPacket(format!("{context} too short")));
    }

    Ok(packet.payload())
}

fn pack_control_packet(payload: &[u8]) -> ZCPacket {
    let mut packet = ZCPacket::new_with_payload(payload);
    packet.fill_peer_manager_hdr(0, 0, PacketType::Data as u8);
    packet
}

fn encode_noise_payload_with_magic(magic: &[u8], buf: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(magic.len() + buf.len());
    payload.extend_from_slice(magic);
    payload.extend_from_slice(buf);
    payload
}

fn encode_noise_payload(buf: &[u8]) -> Vec<u8> {
    encode_noise_payload_with_magic(NOISE_MAGIC, buf)
}

fn decode_noise_payload(payload: &[u8]) -> Option<&[u8]> {
    payload.strip_prefix(NOISE_MAGIC)
}

fn decode_noise_nk_payload(payload: &[u8]) -> Option<&[u8]> {
    payload.strip_prefix(NOISE_NK_MAGIC)
}

pub fn web_secure_tunnel_supported() -> bool {
    crate::tunnel::encrypt::algorithm_is_available(crate::config::EncryptionAlgorithm::AesGcm)
}

fn web_secure_cipher_algorithm() -> Result<&'static str, TunnelError> {
    if !web_secure_tunnel_supported() {
        return Err(TunnelError::InternalError(format!(
            "web secure tunnel requires {WEB_SECURE_CIPHER_ALGORITHM} support"
        )));
    }
    Ok(WEB_SECURE_CIPHER_ALGORITHM)
}

fn new_web_secure_session(root_key: [u8; 32], algorithm: &str) -> Arc<SecureDatagramSession> {
    let algo = algorithm.to_string();
    Arc::new(SecureDatagramSession::new(
        root_key,
        WEB_SESSION_GENERATION,
        WEB_INITIAL_EPOCH,
        algo.clone(),
        algo,
    ))
}

fn wrap_secure_tunnel(
    info: Option<TunnelInfo>,
    stream: std::pin::Pin<Box<dyn ZCPacketStream>>,
    sink: std::pin::Pin<Box<dyn ZCPacketSink>>,
    session: Arc<SecureDatagramSession>,
    role: SecureTunnelRole,
) -> Box<dyn Tunnel> {
    let raw = RawSplitTunnel::new(info, stream, sink);
    Box::new(TunnelWithFilter::new(
        raw,
        SecureDatagramTunnelFilter { session, role },
    ))
}

pub async fn upgrade_client_tunnel(
    tunnel: Box<dyn Tunnel>,
) -> Result<Box<dyn Tunnel>, TunnelError> {
    let web_cipher_algorithm = web_secure_cipher_algorithm()?;
    let info = tunnel.info();
    let (mut stream, mut sink) = tunnel.split();

    let params: NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| TunnelError::InternalError(format!("parse noise params failed: {e}")))?;
    let mut state = Builder::new(params)
        .prologue(NOISE_PROLOGUE)
        .map_err(|e| TunnelError::InternalError(format!("set prologue failed: {e}")))?
        .build_initiator()
        .map_err(|e| TunnelError::InternalError(format!("build initiator failed: {e}")))?;

    let mut msg1 = vec![0u8; 1024];
    let msg1_len = state
        .write_message(&[], &mut msg1)
        .map_err(|e| TunnelError::InternalError(format!("write noise msg1 failed: {e}")))?;
    sink.send(pack_control_packet(&encode_noise_payload(
        &msg1[..msg1_len],
    )))
    .await?;

    let msg2_packet = match timeout(WEB_SECURE_HANDSHAKE_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(packet))) => packet,
        Ok(Some(Err(error))) => return Err(error),
        Ok(None) => return Err(TunnelError::Shutdown),
        Err(error) => return Err(error.into()),
    };
    let msg2_payload = checked_payload(&msg2_packet, "noise msg2 packet")?;
    let msg2_cipher = decode_noise_payload(msg2_payload)
        .ok_or_else(|| TunnelError::InvalidPacket("invalid noise msg2 magic".to_string()))?;
    let mut root_key_buf = [0u8; 32];
    let root_key_len = state
        .read_message(msg2_cipher, &mut root_key_buf)
        .map_err(|e| TunnelError::InvalidPacket(format!("read noise msg2 failed: {e}")))?;
    if root_key_len != root_key_buf.len() {
        return Err(TunnelError::InvalidPacket(format!(
            "invalid web secure root key len: {root_key_len}"
        )));
    }

    Ok(wrap_secure_tunnel(
        info,
        stream,
        sink,
        new_web_secure_session(root_key_buf, web_cipher_algorithm),
        SecureTunnelRole::Initiator,
    ))
}

pub async fn upgrade_client_tunnel_nk(
    tunnel: Box<dyn Tunnel>,
    server_public_key: &[u8; 32],
) -> Result<Box<dyn Tunnel>, TunnelError> {
    let web_cipher_algorithm = web_secure_cipher_algorithm()?;
    let info = tunnel.info();
    let (mut stream, mut sink) = tunnel.split();

    let params: NoiseParams = NOISE_NK_PATTERN
        .parse()
        .map_err(|e| TunnelError::InternalError(format!("parse noise nk params failed: {e}")))?;
    let mut state = Builder::new(params)
        .prologue(NOISE_NK_PROLOGUE)
        .map_err(|e| TunnelError::InternalError(format!("set nk prologue failed: {e}")))?
        .remote_public_key(server_public_key)
        .map_err(|e| TunnelError::InternalError(format!("set remote pubkey failed: {e}")))?
        .build_initiator()
        .map_err(|e| TunnelError::InternalError(format!("build nk initiator failed: {e}")))?;

    let mut msg1 = vec![0u8; 1024];
    let msg1_len = state
        .write_message(&[], &mut msg1)
        .map_err(|e| TunnelError::InternalError(format!("write noise nk msg1 failed: {e}")))?;
    sink.send(pack_control_packet(&encode_noise_payload_with_magic(
        NOISE_NK_MAGIC,
        &msg1[..msg1_len],
    )))
    .await?;

    let msg2_packet = match timeout(WEB_SECURE_HANDSHAKE_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(packet))) => packet,
        Ok(Some(Err(error))) => return Err(error),
        Ok(None) => return Err(TunnelError::Shutdown),
        Err(error) => return Err(error.into()),
    };
    let msg2_payload = checked_payload(&msg2_packet, "noise nk msg2 packet")?;
    let msg2_cipher = decode_noise_nk_payload(msg2_payload)
        .ok_or_else(|| TunnelError::InvalidPacket("invalid noise nk msg2 magic".to_string()))?;
    let mut root_key_buf = [0u8; 32];
    let root_key_len = state
        .read_message(msg2_cipher, &mut root_key_buf)
        .map_err(|e| {
            TunnelError::InvalidPacket(format!(
                "noise nk server authentication failed: {e}"
            ))
        })?;
    if root_key_len != root_key_buf.len() {
        return Err(TunnelError::InvalidPacket(format!(
            "invalid web secure nk root key len: {root_key_len}"
        )));
    }

    Ok(wrap_secure_tunnel(
        info,
        stream,
        sink,
        new_web_secure_session(root_key_buf, web_cipher_algorithm),
        SecureTunnelRole::Initiator,
    ))
}

pub async fn accept_or_upgrade_server_tunnel(
    tunnel: Box<dyn Tunnel>,
) -> Result<(Box<dyn Tunnel>, bool), TunnelError> {
    accept_or_upgrade_server_tunnel_with_key(tunnel, None).await
}

pub async fn accept_or_upgrade_server_tunnel_with_key(
    tunnel: Box<dyn Tunnel>,
    server_private_key: Option<&[u8; 32]>,
) -> Result<(Box<dyn Tunnel>, bool), TunnelError> {
    let info = tunnel.info();
    let (stream, sink) = tunnel.split();
    let mut stream = stream;
    let mut sink = sink;

    let first_packet = match timeout(WEB_SECURE_ACCEPT_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(packet))) => packet,
        Ok(Some(Err(error))) => return Err(error),
        Ok(None) => return Err(TunnelError::Shutdown),
        Err(_) => {
            return Ok((
                Box::new(RawSplitTunnel::new(info, stream, sink)) as Box<dyn Tunnel>,
                false,
            ));
        }
    };
    let first_payload = checked_payload(&first_packet, "first packet")?;
    if let Some(msg1_cipher) = decode_noise_nk_payload(first_payload) {
        let priv_key = server_private_key.ok_or_else(|| {
            TunnelError::InvalidPacket(
                "controller static key is not configured for Noise_NK".to_string(),
            )
        })?;
        let web_cipher_algorithm = web_secure_cipher_algorithm()?;
        let params: NoiseParams = NOISE_NK_PATTERN
            .parse()
            .map_err(|e| TunnelError::InternalError(format!("parse noise nk params failed: {e}")))?;
        let mut state = Builder::new(params)
            .prologue(NOISE_NK_PROLOGUE)
            .map_err(|e| TunnelError::InternalError(format!("set nk prologue failed: {e}")))?
            .local_private_key(priv_key)
            .map_err(|e| TunnelError::InternalError(format!("set local privkey failed: {e}")))?
            .build_responder()
            .map_err(|e| TunnelError::InternalError(format!("build nk responder failed: {e}")))?;

        let mut msg1 = vec![0u8; 1024];
        state
            .read_message(msg1_cipher, &mut msg1)
            .map_err(|e| TunnelError::InvalidPacket(format!("read noise nk msg1 failed: {e}")))?;

        let root_key = SecureDatagramSession::new_root_key();
        let mut msg2 = vec![0u8; 1024];
        let msg2_len = state
            .write_message(&root_key, &mut msg2)
            .map_err(|e| TunnelError::InternalError(format!("write noise nk msg2 failed: {e}")))?;
        sink.send(pack_control_packet(&encode_noise_payload_with_magic(
            NOISE_NK_MAGIC,
            &msg2[..msg2_len],
        )))
        .await?;

        return Ok((
            wrap_secure_tunnel(
                info,
                stream,
                sink,
                new_web_secure_session(root_key, web_cipher_algorithm),
                SecureTunnelRole::Responder,
            ),
            true,
        ));
    }
    let Some(msg1_cipher) = decode_noise_payload(first_payload) else {
        let stream = Box::pin(futures::stream::once(async move { Ok(first_packet) }).chain(stream));
        return Ok((
            Box::new(RawSplitTunnel::new(info, stream, sink)) as Box<dyn Tunnel>,
            false,
        ));
    };
    let web_cipher_algorithm = web_secure_cipher_algorithm()?;

    let params: NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| TunnelError::InternalError(format!("parse noise params failed: {e}")))?;
    let mut state = Builder::new(params)
        .prologue(NOISE_PROLOGUE)
        .map_err(|e| TunnelError::InternalError(format!("set prologue failed: {e}")))?
        .build_responder()
        .map_err(|e| TunnelError::InternalError(format!("build responder failed: {e}")))?;

    let mut msg1 = vec![0u8; 1024];
    state
        .read_message(msg1_cipher, &mut msg1)
        .map_err(|e| TunnelError::InvalidPacket(format!("read noise msg1 failed: {e}")))?;

    let root_key = SecureDatagramSession::new_root_key();
    let mut msg2 = vec![0u8; 1024];
    let msg2_len = state
        .write_message(&root_key, &mut msg2)
        .map_err(|e| TunnelError::InternalError(format!("write noise msg2 failed: {e}")))?;
    sink.send(pack_control_packet(&encode_noise_payload(
        &msg2[..msg2_len],
    )))
    .await?;

    Ok((
        wrap_secure_tunnel(
            info,
            stream,
            sink,
            new_web_secure_session(root_key, web_cipher_algorithm),
            SecureTunnelRole::Responder,
        ),
        true,
    ))
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use crate::{foundation::time::sleep, tunnel::ring::create_ring_tunnel_pair};

    use super::*;

    #[test]
    fn web_secure_cipher_algorithm_matches_support_flag() {
        let result = web_secure_cipher_algorithm();
        if web_secure_tunnel_supported() {
            assert_eq!(result.unwrap(), WEB_SECURE_CIPHER_ALGORITHM);
        } else {
            assert!(matches!(result, Err(TunnelError::InternalError(_))));
        }
    }

    #[test]
    fn web_secure_session_uses_pinned_cipher_algorithm() {
        if !web_secure_tunnel_supported() {
            return;
        }

        let session = new_web_secure_session(
            SecureDatagramSession::new_root_key(),
            web_secure_cipher_algorithm().unwrap(),
        );
        session
            .check_encrypt_algo_same(WEB_SECURE_CIPHER_ALGORITHM, WEB_SECURE_CIPHER_ALGORITHM)
            .unwrap();
    }

    #[tokio::test]
    async fn upgrade_client_tunnel_times_out_when_server_never_replies() {
        if !web_secure_tunnel_supported() {
            return;
        }

        let (server_tunnel, client_tunnel) = create_ring_tunnel_pair();
        let _server_tunnel = server_tunnel;

        let err = upgrade_client_tunnel(client_tunnel).await.unwrap_err();
        assert!(matches!(err, TunnelError::Timeout(_)));
    }

    #[tokio::test]
    async fn accept_secure_tunnel_rejects_short_first_packet() {
        let (server_tunnel, client_tunnel) = create_ring_tunnel_pair();

        let server_task =
            tokio::spawn(async move { accept_or_upgrade_server_tunnel(server_tunnel).await });

        let (_stream, mut sink) = client_tunnel.split();
        sink.send(ZCPacket::new_from_buf(
            BytesMut::from(&b"\x01"[..]),
            ZCPacketType::TCP,
        ))
        .await
        .unwrap();

        let err = server_task.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            TunnelError::InvalidPacket(msg) if msg == "first packet too short"
        ));
    }

    #[tokio::test]
    async fn accept_secure_tunnel_after_short_client_delay() {
        if !web_secure_tunnel_supported() {
            return;
        }

        let (server_tunnel, client_tunnel) = create_ring_tunnel_pair();

        let server_task =
            tokio::spawn(async move { accept_or_upgrade_server_tunnel(server_tunnel).await });

        sleep(Duration::from_millis(1500)).await;

        let client_task = tokio::spawn(async move { upgrade_client_tunnel(client_tunnel).await });

        let (server_res, client_res) = tokio::join!(server_task, client_task);
        let (_, secure) = server_res.unwrap().unwrap();
        assert!(secure);
        assert!(client_res.unwrap().is_ok());
    }

    #[tokio::test]
    async fn noise_nk_authenticates_controller_and_rejects_wrong_pubkey() {
        if !web_secure_tunnel_supported() {
            return;
        }
        let server_kp = WebServerStaticKeypair::generate();
        let parsed = parse_key_32(&server_kp.public_key_b64()).unwrap();
        assert_eq!(parsed, *server_kp.public_key());
        assert!(!format!("{server_kp:?}").contains(&server_kp.private_key_b64()));

        // Matching pinned public key succeeds in a single handshake and carries encrypted traffic.
        let (server_tunnel, client_tunnel) = create_ring_tunnel_pair();
        let priv_key = *server_kp.private_key();
        let pub_key = *server_kp.public_key();
        let (server_res, client_res) = tokio::join!(
            accept_or_upgrade_server_tunnel_with_key(server_tunnel, Some(&priv_key)),
            upgrade_client_tunnel_nk(client_tunnel, &pub_key),
        );
        let (server_sec, is_sec) = server_res.unwrap();
        assert!(is_sec);
        let client_sec = client_res.unwrap();
        let (mut srv_rx, _) = server_sec.split();
        let (_, mut cli_tx) = client_sec.split();
        let mut msg = ZCPacket::new_with_payload(b"nk-authenticated");
        msg.fill_peer_manager_hdr(1, 2, PacketType::RpcReq as u8);
        cli_tx.send(msg).await.unwrap();
        let got = srv_rx.next().await.unwrap().unwrap();
        assert_eq!(got.payload(), b"nk-authenticated");

        // Wrong pinned public key fails cryptographically without leaking payload.
        let wrong_kp = WebServerStaticKeypair::generate();
        let (server_tunnel, client_tunnel) = create_ring_tunnel_pair();
        let (server_res, client_res) = tokio::join!(
            accept_or_upgrade_server_tunnel_with_key(server_tunnel, Some(&priv_key)),
            upgrade_client_tunnel_nk(client_tunnel, wrong_kp.public_key()),
        );
        assert!(server_res.is_err() || client_res.is_err());
    }
}
