// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/net_serv.cc, sql/sql_client.cc.

//! `NET`: packets on a connection. A packet has three bytes of length and one of its number; one of 16 MiB - 1 bytes goes
//! on in the next. A compressed connection packs what would be written at once into packets of its own.
//!
//! Reading and writing have buffers of their own, made when they are needed, where MySQL has one for both: what is
//! read is handed out without a copy, and an idle connection holds little.

use crate::my_compress::CompressContext;
use crate::mysql_com::MAX_PACKET_LENGTH;
use crate::vio::{Vio, is_timeout};
use errors::*;
use session::system_variables::global_system_variables;
use session::{Thd, ThdShared};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

const NET_HEADER_SIZE: usize = 4;
const COMP_HEADER_SIZE: usize = 3;

/// `NET::error`: what of the connection can still be used after an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetErrorState {
    Unset,
    Recoverable,
    Unusable,
    NotReadable,
    NotWritable,
}

/// The number of an error of the connection. `Protocol` reports it to the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetError(pub u32);

type NetResult<T> = Result<T, NetError>;

pub struct Net {
    vio: Option<Box<dyn Vio>>,
    /// Whose bytes are counted.
    shared: Arc<ThdShared>,
    write_buf: Vec<u8>,
    read_buf: Vec<u8>,
    /// What came uncompressed out of compressed packets, and how much of it has been read.
    remain: Vec<u8>,
    remain_pos: usize,
    compress: Option<CompressContext>,
    pub pkt_nr: u8,
    compress_pkt_nr: u8,
    /// `net_buffer_length`: so much is gathered before it is written.
    max_packet: usize,
    /// `max_allowed_packet`: a longer packet is not read.
    pub max_packet_size: usize,
    read_timeout: u64,
    write_timeout: u64,
    pub retry_count: u64,
    /// The timeout is for a whole packet, not for each read.
    pub timeout_on_full_packet: bool,
    pub error: NetErrorState,
    pub last_errno: u32,
}

impl Net {
    /// `my_net_init`
    pub fn new(vio: Option<Box<dyn Vio>>, shared: Arc<ThdShared>) -> Net {
        let vars = global_system_variables();
        let mut net = Net {
            vio,
            shared,
            write_buf: Vec::new(),
            read_buf: Vec::new(),
            remain: Vec::new(),
            remain_pos: 0,
            compress: None,
            pkt_nr: 0,
            compress_pkt_nr: 0,
            max_packet: vars.net_buffer_length as usize,
            max_packet_size: vars.net_buffer_length.max(vars.max_allowed_packet) as usize,
            read_timeout: 0,
            write_timeout: 0,
            retry_count: vars.net_retry_count,
            timeout_on_full_packet: false,
            error: NetErrorState::Unset,
            last_errno: 0,
        };
        net.set_read_timeout(vars.net_read_timeout);
        net.set_write_timeout(vars.net_write_timeout);
        net
    }

    pub fn vio(&self) -> Option<&dyn Vio> {
        self.vio.as_deref()
    }

    pub fn set_idle(&self, on: bool) {
        if let Some(vio) = &self.vio {
            vio.set_idle(on);
        }
    }

    /// `end_net`: closes the connection. What is written afterwards is dropped.
    pub fn end(&mut self) -> Option<Box<dyn Vio>> {
        self.vio.take()
    }

    /// Puts the connection back, with TLS on it.
    pub fn set_vio(&mut self, vio: Box<dyn Vio>) {
        self.vio = Some(vio);
        self.apply_timeouts();
    }

    pub fn compress(&self) -> Option<&CompressContext> {
        self.compress.as_ref()
    }

    /// Both sides compress from the end of the handshake on.
    pub fn set_compress(&mut self, context: Option<CompressContext>) {
        self.compress = context;
    }

    fn apply_timeouts(&mut self) {
        if let Some(vio) = &mut self.vio {
            vio.set_read_timeout(Some(Duration::from_secs(self.read_timeout)));
            vio.set_write_timeout(Some(Duration::from_secs(self.write_timeout)));
        }
    }

