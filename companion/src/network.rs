use crate::{
    compatibility::GameBuildIdentity,
    model::{Envelope, ParticipantRole, RenderSample, PROTOCOL_VERSION},
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use hmac::{Hmac, Mac};
use quinn::{crypto::rustls::QuicClientConfig, Connection, Endpoint, RecvStream, SendStream};
use rcgen::generate_simple_self_signed;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, RwLock, Semaphore};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;
const AUTH_IDENTITY: &[u8] = b"beatblock-online-room-v3";
const MAX_CONTROL_FRAME: usize = 64 * 1024;
const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);
const MAX_PASSWORD_FAILURE_IPS: usize = 4_096;
const MAX_PASSWORD_FAILURES_PER_IP: usize = 5;
/// Rate-limiting bucket key. IPv4 addresses are tracked per-address (full
/// 32-bit). IPv6 addresses are collapsed to their /64 prefix — the smallest
/// standard routed allocation — so all 2^64 addresses within one /64 share a
/// single bucket and a single failure counter. Without this, one machine with a
/// routed /64 could fill the 4 096-entry table using distinct /128 addresses
/// and evict every other legitimate player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RateLimitBucket {
    /// Full IPv4 address — each host is its own bucket.
    V4(Ipv4Addr),
    /// Top 64 bits of an IPv6 address (the /64 network prefix).
    V6Prefix([u8; 8]),
}

impl RateLimitBucket {
    fn from_addr(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(v4) => RateLimitBucket::V4(v4),
            IpAddr::V6(v6) => {
                let octets = v6.octets();
                let mut prefix = [0u8; 8];
                prefix.copy_from_slice(&octets[..8]);
                RateLimitBucket::V6Prefix(prefix)
            }
        }
    }
}

const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const QUIC_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const QUIC_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_REJECTION_FLUSH_DELAY: Duration = Duration::from_millis(250);
const MAX_PENDING_AUTHENTICATIONS: usize = 64;
const OUTGOING_QUEUE_CAPACITY: usize = 512;
const TARGETED_SEND_TIMEOUT: Duration = Duration::from_millis(250);
const TRANSFER_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TRANSFER_REQUEST_ID_CHARS: usize = 80;
const MAX_TRANSFER_NAME_CHARS: usize = 256;

/// Resolves a host address or `bbt://` join URI to an IPv4 socket address for
/// the IPv4-only QUIC transport, preferring IPv4 even on dual-stack hosts where
/// `localhost` or DNS returns IPv6 (`[::1]` / `AAAA`) records first.
pub(crate) async fn resolve_ipv4_address(value: &str) -> Result<SocketAddr> {
    let trimmed = value.trim();
    let stripped = trimmed
        .strip_prefix("bbt://")
        .unwrap_or(trimmed)
        .split('?')
        .next()
        .unwrap_or(trimmed);
    let with_port = if stripped.starts_with('[') {
        if stripped.contains("]:") {
            stripped.to_owned()
        } else {
            format!("{stripped}:{}", crate::model::DEFAULT_HOST_PORT)
        }
    } else if stripped.matches(':').count() == 1 {
        stripped.to_owned()
    } else if stripped.contains(':') {
        format!("[{stripped}]:{}", crate::model::DEFAULT_HOST_PORT)
    } else {
        format!("{stripped}:{}", crate::model::DEFAULT_HOST_PORT)
    };
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host(&with_port).await?.collect();
    if resolved.is_empty() {
        bail!("host address did not resolve");
    }
    resolved
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "host address resolved only to IPv6, which is not supported by the IPv4-only direct QUIC transport"
            )
        })
}

#[derive(Default)]
struct PasswordRateLimiter {
    failures: HashMap<RateLimitBucket, VecDeque<Instant>>,
    in_flight: HashMap<RateLimitBucket, usize>,
}

impl PasswordRateLimiter {
    fn try_reserve(&mut self, bucket: RateLimitBucket, now: Instant) -> bool {
        prune_password_failures(&mut self.failures, now);
        let recorded = self.failures.get(&bucket).map_or(0, VecDeque::len);
        let pending = self.in_flight.get(&bucket).copied().unwrap_or(0);
        if recorded.saturating_add(pending) >= MAX_PASSWORD_FAILURES_PER_IP {
            return false;
        }
        *self.in_flight.entry(bucket).or_insert(0) += 1;
        true
    }

    fn release_in_flight(&mut self, bucket: RateLimitBucket) {
        if let Some(count) = self.in_flight.get_mut(&bucket) {
            if *count <= 1 {
                self.in_flight.remove(&bucket);
            } else {
                *count -= 1;
            }
        }
    }
}

struct PasswordAttemptReservation {
    limiter: Arc<Mutex<PasswordRateLimiter>>,
    bucket: RateLimitBucket,
    armed: bool,
}

impl PasswordAttemptReservation {
    fn finish_password_failure(mut self, now: Instant) {
        self.armed = false;
        let mut limiter = self
            .limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        limiter.release_in_flight(self.bucket);
        record_password_failure(&mut limiter.failures, self.bucket, now);
    }

    fn finish_password_success(mut self) {
        self.armed = false;
        let mut limiter = self
            .limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        limiter.release_in_flight(self.bucket);
    }
}

