// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/client.cc, plugin/x/src/ngs/protocol_decoder.cc, plugin/x/src/ngs/message_decoder.cc,
// plugin/x/src/io/vio_input_stream.cc.

//! A connection of the X protocol, from the accepted socket to its end.
//!
//! [`Client`] belongs to the thread that serves it. What other threads may see and do is in [`ClientShared`] and [`SessionShared`].

use crate::capabilities;
use crate::compression::{CompressionAlgorithm, CompressionOptions, Compressor, Decompressor, parse_compressed_header};
use crate::document_id::DocumentIdAggregator;
use crate::encoder::Encoder;
use crate::log_plugin;
use crate::messages::*;
use crate::notices::{FrameScope, FrameType, NoticeQueue, NoticeType, WarningLevel, serialize_warning};
use crate::protobuf::{MAX_RECURSION_LIMIT, ParseError};
use crate::server::Server;
use crate::session::Session;
use crate::status_variables::{CommonStatusVariables, GLOBALS, Variable};
use crate::xpl_error::*;
use error_log::WARNING_LEVEL;
use errors::*;
use parking_lot::Mutex;
use protocol::{Vio, VioType, is_timeout};
use session::{GLOBAL, KilledState, SslInfo, ThdShared};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// `Client::State`, in which the order counts
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Invalid,
    Accepted,
    AcceptedWithSession,
    AuthenticatingFirst,
    Running,
    Closing,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    None,
    NetError,
    Error,
    Normal,
    ServerShutdown,
    Kill,
    ConnectTimeout,
    WriteTimeout,
    ReadTimeout,
}

/// What other threads see of a session: the one that reads the status, that kills, that has a notice for it
pub struct SessionShared {
    pub thd: Arc<ThdShared>,
    pub status: CommonStatusVariables,
    pub fatal_errors_sent: Variable,
    pub notices: NoticeQueue,
    pub document_ids: Mutex<DocumentIdAggregator>,
    /// The numbers that the server has for the prepared statements of the client
    pub prepared: Mutex<BTreeMap<u32, u32>>,
    /// The account, once the client has proved that it is its
    pub owner: Mutex<Option<Vec<u8>>>,
    /// `m_state_before_close` is not `k_authenticating`: it counts as closed.
    pub is_closed: AtomicBool,
}

impl SessionShared {
    pub fn new(thd: Arc<ThdShared>) -> SessionShared {
        SessionShared {
            thd,
            status: CommonStatusVariables::default(),
            fatal_errors_sent: Variable::default(),
            notices: NoticeQueue::default(),
            document_ids: Mutex::default(),
            prepared: Mutex::default(),
            owner: Mutex::default(),
            is_closed: AtomicBool::new(false),
        }
    }

    /// `on_close(k_update_old_state)`
    pub fn note_close(&self) {
        if self.owner.lock().is_some() {
            self.is_closed.store(true, Relaxed);
        }
    }

    /// `Sql_data_context::is_killed`: the session, and not only its statement
    pub fn is_killed(&self) -> bool {
        self.thd.killed() == KilledState::KillConnection
    }
}

type Callback = Arc<dyn Fn() + Send + Sync>;

pub struct ClientShared {
    pub id: u64,
    state: AtomicU8,
    /// Why it ends, and in which state that was known
    close_reason: Mutex<(CloseReason, State)>,
    vio: Mutex<(VioType, Callback)>,
    /// `vio_is_connected`, the same with TLS
    pub is_connected: Arc<dyn Fn() -> bool + Send + Sync>,
    is_vio_closed: AtomicBool,
    pub accept_time: Instant,
    session: Mutex<Option<Arc<SessionShared>>>,
    /// In seconds
    pub wait_timeout: AtomicU32,
    pub read_timeout: AtomicU32,
    pub write_timeout: AtomicU32,
    pub is_interactive: AtomicBool,
    compression: Mutex<(CompressionAlgorithm, i32)>,
    /// What a connection with TLS has agreed on
    ssl: Mutex<Option<SslInfo>>,
    /// `client_hostname_or_address`
    pub host: Mutex<String>,
}