    pub fn set_read_timeout(&mut self, seconds: u64) {
        // Two system calls for each command, unless the values are the same.
        if self.read_timeout != seconds {
            self.read_timeout = seconds;
            if let Some(vio) = &mut self.vio {
                vio.set_read_timeout(Some(Duration::from_secs(seconds)));
            }
        }
    }

    pub fn set_write_timeout(&mut self, seconds: u64) {
        if self.write_timeout != seconds {
            self.write_timeout = seconds;
            if let Some(vio) = &mut self.vio {
                vio.set_write_timeout(Some(Duration::from_secs(seconds)));
            }
        }
    }

    /// `net_clear`: a command begins, and the numbers of the packets with it.
    pub fn new_transaction(&mut self) {
        self.pkt_nr = 0;
        self.compress_pkt_nr = 0;
        self.write_buf.clear();
    }

    fn fail<T>(&mut self, state: NetErrorState, errno: u32) -> NetResult<T> {
        self.error = state;
        self.last_errno = errno;
        Err(NetError(errno))
    }

    /// `my_net_write`: a packet, which goes out when the buffer is full or at the next `flush`.
    pub fn write(&mut self, mut packet: &[u8]) -> NetResult<()> {
        if self.vio.is_none() {
            return Ok(());
        }
        while packet.len() >= MAX_PACKET_LENGTH {
            let (head, rest) = packet.split_at(MAX_PACKET_LENGTH);
            self.write_header(MAX_PACKET_LENGTH)?;
            self.write_buff(head)?;
            packet = rest;
        }
        self.write_header(packet.len())?;
        self.write_buff(packet)
    }

    fn write_header(&mut self, length: usize) -> NetResult<()> {
        let mut header = (length as u32).to_le_bytes();
        header[3] = self.pkt_nr;
        self.pkt_nr = self.pkt_nr.wrapping_add(1);
        self.write_buff(&header)
    }

    #[inline]
    fn write_buff(&mut self, mut data: &[u8]) -> NetResult<()> {
        let left = self.max_packet.saturating_sub(self.write_buf.len());
        if data.len() > left {
            if !self.write_buf.is_empty() {
                self.write_buf.extend_from_slice(&data[..left]);
                data = &data[left..];
                let full = std::mem::take(&mut self.write_buf);
                let done = self.write_packet(&full);
                self.write_buf = full;
                self.write_buf.clear();
                done?;
            }
            if self.compress.is_some() {
                while data.len() > MAX_PACKET_LENGTH {
                    let (head, rest) = data.split_at(MAX_PACKET_LENGTH);
                    self.write_packet(head)?;
                    data = rest;
                }
            }
            if data.len() > self.max_packet {
                return self.write_packet(data);
            }
        }
        self.write_buf.extend_from_slice(data);
        Ok(())
    }

    /// `net_flush`
    pub fn flush(&mut self) -> NetResult<()> {
        let mut done = Ok(());
        if !self.write_buf.is_empty() {
            let full = std::mem::take(&mut self.write_buf);
            done = self.write_packet(&full);
            self.write_buf = full;
            self.write_buf.clear();
        }
        if self.compress.is_some() {
            self.pkt_nr = self.compress_pkt_nr;
        }
        done
    }

    /// `net_write_packet`
    fn write_packet(&mut self, packet: &[u8]) -> NetResult<()> {
        if matches!(self.error, NetErrorState::Unusable | NetErrorState::NotWritable) {
            return Err(NetError(self.last_errno));
        }
        self.shared.rw_status.store(2, Relaxed);
        let done = match self.compress {
            Some(context) => {
                let packed = context.compress(packet);
                let body = packed.as_deref().unwrap_or(packet);
                let mut out = Vec::with_capacity(body.len() + NET_HEADER_SIZE + COMP_HEADER_SIZE);
                out.extend_from_slice(&(body.len() as u32).to_le_bytes()[..3]);
                out.push(self.compress_pkt_nr);
                self.compress_pkt_nr = self.compress_pkt_nr.wrapping_add(1);
                let plain_length = if packed.is_some() { packet.len() as u32 } else { 0 };
                out.extend_from_slice(&plain_length.to_le_bytes()[..3]);
                out.extend_from_slice(body);
                self.write_raw_loop(&out)
            }
            None => self.write_raw_loop(packet),
        };
        self.shared.rw_status.store(0, Relaxed);
        // The error has been sent, and nothing can be read.
        if done.is_ok() && self.error == NetErrorState::NotReadable {
            self.error = NetErrorState::Unusable;
            return Err(NetError(self.last_errno));
        }
        done
    }