impl Drop for PasswordAttemptReservation {
    fn drop(&mut self) {
        if self.armed {
            let mut limiter = self
                .limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            limiter.release_in_flight(self.bucket);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct HostGameBuildPolicy {
    required: bool,
    identity: Option<GameBuildIdentity>,
}

#[derive(Debug, Clone)]
pub enum NetworkEvent {
    Authenticated {
        session_id: String,
        display_name: String,
        role: ParticipantRole,
        remote_address: SocketAddr,
        hosting: bool,
    },
    Envelope {
        session_id: String,
        envelope: Envelope,
    },
    RenderSample {
        session_id: String,
        sample: RenderSample,
    },
    ChartTransferProgress {
        session_id: String,
        request_id: String,
        received: u64,
        total: u64,
    },
    ChartTransferReceived {
        session_id: String,
        header: ChartTransferHeader,
        path: PathBuf,
        executable_content_confirmed: bool,
    },
    ChartTransferFailed {
        session_id: String,
        request_id: String,
        reason: String,
    },
    Disconnected {
        session_id: String,
        reason: String,
    },
    Diagnostic(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChartTransferHeader {
    pub request_id: String,
    pub name: String,
    pub size: u64,
    pub archive_sha256: String,
    pub chart_hash: String,
    pub contains_executable_content: bool,
}

impl ChartTransferHeader {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.request_id.is_empty()
            || self.request_id.chars().count() > MAX_TRANSFER_REQUEST_ID_CHARS
        {
            bail!("chart transfer request id exceeds the safety limit");
        }
        if self.name.is_empty() || self.name.chars().count() > MAX_TRANSFER_NAME_CHARS {
            bail!("chart transfer name exceeds the safety limit");
        }
        if self.size == 0 || self.size > crate::transfer::MAX_TRANSFER_BYTES {
            bail!("chart transfer size is outside the 1 byte to 1 GiB safety range");
        }
        if !is_sha256_hex(&self.archive_sha256) || !is_sha256_hex(&self.chart_hash) {
            bail!("chart transfer metadata contains an invalid SHA-256 digest");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthHello {
    version: u8,
    /// Protocol v3 predates room modifiers, so the explicit capability closes
    /// the downgrade path where an older runtime would accept but ignore them.
    #[serde(default)]
    room_modifiers_supported: bool,
    display_name: String,
    role: ParticipantRole,
    spake_message: String,
    #[serde(default)]
    resume_token: Option<String>,
    #[serde(default)]
    game_build: Option<GameBuildIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthChallenge {
    version: u8,
    #[serde(default)]
    room_modifiers_supported: bool,
    #[serde(default)]
    spake_message: String,
    #[serde(default)]
    nonce: String,
    #[serde(default)]
    certificate_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthProof {
    proof: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthWelcome {
    accepted: bool,
    session_id: String,
    message: String,
    #[serde(default)]
    resume_token: Option<String>,
    #[serde(default)]
    server_proof: Option<String>,
}

#[derive(Debug, Clone)]
struct IncomingTransferAuthorization {
    header: ChartTransferHeader,
    executable_content_confirmed: bool,
}

/// Removes a partially received archive if its task errors, disconnects, or is
/// cancelled. Completed files are explicitly disarmed after ownership passes
/// to the application state.
struct TemporaryTransferFile {
    path: PathBuf,
    armed: bool,
}

impl Drop for TemporaryTransferFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Clone)]
pub struct NetworkHub {
    events: mpsc::Sender<NetworkEvent>,
    peers: Arc<RwLock<HashMap<String, mpsc::Sender<Envelope>>>>,
    peer_connections: Arc<RwLock<HashMap<String, Connection>>>,
    server_writer: Arc<RwLock<Option<mpsc::Sender<Envelope>>>>,
    server_connection: Arc<RwLock<Option<Connection>>>,
    endpoint: Arc<Mutex<Option<Endpoint>>>,
    password_rate_limiter: Arc<Mutex<PasswordRateLimiter>>,
    resume_sessions: Arc<RwLock<HashMap<String, String>>>,
    client_resume_token: Arc<RwLock<Option<String>>>,
    incoming_transfer_authorizations:
        Arc<RwLock<HashMap<(String, String), IncomingTransferAuthorization>>>,
    host_game_build_policy: Arc<RwLock<HostGameBuildPolicy>>,
}

impl NetworkHub {
    pub fn new(events: mpsc::Sender<NetworkEvent>) -> Self {
        Self {
            events,
            peers: Arc::new(RwLock::new(HashMap::new())),
            peer_connections: Arc::new(RwLock::new(HashMap::new())),
            server_writer: Arc::new(RwLock::new(None)),
            server_connection: Arc::new(RwLock::new(None)),
            endpoint: Arc::new(Mutex::new(None)),
            password_rate_limiter: Arc::new(Mutex::new(PasswordRateLimiter::default())),
            resume_sessions: Arc::new(RwLock::new(HashMap::new())),
            client_resume_token: Arc::new(RwLock::new(None)),
            incoming_transfer_authorizations: Arc::new(RwLock::new(HashMap::new())),
            host_game_build_policy: Arc::new(RwLock::new(HostGameBuildPolicy::default())),
        }
    }

    pub async fn start_host(&self, port: u16, password: String) -> Result<SocketAddr> {
        self.start_host_with_game_build(port, password, None, false)
            .await
    }

    pub async fn start_host_with_game_build(
        &self,
        port: u16,
        password: String,
        identity: Option<GameBuildIdentity>,
        require_same_game_build: bool,
    ) -> Result<SocketAddr> {
        self.shutdown().await;
        self.resume_sessions.write().await.clear();
        *self.client_resume_token.write().await = None;
        if require_same_game_build && identity.is_none() {
            bail!(
                "Beatblock build matching requires a running game build identity; disable Same Build only for casual compatibility testing"
            );
        }
        if let Some(identity) = identity.as_ref() {
            identity.validate()?;
        }
        *self.host_game_build_policy.write().await = HostGameBuildPolicy {
            required: require_same_game_build,
            identity,
        };
        if password.chars().count() < 4 || password.chars().count() > 128 {
            bail!("room password must contain 4-128 characters");
        }
        let certified = generate_simple_self_signed(vec!["beatblock-online.local".into()])?;
        let cert_der = certified.cert.der().clone();
        let certificate_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
        let key = PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der());
        let mut server_config = quinn::ServerConfig::with_single_cert(vec![cert_der], key.into())?;
        let transport = Arc::get_mut(&mut server_config.transport)
            .context("QUIC server transport configuration was unexpectedly shared")?;
        configure_transport(transport)?;
        let endpoint = Endpoint::server(
            server_config,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
        )?;
        let mut address = endpoint.local_addr()?;
        if address.ip().is_unspecified() {
            address.set_ip(local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        }
        *self.endpoint.lock().expect("endpoint mutex poisoned") = Some(endpoint.clone());
        let hub = self.clone();
        tokio::spawn(async move {
            // A remote peer that never opens its authentication stream must not
            // retain a task and QUIC connection indefinitely.
            let authentication_slots = Arc::new(Semaphore::new(MAX_PENDING_AUTHENTICATIONS));
            while let Some(incoming) = endpoint.accept().await {
                let Ok(authentication_slot) = authentication_slots.clone().try_acquire_owned()
                else {
                    incoming.refuse();
                    continue;
                };
                let hub = hub.clone();
                let password = password.clone();
                let certificate_sha256 = certificate_sha256;
                tokio::spawn(async move {
                    let _authentication_slot = authentication_slot;
                    let connected = tokio::time::timeout(AUTH_TIMEOUT, incoming).await;
                    let error = match connected {
                        Ok(Ok(connection)) => {
                            match tokio::time::timeout(
                                AUTH_TIMEOUT,
                                hub.accept_peer(connection.clone(), &password, &certificate_sha256),
                            )
                            .await
                            {
                                Ok(Ok(())) => None,
                                Ok(Err(error)) => Some(error.to_string()),
                                Err(_) => {
                                    connection.close(1u32.into(), b"authentication timed out");
                                    Some("room authentication timed out".into())
                                }
                            }
                        }
                        Ok(Err(error)) => Some(error.to_string()),
                        Err(_) => Some("QUIC connection handshake timed out".into()),
                    };
                    if let Some(error) = error {
                        let _ = hub.events.send(NetworkEvent::Diagnostic(error)).await;
                    }
                });
            }
        });
        Ok(address)
    }

    pub async fn join(
        &self,
        address: SocketAddr,
        password: &str,
        display_name: &str,
        role: ParticipantRole,
    ) -> Result<String> {
        self.join_with_game_build(address, password, display_name, role, None)
            .await
    }

    pub async fn join_with_game_build(
        &self,
        address: SocketAddr,
        password: &str,
        display_name: &str,
        role: ParticipantRole,
        game_build: Option<GameBuildIdentity>,
    ) -> Result<String> {
        if password.chars().count() < 4 || password.chars().count() > 128 {
            bail!("room password must contain 4-128 characters");
        }
        let display_name = display_name.trim();
        if display_name.is_empty() || display_name.chars().count() > 48 {
            bail!("display name must contain 1-48 characters");
        }
        if role == ParticipantRole::Host {
            bail!("a joining peer cannot request the host role");
        }
        tokio::time::timeout(
            JOIN_TIMEOUT,
            self.join_inner(address, password, display_name, role, game_build, true),
        )
        .await
        .context("timed out while connecting to the room")?
    }

    async fn join_inner(
        &self,
        address: SocketAddr,
        password: &str,
        display_name: &str,
        role: ParticipantRole,
        game_build: Option<GameBuildIdentity>,
        room_modifiers_supported: bool,
    ) -> Result<String> {
        self.shutdown().await;
        let mut endpoint = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))?;
        endpoint.set_default_client_config(insecure_client_config()?);
        let connection = endpoint
            .connect(address, "beatblock-online.local")?
            .await
            .context("connect to host QUIC endpoint")?;
        let observed_certificate_sha256 = peer_certificate_sha256(&connection)?;
        let (mut send, mut recv) = connection.open_bi().await?;
        let (spake, client_message) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(password.as_bytes()),
            &Identity::new(AUTH_IDENTITY),
        );
        write_frame(
            &mut send,
            &AuthHello {
                version: PROTOCOL_VERSION,
                room_modifiers_supported,
                display_name: display_name.trim().into(),
                role,
                spake_message: BASE64.encode(&client_message),
                resume_token: self.client_resume_token.read().await.clone(),
                game_build,
            },
        )
        .await?;
        let challenge: AuthChallenge = read_frame(&mut recv).await?;
        if let Some(error) = challenge.error {
            bail!(error);
        }
        if challenge.version != PROTOCOL_VERSION {
            bail!("host uses incompatible protocol version");
        }
        if !challenge.room_modifiers_supported {
            bail!("host cannot enforce room modifiers; update the host's Beatblock Online runtime");
        }
        let challenged_certificate_sha256 = hex::decode(&challenge.certificate_sha256)
            .context("host certificate digest is invalid")?;
        if !constant_time_eq(&challenged_certificate_sha256, &observed_certificate_sha256) {
            bail!("host authentication was bound to a different TLS certificate");
        }
        let server_message = BASE64.decode(&challenge.spake_message)?;
        let nonce = BASE64.decode(&challenge.nonce)?;
        let key = spake
            .finish(&server_message)
            .map_err(|_| anyhow::anyhow!("password exchange failed"))?;
        let proof = auth_proof(
            &key,
            &client_message,
            &server_message,
            &nonce,
            &observed_certificate_sha256,
            b"client",
        )?;
        write_frame(&mut send, &AuthProof { proof }).await?;
        let welcome: AuthWelcome = read_frame(&mut recv).await?;
        if !welcome.accepted {
            bail!(welcome.message);
        }
        let expected_server_proof = auth_proof(
            &key,
            &client_message,
            &server_message,
            &nonce,
            &observed_certificate_sha256,
            b"server",
        )?;
        let server_proof = welcome
            .server_proof
            .as_deref()
            .context("host did not prove possession of the room password")?;
        if !constant_time_eq(server_proof.as_bytes(), expected_server_proof.as_bytes()) {
            bail!("host password proof is invalid");
        }
        *self.client_resume_token.write().await = welcome.resume_token.clone();
        let (outgoing_tx, outgoing_rx) = mpsc::channel(OUTGOING_QUEUE_CAPACITY);
        {
            let mut server_conn = self.server_connection.write().await;
            let mut server_writer = self.server_writer.write().await;
            *server_writer = Some(outgoing_tx);
            *server_conn = Some(connection.clone());
        }
        *self.endpoint.lock().expect("endpoint mutex poisoned") = Some(endpoint);
        self.spawn_writer(send, outgoing_rx, connection.clone());
        self.spawn_reader(welcome.session_id.clone(), recv, connection.clone(), false);
        let _ = self.events.try_send(NetworkEvent::Authenticated {
            session_id: welcome.session_id.clone(),
            display_name: display_name.trim().into(),
            role,
            remote_address: address,
            hosting: false,
        });
        Ok(welcome.session_id)
    }

    pub async fn broadcast(&self, envelope: Envelope) {
        let peer_writers = self
            .peers
            .read()
            .await
            .iter()
            .map(|(session_id, writer)| (session_id.clone(), writer.clone()))
            .collect::<Vec<_>>();
        let mut overloaded_peers = Vec::new();
        for (session_id, writer) in peer_writers {
            if writer.try_send(envelope.clone()).is_err() {
                overloaded_peers.push(session_id);
            }
        }
        for session_id in overloaded_peers {
            self.disconnect_peer(
                &session_id,
                "Disconnected because the control-message queue was full",
                true,
            )
            .await;
        }
        let server_writer = self.server_writer.read().await.clone();
        if let Some(writer) = server_writer {
            if writer.try_send(envelope).is_err() {
                *self.server_writer.write().await = None;
                if let Some(connection) = self.server_connection.read().await.clone() {
                    connection.close(1u32.into(), b"control-message queue was full");
                }
            }
        }
    }

    pub async fn send_to(&self, session_id: &str, envelope: Envelope) -> Result<()> {
        if let Some(writer) = self.peers.read().await.get(session_id).cloned() {
            match tokio::time::timeout(TARGETED_SEND_TIMEOUT, writer.send(envelope)).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => {
                    self.disconnect_peer(session_id, "Control stream closed", true)
                        .await;
                    return Err(error.into());
                }
                Err(_) => {
                    self.disconnect_peer(
                        session_id,
                        "Disconnected because the control-message queue was full",
                        true,
                    )
                    .await;
                    bail!("timed out enqueueing a control message for {session_id}");
                }
            }
        }
        if let Some(writer) = self.server_writer.read().await.clone() {
            match tokio::time::timeout(TARGETED_SEND_TIMEOUT, writer.send(envelope)).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => {
                    *self.server_writer.write().await = None;
                    if let Some(connection) = self.server_connection.read().await.clone() {
                        connection.close(1u32.into(), b"control stream closed");
                    }
                    return Err(error.into());
                }
                Err(_) => {
                    *self.server_writer.write().await = None;
                    if let Some(connection) = self.server_connection.read().await.clone() {
                        connection.close(1u32.into(), b"control-message queue was full");
                    }
                    bail!("timed out enqueueing a control message for the room host");
                }
            }
        }
        bail!("network session is not connected")
    }

    /// Grants exactly one incoming archive stream permission for the supplied
    /// session and metadata. Authorization is consumed even when a sender
    /// reuses the request ID with different metadata, preventing retries from
    /// turning a prior consent decision into a wildcard.
    pub async fn authorize_incoming_chart_transfer(
        &self,
        session_id: &str,
        header: ChartTransferHeader,
        executable_content_confirmed: bool,
    ) -> Result<()> {
        header.validate()?;
        if header.contains_executable_content && !executable_content_confirmed {
            bail!("executable chart content requires explicit confirmation");
        }
        let key = (session_id.to_owned(), header.request_id.clone());
        let mut authorizations = self.incoming_transfer_authorizations.write().await;
        if authorizations.contains_key(&key) {
            bail!("chart transfer request is already authorized");
        }
        authorizations.insert(
            key,
            IncomingTransferAuthorization {
                header,
                executable_content_confirmed,
            },
        );
        Ok(())
    }

    pub async fn clear_incoming_chart_transfers(&self) {
        self.incoming_transfer_authorizations.write().await.clear();
    }

    pub async fn send_render_sample(&self, sample: &RenderSample) -> Result<()> {
        let bytes = sample.encode().to_vec().into();
        if let Some(connection) = self.server_connection.read().await.as_ref() {
            connection.send_datagram(bytes)?;
            return Ok(());
        }
        bail!("render datagrams are sent by participants, not the host")
    }

    /// Relays an already validated render sample only to authorized
    /// Commentators. This avoids broadcasting high-rate telemetry to ordinary
    /// spectators and keeps local mirror enablement an explicit subscription.
    pub async fn send_render_sample_to(
        &self,
        session_ids: &[String],
        sample: &RenderSample,
    ) -> Result<()> {
        let bytes = sample.encode().to_vec();
        let connections = self.peer_connections.read().await;
        for session_id in session_ids {
            if let Some(connection) = connections.get(session_id) {
                if let Err(error) = connection.send_datagram(bytes.clone().into()) {
                    tracing::debug!(
                        %session_id,
                        %error,
                        "failed to relay render sample datagram to commentator"
                    );
                }
            }
        }
        Ok(())
    }

    /// Sends one bounded chart archive on a QUIC uni stream. Control messages
    /// carry consent and metadata; package bytes never compete with the room's
    /// ordered control stream.
    pub async fn send_chart_transfer(
        &self,
        session_id: &str,
        header: &ChartTransferHeader,
        path: &std::path::Path,
    ) -> Result<()> {
        if header.size > crate::transfer::MAX_TRANSFER_BYTES {
            bail!("chart transfer exceeds 1 GiB");
        }
        let connection = self
            .peer_connections
            .read()
            .await
            .get(session_id)
            .cloned()
            .context("chart transfer peer is not connected")?;
        let mut stream = connection.open_uni().await?;
        write_frame(&mut stream, header).await?;
        let mut file = tokio::fs::File::open(path).await?;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut sent = 0u64;
        loop {
            let count = file.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            sent = sent.saturating_add(count as u64);
            if sent > header.size || sent > crate::transfer::MAX_TRANSFER_BYTES {
                stream.reset(2u32.into())?;
                bail!("chart package changed or exceeded its offered size");
            }
            stream.write_all(&buffer[..count]).await?;
        }
        if sent != header.size {
            stream.reset(2u32.into())?;
            bail!("chart package size changed during transfer");
        }
        stream.finish()?;
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown_with_reason("Runtime stopped").await;
    }

    /// Close every transport with a user-facing reason that the remote room
    /// lifecycle can classify without presenting an intentional close as a
    /// runtime crash.
    pub async fn shutdown_with_reason(&self, reason: &str) {
        if let Some(endpoint) = self
            .endpoint
            .lock()
            .expect("endpoint mutex poisoned")
            .take()
        {
            endpoint.close(0u32.into(), reason.as_bytes());
        }
        self.peers.write().await.clear();
        self.peer_connections.write().await.clear();
        *self.server_writer.write().await = None;
        *self.server_connection.write().await = None;
        self.incoming_transfer_authorizations.write().await.clear();
        *self.host_game_build_policy.write().await = HostGameBuildPolicy::default();
    }

    pub async fn peer_count(&self) -> usize {
        self.peers.read().await.len()
    }

    pub async fn disconnect_peer(&self, session_id: &str, reason: &str, allow_resume: bool) {
        if !allow_resume {
            self.resume_sessions
                .write()
                .await
                .retain(|_, mapped_session| mapped_session != session_id);
        }
        self.peers.write().await.remove(session_id);
        self.incoming_transfer_authorizations
            .write()
            .await
            .retain(|(authorized_session, _), _| authorized_session != session_id);
        if let Some(connection) = self.peer_connections.write().await.remove(session_id) {
            connection.close(1u32.into(), reason.as_bytes());
            if allow_resume {
                let _ = self.events.try_send(NetworkEvent::Disconnected {
                    session_id: session_id.to_owned(),
                    reason: reason.to_owned(),
                });
            }
        }
    }

    pub async fn clear_client_resume(&self) {
        *self.client_resume_token.write().await = None;
    }

    /// A host may relax exact-build matching for the lifetime of the current
    /// room. Re-enabling requires creating a new room so an in-flight relaxed
    /// authentication can never slip into a newly strict roster.
    pub async fn relax_host_game_build_policy(&self) {
        self.host_game_build_policy.write().await.required = false;
    }

    async fn accept_peer(
        &self,
        connection: Connection,
        password: &str,
        certificate_sha256: &[u8; 32],
    ) -> Result<()> {
        let remote_address = connection.remote_address();
        let bucket = RateLimitBucket::from_addr(remote_address.ip());
        let reservation = {
            let mut limiter = self
                .password_rate_limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !limiter.try_reserve(bucket, Instant::now()) {
                None
            } else {
                Some(PasswordAttemptReservation {
                    limiter: self.password_rate_limiter.clone(),
                    bucket,
                    armed: true,
                })
            }
        };
        let Some(reservation) = reservation else {
            let message = "Too many password attempts; retry later";
            if let Ok(Ok((mut send, _recv))) =
                tokio::time::timeout(Duration::from_secs(1), connection.accept_bi()).await
            {
                reject_before_challenge(&connection, &mut send, message).await;
            } else {
                connection.close(1u32.into(), message.as_bytes());
            }
            bail!("too many password attempts from {remote_address}; retry later");
        };
        let (mut send, mut recv) = connection.accept_bi().await?;
        let hello: AuthHello = read_frame(&mut recv).await?;
        if hello.version != PROTOCOL_VERSION {
            let reason = "This room uses Beatblock Online protocol v3; update every client";
            reject_before_challenge(&connection, &mut send, reason).await;
            bail!("incompatible participant protocol");
        }
        if !hello.room_modifiers_supported {
            let reason =
                "participant cannot enforce room modifiers; update every Beatblock Online client";
            reject_before_challenge(&connection, &mut send, reason).await;
            bail!("{reason}");
        }
        let client_message = BASE64.decode(hello.spake_message)?;
        let (spake, server_message) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(password.as_bytes()),
            &Identity::new(AUTH_IDENTITY),
        );
        let key = spake
            .finish(&client_message)
            .map_err(|_| anyhow::anyhow!("password exchange failed"))?;
        let nonce_bytes: [u8; 32] = rand::random();
        write_frame(
            &mut send,
            &AuthChallenge {
                version: PROTOCOL_VERSION,
                room_modifiers_supported: true,
                spake_message: BASE64.encode(&server_message),
                nonce: BASE64.encode(nonce_bytes),
                certificate_sha256: hex::encode(certificate_sha256),
                error: None,
            },
        )
        .await?;
        let proof: AuthProof = read_frame(&mut recv).await?;
        let expected = auth_proof(
            &key,
            &client_message,
            &server_message,
            &nonce_bytes,
            certificate_sha256,
            b"client",
        )?;
        if !constant_time_eq(proof.proof.as_bytes(), expected.as_bytes()) {
            reservation.finish_password_failure(Instant::now());
            reject_after_challenge(&connection, &mut send, "Incorrect room password").await;
            bail!("room password authentication failed for {remote_address}");
        }
        reservation.finish_password_success();
        let build_check = {
            let policy = self.host_game_build_policy.read().await;
            game_build_allowed(&policy, hello.game_build.as_ref())
        };
        if let Err(reason) = build_check {
            reject_after_challenge(&connection, &mut send, &reason).await;
            return Ok(());
        }
        self.password_rate_limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .failures
            .remove(&bucket);
        let (session_id, resume_token) = if let Some(token) = hello.resume_token.as_ref() {
            let session = self.resume_sessions.read().await.get(token).cloned();
            if let Some(session) = session {
                // The client proved both the room password and the opaque
                // session resume token. Supersede any stale connection that
                // has not hit idle timeout yet instead of deadlocking the
                // 30-second reconnect window.
                (session, token.clone())
            } else {
                (Uuid::new_v4().to_string(), random_resume_token())
            }
        } else {
            (Uuid::new_v4().to_string(), random_resume_token())
        };
        self.resume_sessions
            .write()
            .await
            .insert(resume_token.clone(), session_id.clone());
        write_frame(
            &mut send,
            &AuthWelcome {
                accepted: true,
                session_id: session_id.clone(),
                message: "Authenticated; awaiting room admission policy".into(),
                resume_token: Some(resume_token),
                server_proof: Some(auth_proof(
                    &key,
                    &client_message,
                    &server_message,
                    &nonce_bytes,
                    certificate_sha256,
                    b"server",
                )?),
            },
        )
        .await?;
        let (outgoing_tx, outgoing_rx) = mpsc::channel(OUTGOING_QUEUE_CAPACITY);
        let superseded_connection = {
            let mut peer_conns = self.peer_connections.write().await;
            let mut peers = self.peers.write().await;
            peers.insert(session_id.clone(), outgoing_tx);
            peer_conns.insert(session_id.clone(), connection.clone())
        };
        self.spawn_writer(send, outgoing_rx, connection.clone());
        self.spawn_reader(session_id.clone(), recv, connection.clone(), true);
        if let Some(previous) = superseded_connection {
            if previous.stable_id() != connection.stable_id() {
                previous.close(1u32.into(), b"Session superseded by reconnect");
            }
        }
        let _ = self
            .events
            .send(NetworkEvent::Authenticated {
                session_id,
                display_name: hello.display_name,
                role: hello.role,
                remote_address,
                hosting: true,
            })
            .await;
        Ok(())
    }

    fn spawn_writer(
        &self,
        mut send: SendStream,
        mut outgoing: mpsc::Receiver<Envelope>,
        connection: Connection,
    ) {
        let events = self.events.clone();
        tokio::spawn(async move {
            while let Some(envelope) = outgoing.recv().await {
                if let Err(error) = write_frame(&mut send, &envelope).await {
                    let _ = events.try_send(NetworkEvent::Diagnostic(error.to_string()));
                    if connection.close_reason().is_none() {
                        connection.close(1u32.into(), b"Control stream write failed");
                    }
                    break;
                }
            }
            let _ = send.finish();
        });
    }

    fn spawn_reader(
        &self,
        session_id: String,
        mut recv: RecvStream,
        connection: Connection,
        hosting: bool,
    ) {
        let events = self.events.clone();
        let peers = self.peers.clone();
        let peer_connections = self.peer_connections.clone();
        let server_writer = self.server_writer.clone();
        let server_connection = self.server_connection.clone();
        let incoming_transfer_authorizations = self.incoming_transfer_authorizations.clone();
        let stable_id = connection.stable_id();
        tokio::spawn(async move {
            let reliable_events = events.clone();
            let reliable_session = session_id.clone();
            let reliable_connection = connection.clone();
            let reliable = tokio::spawn(async move {
                loop {
                    match read_frame::<Envelope>(&mut recv).await {
                        Ok(envelope) if envelope.version == PROTOCOL_VERSION => {
                            let _ = reliable_events
                                .send(NetworkEvent::Envelope {
                                    session_id: reliable_session.clone(),
                                    envelope,
                                })
                                .await;
                        }
                        Ok(_) => {
                            let _ = reliable_events
                                .send(NetworkEvent::Diagnostic(
                                    "Incompatible control message".into(),
                                ))
                                .await;
                            if reliable_connection.close_reason().is_none() {
                                reliable_connection
                                    .close(1u32.into(), b"Incompatible control message");
                            }
                            break;
                        }
                        Err(_) => {
                            if reliable_connection.close_reason().is_none() {
                                reliable_connection.close(1u32.into(), b"Control stream closed");
                            }
                            break;
                        }
                    }
                }
            });
            let transfer_events = events.clone();
            let transfer_session = session_id.clone();
            let transfer_connection = connection.clone();
            let transfer_authorizations = incoming_transfer_authorizations.clone();
            let transfers = tokio::spawn(async move {
                while let Ok(mut stream) = transfer_connection.accept_uni().await {
                    let mut authorized_request_id: Option<String> = None;
                    let mut parsed_header = false;
                    let result = async {
                        let header: ChartTransferHeader =
                            tokio::time::timeout(TRANSFER_HEADER_TIMEOUT, read_frame(&mut stream))
                                .await
                                .context("chart transfer header stalled for 10 seconds")??;
                        parsed_header = true;
                        header.validate()?;
                        let authorization = consume_incoming_transfer_authorization(
                            &transfer_authorizations,
                            &transfer_session,
                            &header,
                            &mut authorized_request_id,
                        )
                        .await?;
                        let directory = std::env::temp_dir().join("beatblock-online-transfers");
                        tokio::fs::create_dir_all(&directory).await?;
                        // Never derive local paths from peer-controlled request
                        // IDs. A UUID plus create_new also prevents clobbering a
                        // concurrently received or pre-existing file.
                        let path = directory.join(format!("{}.partial", Uuid::new_v4()));
                        let mut temporary_file = TemporaryTransferFile {
                            path: path.clone(),
                            armed: true,
                        };
                        let mut file = tokio::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&path)
                            .await?;
                        let mut received = 0u64;
                        loop {
                            let chunk = tokio::time::timeout(
                                Duration::from_secs(30),
                                stream.read_chunk(64 * 1024, true),
                            )
                            .await
                            .context("chart transfer stalled for 30 seconds")??;
                            let Some(chunk) = chunk else { break };
                            received = received.saturating_add(chunk.bytes.len() as u64);
                            if received > header.size
                                || received > crate::transfer::MAX_TRANSFER_BYTES
                            {
                                bail!("incoming chart transfer exceeded its offered size");
                            }
                            file.write_all(&chunk.bytes).await?;
                            let _ = transfer_events.try_send(NetworkEvent::ChartTransferProgress {
                                session_id: transfer_session.clone(),
                                request_id: header.request_id.clone(),
                                received,
                                total: header.size,
                            });
                        }
                        file.flush().await?;
                        if received != header.size {
                            bail!("incoming chart transfer ended before completion");
                        }
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            transfer_events.send(NetworkEvent::ChartTransferReceived {
                                session_id: transfer_session.clone(),
                                header,
                                path: path.clone(),
                                executable_content_confirmed: authorization
                                    .executable_content_confirmed,
                            }),
                        )
                        .await
                        .context("application event queue stalled for 5 seconds")?
                        .context("application stopped before chart transfer completed")?;
                        temporary_file.armed = false;
                        Ok::<(), anyhow::Error>(())
                    }
                    .await;
                    if let Err(error) = result {
                        let reason = error.to_string();
                        if authorized_request_id.is_none() && !parsed_header {
                            let mut pending = transfer_authorizations.write().await;
                            if let Some(key) = pending
                                .keys()
                                .find(|(session, _)| session == &transfer_session)
                                .cloned()
                            {
                                pending.remove(&key);
                                authorized_request_id = Some(key.1);
                            }
                        }
                        if let Some(request_id) = authorized_request_id {
                            let _ = transfer_events
                                .send(NetworkEvent::ChartTransferFailed {
                                    session_id: transfer_session.clone(),
                                    request_id,
                                    reason: reason.clone(),
                                })
                                .await;
                        }
                        let _ = transfer_events
                            .send(NetworkEvent::Diagnostic(format!(
                                "chart transfer failed: {reason}"
                            )))
                            .await;
                    }
                }
            });
            while let Ok(bytes) = connection.read_datagram().await {
                match RenderSample::decode(&bytes) {
                    Ok(sample) => {
                        let _ = events.try_send(NetworkEvent::RenderSample {
                            session_id: session_id.clone(),
                            sample,
                        });
                    }
                    Err(error) => {
                        let _ = events.try_send(NetworkEvent::Diagnostic(error.to_string()));
                    }
                }
            }
            reliable.abort();
            transfers.abort();
            let still_current = if hosting {
                let mut peer_conns = peer_connections.write().await;
                if peer_conns
                    .get(&session_id)
                    .is_some_and(|current| current.stable_id() == stable_id)
                {
                    peer_conns.remove(&session_id);
                    peers.write().await.remove(&session_id);
                    incoming_transfer_authorizations
                        .write()
                        .await
                        .retain(|(authorized_session, _), _| authorized_session != &session_id);
                    true
                } else {
                    false
                }
            } else {
                let mut server_conn = server_connection.write().await;
                if server_conn
                    .as_ref()
                    .is_some_and(|current| current.stable_id() == stable_id)
                {
                    *server_conn = None;
                    *server_writer.write().await = None;
                    incoming_transfer_authorizations
                        .write()
                        .await
                        .retain(|(authorized_session, _), _| authorized_session != &session_id);
                    true
                } else {
                    false
                }
            };
            if still_current {
                let reason = match connection.close_reason() {
                    Some(quinn::ConnectionError::ApplicationClosed(close)) => {
                        String::from_utf8_lossy(&close.reason).into_owned()
                    }
                    Some(error) => error.to_string(),
                    None => "QUIC connection closed".into(),
                };
                let _ = events
                    .send(NetworkEvent::Disconnected { session_id, reason })
                    .await;
            }
        });
    }
}