impl ClientShared {
    pub fn new(id: u64, vio: &dyn Vio) -> ClientShared {
        let timeouts = session::system_variables::global_system_variables();
        ClientShared {
            id,
            state: AtomicU8::new(State::Invalid as u8),
            close_reason: Mutex::new((CloseReason::None, State::Invalid)),
            vio: Mutex::new((vio.vio_type(), vio.shutdown_fn())),
            is_connected: vio.is_connected_fn(),
            is_vio_closed: AtomicBool::new(false),
            accept_time: Instant::now(),
            session: Mutex::new(None),
            wait_timeout: AtomicU32::new(timeouts.mysqlx_wait_timeout),
            read_timeout: AtomicU32::new(timeouts.mysqlx_read_timeout),
            write_timeout: AtomicU32::new(timeouts.mysqlx_write_timeout),
            is_interactive: AtomicBool::new(false),
            compression: Mutex::default(),
            ssl: Mutex::new(None),
            host: Mutex::new("n/c".into()),
        }
    }

    pub fn state(&self) -> State {
        use State::*;
        const STATES: [State; 7] = [
            Invalid,
            Accepted,
            AcceptedWithSession,
            AuthenticatingFirst,
            Running,
            Closing,
            Closed,
        ];
        STATES[self.state.load(Relaxed) as usize]
    }

    pub fn set_state(&self, state: State) {
        self.state.store(state as u8, Relaxed);
    }

    /// `compare_exchange_strong`
    fn change_state(&self, from: State, to: State) -> bool {
        self.state
            .compare_exchange(from as u8, to as u8, Relaxed, Relaxed)
            .is_ok()
    }

    pub fn session(&self) -> Option<Arc<SessionShared>> {
        self.session.lock().clone()
    }

    pub fn vio_type(&self) -> VioType {
        self.vio.lock().0
    }

    /// TLS or a Unix socket: nobody else reads what the client sends.
    pub fn is_secure(&self) -> bool {
        matches!(self.vio_type(), VioType::Ssl | VioType::Socket)
    }

    pub fn ssl(&self) -> Option<SslInfo> {
        self.ssl.lock().clone()
    }

    pub fn is_vio_closed(&self) -> bool {
        self.is_vio_closed.load(Relaxed)
    }

    pub fn compression(&self) -> (CompressionAlgorithm, i32) {
        *self.compression.lock()
    }

    pub fn set_close_reason_if_non_fatal(&self, reason: CloseReason) {
        let mut now = self.close_reason.lock();
        if matches!(now.0, CloseReason::None | CloseReason::Normal) {
            *now = (reason, self.state());
        }
    }

    /// `m_connection->shutdown()`: a read that waits ends.
    pub fn close_vio(&self) {
        if !self.is_vio_closed.swap(true, Relaxed) {
            let shutdown = self.vio.lock().1.clone();
            shutdown();
        }
    }

    /// `on_network_error`; without an error the other side has left.
    pub fn on_network_error(&self, error: Option<&io::Error>) {
        if let Some(error) = error {
            if is_timeout(error) {
                self.set_close_reason_if_non_fatal(CloseReason::WriteTimeout);
            }
            if self.state() != State::Closing {
                self.set_close_reason_if_non_fatal(CloseReason::NetError);
            }
        }
        self.set_state(State::Closing);
    }

    /// `on_auth_timeout`, from the thread that accepts
    pub fn on_auth_timeout(&self) {
        self.set_close_reason_if_non_fatal(CloseReason::ConnectTimeout);
        self.set_state(State::Closing);
        self.close_vio();
    }

    /// `on_server_shutdown`
    pub fn on_server_shutdown(&self) {
        let Some(session) = self.session() else { return };
        if self.state() != State::Closed {
            self.set_close_reason_if_non_fatal(CloseReason::ServerShutdown);
            self.set_state(State::Closing);
        }
        session.note_close();
    }

    /// `kill`, after the session of the server has been killed
    pub fn kill(&self) {
        if self.state() == State::Accepted {
            self.set_close_reason_if_non_fatal(CloseReason::Normal);
            self.set_state(State::Closing);
            return self.close_vio();
        }
        if let Some(session) = self.session() {
            if self.state() != State::Closed {
                self.set_close_reason_if_non_fatal(CloseReason::Kill);
                self.set_state(State::Closing);
            }
            session.thd.awake(KilledState::KillConnection);
            session.note_close();
        }
        GLOBALS.killed_sessions_count.add(1);
    }
}