    /// `net_write_raw_loop`
    fn write_raw_loop(&mut self, mut data: &[u8]) -> NetResult<()> {
        let mut retries = 0;
        while !data.is_empty() {
            let Some(vio) = &mut self.vio else { return Ok(()) };
            match vio.write(data) {
                Ok(n) if n > 0 => {
                    data = &data[n..];
                    self.shared.status.bytes_sent.add(n as u64);
                }
                Err(e) if self.should_retry(&e, &mut retries) => {}
                Err(e) if is_timeout(&e) => return self.fail(NetErrorState::Unusable, ER_NET_WRITE_INTERRUPTED),
                _ => return self.fail(NetErrorState::Unusable, ER_NET_ERROR_ON_WRITE),
            }
        }
        Ok(())
    }

    /// `net_should_retry`
    fn should_retry(&self, e: &io::Error, retries: &mut u64) -> bool {
        *retries += 1;
        e.kind() == io::ErrorKind::Interrupted && *retries <= self.retry_count
    }

    /// `net_read_raw_loop`: `count` bytes, behind what is in `read_buf`.
    fn read_raw_loop(&mut self, count: usize) -> NetResult<()> {
        let start = self.read_buf.len();
        self.read_buf.resize(start + count, 0);
        let mut at = start;
        let mut retries = 0;
        let began = self.timeout_on_full_packet.then(Instant::now);
        let mut timed_out = false;
        while at < start + count {
            let Some(vio) = &mut self.vio else { break };
            match vio.read(&mut self.read_buf[at..]) {
                Ok(0) => break,
                Ok(n) => {
                    at += n;
                    self.shared.status.bytes_received.add(n as u64);
                    if began.is_some_and(|b| b.elapsed().as_secs() > self.read_timeout) {
                        timed_out = true;
                        break;
                    }
                }
                Err(e) if self.should_retry(&e, &mut retries) => {}
                Err(e) => {
                    timed_out = is_timeout(&e);
                    break;
                }
            }
        }
        if at == start + count {
            return Ok(());
        }
        self.read_buf.truncate(start);
        let errno = match timed_out {
            true if self.pkt_nr == 0 => ER_CLIENT_INTERACTION_TIMEOUT,
            true => ER_NET_READ_INTERRUPTED,
            false => ER_NET_READ_ERROR,
        };
        self.fail(NetErrorState::NotReadable, errno)
    }

    /// `net_read_packet`: one packet behind what is in `read_buf`; returns its length, and the one it had before it was
    /// compressed.
    fn read_packet(&mut self, buffered: usize) -> NetResult<(usize, usize)> {
        self.shared.rw_status.store(1, Relaxed);
        let done = self.read_packet_inner(buffered);
        self.shared.rw_status.store(0, Relaxed);
        if self.error == NetErrorState::NotWritable {
            self.error = NetErrorState::Unusable;
        }
        done
    }