async fn reject_with_frame<T: Serialize>(
    connection: &Connection,
    send: &mut SendStream,
    frame: &T,
    close_reason: &str,
) {
    if write_frame(send, frame).await.is_ok() {
        let _ = send.finish();
    }
    // Keep one connection handle alive long enough for the peer to receive the
    // structured rejection frame. Dropping the last handle immediately can
    // collapse a clear rejection into "connection lost" on fast local links.
    let rejected_connection = connection.clone();
    let reason = close_reason.to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(AUTH_REJECTION_FLUSH_DELAY).await;
        rejected_connection.close(1u32.into(), reason.as_bytes());
    });
}

async fn reject_before_challenge(connection: &Connection, send: &mut SendStream, reason: &str) {
    reject_with_frame(
        connection,
        send,
        &AuthChallenge {
            version: PROTOCOL_VERSION,
            room_modifiers_supported: true,
            spake_message: String::new(),
            nonce: String::new(),
            certificate_sha256: String::new(),
            error: Some(reason.to_owned()),
        },
        reason,
    )
    .await;
}

async fn reject_after_challenge(connection: &Connection, send: &mut SendStream, reason: &str) {
    reject_with_frame(
        connection,
        send,
        &AuthWelcome {
            accepted: false,
            session_id: String::new(),
            message: reason.to_owned(),
            resume_token: None,
            server_proof: None,
        },
        reason,
    )
    .await;
}