/// `Decode_error`
enum DecodeError {
    PeerDisconnected,
    Io(io::Error),
    Logic(ErrorCode),
}

impl From<io::Error> for DecodeError {
    fn from(error: io::Error) -> DecodeError {
        match error.kind() {
            io::ErrorKind::UnexpectedEof => DecodeError::PeerDisconnected,
            _ => DecodeError::Io(error),
        }
    }
}

fn decompression_failed() -> DecodeError {
    let text = "Payload decompression failed";
    DecodeError::Logic(ErrorCode::new(ER_X_DECOMPRESSION_FAILED, text))
}

/// `Vio_input_stream`: what came and was not asked for yet
struct Input {
    buffer: Box<[u8; 4096]>,
    start: usize,
    end: usize,
}

impl Input {
    /// `UnexpectedEof` when the client has left.
    fn fill(&mut self, vio: &mut dyn Vio) -> io::Result<()> {
        loop {
            match vio.read(&mut self.buffer[..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    (self.start, self.end) = (0, n);
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn take(&mut self, n: usize) -> &[u8] {
        let start = self.start;
        self.start = (start + n).min(self.end);
        &self.buffer[start..self.start]
    }
}

pub struct Client {
    pub shared: Arc<ClientShared>,
    pub server: Arc<Server>,
    encoder: Option<Box<Encoder>>,
    input: Input,
    session: Option<Session>,
    /// `client_hostname`, `client_address`
    pub hostname: String,
    pub address: String,
    pub port: u16,
    pub supports_expired_passwords: bool,
    /// Used once the client has logged in
    pub compression: Option<CompressionOptions>,
    decompressor: Option<Decompressor>,
}

/// In the place of a connection that is handed over to TLS
struct Gone;

impl Vio for Gone {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::NotConnected.into())
    }
    fn set_read_timeout(&mut self, _: Option<Duration>) {}
    fn set_write_timeout(&mut self, _: Option<Duration>) {}
    fn vio_type(&self) -> VioType {
        VioType::Ssl
    }
    fn shutdown_fn(&self) -> Callback {
        Arc::new(|| {})
    }
}

/// The address and the port of a client that is not on this machine's Unix socket
pub type Peer = Option<(String, u16)>;

impl Client {
    pub fn new(server: Arc<Server>, shared: Arc<ClientShared>, vio: Box<dyn Vio>, peer: Peer) -> Client {
        let (hostname, address, port) = match peer {
            None => ("localhost".into(), "n/c".into(), 0),
            Some((address, port)) => {
                // `ip_to_hostname` knows the loopback; asking the name service for others is not ported yet.
                let is_local = !GLOBAL.skip_name_resolve.get() && matches!(address.as_str(), "127.0.0.1" | "::1");
                (if is_local { "localhost".into() } else { String::new() }, address, port)
            }
        };
        *shared.host.lock() = if hostname.is_empty() {
            address.clone()
        } else {
            hostname.clone()
        };
        Client {
            encoder: Some(Box::new(Encoder::new(vio, shared.clone()))),
            shared,
            server,
            input: Input {
                buffer: Box::new([0; 4096]),
                start: 0,
                end: 0,
            },
            session: None,
            hostname,
            address,
            port,
            supports_expired_passwords: false,
            compression: None,
            decompressor: None,
        }
    }

    pub fn proto(&mut self) -> &mut Encoder {
        self.encoder.as_mut().expect("the encoder is here between commands")
    }

    /// For as long as a command runs
    pub fn take_encoder(&mut self) -> Box<Encoder> {
        self.encoder.take().expect("the encoder is here between commands")
    }

    pub fn put_encoder(&mut self, encoder: Box<Encoder>) {
        self.encoder = Some(encoder);
    }

    /// `run`
    pub fn run(mut self) {
        self.on_accept();
        while self.shared.state() != State::Closing && self.session.is_some() {
            let done = self.read_one_message_and_dispatch();
            if self.shared.state() == State::Closing {
                break;
            }
            if let Err(error) = done {
                self.proto().send_result(&error.fatal());
                self.disconnect_and_trigger_close();
                break;
            }
        }
        if self.session.is_some() {
            self.queue_up_disconnection_notice_if_necessary();
            self.proto().send_queued_notices(true);
        }
        self.shared.set_state(State::Closed);
        self.update_counters();
        // The session counts itself before the connection does: who waits for the connection finds both.
        self.session = None;
        self.server.on_client_closed(&self.shared);
        self.shared.close_vio();
    }

    fn on_accept(&mut self) {
        self.proto().vio.set_thread_owner();
        self.shared.change_state(State::Invalid, State::Accepted);
        if !self.create_session() {
            *self.shared.close_reason.lock() = (CloseReason::Error, self.shared.state());
            return self.disconnect_and_trigger_close();
        }
        if GLOBAL.mysqlx_enable_hello_notice.get() {
            self.proto()
                .send_notice(FrameType::ServerHello, FrameScope::Global, b"", true);
        }
    }

    fn create_session(&mut self) -> bool {
        if !self.server.is_running() {
            let id = self.shared.id.to_string();
            log_plugin!(
                WARNING_LEVEL,
                ER_XPLUGIN_FAILED_TO_CREATE_SESSION_FOR_CONN,
                &id,
                &self.address
            );
            let error = ErrorCode::new(ER_OUT_OF_RESOURCES, "Could not allocate new session");
            self.proto().send_result(&error.fatal());
            return false;
        }
        match Session::new(self) {
            Ok(session) => {
                let shared = session.shared.clone();
                *self.shared.session.lock() = Some(shared.clone());
                self.proto().session = Some(shared);
                self.session = Some(session);
                true
            }
            Err(error) => {
                let id = self.shared.id.to_string();
                log_plugin!(
                    WARNING_LEVEL,
                    ER_XPLUGIN_FAILED_TO_INITIALIZE_SESSION,
                    &id,
                    &error.text()
                );
                self.proto().send_result(&error.fatal());
                false
            }
        }
    }

    /// `disconnect_and_trigger_close`
    pub fn disconnect_and_trigger_close(&mut self) {
        self.shared.set_close_reason_if_non_fatal(CloseReason::Normal);
        self.proto().send_queued_notices(true);
        self.shared.set_state(State::Closing);
        self.shared.close_vio();
    }

    fn update_counters(&self) {
        let reason = self.shared.close_reason.lock().0;
        match reason {
            CloseReason::WriteTimeout | CloseReason::ReadTimeout => {
                GLOBALS.aborted_clients.add(1);
                GLOBALS.connection_errors_count.add(1);
            }
            CloseReason::ConnectTimeout | CloseReason::NetError => GLOBALS.connection_errors_count.add(1),
            _ => {}
        }
    }

    fn queue_up_disconnection_notice(&mut self, error: &ErrorCode) {
        let notice = serialize_warning(WarningLevel::Error, error.error, &error.message);
        if let Some(session) = self.shared.session() {
            session.notices.push(NoticeType::Warning, notice.into());
        }
    }

    fn queue_up_disconnection_notice_if_necessary(&mut self) {
        let (reason, state) = *self.shared.close_reason.lock();
        if state != State::Running {
            return;
        }
        let fatal_errors = self.shared.session().map_or(0, |s| s.fatal_errors_sent.load());
        match reason {
            CloseReason::ServerShutdown => self.queue_up_disconnection_notice(&sql_error!(ER_SERVER_SHUTDOWN)),
            CloseReason::Kill if fatal_errors == 0 => {
                self.queue_up_disconnection_notice(&sql_error!(ER_SESSION_WAS_KILLED))
            }
            _ => {}
        }
    }

    // `Protocol_decoder`

    /// `read_one_message_and_dispatch`
    fn read_one_message_and_dispatch(&mut self) -> Result {
        let mut received = 0;
        let done = self.read_and_dispatch(&mut received);
        if received > 0 {
            self.proto().count(|s| &s.bytes_received, received as i64);
        }
        match done {
            Ok(()) => Ok(()),
            Err(DecodeError::Logic(error)) => Err(error),
            Err(DecodeError::PeerDisconnected) => {
                self.shared.on_network_error(None);
                Ok(())
            }
            Err(DecodeError::Io(error)) => {
                if is_timeout(&error) {
                    self.shared.set_close_reason_if_non_fatal(CloseReason::ReadTimeout);
                    let error = ErrorCode::new(ER_IO_READ_ERROR, "IO Read error: read_timeout exceeded");
                    self.queue_up_disconnection_notice(&error);
                }
                if error.raw_os_error() != Some(libc::EBADF) {
                    self.shared.on_network_error(Some(&error));
                }
                Ok(())
            }
        }
    }

    /// `Client_idle_reporting::on_idle_or_before_read`. `false`: the connection ends.
    fn on_idle_or_before_read(&mut self) -> bool {
        let state = self.shared.state();
        if state == State::Running && self.shared.session().is_some_and(|s| s.is_killed()) {
            self.shared.set_close_reason_if_non_fatal(CloseReason::Kill);
            return false;
        }
        if matches!(state, State::Closed | State::Closing) {
            return false;
        }
        self.proto().send_queued_notices(true);
        true
    }

    /// The four bytes of the length. It waits in short steps, so that a kill or a notice does not have to.
    fn read_length(&mut self, received: &mut usize) -> std::result::Result<u32, DecodeError> {
        const ON_IDLE_TIMEOUT: Duration = Duration::from_millis(500);
        let wait_timeout = Duration::from_secs(self.shared.wait_timeout.load(Relaxed).into());
        self.proto().vio.set_read_timeout(Some(ON_IDLE_TIMEOUT));
        let mut waited = Duration::ZERO;
        let (mut length, mut have) = ([0; 4], 0);
        while have < 4 {
            if !self.on_idle_or_before_read() {
                return Err(DecodeError::PeerDisconnected);
            }
            if self.input.start == self.input.end {
                let encoder = self.encoder.as_mut().expect("the encoder is here between commands");
                encoder.vio.set_idle(true);
                let filled = self.input.fill(&mut *encoder.vio);
                encoder.vio.set_idle(false);
                match filled {
                    Ok(()) => {}
                    Err(e) if is_timeout(&e) => {
                        waited += ON_IDLE_TIMEOUT;
                        if waited >= wait_timeout {
                            return Err(e.into());
                        }
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let part = self.input.take(4 - have);
            length[have..have + part.len()].copy_from_slice(part);
            have += part.len();
            *received += part.len();
        }
        Ok(u32::from_le_bytes(length))
    }

    fn read_bytes(&mut self, n: usize, received: &mut usize) -> std::result::Result<Vec<u8>, DecodeError> {
        let mut bytes = Vec::new();
        while bytes.len() < n {
            if self.input.start == self.input.end {
                let encoder = self.encoder.as_mut().expect("the encoder is here between commands");
                self.input.fill(&mut *encoder.vio)?;
            }
            let part = self.input.take(n - bytes.len());
            bytes.extend_from_slice(part);
            *received += part.len();
        }
        Ok(bytes)
    }

    fn read_and_dispatch(&mut self, received: &mut usize) -> std::result::Result<(), DecodeError> {
        let length = self.read_length(received)?;
        let read_timeout = self.shared.read_timeout.load(Relaxed);
        self.proto()
            .vio
            .set_read_timeout(Some(Duration::from_secs(read_timeout.into())));
        if length == 0 {
            let error = ErrorCode::new(ER_X_BAD_MESSAGE, "Messages without payload are not supported");
            return Err(DecodeError::Logic(error));
        }
        let message_type = self.read_bytes(1, received)?[0];
        if GLOBAL.mysqlx_max_allowed_packet.get() < length {
            return Err(DecodeError::PeerDisconnected);
        }
        let size = length as usize - 1;
        if message_type == ClientMessages::COMPRESSION {
            let Some(mut decompressor) = self.decompressor.take() else {
                let error = ErrorCode::new(ER_X_FRAME_COMPRESSION_DISABLED, "Client didn't enable the compression.");
                return Err(DecodeError::Logic(error));
            };
            let frame = self.read_bytes(size, received)?;
            let done = self.dispatch_compressed(&frame, &mut decompressor);
            self.decompressor = Some(decompressor);
            return done;
        }
        // What nobody knows is answered before the rest of it has come.
        if !ClientMessage::is_known(message_type) {
            self.handle_message(message_type, ClientMessage::Unknown);
            self.read_bytes(size, received)?;
            return Ok(());
        }
        let payload = self.read_bytes(size, received)?;
        self.parse_and_handle(message_type, &payload)
    }

    fn parse_and_handle(&mut self, message_type: u8, payload: &[u8]) -> std::result::Result<(), DecodeError> {
        let message = ClientMessage::parse(message_type, payload).map_err(|error| {
            let text = match error {
                ParseError::TooDeep => {
                    format!("X Protocol message recursion limit ({MAX_RECURSION_LIMIT}) exceeded")
                }
                ParseError::Malformed => "Parse error unserializing protobuf message".into(),
                ParseError::BytesLeft => "Invalid message-frame.".into(),
            };
            DecodeError::Logic(ErrorCode::new(ER_X_BAD_MESSAGE, text))
        })?;
        self.handle_message(message_type, message);
        Ok(())
    }

    /// `parse_compressed_frame`: the messages in it, one after the other; each is answered before the next is unpacked.
    fn dispatch_compressed(
        &mut self,
        frame: &[u8],
        decompressor: &mut Decompressor,
    ) -> std::result::Result<(), DecodeError> {
        let (size, payload) = parse_compressed_header(frame).map_err(DecodeError::Logic)?;
        let most = u64::from(GLOBAL.mysqlx_max_allowed_packet.get());
        if size.is_some_and(|size| size > most) {
            return Err(DecodeError::PeerDisconnected);
        }
        let mut unpacked = 0;
        let mut source = decompressor.open(payload).take(size.unwrap_or(u64::MAX));
        let done = loop {
            let mut header = Vec::new();
            match source.by_ref().take(5).read_to_end(&mut header) {
                Err(_) => break Err(decompression_failed()),
                // What is no whole header is passed over.
                Ok(read) => unpacked += read as i64,
            }
            let Ok(header) = <[u8; 5]>::try_from(header) else {
                break Ok(());
            };
            let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]).wrapping_sub(1);
            if u64::from(length) > most {
                break Err(DecodeError::PeerDisconnected);
            }
            let message_type = header[4];
            let mut message = Vec::new();
            match source.by_ref().take(length.into()).read_to_end(&mut message) {
                Err(_) => break Err(decompression_failed()),
                Ok(read) => unpacked += read as i64,
            }
            if message.len() < length as usize {
                let error = ErrorCode::new(ER_X_BAD_MESSAGE, "Parse error unserializing protobuf message");
                break Err(DecodeError::Logic(error));
            }
            if !ClientMessage::is_known(message_type) {
                self.handle_message(message_type, ClientMessage::Unknown);
            } else if let Err(error) = self.parse_and_handle(message_type, &message) {
                break Err(error);
            }
        };
        let proto = self.proto();
        proto.count(|s| &s.bytes_received_compressed_payload, payload.len() as i64);
        proto.count(|s| &s.bytes_received_uncompressed_frame, unpacked);
        done
    }

    // Messages

    fn handle_message(&mut self, message_type: u8, message: ClientMessage) {
        let state = self.shared.state();
        if state == State::AcceptedWithSession
            && let ClientMessage::CapabilitiesSet(set) = message
        {
            return self.handle_session_connect_attr_set(&set.capabilities);
        }
        if state != State::Accepted {
            return self.with_session(|session, client| session.handle_message(client, message_type, message));
        }
        match message {
            ClientMessage::ConnectionClose(_) => {
                self.proto().send_ok("bye!");
                self.disconnect_and_trigger_close();
            }
            ClientMessage::SessionReset(_) => {}
            ClientMessage::CapabilitiesGet(_) => {
                let capabilities = capabilities::get(self);
                self.proto()
                    .send_message(ServerMessages::CONN_CAPABILITIES, &capabilities);
            }
            ClientMessage::CapabilitiesSet(set) => self.set_capabilities(&set.capabilities),
            ClientMessage::AuthenticateStart(_)
                if self.shared.change_state(State::Accepted, State::AuthenticatingFirst)
                    && self.server.is_running() =>
            {
                self.with_session(|session, client| session.handle_message(client, message_type, message));
            }
            _ => {
                self.proto().count(|s| &s.errors_unknown_message_type, 1);
                let error = ErrorCode::new(ER_X_BAD_MESSAGE, "Invalid message").fatal();
                self.proto().send_result(&error);
                self.shared.set_close_reason_if_non_fatal(CloseReason::Error);
                self.disconnect_and_trigger_close();
            }
        }
    }

    /// The session may put another one in its place (`on_session_reset`); then it ends here.
    fn with_session(&mut self, work: impl FnOnce(&mut Session, &mut Client)) {
        let Some(mut session) = self.session.take() else { return };
        work(&mut session, self);
        if self.session.is_none() {
            self.session = Some(session);
        }
    }

    fn set_capabilities(&mut self, capabilities: &Capabilities) {
        match capabilities::prepare_set(self, capabilities) {
            Ok(prepared) => {
                self.proto().send_ok("");
                prepared.into_iter().for_each(|capability| capability.commit(self));
            }
            Err(error) => {
                self.proto().send_result(&error);
            }
        }
    }

    fn handle_session_connect_attr_set(&mut self, set: &Capabilities) {
        if matches!(&set.capabilities[..], [one] if one.name == b"session_connect_attrs") {
            return self.set_capabilities(set);
        }
        let text = "Only session_connect_attr capability is allowed after Session.Reset";
        self.proto()
            .send_result(&ErrorCode::new(ER_X_CAPABILITY_SET_NOT_ALLOWED, text).fatal());
    }

    /// `activate_tls`: the client has the OK, and begins. What it has sent before in clear text is not taken for what comes through TLS.
    pub fn activate_tls(&mut self) {
        let timeout = GLOBAL.mysqlx_connect_timeout.get();
        let timeout = timeout.min(self.shared.read_timeout.load(Relaxed));
        let channel = self.server.ssl().channel.clone();
        let is_clean = self.input.start == self.input.end;
        let proto = self.proto();
        proto.vio.set_read_timeout(Some(Duration::from_secs(timeout.into())));
        let plain = std::mem::replace(&mut proto.vio, Box::new(Gone));
        let Ok(vio) = (match is_clean {
            true => tls::accept(plain, &channel),
            false => Err(io::ErrorKind::InvalidData.into()),
        }) else {
            return self.disconnect_and_trigger_close();
        };
        *self.shared.ssl.lock() = Some(vio.info());
        *self.shared.vio.lock() = (vio.vio_type(), vio.shutdown_fn());
        self.proto().vio = Box::new(vio);
        if let Some(session) = self.shared.session() {
            session.thd.data().plugin_has_tls = true;
        }
    }

    /// `set_is_interactive`
    pub fn set_is_interactive(&mut self, on: bool) {
        self.shared.is_interactive.store(on, Relaxed);
        let timeout = match on {
            true => GLOBAL.mysqlx_interactive_timeout.get(),
            false => session::system_variables::global_system_variables().mysqlx_wait_timeout,
        };
        if let Some(session) = &mut self.session {
            self.shared.wait_timeout.store(timeout, Relaxed);
            session.sql.thd().variables.mysqlx_wait_timeout = timeout;
        }
    }

    pub fn set_connection_attributes(&mut self, attributes: Vec<u8>) {
        if let Some(thread) = psi::current_thread() {
            let max = GLOBAL.performance_schema_session_connect_attrs_size.get();
            thread.set_connect_attrs(&attributes, session::charset::UTF8MB4_0900_AI_CI.0.into(), max);
        }
        if let Some(session) = &mut self.session {
            session.sql.thd().connection_attributes = attributes;
        }
    }

    /// `on_session_auth_success`
    pub fn on_session_auth_success(&mut self) {
        self.shared.change_state(State::AuthenticatingFirst, State::Running);
        if let Some(options) = self.compression.take() {
            self.proto().set_compressor(Compressor::new(&options));
            self.decompressor = Decompressor::new(options.algorithm);
            *self.shared.compression.lock() = (options.algorithm, options.level);
        }
    }

    /// `on_session_close`
    pub fn on_session_close(&mut self) {
        self.disconnect_and_trigger_close();
    }

    /// `on_session_reset`
    pub fn on_session_reset(&mut self) {
        if !self.create_session() {
            self.shared.set_state(State::Closing);
            return;
        }
        if let Some(thread) = psi::current_thread() {
            thread.set_connect_attrs(b"", 0, 0);
        }
        self.shared.set_state(State::AcceptedWithSession);
        self.proto().send_ok("");
    }
}