    fn read_packet_inner(&mut self, buffered: usize) -> NetResult<(usize, usize)> {
        let start = self.read_buf.len();
        let header_size = NET_HEADER_SIZE + if self.compress.is_some() { COMP_HEADER_SIZE } else { 0 };
        self.read_raw_loop(header_size)?;
        let h = &self.read_buf[start..];
        let length = u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize;
        let complen = if self.compress.is_some() {
            u32::from_le_bytes([h[4], h[5], h[6], 0]) as usize
        } else {
            0
        };
        let pkt_nr = h[3];
        self.read_buf.truncate(start);
        if pkt_nr != self.pkt_nr {
            // The connection stays as it is: the caller gives it up.
            return Err(NetError(ER_NET_PACKETS_OUT_OF_ORDER));
        }
        self.pkt_nr = self.pkt_nr.wrapping_add(1);
        self.compress_pkt_nr = self.pkt_nr;
        if length == 0 {
            return Ok((0, 0));
        }
        if buffered + length.max(complen) >= self.max_packet_size.max(self.max_packet) {
            return self.fail(NetErrorState::Recoverable, ER_NET_PACKET_TOO_LARGE);
        }
        self.read_raw_loop(length)?;
        Ok((length, complen))
    }

    /// `my_net_read`: the next packet. Give the buffer back with `recycle`.
    pub fn read(&mut self) -> NetResult<Vec<u8>> {
        self.read_buf.clear();
        if self.compress.is_some() {
            self.read_compressed_packet()?;
        } else {
            while self.read_packet(self.read_buf.len())?.0 == MAX_PACKET_LENGTH {}
        }
        Ok(std::mem::take(&mut self.read_buf))
    }

    /// Keeps the buffer of a packet for the next one, unless it is large.
    pub fn recycle(&mut self, buffer: Vec<u8>) {
        if buffer.capacity() <= self.max_packet {
            self.read_buf = buffer;
        }
        self.write_buf.shrink_to(self.max_packet);
    }

    /// `net_read_compressed_packet`: a compressed packet holds parts of plain ones, or several.
    fn read_compressed_packet(&mut self) -> NetResult<()> {
        loop {
            let Some(header) = self.take_remaining(NET_HEADER_SIZE)? else {
                continue;
            };
            let length = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
            let mut wanted = length;
            while wanted > 0 {
                if self.remain_pos == self.remain.len() {
                    self.fill_remain()?;
                    continue;
                }
                let n = wanted.min(self.remain.len() - self.remain_pos);
                self.read_buf
                    .extend_from_slice(&self.remain[self.remain_pos..self.remain_pos + n]);
                self.remain_pos += n;
                wanted -= n;
            }
            if length < MAX_PACKET_LENGTH {
                return Ok(());
            }
        }
    }

    /// `n` bytes that came uncompressed; `None` when a further packet had to be read first.
    fn take_remaining(&mut self, n: usize) -> NetResult<Option<[u8; NET_HEADER_SIZE]>> {
        if self.remain.len() - self.remain_pos < n {
            self.fill_remain()?;
            return Ok(None);
        }
        let bytes = self.remain[self.remain_pos..][..n]
            .try_into()
            .expect("n bytes are there");
        self.remain_pos += n;
        Ok(Some(bytes))
    }

    fn fill_remain(&mut self) -> NetResult<()> {
        self.remain.drain(..self.remain_pos);
        self.remain_pos = 0;
        let start = self.read_buf.len();
        let (length, complen) = self.read_packet(start + self.remain.len())?;
        let Some(context) = self.compress else { return Ok(()) };
        let done = if complen == 0 {
            self.remain.extend_from_slice(&self.read_buf[start..start + length]);
            Some(())
        } else {
            context.uncompress(&self.read_buf[start..], complen, &mut self.remain)
        };
        self.read_buf.truncate(start);
        match done {
            Some(()) => Ok(()),
            None => self.fail(NetErrorState::Unusable, ER_NET_UNCOMPRESS_ERROR),
        }
    }

    /// `net_send_error`, for a client that is no session yet: without an SQLSTATE.
    pub fn send_error(&mut self, errno: u32, text: &[u8]) -> NetResult<()> {
        let mut packet = vec![255];
        packet.extend_from_slice(&(errno as u16).to_le_bytes());
        packet.extend_from_slice(text);
        self.write(&packet)?;
        self.flush()
    }
}

impl NetError {
    /// Reports the error to the session, as MySQL does where it happens.
    pub fn report(self, thd: &mut Thd) -> session::Reported {
        thd.my_error(self.0, &[])
    }
}