fn configure_transport(transport: &mut quinn::TransportConfig) -> Result<()> {
    transport.max_concurrent_bidi_streams(64u32.into());
    transport.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
    transport.datagram_send_buffer_size(4 * 1024 * 1024);
    transport.keep_alive_interval(Some(QUIC_KEEP_ALIVE_INTERVAL));
    transport.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(QUIC_MAX_IDLE_TIMEOUT)
            .context("configure QUIC idle timeout")?,
    ));
    Ok(())
}

fn game_build_allowed(
    policy: &HostGameBuildPolicy,
    participant: Option<&GameBuildIdentity>,
) -> std::result::Result<(), String> {
    if !policy.required {
        return Ok(());
    }
    let host = policy.identity.as_ref().ok_or_else(|| {
        "The host could not identify its Beatblock build. Ask the host to recreate the room with Same Build disabled.".to_owned()
    })?;
    let participant = participant.ok_or_else(|| {
        format!(
            "This room requires Beatblock {} [{}]. Your game build could not be identified.",
            host.displayed_version,
            host.short_build_id()
        )
    })?;
    participant
        .validate()
        .map_err(|_| "Your Beatblock build identity is invalid.".to_owned())?;
    if host.build_id != participant.build_id {
        return Err(format!(
            "Beatblock build mismatch: this room requires {} [{}], but you use {} [{}]. The host can disable Same Build for a casual room.",
            host.displayed_version,
            host.short_build_id(),
            participant.displayed_version,
            participant.short_build_id()
        ));
    }
    Ok(())
}

