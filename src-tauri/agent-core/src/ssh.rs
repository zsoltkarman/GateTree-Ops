use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use russh::{
    ChannelMsg, Disconnect,
    client::{self, AuthResult, KeyboardInteractiveAuthResponse},
    keys::{
        HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey,
        agent::{
            AgentIdentity,
            client::{AgentClient, AgentStream},
        },
    },
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;
use zeroize::Zeroizing;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TERMINAL_BUFFER: usize = 4 * 1024 * 1024;
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const KEEPALIVE_MAX_FAILURES: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshHostKey {
    pub public_key: String,
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SshAuthentication {
    Password {
        password: String,
    },
    PrivateKey {
        private_key: String,
        passphrase: Option<String>,
    },
    KeyboardInteractive {
        response: String,
    },
    SshAgent,
    OpenSsh,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SshLocalTunnel {
    pub source_port: u16,
    pub destination_host: String,
    pub destination_port: u16,
}

impl SshLocalTunnel {
    pub fn validate_all(tunnels: &[Self]) -> Result<(), String> {
        let mut ports = std::collections::HashSet::new();
        if tunnels.len() > 32 {
            return Err("At most 32 local tunnels are supported.".into());
        }
        for tunnel in tunnels {
            let host = &tunnel.destination_host;
            let valid_host = host.parse::<std::net::IpAddr>().is_ok()
                || (!host.is_empty()
                    && host.len() <= 253
                    && host.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    }));
            if tunnel.source_port == 0 || tunnel.destination_port == 0 || !valid_host {
                return Err("Tunnels require ports between 1 and 65535 and a valid destination hostname or IP address.".into());
            }
            if !ports.insert(tunnel.source_port) {
                return Err("Each tunnel needs a different local source port.".into());
            }
        }
        Ok(())
    }

    fn forward_spec(&self) -> String {
        let host = if self.destination_host.contains(':') {
            format!("[{}]", self.destination_host)
        } else {
            self.destination_host.clone()
        };
        format!(
            "127.0.0.1:{}:{}:{}",
            self.source_port, host, self.destination_port
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConnectRequest {
    pub connection_id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub authentication: SshAuthentication,
    #[serde(default)]
    pub local_tunnels: Vec<SshLocalTunnel>,
    pub trusted_host_key: String,
    pub columns: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SshSessionStatus {
    pub id: String,
    pub connection_id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub status: String,
    pub connected_at: u64,
    pub buffered_bytes: usize,
    pub keepalive_interval_seconds: u64,
    pub keepalive_max_failures: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SshTerminalChunk {
    pub data: Vec<u8>,
    pub closed: bool,
    pub next_offset: u64,
    pub truncated: bool,
}

#[derive(Default)]
struct TerminalBuffer {
    bytes: VecDeque<u8>,
    start_offset: u64,
    end_offset: u64,
}

struct ManagedSession {
    status: SshSessionStatus,
    backend: SessionBackend,
    output: Arc<Mutex<TerminalBuffer>>,
    closed: Arc<AtomicBool>,
}

enum SessionBackend {
    Russh {
        handle: client::Handle<StrictHostKeyClient>,
        writer: russh::ChannelWriteHalf<client::Msg>,
    },
    OpenSsh {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        master: Box<dyn MasterPty + Send>,
        writer: Mutex<Box<dyn Write + Send>>,
    },
}

pub(crate) struct SshSessionManager {
    runtime: Runtime,
    sessions: Mutex<HashMap<String, ManagedSession>>,
    stopping: AtomicBool,
}

impl SshSessionManager {
    pub(crate) fn new() -> Result<Self, SshManagerError> {
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .thread_name("gatetree-ops-ssh")
            .build()?;
        Ok(Self {
            runtime,
            sessions: Mutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
        })
    }

    pub(crate) fn scan_host_key(
        &self,
        host: String,
        port: u16,
    ) -> Result<SshHostKey, SshManagerError> {
        validate_host(&host, port)?;
        self.runtime.block_on(async move {
            let captured = Arc::new(Mutex::new(None));
            let handler = HostKeyProbe {
                captured: Arc::clone(&captured),
            };
            let config = Arc::new(client_config());
            let _ = tokio::time::timeout(
                CONNECT_TIMEOUT,
                client::connect(config, (host.as_str(), port), handler),
            )
            .await
            .map_err(|_| SshManagerError::Timeout)?;
            let key = captured
                .lock()
                .map_err(|_| SshManagerError::StatePoisoned)?
                .clone()
                .ok_or(SshManagerError::HostKeyUnavailable)?;
            host_key_details(&key)
        })
    }

    pub(crate) fn connect(
        &self,
        request: SshConnectRequest,
    ) -> Result<SshSessionStatus, SshManagerError> {
        self.connect_with_timeout(request, CONNECT_TIMEOUT)
    }

    fn connect_with_timeout(
        &self,
        request: SshConnectRequest,
        timeout: Duration,
    ) -> Result<SshSessionStatus, SshManagerError> {
        validate_request(&request)?;
        if matches!(request.authentication, SshAuthentication::OpenSsh) {
            return self.connect_openssh(request);
        }
        let SshConnectRequest {
            connection_id,
            name,
            host,
            port,
            username,
            authentication,
            trusted_host_key,
            local_tunnels: _,
            columns,
            rows,
        } = request;
        let trusted_key = PublicKey::from_openssh(&trusted_host_key)
            .map_err(|error| SshManagerError::InvalidHostKey(error.to_string()))?;
        let handler = StrictHostKeyClient {
            trusted_key: Arc::new(trusted_key),
        };
        // One deadline covers the handshake, authentication and shell setup.
        // A server or key agent that stalls must not outlive the IPC request.
        let (handle, channel) = self.runtime.block_on(async {
            tokio::time::timeout(timeout, async {
                let mut handle =
                    client::connect(Arc::new(client_config()), (host.as_str(), port), handler)
                        .await?;
                if !authenticate(&mut handle, &username, authentication).await? {
                    let _ = handle
                        .disconnect(Disconnect::ByApplication, "authentication failed", "en")
                        .await;
                    return Err(SshManagerError::AuthenticationFailed);
                }
                let channel = handle.channel_open_session().await?;
                channel
                    .request_pty(
                        false,
                        "xterm-256color",
                        u32::from(columns),
                        u32::from(rows),
                        0,
                        0,
                        &[],
                    )
                    .await?;
                channel.request_shell(false).await?;
                Ok::<_, SshManagerError>((handle, channel))
            })
            .await
            .map_err(|_| SshManagerError::Timeout)?
        })?;
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?;
        if self.stopping.load(Ordering::Acquire) {
            drop(sessions);
            let _ = self.runtime.block_on(handle.disconnect(
                Disconnect::ByApplication,
                "Agent stopped",
                "en",
            ));
            return Err(SshManagerError::TerminalClosed);
        }
        let (mut reader, writer) = channel.split();
        let output = Arc::new(Mutex::new(TerminalBuffer::default()));
        let reader_output = Arc::clone(&output);
        let closed = Arc::new(AtomicBool::new(false));
        let reader_closed = Arc::clone(&closed);
        self.runtime.spawn(async move {
            while let Some(message) = reader.wait().await {
                match message {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        append_terminal_output(&reader_output, &data);
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
            reader_closed.store(true, Ordering::Release);
        });

        let id = Uuid::new_v4().to_string();
        let status = SshSessionStatus {
            id: id.clone(),
            connection_id,
            name,
            host,
            port,
            username,
            status: "connected".into(),
            connected_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            buffered_bytes: 0,
            keepalive_interval_seconds: KEEPALIVE_INTERVAL.as_secs(),
            keepalive_max_failures: KEEPALIVE_MAX_FAILURES,
        };
        sessions.insert(
            id,
            ManagedSession {
                status: status.clone(),
                backend: SessionBackend::Russh { handle, writer },
                output,
                closed,
            },
        );
        Ok(status)
    }

    fn connect_openssh(
        &self,
        request: SshConnectRequest,
    ) -> Result<SshSessionStatus, SshManagerError> {
        self.connect_openssh_with_command(request, CommandBuilder::new(openssh_executable()))
    }

    fn connect_openssh_with_command(
        &self,
        request: SshConnectRequest,
        mut command: CommandBuilder,
    ) -> Result<SshSessionStatus, SshManagerError> {
        let pair = native_pty_system().openpty(PtySize {
            rows: request.rows,
            cols: request.columns,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let port = request.port.to_string();
        command.args([
            "-tt",
            "-o",
            "BatchMode=no",
            "-o",
            "PreferredAuthentications=keyboard-interactive,password",
            "-o",
            "PubkeyAuthentication=no",
            "-o",
            "HostbasedAuthentication=no",
            "-o",
            "GSSAPIAuthentication=no",
            "-o",
            "IdentityAgent=none",
            "-o",
            "NumberOfPasswordPrompts=1",
            "-o",
            "ConnectionAttempts=1",
            "-o",
            "ServerAliveInterval=20",
            "-o",
            "ServerAliveCountMax=3",
            "-p",
            port.as_str(),
        ]);
        if !request.local_tunnels.is_empty() {
            command.args(["-o", "ExitOnForwardFailure=yes"]);
            for tunnel in &request.local_tunnels {
                command.arg("-L");
                command.arg(tunnel.forward_spec());
            }
        }
        command.args(["-l", request.username.trim()]);
        command.arg(request.host.as_str());
        command.env("TERM", "xterm-256color");
        command.env("SSH_ASKPASS_REQUIRE", "never");

        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let output = Arc::new(Mutex::new(TerminalBuffer::default()));
        let reader_output = Arc::clone(&output);
        let closed = Arc::new(AtomicBool::new(false));
        let reader_closed = Arc::clone(&closed);
        thread::Builder::new()
            .name("gatetree-ops-openssh-reader".into())
            .spawn(move || {
                let mut buffer = [0_u8; 16 * 1024];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => append_terminal_output(&reader_output, &buffer[..count]),
                    }
                }
                reader_closed.store(true, Ordering::Release);
            })?;

        let id = Uuid::new_v4().to_string();
        let status = SshSessionStatus {
            id: id.clone(),
            connection_id: request.connection_id,
            name: request.name,
            host: request.host,
            port: request.port,
            username: request.username,
            status: "connected".into(),
            connected_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            buffered_bytes: 0,
            keepalive_interval_seconds: KEEPALIVE_INTERVAL.as_secs(),
            keepalive_max_failures: KEEPALIVE_MAX_FAILURES,
        };
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?;
        if self.stopping.load(Ordering::Acquire) {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(SshManagerError::TerminalClosed);
        }
        sessions.insert(
            id,
            ManagedSession {
                status: status.clone(),
                backend: SessionBackend::OpenSsh {
                    child,
                    master: pair.master,
                    writer: Mutex::new(writer),
                },
                output,
                closed,
            },
        );
        Ok(status)
    }

    pub(crate) fn list(&self) -> Vec<SshSessionStatus> {
        let mut sessions = self.sessions.lock().expect("SSH session lock");
        sessions.retain(|_, session| match &session.backend {
            SessionBackend::Russh { handle, .. } => !handle.is_closed(),
            SessionBackend::OpenSsh { .. } => !session.closed.load(Ordering::Acquire),
        });
        let mut sessions = sessions
            .values()
            .map(|session| {
                let mut status = session.status.clone();
                status.buffered_bytes = session
                    .output
                    .lock()
                    .map(|output| output.bytes.len())
                    .unwrap_or_default();
                status
            })
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| right.connected_at.cmp(&left.connected_at));
        sessions
    }

    pub(crate) fn disconnect(&self, id: &str) -> Result<(), SshManagerError> {
        let session = self
            .sessions
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?
            .remove(id)
            .ok_or(SshManagerError::SessionNotFound)?;
        match session.backend {
            SessionBackend::Russh { handle, .. } => self
                .runtime
                .block_on(handle.disconnect(
                    Disconnect::ByApplication,
                    "GateTree-Ops session closed",
                    "en",
                ))
                .map_err(SshManagerError::from),
            SessionBackend::OpenSsh { mut child, .. } => {
                child.kill()?;
                let _ = child.wait();
                Ok(())
            }
        }
    }

    pub(crate) fn write_terminal(&self, id: &str, data: Vec<u8>) -> Result<(), SshManagerError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?;
        let session = sessions.get(id).ok_or(SshManagerError::SessionNotFound)?;
        if session.closed.load(Ordering::Acquire) {
            return Err(SshManagerError::TerminalClosed);
        }
        match &session.backend {
            SessionBackend::Russh { writer, .. } => self
                .runtime
                .block_on(writer.data_bytes(data))
                .map_err(SshManagerError::from),
            SessionBackend::OpenSsh { writer, .. } => {
                let mut writer = writer.lock().map_err(|_| SshManagerError::StatePoisoned)?;
                writer.write_all(&data)?;
                writer.flush()?;
                Ok(())
            }
        }
    }

    pub(crate) fn resize_terminal(
        &self,
        id: &str,
        columns: u16,
        rows: u16,
    ) -> Result<(), SshManagerError> {
        validate_terminal_size(columns, rows)?;
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?;
        let session = sessions.get(id).ok_or(SshManagerError::SessionNotFound)?;
        match &session.backend {
            SessionBackend::Russh { writer, .. } => self
                .runtime
                .block_on(writer.window_change(u32::from(columns), u32::from(rows), 0, 0))
                .map_err(SshManagerError::from),
            SessionBackend::OpenSsh { master, .. } => master
                .resize(PtySize {
                    rows,
                    cols: columns,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(SshManagerError::from),
        }
    }

    pub(crate) fn read_terminal(
        &self,
        id: &str,
        offset: Option<u64>,
        maximum_bytes: usize,
    ) -> Result<SshTerminalChunk, SshManagerError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?;
        let session = sessions.get(id).ok_or(SshManagerError::SessionNotFound)?;
        let output = session
            .output
            .lock()
            .map_err(|_| SshManagerError::StatePoisoned)?;
        let requested_offset = offset.unwrap_or(output.start_offset);
        let truncated = requested_offset < output.start_offset;
        let read_offset = requested_offset.clamp(output.start_offset, output.end_offset);
        let start = usize::try_from(read_offset - output.start_offset).unwrap_or(usize::MAX);
        let count = maximum_bytes
            .clamp(1, 64 * 1024)
            .min(output.bytes.len().saturating_sub(start));
        let data = output
            .bytes
            .iter()
            .skip(start)
            .take(count)
            .copied()
            .collect();
        Ok(SshTerminalChunk {
            data,
            closed: session.closed.load(Ordering::Acquire),
            next_offset: read_offset + count as u64,
            truncated,
        })
    }

    pub(crate) fn disconnect_all(&self) {
        let sessions = {
            let mut sessions = self.sessions.lock().expect("SSH session lock");
            self.stopping.store(true, Ordering::Release);
            std::mem::take(&mut *sessions)
        };
        for (_, session) in sessions {
            match session.backend {
                SessionBackend::Russh { handle, .. } => {
                    let _ = self.runtime.block_on(handle.disconnect(
                        Disconnect::ByApplication,
                        "GateTree-Ops Agent stopped",
                        "en",
                    ));
                }
                SessionBackend::OpenSsh { mut child, .. } => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn openssh_executable() -> &'static str {
    "/usr/bin/ssh"
}

#[cfg(not(target_os = "macos"))]
fn openssh_executable() -> &'static str {
    "ssh"
}

fn client_config() -> client::Config {
    client::Config {
        inactivity_timeout: Some(Duration::from_secs(60)),
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX_FAILURES,
        ..Default::default()
    }
}

async fn authenticate(
    handle: &mut client::Handle<StrictHostKeyClient>,
    username: &str,
    authentication: SshAuthentication,
) -> Result<bool, SshManagerError> {
    let result = match authentication {
        SshAuthentication::Password { password } => {
            let password = Zeroizing::new(password);
            handle
                .authenticate_password(username, password.as_str())
                .await?
        }
        SshAuthentication::PrivateKey {
            private_key,
            passphrase,
        } => {
            let private_key = Zeroizing::new(private_key);
            let passphrase = passphrase.map(Zeroizing::new);
            let key = PrivateKey::from_openssh(private_key.as_bytes())
                .map_err(|error| SshManagerError::InvalidPrivateKey(error.to_string()))?;
            let key = if key.is_encrypted() {
                let passphrase = passphrase
                    .as_deref()
                    .ok_or(SshManagerError::PrivateKeyPassphraseRequired)?;
                key.decrypt(passphrase.as_bytes())
                    .map_err(|error| SshManagerError::InvalidPrivateKey(error.to_string()))?
            } else {
                key
            };
            let hash = handle.best_supported_rsa_hash().await?.flatten();
            handle
                .authenticate_publickey(username, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?
        }
        SshAuthentication::KeyboardInteractive { response } => {
            let response = Zeroizing::new(response);
            let mut response_sent = false;
            let mut result = handle
                .authenticate_keyboard_interactive_start(username, None::<String>)
                .await?;
            for _ in 0..4 {
                result = match result {
                    KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        // A stored password must not be replayed at a retry or MFA prompt.
                        if !prompts.is_empty() {
                            if response_sent || prompts.len() != 1 {
                                return Err(SshManagerError::TooManyAuthenticationPrompts);
                            }
                            response_sent = true;
                        }
                        handle
                            .authenticate_keyboard_interactive_respond(
                                prompts.into_iter().map(|_| response.to_string()).collect(),
                            )
                            .await?
                    }
                    KeyboardInteractiveAuthResponse::Success => return Ok(true),
                    KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
                };
            }
            return Err(SshManagerError::TooManyAuthenticationPrompts);
        }
        SshAuthentication::SshAgent => {
            return authenticate_with_ssh_agent(handle, username).await;
        }
        SshAuthentication::OpenSsh => return Err(SshManagerError::InvalidRequest),
    };
    Ok(matches!(result, AuthResult::Success))
}

async fn authenticate_with_ssh_agent(
    handle: &mut client::Handle<StrictHostKeyClient>,
    username: &str,
) -> Result<bool, SshManagerError> {
    let mut agent = connect_platform_ssh_agent().await?;
    let identities = agent
        .request_identities()
        .await
        .map_err(|error| SshManagerError::SshAgentUnavailable(error.to_string()))?;
    let hash = handle.best_supported_rsa_hash().await?.flatten();
    for identity in identities {
        let result = match identity {
            AgentIdentity::PublicKey { key, .. } => handle
                .authenticate_publickey_with(username, key, hash, &mut agent)
                .await
                .map_err(|error| SshManagerError::SshAgentUnavailable(error.to_string()))?,
            AgentIdentity::Certificate { certificate, .. } => handle
                .authenticate_certificate_with(username, certificate, hash, &mut agent)
                .await
                .map_err(|error| SshManagerError::SshAgentUnavailable(error.to_string()))?,
        };
        if matches!(result, AuthResult::Success) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(unix)]
async fn connect_platform_ssh_agent()
-> Result<AgentClient<Box<dyn AgentStream + Send + Unpin>>, SshManagerError> {
    AgentClient::connect_env()
        .await
        .map(AgentClient::dynamic)
        .map_err(|error| SshManagerError::SshAgentUnavailable(error.to_string()))
}

#[cfg(target_os = "windows")]
async fn connect_platform_ssh_agent()
-> Result<AgentClient<Box<dyn AgentStream + Send + Unpin>>, SshManagerError> {
    if let Ok(agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        return Ok(agent.dynamic());
    }
    AgentClient::connect_pageant()
        .await
        .map(AgentClient::dynamic)
        .map_err(|error| SshManagerError::SshAgentUnavailable(error.to_string()))
}

fn validate_request(request: &SshConnectRequest) -> Result<(), SshManagerError> {
    SshLocalTunnel::validate_all(&request.local_tunnels).map_err(SshManagerError::InvalidTunnel)?;
    if !request.local_tunnels.is_empty()
        && !matches!(request.authentication, SshAuthentication::OpenSsh)
    {
        return Err(SshManagerError::InvalidTunnel(
            "Local tunnels require Terminal login (OpenSSH).".into(),
        ));
    }
    validate_host(&request.host, request.port)?;
    validate_terminal_size(request.columns, request.rows)?;
    if request.connection_id.trim().is_empty()
        || request.name.trim().is_empty()
        || request.username.trim().is_empty()
    {
        return Err(SshManagerError::InvalidRequest);
    }
    if !matches!(request.authentication, SshAuthentication::OpenSsh)
        && request.trusted_host_key.trim().is_empty()
    {
        return Err(SshManagerError::HostKeyRequired);
    }
    Ok(())
}

fn validate_terminal_size(columns: u16, rows: u16) -> Result<(), SshManagerError> {
    if columns < 2 || rows == 0 {
        Err(SshManagerError::InvalidTerminalSize)
    } else {
        Ok(())
    }
}

fn append_terminal_output(output: &Arc<Mutex<TerminalBuffer>>, data: &[u8]) {
    let Ok(mut output) = output.lock() else {
        return;
    };
    output.end_offset = output.end_offset.saturating_add(data.len() as u64);
    let overflow = output
        .bytes
        .len()
        .saturating_add(data.len())
        .saturating_sub(MAX_TERMINAL_BUFFER);
    if overflow > 0 {
        let drop_count = overflow.min(output.bytes.len());
        output.bytes.drain(..drop_count);
        output.start_offset = output.start_offset.saturating_add(drop_count as u64);
    }
    if data.len() > MAX_TERMINAL_BUFFER {
        let retained = &data[data.len() - MAX_TERMINAL_BUFFER..];
        output.bytes.clear();
        output.bytes.extend(retained);
        output.start_offset = output.end_offset - retained.len() as u64;
    } else {
        output.bytes.extend(data);
    }
}

fn validate_host(host: &str, port: u16) -> Result<(), SshManagerError> {
    if host.trim().is_empty() || host.contains(['\r', '\n']) || port == 0 {
        Err(SshManagerError::InvalidTarget)
    } else {
        Ok(())
    }
}

fn host_key_details(key: &PublicKey) -> Result<SshHostKey, SshManagerError> {
    Ok(SshHostKey {
        public_key: key
            .to_openssh()
            .map_err(|error| SshManagerError::InvalidHostKey(error.to_string()))?,
        fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
    })
}

#[derive(Clone)]
struct StrictHostKeyClient {
    trusted_key: Arc<PublicKey>,
}

impl client::Handler for StrictHostKeyClient {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        Ok(key == self.trusted_key.as_ref())
    }
}

#[derive(Clone)]
struct HostKeyProbe {
    captured: Arc<Mutex<Option<PublicKey>>>,
}

impl client::Handler for HostKeyProbe {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        if let Ok(mut captured) = self.captured.lock() {
            *captured = Some(key.clone());
        }
        Ok(false)
    }
}

#[derive(Debug, Error)]
pub(crate) enum SshManagerError {
    #[error("SSH target is invalid")]
    InvalidTarget,
    #[error("{0}")]
    InvalidTunnel(String),
    #[error("SSH connection request is incomplete")]
    InvalidRequest,
    #[error("A trusted SSH host key is required")]
    HostKeyRequired,
    #[error("The SSH server did not provide a host key")]
    HostKeyUnavailable,
    #[error("SSH host key is invalid: {0}")]
    InvalidHostKey(String),
    #[error("SSH private key is invalid or its passphrase is incorrect: {0}")]
    InvalidPrivateKey(String),
    #[error("The SSH private key requires a passphrase")]
    PrivateKeyPassphraseRequired,
    #[error("SSH authentication failed")]
    AuthenticationFailed,
    #[error("SSH agent authentication is unavailable: {0}")]
    SshAgentUnavailable(String),
    #[error(
        "SSH requested additional authentication responses. Use Terminal login to answer password or MFA prompts interactively; the saved password was not sent again."
    )]
    TooManyAuthenticationPrompts,
    #[error(
        "SSH connection setup timed out after 15 seconds (handshake, authentication or shell setup)"
    )]
    Timeout,
    #[error("SSH session was not found")]
    SessionNotFound,
    #[error("SSH terminal size is invalid")]
    InvalidTerminalSize,
    #[error("SSH terminal is closed")]
    TerminalClosed,
    #[error("SSH session state is unavailable")]
    StatePoisoned,
    #[error("Could not start the SSH runtime: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("Could not start the local OpenSSH session: {0}")]
    OpenSsh(#[from] anyhow::Error),
    #[error("SSH error: {0}")]
    Russh(#[from] russh::Error),
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    use russh::{
        Channel, ChannelId, Pty,
        keys::{Algorithm, PrivateKey},
        server::{self, Msg, Session},
    };
    use tokio::net::TcpListener;

    use super::*;

    const USERNAME: &str = "gatetree-ops-test";
    const PASSWORD: &str = "test-only-password";

    #[derive(Clone)]
    struct TestHandler {
        auth_delay: Duration,
        keyboard_responses: Arc<AtomicUsize>,
    }

    impl server::Handler for TestHandler {
        type Error = russh::Error;

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            _user: &str,
            _submethods: &str,
            response: Option<server::Response<'a>>,
        ) -> Result<server::Auth, Self::Error> {
            if response.is_some() {
                self.keyboard_responses.fetch_add(1, Ordering::SeqCst);
            }
            Ok(server::Auth::Partial {
                name: "Login".into(),
                instructions: "".into(),
                prompts: vec![("Password: ".into(), false)].into(),
            })
        }

        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> Result<server::Auth, Self::Error> {
            tokio::time::sleep(self.auth_delay).await;
            Ok(if user == USERNAME && password == PASSWORD {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            })
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: ChannelId,
            _term: &str,
            _col_width: u32,
            _row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(Pty, u32)],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }

        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.data(channel, data.to_vec())?;
            Ok(())
        }
    }

    struct TestServer {
        address: std::net::SocketAddr,
        public_key: String,
        keyboard_responses: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start() -> Self {
            Self::start_with_auth_delay(Duration::ZERO)
        }

        fn start_with_auth_delay(auth_delay: Duration) -> Self {
            let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let public_key = host_key.public_key().to_openssh().unwrap();
            let keyboard_responses = Arc::new(AtomicUsize::new(0));
            let server_keyboard_responses = Arc::clone(&keyboard_responses);
            let stop = Arc::new(AtomicBool::new(false));
            let server_stop = Arc::clone(&stop);
            let (address_tx, address_rx) = mpsc::sync_channel(1);
            let thread = thread::spawn(move || {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async move {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                    address_tx.send(listener.local_addr().unwrap()).unwrap();
                    let config = Arc::new(server::Config {
                        auth_rejection_time: Duration::ZERO,
                        auth_rejection_time_initial: Some(Duration::ZERO),
                        keys: vec![host_key],
                        ..Default::default()
                    });
                    while !server_stop.load(Ordering::Acquire) {
                        if let Ok(Ok((socket, _))) =
                            tokio::time::timeout(Duration::from_millis(50), listener.accept()).await
                        {
                            let config = Arc::clone(&config);
                            let keyboard_responses = Arc::clone(&server_keyboard_responses);
                            tokio::spawn(async move {
                                if let Ok(session) = server::run_stream(
                                    config,
                                    socket,
                                    TestHandler {
                                        auth_delay,
                                        keyboard_responses,
                                    },
                                )
                                .await
                                {
                                    let _ = session.await;
                                }
                            });
                        }
                    }
                });
            });
            Self {
                address: address_rx.recv().unwrap(),
                public_key,
                keyboard_responses,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }

    #[test]
    fn repeated_keyboard_challenge_does_not_replay_the_stored_password() {
        let server = TestServer::start();
        let manager = SshSessionManager::new().unwrap();
        let result = manager.connect(SshConnectRequest {
            local_tunnels: Vec::new(),
            connection_id: "repeat-prompt".into(),
            name: "Repeated prompt".into(),
            host: server.address.ip().to_string(),
            port: server.address.port(),
            username: USERNAME.into(),
            authentication: SshAuthentication::KeyboardInteractive {
                response: PASSWORD.into(),
            },
            trusted_host_key: server.public_key.clone(),
            columns: 80,
            rows: 24,
        });
        assert!(matches!(
            result,
            Err(SshManagerError::TooManyAuthenticationPrompts)
        ));
        assert_eq!(server.keyboard_responses.load(Ordering::SeqCst), 1);
        assert!(manager.list().is_empty());
    }

    #[test]
    fn local_tunnels_validate_ports_destinations_and_unique_listeners() {
        let good = SshLocalTunnel {
            source_port: 13306,
            destination_host: "127.0.0.1".into(),
            destination_port: 3306,
        };
        assert!(SshLocalTunnel::validate_all(&[]).is_ok());
        assert!(SshLocalTunnel::validate_all(&[good.clone()]).is_ok());
        assert!(SshLocalTunnel::validate_all(&[good.clone(), good.clone()]).is_err());
        assert!(
            SshLocalTunnel::validate_all(&[SshLocalTunnel {
                source_port: 0,
                ..good.clone()
            }])
            .is_err()
        );
        assert!(
            SshLocalTunnel::validate_all(&[SshLocalTunnel {
                destination_port: 0,
                ..good.clone()
            }])
            .is_err()
        );
        for host in [
            "",
            "host:22",
            "host\n-L",
            "-option",
            "host/path",
            "host name",
        ] {
            assert!(
                SshLocalTunnel::validate_all(&[SshLocalTunnel {
                    destination_host: host.into(),
                    ..good.clone()
                }])
                .is_err(),
                "{host}"
            );
        }
        for host in ["db.internal", "::1", "2001:db8::1"] {
            assert!(
                SshLocalTunnel::validate_all(&[SshLocalTunnel {
                    destination_host: host.into(),
                    ..good.clone()
                }])
                .is_ok()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminal_login_effective_openssh_config_preserves_authentication_and_local_tunnels() {
        let manager = SshSessionManager::new().unwrap();
        let mut command = CommandBuilder::new(openssh_executable());
        // -G prints the effective configuration and exits without connecting.
        command.args(["-G", "-F", "/dev/null"]);
        let session = manager
            .connect_openssh_with_command(
                SshConnectRequest {
                    local_tunnels: vec![
                        SshLocalTunnel {
                            source_port: 13306,
                            destination_host: "127.0.0.1".into(),
                            destination_port: 3306,
                        },
                        SshLocalTunnel {
                            source_port: 15432,
                            destination_host: "::1".into(),
                            destination_port: 5432,
                        },
                    ],
                    connection_id: "config-probe".into(),
                    name: "Configuration".into(),
                    host: "unused.test".into(),
                    port: 22,
                    username: "test-user".into(),
                    authentication: SshAuthentication::OpenSsh,
                    trusted_host_key: String::new(),
                    columns: 80,
                    rows: 24,
                },
                command,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let output = loop {
            let chunk = manager.read_terminal(&session.id, None, 65536).unwrap();
            if chunk.closed {
                break String::from_utf8_lossy(&chunk.data).replace('\r', "");
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        for expected in [
            "exitonforwardfailure yes",
            "localforward 127.0.0.1:13306 127.0.0.1:3306",
            "localforward 127.0.0.1:15432 ::1:5432",
            "preferredauthentications keyboard-interactive,password",
            "pubkeyauthentication false",
            "hostbasedauthentication no",
            "gssapiauthentication no",
            "identityagent none",
            "numberofpasswordprompts 1",
            "connectionattempts 1",
        ] {
            assert!(
                output
                    .lines()
                    .any(|line| line.replace(['[', ']'], "") == expected),
                "Missing {expected}: {output}"
            );
        }
        manager.disconnect(&session.id).unwrap();
    }

    #[test]
    fn stalled_authentication_obeys_the_connection_deadline_without_creating_a_session() {
        let server = TestServer::start_with_auth_delay(Duration::from_secs(5));
        let manager = SshSessionManager::new().unwrap();
        let started = std::time::Instant::now();
        let result = manager.connect_with_timeout(
            SshConnectRequest {
                local_tunnels: Vec::new(),
                connection_id: "slow-auth".into(),
                name: "Slow authentication".into(),
                host: server.address.ip().to_string(),
                port: server.address.port(),
                username: USERNAME.into(),
                authentication: SshAuthentication::Password {
                    password: PASSWORD.into(),
                },
                trusted_host_key: server.public_key.clone(),
                columns: 80,
                rows: 24,
            },
            Duration::from_millis(300),
        );
        assert!(matches!(result, Err(SshManagerError::Timeout)));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(manager.list().is_empty());
    }

    #[test]
    fn openssh_requires_an_explicit_username_instead_of_using_the_local_account() {
        let mut request = SshConnectRequest {
            local_tunnels: Vec::new(),
            connection_id: "connection".into(),
            name: "Host".into(),
            host: "192.0.2.1".into(),
            port: 22,
            username: String::new(),
            authentication: SshAuthentication::OpenSsh,
            trusted_host_key: String::new(),
            columns: 80,
            rows: 24,
        };
        assert!(validate_request(&request).is_err());
        request.username = "   ".into();
        assert!(validate_request(&request).is_err());
        request.username = "remote-user".into();
        assert!(validate_request(&request).is_ok());
        request.local_tunnels = vec![SshLocalTunnel {
            source_port: 13306,
            destination_host: "127.0.0.1".into(),
            destination_port: 3306,
        }];
        assert!(validate_request(&request).is_ok());
        request.authentication = SshAuthentication::Password {
            password: "test".into(),
        };
        assert!(matches!(
            validate_request(&request),
            Err(SshManagerError::InvalidTunnel(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn terminal_login_exposes_password_and_mfa_prompts_before_authentication_finishes() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("gatetree-interactive-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("fake-ssh");
        std::fs::write(&script, "#!/bin/sh\nstty -echo\nprintf 'Password: '\nIFS= read -r login_password\nprintf '\\r\\nMFA: '\nIFS= read -r login_otp\nunset login_password login_otp\nstty echo\nprintf '\\r\\nAuthenticated\\r\\n'\nIFS= read -r keep_open\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let manager = SshSessionManager::new().unwrap();
        let session = manager
            .connect_openssh_with_command(
                SshConnectRequest {
                    local_tunnels: Vec::new(),
                    connection_id: "interactive-test".into(),
                    name: "Test terminal login".into(),
                    host: "unused.test".into(),
                    port: 22,
                    username: "test-user".into(),
                    authentication: SshAuthentication::OpenSsh,
                    trusted_host_key: String::new(),
                    columns: 80,
                    rows: 24,
                },
                CommandBuilder::new(&script),
            )
            .unwrap();
        let wait_for = |expected: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let chunk = manager.read_terminal(&session.id, None, 4096).unwrap();
                let output = String::from_utf8_lossy(&chunk.data).to_string();
                if output.contains(expected) {
                    return output;
                }
                assert!(
                    !chunk.closed,
                    "Terminal closed before showing {expected}: {output}"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "Missing {expected}: {output}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let first = wait_for("Password: ");
        assert!(!first.contains("Authenticated"));
        manager
            .write_terminal(&session.id, b"test-password\r".to_vec())
            .unwrap();
        let second = wait_for("MFA: ");
        assert!(!second.contains("test-password"));
        assert!(!second.contains("Authenticated"));
        manager
            .write_terminal(&session.id, b"123456\r".to_vec())
            .unwrap();
        let authenticated = wait_for("Authenticated");
        assert!(!authenticated.contains("123456"));
        manager.disconnect(&session.id).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn opening_a_second_ssh_session_keeps_the_first_session_working() {
        let server = TestServer::start();
        let manager = SshSessionManager::new().unwrap();
        let scanned = manager
            .scan_host_key(server.address.ip().to_string(), server.address.port())
            .unwrap();
        assert_eq!(scanned.public_key, server.public_key);
        assert!(scanned.fingerprint.starts_with("SHA256:"));

        let session = manager
            .connect(SshConnectRequest {
                local_tunnels: Vec::new(),
                connection_id: "connection-1".into(),
                name: "Test host".into(),
                host: server.address.ip().to_string(),
                port: server.address.port(),
                username: USERNAME.into(),
                authentication: SshAuthentication::Password {
                    password: PASSWORD.into(),
                },
                trusted_host_key: scanned.public_key.clone(),
                columns: 80,
                rows: 24,
            })
            .unwrap();
        assert_eq!(manager.list(), vec![session.clone()]);
        let second = manager
            .connect(SshConnectRequest {
                local_tunnels: Vec::new(),
                connection_id: "connection-2".into(),
                name: "Second test host".into(),
                host: server.address.ip().to_string(),
                port: server.address.port(),
                username: USERNAME.into(),
                authentication: SshAuthentication::Password {
                    password: PASSWORD.into(),
                },
                trusted_host_key: scanned.public_key,
                columns: 80,
                rows: 24,
            })
            .unwrap();
        assert_eq!(manager.list().len(), 2);

        manager
            .write_terminal(&session.id, b"echo test\r".to_vec())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let output = loop {
            let chunk = manager.read_terminal(&session.id, None, 1024).unwrap();
            if !chunk.data.is_empty() {
                break chunk;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(output.data, b"echo test\r");
        assert!(output.next_offset > 0);
        let no_duplicate = manager
            .read_terminal(&session.id, Some(output.next_offset), 1024)
            .unwrap();
        assert!(no_duplicate.data.is_empty());
        let replay = manager.read_terminal(&session.id, None, 1024).unwrap();
        assert_eq!(replay.data, b"echo test\r");
        manager.resize_terminal(&session.id, 120, 40).unwrap();
        manager.disconnect(&session.id).unwrap();
        let remaining = manager.list();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, second.id);
        manager.disconnect(&second.id).unwrap();
        assert!(manager.list().is_empty());
    }
}