async fn write_frame<T: Serialize>(send: &mut SendStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_CONTROL_FRAME {
        bail!("control message exceeds 64 KiB");
    }
    send.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    let mut length = [0u8; 4];
    recv.read_exact(&mut length).await?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_CONTROL_FRAME {
        bail!("control message exceeds 64 KiB");
    }
    let mut bytes = vec![0u8; length];
    recv.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Authenticates the complete password-exchange transcript and the certificate
/// actually observed by the client. This turns the otherwise unauthenticated
/// self-signed QUIC certificate into a password-authenticated channel binding.
fn auth_proof(
    key: &[u8],
    client_message: &[u8],
    server_message: &[u8],
    nonce: &[u8],
    certificate_sha256: &[u8],
    label: &[u8],
) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(key)?;
    for field in [
        AUTH_IDENTITY,
        &[PROTOCOL_VERSION],
        client_message,
        server_message,
        nonce,
        certificate_sha256,
        label,
    ] {
        mac.update(&(field.len() as u64).to_le_bytes());
        mac.update(field);
    }
    Ok(BASE64.encode(mac.finalize().into_bytes()))
}

fn peer_certificate_sha256(connection: &Connection) -> Result<[u8; 32]> {
    let identity = connection
        .peer_identity()
        .context("QUIC peer did not provide a TLS identity")?;
    let certificates = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow::anyhow!("QUIC peer identity was not a certificate chain"))?;
    let certificate = certificates
        .first()
        .context("QUIC peer certificate chain was empty")?;
    Ok(Sha256::digest(certificate.as_ref()).into())
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

async fn consume_incoming_transfer_authorization(
    authorizations: &RwLock<HashMap<(String, String), IncomingTransferAuthorization>>,
    session_id: &str,
    header: &ChartTransferHeader,
    authorized_request_id: &mut Option<String>,
) -> Result<IncomingTransferAuthorization> {
    header.validate()?;
    let authorization = authorizations
        .write()
        .await
        .remove(&(session_id.to_owned(), header.request_id.clone()))
        .context("unsolicited chart transfer was rejected")?;
    *authorized_request_id = Some(header.request_id.clone());
    if authorization.header != *header {
        bail!("chart transfer metadata does not match the accepted offer");
    }
    Ok(authorization)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn random_resume_token() -> String {
    let token: [u8; 32] = rand::random();
    BASE64.encode(token)
}

/// Removes expired authentication state and enforces a hard upper bound on
/// distinct rate-limit buckets. An internet-facing host must not let spoofed or
/// rotating addresses grow this map for the lifetime of the process.
fn prune_password_failures(
    failures: &mut HashMap<RateLimitBucket, VecDeque<Instant>>,
    now: Instant,
) {
    failures.retain(|_, attempts| {
        while attempts
            .front()
            .is_some_and(|attempt| now.saturating_duration_since(*attempt) > AUTH_FAILURE_WINDOW)
        {
            attempts.pop_front();
        }
        !attempts.is_empty()
    });
}

/// Evict the bucket whose most-recent failure is the oldest, i.e. the one that
/// has been idle the longest. This is the least-recently-active entry and the
/// safest to remove: it has had the most time to exhaust its window naturally.
///
/// Self-eviction concern: can an attacker clear their own live 5-strike record
/// by flooding the table with new buckets? With /64 bucketing, every address
/// from one /64 maps to the *same* bucket, so the attacker controls exactly one
/// entry and cannot evict it with their own traffic. An attacker would need
/// MAX_PASSWORD_FAILURE_IPS distinct /64s or IPv4 addresses to push out a
/// single victim. At 4 096 buckets that is a non-trivial resource requirement,
/// and the victim simply gets a fresh (empty) bucket on their next attempt
/// rather than being permanently locked out — which is strictly better than the
/// previous bug that locked them out entirely.
fn evict_oldest_bucket(failures: &mut HashMap<RateLimitBucket, VecDeque<Instant>>) {
    // Find the bucket whose most-recent failure is furthest in the past.
    let oldest_key = failures
        .iter()
        .min_by_key(|(_, attempts)| attempts.back().copied())
        .map(|(key, _)| *key);
    if let Some(key) = oldest_key {
        failures.remove(&key);
    }
}

#[cfg(test)]
fn password_attempt_allowed(
    failures: &mut HashMap<RateLimitBucket, VecDeque<Instant>>,
    bucket: RateLimitBucket,
    now: Instant,
) -> bool {
    prune_password_failures(failures, now);
    // A full table never denies an unknown bucket. Returning false here would
    // let an attacker with many /64s lock out all legitimate players — the
    // exact defect this function replaces. Instead we evict the stalest bucket
    // at record time (see record_password_failure) and always admit unknowns.
    failures
        .get(&bucket)
        .is_none_or(|attempts| attempts.len() < MAX_PASSWORD_FAILURES_PER_IP)
}

fn record_password_failure(
    failures: &mut HashMap<RateLimitBucket, VecDeque<Instant>>,
    bucket: RateLimitBucket,
    now: Instant,
) {
    prune_password_failures(failures, now);
    if let Some(attempts) = failures.get_mut(&bucket) {
        if attempts.len() < MAX_PASSWORD_FAILURES_PER_IP {
            attempts.push_back(now);
        }
    } else {
        // If the table is at capacity, evict the least-recently-active bucket
        // before inserting. Because buckets are keyed by /64 prefix (IPv6) or
        // full address (IPv4), an attacker from one /64 owns exactly one bucket
        // and cannot evict it with their own traffic.
        if failures.len() >= MAX_PASSWORD_FAILURE_IPS {
            evict_oldest_bucket(failures);
        }
        failures.insert(bucket, VecDeque::from([now]));
    }
}

fn insecure_client_config() -> Result<quinn::ClientConfig> {
    let rustls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(SkipServerVerification::new())
        .with_no_client_auth();
    let mut client_config =
        quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(rustls_config)?));
    let mut transport = quinn::TransportConfig::default();
    configure_transport(&mut transport)?;
    client_config.transport_config(Arc::new(transport));
    Ok(client_config)
}

#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl SkipServerVerification {
    fn new() -> Arc<Self> {
        Arc::new(Self(Arc::new(rustls::crypto::ring::default_provider())))
    }
}

impl ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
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
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

pub fn certificate_fingerprint(certificate: &[u8]) -> String {
    let digest = Sha256::digest(certificate);
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    fn game_build(version: &str) -> GameBuildIdentity {
        GameBuildIdentity::from_displayed_version(version).unwrap()
    }

    #[test]
    fn legacy_protocol_v3_authentication_cannot_silently_skip_modifier_enforcement() {
        let legacy_hello: AuthHello = serde_json::from_value(serde_json::json!({
            "version":PROTOCOL_VERSION,
            "displayName":"Legacy",
            "role":"player",
            "spakeMessage":"legacy",
            "resumeToken":null,
            "gameBuild":null
        }))
        .unwrap();
        assert!(!legacy_hello.room_modifiers_supported);

        let current: AuthHello = serde_json::from_value(serde_json::json!({
            "version":PROTOCOL_VERSION,
            "roomModifiersSupported":true,
            "displayName":"Current",
            "role":"player",
            "spakeMessage":"current",
            "resumeToken":null,
            "gameBuild":null
        }))
        .unwrap();
        assert!(current.room_modifiers_supported);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn room_authentication_accepts_current_peers_and_rejects_legacy_v3_peers() {
        let (host_events, mut host_receiver) = mpsc::channel(16);
        let host = NetworkHub::new(host_events);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();

        let (current_events, _receiver) = mpsc::channel(8);
        let current = NetworkHub::new(current_events);
        current
            .join(address, "correct horse", "Current", ParticipantRole::Player)
            .await
            .unwrap();
        assert_eq!(host.peer_count().await, 1);

        let (legacy_events, _receiver) = mpsc::channel(8);
        let legacy = NetworkHub::new(legacy_events);
        let legacy_error = legacy
            .join_inner(
                address,
                "correct horse",
                "Legacy",
                ParticipantRole::Player,
                None,
                false,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(!legacy_error.is_empty());
        let host_diagnostic = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(NetworkEvent::Diagnostic(message)) = host_receiver.recv().await {
                    if message.contains("cannot enforce room modifiers") {
                        break message;
                    }
                }
            }
        })
        .await
        .expect("host must report the rejected legacy capability");
        assert!(host_diagnostic.contains("update every Beatblock Online client"));
        assert_eq!(host.peer_count().await, 1);

        legacy.shutdown().await;
        current.shutdown().await;
        host.shutdown().await;
    }

    #[tokio::test]
    async fn join_rejects_invalid_credentials_before_network_allocation() {
        let (events, _receiver) = mpsc::channel(1);
        let network = NetworkHub::new(events);
        let address: SocketAddr = "127.0.0.1:9".parse().unwrap();

        assert!(network
            .join(address, "abc", "Player", ParticipantRole::Player)
            .await
            .is_err());
        assert!(network
            .join(address, "password", "", ParticipantRole::Player)
            .await
            .is_err());
        assert!(network
            .join(address, "password", "Player", ParticipantRole::Host)
            .await
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn strict_room_rejects_a_different_beatblock_build_before_roster_authentication() {
        let host_build = game_build("1.7.1a (Early Access)[d40b7083]");
        let other_build = game_build("1.7.2 (Early Access)[abc12345]");
        let (host_events, _receiver) = mpsc::channel(16);
        let host = NetworkHub::new(host_events);
        let address = host
            .start_host_with_game_build(0, "correct horse".into(), Some(host_build.clone()), true)
            .await
            .unwrap();

        let (mismatch_events, _receiver) = mpsc::channel(8);
        let mismatch = NetworkHub::new(mismatch_events);
        let error = mismatch
            .join_with_game_build(
                address,
                "correct horse",
                "Different Build",
                ParticipantRole::Player,
                Some(other_build.clone()),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Beatblock build mismatch"), "{error}");
        assert!(error.contains("d40b7083"));
        assert!(error.contains("abc12345"));
        assert_eq!(host.peer_count().await, 0);

        let (matching_events, _receiver) = mpsc::channel(8);
        let matching = NetworkHub::new(matching_events);
        matching
            .join_with_game_build(
                address,
                "correct horse",
                "Matching Build",
                ParticipantRole::Player,
                Some(host_build),
            )
            .await
            .unwrap();
        assert_eq!(host.peer_count().await, 1);

        host.relax_host_game_build_policy().await;
        let (casual_events, _receiver) = mpsc::channel(8);
        let casual = NetworkHub::new(casual_events);
        casual
            .join_with_game_build(
                address,
                "correct horse",
                "Casual Build",
                ParticipantRole::Player,
                Some(other_build),
            )
            .await
            .unwrap();
        assert_eq!(host.peer_count().await, 2);

        casual.shutdown().await;
        matching.shutdown().await;
        host.shutdown().await;
    }

    /// Build an IPv6 address where the /64 prefix encodes `index` in the first
    /// 8 bytes. This gives each index a distinct /64 bucket even after /64
    /// collapsing, which is required to fill the failure table.
    fn ipv6_with_prefix(index: u64) -> IpAddr {
        let prefix_bytes = index.to_be_bytes();
        let mut octets = [0u8; 16];
        octets[..8].copy_from_slice(&prefix_bytes);
        IpAddr::V6(Ipv6Addr::from(octets))
    }

    #[test]
    fn password_failure_tracking_expires_and_stays_bounded() {
        let now = Instant::now();
        let stale = now - AUTH_FAILURE_WINDOW - Duration::from_secs(1);

        // Expiry: stale entries are pruned, fresh ones are kept.
        let mut failures: HashMap<RateLimitBucket, VecDeque<Instant>> = HashMap::new();
        failures.insert(
            RateLimitBucket::from_addr(IpAddr::from([10, 0, 0, 1])),
            VecDeque::from([stale]),
        );
        failures.insert(
            RateLimitBucket::from_addr(IpAddr::from([10, 0, 0, 2])),
            VecDeque::from([now]),
        );
        prune_password_failures(&mut failures, now);
        assert!(!failures.contains_key(&RateLimitBucket::from_addr(IpAddr::from([10, 0, 0, 1]))));
        assert!(failures.contains_key(&RateLimitBucket::from_addr(IpAddr::from([10, 0, 0, 2]))));

        // Bounded table: filling the table and then adding one more causes
        // eviction of the oldest entry rather than denying the new one.
        failures.clear();
        for index in 0..MAX_PASSWORD_FAILURE_IPS {
            // Use distinct /64 prefixes so each address maps to a different bucket.
            let address = ipv6_with_prefix(index as u64 + 1);
            record_password_failure(&mut failures, RateLimitBucket::from_addr(address), now);
        }
        assert_eq!(failures.len(), MAX_PASSWORD_FAILURE_IPS);

        // A brand-new address must be admitted even when the table is full.
        // Previously this returned false (the defect). Now it evicts the oldest
        // bucket and inserts the new one, so the new address is allowed.
        let overflow = IpAddr::from([192, 0, 2, 1]);
        record_password_failure(&mut failures, RateLimitBucket::from_addr(overflow), now);
        // After eviction the table stays at capacity.
        assert_eq!(failures.len(), MAX_PASSWORD_FAILURE_IPS);
        // The overflow address has exactly one failure, which is below the per-IP
        // limit, so it must be allowed (not denied as the old code did).
        assert!(password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(overflow),
            now
        ));

        // A bucket that has consumed all its attempts is still denied.
        let tracked = ipv6_with_prefix(1);
        // tracked already has 1 failure from the fill loop; add the rest.
        for _ in 1..MAX_PASSWORD_FAILURES_PER_IP {
            record_password_failure(&mut failures, RateLimitBucket::from_addr(tracked), now);
        }
        assert!(!password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(tracked),
            now
        ));
    }

    // --- Regression tests for the two-part fix ---

    #[test]
    fn full_table_admits_fresh_legitimate_address() {
        let now = Instant::now();
        let mut failures: HashMap<RateLimitBucket, VecDeque<Instant>> = HashMap::new();
        // Fill table with MAX_PASSWORD_FAILURE_IPS distinct buckets.
        for index in 0..MAX_PASSWORD_FAILURE_IPS {
            let addr = ipv6_with_prefix(index as u64 + 1);
            record_password_failure(&mut failures, RateLimitBucket::from_addr(addr), now);
        }
        assert_eq!(failures.len(), MAX_PASSWORD_FAILURE_IPS);

        // A fresh address never seen before must be admitted, even with a full table.
        let legitimate = IpAddr::from([198, 51, 100, 42]);
        assert!(password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(legitimate),
            now
        ));
    }

    #[test]
    fn ipv6_slash64_buckets_distinct_within_prefix() {
        let now = Instant::now();
        let mut failures: HashMap<RateLimitBucket, VecDeque<Instant>> = HashMap::new();

        // 4 096 addresses all in the same /64 (only lower 8 bytes differ).
        let mut base_octets = [0u8; 16];
        base_octets[..8].copy_from_slice(&42u64.to_be_bytes()); // fixed /64 prefix
        for host in 0u64..4096 {
            let mut octets = base_octets;
            octets[8..].copy_from_slice(&host.to_be_bytes());
            let addr = IpAddr::V6(Ipv6Addr::from(octets));
            record_password_failure(&mut failures, RateLimitBucket::from_addr(addr), now);
        }

        // All those addresses share one /64 bucket, so only 1 entry in the table.
        assert_eq!(failures.len(), 1);

        // The single bucket now has MAX_PASSWORD_FAILURES_PER_IP failures and
        // must be denied (all 4 096 "hosts" saturated the shared counter).
        let representative = {
            let mut octets = base_octets;
            octets[8..].copy_from_slice(&0u64.to_be_bytes());
            IpAddr::V6(Ipv6Addr::from(octets))
        };
        assert!(!password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(representative),
            now
        ));
    }

    #[test]
    fn two_ipv6_slash64s_are_limited_independently() {
        let now = Instant::now();
        let mut failures: HashMap<RateLimitBucket, VecDeque<Instant>> = HashMap::new();

        // Saturate /64 prefix A.
        let prefix_a = 0xAAAA_u64;
        let prefix_b = 0xBBBB_u64;
        let make_addr = |prefix: u64, host: u64| {
            let mut octets = [0u8; 16];
            octets[..8].copy_from_slice(&prefix.to_be_bytes());
            octets[8..].copy_from_slice(&host.to_be_bytes());
            IpAddr::V6(Ipv6Addr::from(octets))
        };

        for _ in 0..MAX_PASSWORD_FAILURES_PER_IP {
            record_password_failure(
                &mut failures,
                RateLimitBucket::from_addr(make_addr(prefix_a, 1)),
                now,
            );
        }

        // /64 A is blocked.
        assert!(!password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(make_addr(prefix_a, 1)),
            now
        ));

        // /64 B is still fully open — independent bucket.
        assert!(password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(make_addr(prefix_b, 1)),
            now
        ));
    }

    #[test]
    fn ipv4_is_limited_per_full_address() {
        let now = Instant::now();
        let mut failures: HashMap<RateLimitBucket, VecDeque<Instant>> = HashMap::new();
        let addr_a = IpAddr::from([10, 0, 0, 1]);
        let addr_b = IpAddr::from([10, 0, 0, 2]);

        // Saturate addr_a.
        for _ in 0..MAX_PASSWORD_FAILURES_PER_IP {
            record_password_failure(&mut failures, RateLimitBucket::from_addr(addr_a), now);
        }
        assert!(!password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(addr_a),
            now
        ));
        // addr_b shares a /24 but is a different bucket — still allowed.
        assert!(password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(addr_b),
            now
        ));
    }

    #[test]
    fn exhausted_bucket_stays_denied_under_eviction_pressure() {
        let now = Instant::now();
        // Use a time slightly in the past so the window hasn't expired.
        let recent = now - Duration::from_secs(1);
        let mut failures: HashMap<RateLimitBucket, VecDeque<Instant>> = HashMap::new();

        // Saturate the victim bucket with failures at `recent`.
        let victim = IpAddr::from([203, 0, 113, 1]);
        for _ in 0..MAX_PASSWORD_FAILURES_PER_IP {
            record_password_failure(&mut failures, RateLimitBucket::from_addr(victim), recent);
        }
        assert!(!password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(victim),
            now
        ));

        // Fill the rest of the table and then overflow it, causing eviction.
        // The victim's bucket must NOT be evicted: its failures are at `recent`,
        // which is newer than the fill-loop entries that were inserted at even
        // earlier synthetic times. We give the filler entries staler timestamps
        // so the eviction algorithm picks one of them.
        let staler = now - Duration::from_secs(30);
        for index in 1..MAX_PASSWORD_FAILURE_IPS {
            let addr = ipv6_with_prefix(index as u64 + 1000);
            record_password_failure(&mut failures, RateLimitBucket::from_addr(addr), staler);
        }
        // Now the table is full. Adding one more evicts the stalest filler, not the victim.
        let newcomer = ipv6_with_prefix(9_999_999);
        record_password_failure(&mut failures, RateLimitBucket::from_addr(newcomer), now);

        // The victim is still denied — its 5-failure record survived eviction pressure.
        assert!(!password_attempt_allowed(
            &mut failures,
            RateLimitBucket::from_addr(victim),
            now
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_authentication_is_closed_by_the_host() {
        let (host_events, _events) = mpsc::channel(8);
        let host = NetworkHub::new(host_events);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();

        let mut endpoint =
            Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
        endpoint.set_default_client_config(insecure_client_config().unwrap());
        let connection = endpoint
            .connect(address, "beatblock-online.local")
            .unwrap()
            .await
            .unwrap();

        // Deliberately never open the authentication stream. The host should
        // reclaim the connection instead of retaining this peer indefinitely.
        tokio::time::timeout(AUTH_TIMEOUT + Duration::from_secs(3), connection.closed())
            .await
            .expect("host did not close a stalled authentication");
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn authenticates_password_and_exchanges_control_and_datagrams() {
        let (host_events_tx, mut host_events) = mpsc::channel(32);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();
        let (client_events_tx, mut client_events) = mpsc::channel(32);
        let client = NetworkHub::new(client_events_tx);
        let session = client
            .join(address, "correct horse", "Player", ParticipantRole::Player)
            .await
            .unwrap();
        assert!(!session.is_empty());
        let authenticated =
            tokio::time::timeout(std::time::Duration::from_secs(3), host_events.recv())
                .await
                .unwrap()
                .unwrap();
        assert!(matches!(
            authenticated,
            NetworkEvent::Authenticated { hosting: true, .. }
        ));
        client
            .broadcast(Envelope::new(
                "client.ready",
                1,
                serde_json::json!({"ready":true}),
            ))
            .await;
        let control = tokio::time::timeout(std::time::Duration::from_secs(3), host_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(control, NetworkEvent::Envelope { .. }));
        let _ = client_events.recv().await;

        client.shutdown().await;
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(3), host_events.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(event, NetworkEvent::Disconnected { .. }) {
                break;
            }
        }
        let resumed = client
            .join(address, "correct horse", "Player", ParticipantRole::Player)
            .await
            .unwrap();
        assert_eq!(resumed, session, "reconnect must preserve room identity");
        loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(3), client_events.recv())
                    .await
                    .unwrap()
                    .unwrap();
            if matches!(event, NetworkEvent::Authenticated { hosting: false, .. }) {
                break;
            }
        }
        host.disconnect_peer(&session, "Removed from the room by the host", false)
            .await;
        let close_reason = loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(3), client_events.recv())
                    .await
                    .unwrap()
                    .unwrap();
            if let NetworkEvent::Disconnected { reason, .. } = event {
                break reason;
            }
        };
        assert_eq!(close_reason, "Removed from the room by the host");
        host.shutdown().await;
        client.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn streams_one_bounded_chart_archive_without_blocking_control() {
        let (host_events_tx, mut host_events) = mpsc::channel(32);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();
        let (client_events_tx, mut client_events) = mpsc::channel(32);
        let client = NetworkHub::new(client_events_tx);
        let client_session = client
            .join(address, "correct horse", "Player", ParticipantRole::Player)
            .await
            .unwrap();
        let peer = loop {
            if let NetworkEvent::Authenticated {
                session_id,
                hosting: true,
                ..
            } = host_events.recv().await.unwrap()
            {
                break session_id;
            }
        };
        let root = std::env::temp_dir().join(format!("bbt-quic-file-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("chart.zip");
        std::fs::write(&source, b"bounded chart bytes").unwrap();
        let header = ChartTransferHeader {
            request_id: "transfer-1".into(),
            name: "chart.zip".into(),
            size: std::fs::metadata(&source).unwrap().len(),
            archive_sha256: "a".repeat(64),
            chart_hash: "b".repeat(64),
            contains_executable_content: false,
        };
        client
            .authorize_incoming_chart_transfer(&client_session, header.clone(), false)
            .await
            .unwrap();
        host.send_chart_transfer(&peer, &header, &source)
            .await
            .unwrap();
        let received = loop {
            if let NetworkEvent::ChartTransferReceived { path, .. } =
                tokio::time::timeout(Duration::from_secs(3), client_events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            {
                break path;
            }
        };
        assert_eq!(std::fs::read(&received).unwrap(), b"bounded chart bytes");
        let _ = std::fs::remove_file(received);

        // The authorization was consumed by the first stream. Replaying the
        // byte-identical stream must be rejected before another file is made.
        let _ = host.send_chart_transfer(&peer, &header, &source).await;
        let diagnostic = loop {
            match tokio::time::timeout(Duration::from_secs(3), client_events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                NetworkEvent::Diagnostic(message) => break message,
                NetworkEvent::ChartTransferReceived { path, .. } => {
                    panic!("replayed transfer reached disk at {}", path.display())
                }
                _ => {}
            }
        };
        assert!(diagnostic.contains("unsolicited chart transfer"));
        let _ = std::fs::remove_dir_all(root);
        host.shutdown().await;
        client.shutdown().await;
    }

    #[tokio::test]
    async fn incoming_transfer_consent_is_exact_and_one_shot() {
        let (events, _receiver) = mpsc::channel(8);
        let hub = NetworkHub::new(events);
        let offered = ChartTransferHeader {
            request_id: "transfer-1".into(),
            name: "chart.zip".into(),
            size: 32,
            archive_sha256: "a".repeat(64),
            chart_hash: "b".repeat(64),
            contains_executable_content: true,
        };
        assert!(hub
            .authorize_incoming_chart_transfer("host", offered.clone(), false)
            .await
            .is_err());
        hub.authorize_incoming_chart_transfer("host", offered.clone(), true)
            .await
            .unwrap();

        let mut mismatched = offered.clone();
        mismatched.size += 1;
        let mut matched_id = None;
        assert!(consume_incoming_transfer_authorization(
            &hub.incoming_transfer_authorizations,
            "host",
            &mismatched,
            &mut matched_id,
        )
        .await
        .is_err());
        assert_eq!(matched_id.as_deref(), Some("transfer-1"));
        let mut second_id = None;
        assert!(consume_incoming_transfer_authorization(
            &hub.incoming_transfer_authorizations,
            "host",
            &offered,
            &mut second_id,
        )
        .await
        .is_err());
        assert!(second_id.is_none());
        assert!(hub.incoming_transfer_authorizations.read().await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aborted_authorized_transfer_emits_chart_transfer_failed() {
        let (host_events_tx, mut host_events) = mpsc::channel(32);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();
        let (client_events_tx, mut client_events) = mpsc::channel(32);
        let client = NetworkHub::new(client_events_tx);
        let client_session = client
            .join(address, "correct horse", "Player", ParticipantRole::Player)
            .await
            .unwrap();
        let peer = loop {
            if let NetworkEvent::Authenticated {
                session_id,
                hosting: true,
                ..
            } = host_events.recv().await.unwrap()
            {
                break session_id;
            }
        };
        let header = ChartTransferHeader {
            request_id: "transfer-trunc".into(),
            name: "chart.zip".into(),
            size: 1024,
            archive_sha256: "a".repeat(64),
            chart_hash: "b".repeat(64),
            contains_executable_content: false,
        };
        client
            .authorize_incoming_chart_transfer(&client_session, header.clone(), false)
            .await
            .unwrap();
        // Open a raw unidirectional stream from the host and send a valid header
        // followed by fewer bytes than declared so the receiver hits EOF mid-transfer.
        let connection = host
            .peer_connections
            .read()
            .await
            .get(&peer)
            .cloned()
            .unwrap();
        let mut send = connection.open_uni().await.unwrap();
        write_frame(&mut send, &header).await.unwrap();
        send.write_all(b"short").await.unwrap();
        send.finish().unwrap();
        let (failed_request, reason) = loop {
            if let NetworkEvent::ChartTransferFailed {
                request_id, reason, ..
            } = tokio::time::timeout(Duration::from_secs(3), client_events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                break (request_id, reason);
            }
        };
        assert_eq!(failed_request, "transfer-trunc");
        assert!(reason.contains("ended before completion"));
        host.shutdown().await;
        client.shutdown().await;
    }

    #[test]
    fn authentication_proof_binds_both_spake_messages_and_certificate() {
        let key = [7u8; 32];
        let client_message = [1u8; 32];
        let server_message = [2u8; 32];
        let nonce = [3u8; 32];
        let certificate = [4u8; 32];
        let proof = auth_proof(
            &key,
            &client_message,
            &server_message,
            &nonce,
            &certificate,
            b"server",
        )
        .unwrap();

        let mut forged_certificate = certificate;
        forged_certificate[0] ^= 1;
        let forged = auth_proof(
            &key,
            &client_message,
            &server_message,
            &nonce,
            &forged_certificate,
            b"server",
        )
        .unwrap();
        assert_ne!(proof, forged);
    }

    #[test]
    fn chart_transfer_header_limits_match_the_protocol_schema() {
        let valid = ChartTransferHeader {
            request_id: "r".repeat(MAX_TRANSFER_REQUEST_ID_CHARS),
            name: "n".repeat(MAX_TRANSFER_NAME_CHARS),
            size: 1,
            archive_sha256: "a".repeat(64),
            chart_hash: "b".repeat(64),
            contains_executable_content: false,
        };
        valid.validate().unwrap();

        let mut invalid = valid.clone();
        invalid.size = 0;
        assert!(invalid.validate().is_err());
        invalid = valid.clone();
        invalid.archive_sha256 = "A".repeat(64);
        assert!(invalid.validate().is_err());
        invalid = valid;
        invalid.request_id.push('x');
        assert!(invalid.validate().is_err());
    }

    #[tokio::test]
    async fn localhost_resolves_to_ipv4_and_ipv6_only_returns_clear_error() {
        let resolved = resolve_ipv4_address("localhost:32145").await.unwrap();
        assert_eq!(resolved, "127.0.0.1:32145".parse::<SocketAddr>().unwrap());

        let uri_resolved = resolve_ipv4_address("bbt://localhost:32145?v=3")
            .await
            .unwrap();
        assert_eq!(
            uri_resolved,
            "127.0.0.1:32145".parse::<SocketAddr>().unwrap()
        );

        let ipv6_error = resolve_ipv4_address("[::1]:32145")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            ipv6_error.contains("IPv6"),
            "expected IPv6-specific resolution error, got: {ipv6_error}"
        );
    }

    #[test]
    fn concurrent_in_flight_reservations_cannot_exceed_per_ip_password_limit() {
        let now = Instant::now();
        let bucket = RateLimitBucket::from_addr(IpAddr::from([198, 51, 100, 10]));
        let mut limiter = PasswordRateLimiter::default();
        for _ in 0..MAX_PASSWORD_FAILURES_PER_IP {
            assert!(limiter.try_reserve(bucket, now));
        }
        assert!(
            !limiter.try_reserve(bucket, now),
            "6th concurrent handshake from the same IP must be rejected"
        );

        // One succeeds and releases its slot, allowing one more attempt.
        limiter.release_in_flight(bucket);
        assert!(limiter.try_reserve(bucket, now));
        assert!(!limiter.try_reserve(bucket, now));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn resuming_while_old_connection_is_still_open_supersedes_without_stale_disconnect() {
        let (host_events_tx, mut host_events) = mpsc::channel(32);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();

        let (client_a_events_tx, mut client_a_events) = mpsc::channel(16);
        let client_a = NetworkHub::new(client_a_events_tx);
        let session_a = client_a
            .join(address, "correct horse", "Player", ParticipantRole::Player)
            .await
            .unwrap();
        let resume_token = client_a.client_resume_token.read().await.clone().unwrap();

        // Drain initial host Authenticated event.
        let initial = tokio::time::timeout(Duration::from_secs(3), host_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            initial,
            NetworkEvent::Authenticated {
                ref session_id,
                hosting: true,
                ..
            } if session_id == &session_a
        ));

        // Reconnect with the same resume token while client_a is still open on the host.
        let (client_b_events_tx, _client_b_events) = mpsc::channel(16);
        let client_b = NetworkHub::new(client_b_events_tx);
        *client_b.client_resume_token.write().await = Some(resume_token);
        let session_b = client_b
            .join(address, "correct horse", "Player", ParticipantRole::Player)
            .await
            .unwrap();
        assert_eq!(session_b, session_a);
        assert_eq!(host.peer_count().await, 1);

        // The stale connection must be closed with the supersede reason.
        let stale_reason = loop {
            if let NetworkEvent::Disconnected { reason, .. } =
                tokio::time::timeout(Duration::from_secs(3), client_a_events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            {
                break reason;
            }
        };
        assert!(
            stale_reason.contains("superseded"),
            "unexpected stale close reason: {stale_reason}"
        );

        // Host must emit the new Authenticated event and must NOT emit a stale
        // Disconnected event for the superseded session.
        let mut saw_resumed_auth = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, host_events.recv()).await {
            match event {
                NetworkEvent::Authenticated {
                    session_id,
                    hosting: true,
                    ..
                } if session_id == session_a => saw_resumed_auth = true,
                NetworkEvent::Disconnected { session_id, .. } if session_id == session_a => {
                    panic!("stale connection teardown emitted Disconnected for superseded session");
                }
                _ => {}
            }
        }
        assert!(saw_resumed_auth);
        assert_eq!(host.peer_count().await, 1);

        // Verify the superseding connection is fully functional.
        client_b
            .broadcast(Envelope::new(
                "client.ready",
                1,
                serde_json::json!({"ready": true}),
            ))
            .await;
        let env = tokio::time::timeout(Duration::from_secs(3), host_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(env, NetworkEvent::Envelope { session_id, .. } if session_id == session_a)
        );

        client_a.shutdown().await;
        client_b.shutdown().await;
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn wrong_password_protocol_mismatch_and_concurrent_burst_return_structured_errors() {
        let (host_events_tx, _host_events) = mpsc::channel(64);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();

        // Protocol v2 client receives an AuthChallenge error frame instead of a parse error.
        let mut endpoint =
            Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
        endpoint.set_default_client_config(insecure_client_config().unwrap());
        let connection = endpoint
            .connect(address, "beatblock-online.local")
            .unwrap()
            .await
            .unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        write_frame(
            &mut send,
            &AuthHello {
                version: 2,
                room_modifiers_supported: true,
                display_name: "OldClient".into(),
                role: ParticipantRole::Player,
                spake_message: BASE64.encode([0u8; 32]),
                resume_token: None,
                game_build: None,
            },
        )
        .await
        .unwrap();
        let challenge: AuthChallenge = read_frame(&mut recv).await.unwrap();
        assert!(
            challenge
                .error
                .as_deref()
                .is_some_and(|message| message.contains("protocol v3")),
            "expected structured protocol v3 error in AuthChallenge, got: {challenge:?}"
        );
        connection.close(0u32.into(), b"done");

        // Launch more concurrent wrong-password attempts than the per-IP limit.
        let mut handles = Vec::new();
        for index in 0..10 {
            let addr = address;
            handles.push(tokio::spawn(async move {
                let (tx, _rx) = mpsc::channel(4);
                let client = NetworkHub::new(tx);
                let result = client
                    .join(
                        addr,
                        "wrong password",
                        &format!("Attacker{index}"),
                        ParticipantRole::Player,
                    )
                    .await;
                client.shutdown().await;
                result.unwrap_err().to_string()
            }));
        }
        let mut wrong_password_count = 0usize;
        let mut rate_limited_count = 0usize;
        for handle in handles {
            let error = handle.await.unwrap();
            if error.contains("Incorrect room password") {
                wrong_password_count += 1;
            } else if error.contains("Too many password attempts") {
                rate_limited_count += 1;
            } else {
                panic!("unexpected rejection message: {error}");
            }
        }
        assert!(
            wrong_password_count <= MAX_PASSWORD_FAILURES_PER_IP,
            "concurrent attempts bypassed rate limit: {wrong_password_count} reached password verification"
        );
        assert!(
            rate_limited_count >= 5,
            "expected excess concurrent attempts to be rate-limited, got {rate_limited_count}"
        );
        assert_eq!(wrong_password_count + rate_limited_count, 10);

        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn commentator_datagram_fanout_continues_after_a_closed_peer() {
        let (host_events_tx, _host_events) = mpsc::channel(32);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();

        let (c1_tx, _c1_rx) = mpsc::channel(16);
        let c1 = NetworkHub::new(c1_tx);
        let s1 = c1
            .join(
                address,
                "correct horse",
                "Caster1",
                ParticipantRole::Spectator,
            )
            .await
            .unwrap();

        let (c2_tx, mut c2_rx) = mpsc::channel(16);
        let c2 = NetworkHub::new(c2_tx);
        let s2 = c2
            .join(
                address,
                "correct horse",
                "Caster2",
                ParticipantRole::Spectator,
            )
            .await
            .unwrap();

        // Close c1's server-side QUIC connection handle directly without removing
        // it from peer_connections yet so send_datagram returns an error for s1.
        if let Some(conn) = host.peer_connections.read().await.get(&s1).cloned() {
            conn.close(1u32.into(), b"simulated drop");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        let sample = RenderSample {
            session_id: 7,
            sequence: 99,
            run_time_us: 123_456,
            beat: 4.5,
            paddle_angle: 1.25,
            tap_mask: 1,
            flags: 0,
        };
        host.send_render_sample_to(&[s1, s2], &sample)
            .await
            .unwrap();

        let received = loop {
            if let NetworkEvent::RenderSample { sample, .. } =
                tokio::time::timeout(Duration::from_secs(3), c2_rx.recv())
                    .await
                    .unwrap()
                    .unwrap()
            {
                break sample;
            }
        };
        assert_eq!(received.sequence, 99);
        assert_eq!(received.session_id, 7);

        c1.shutdown().await;
        c2.shutdown().await;
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn control_stream_eof_closes_quic_connection_instead_of_leaving_zombie() {
        let (host_events_tx, mut host_events) = mpsc::channel(32);
        let host = NetworkHub::new(host_events_tx);
        let address = host.start_host(0, "correct horse".into()).await.unwrap();

        let mut endpoint =
            Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
        endpoint.set_default_client_config(insecure_client_config().unwrap());
        let connection = endpoint
            .connect(address, "beatblock-online.local")
            .unwrap()
            .await
            .unwrap();
        let observed_cert = peer_certificate_sha256(&connection).unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let (spake, client_msg) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(b"correct horse"),
            &Identity::new(AUTH_IDENTITY),
        );
        write_frame(
            &mut send,
            &AuthHello {
                version: PROTOCOL_VERSION,
                room_modifiers_supported: true,
                display_name: "HalfDead".into(),
                role: ParticipantRole::Player,
                spake_message: BASE64.encode(&client_msg),
                resume_token: None,
                game_build: None,
            },
        )
        .await
        .unwrap();
        let challenge: AuthChallenge = read_frame(&mut recv).await.unwrap();
        let server_msg = BASE64.decode(&challenge.spake_message).unwrap();
        let nonce = BASE64.decode(&challenge.nonce).unwrap();
        let key = spake.finish(&server_msg).unwrap();
        let proof = auth_proof(
            &key,
            &client_msg,
            &server_msg,
            &nonce,
            &observed_cert,
            b"client",
        )
        .unwrap();
        write_frame(&mut send, &AuthProof { proof }).await.unwrap();
        let welcome: AuthWelcome = read_frame(&mut recv).await.unwrap();
        assert!(welcome.accepted);

        // Close ONLY the reliable control stream while keeping the QUIC connection open.
        send.finish().unwrap();

        tokio::time::timeout(Duration::from_secs(3), connection.closed())
            .await
            .expect("host must close the QUIC connection when the control stream ends");
        let disconnected = loop {
            if let NetworkEvent::Disconnected { session_id, .. } =
                tokio::time::timeout(Duration::from_secs(3), host_events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            {
                break session_id;
            }
        };
        assert_eq!(disconnected, welcome.session_id);
        assert_eq!(host.peer_count().await, 0);

        host.shutdown().await;
    }
}
