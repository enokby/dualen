//! Cast Streaming's media transport: encrypted frames in RTP packets, with
//! acknowledgements and retransmission requests coming back over RTCP. The
//! wire format follows Google's openscreen library (cast/streaming).

use aes::cipher::{KeyIvInit, StreamCipher};
use std::collections::VecDeque;
use std::net::UdpSocket;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_PACKET: usize = 1472;
const HEADER_LEN: usize = 19;
/// The protocol allows this many unacknowledged frames.
const MAX_IN_FLIGHT: usize = 120;
/// The TV repeats a request for a missing packet until it arrives. Answering
/// every repeat floods the network, so a packet just sent is not sent again.
const RESEND_AFTER: Duration = Duration::from_millis(50);

/// A sent frame, kept until the TV acknowledges it.
struct Sent {
    id: i64,
    referenced: i64,
    key: bool,
    timestamp: u32,
    encrypted: Vec<u8>,
    /// When each packet last went out.
    sent_at: Vec<Option<Instant>>,
}

impl Sent {
    fn packet_count(&self) -> usize {
        self.encrypted.len().div_ceil(MAX_PACKET - HEADER_LEN).max(1)
    }
}

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub frames: u64,
    pub acknowledged: u64,
    pub packets: u64,
    pub resent: u64,
    pub feedback: u64,
}

/// One media stream (audio or video).
pub struct Stream {
    pub ssrc: u32,
    pub receiver_ssrc: u32,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub key: [u8; 16],
    pub iv_mask: [u8; 16],
    sequence: u16,
    octets: u32,
    next_id: i64,
    /// Every frame up to this one has arrived.
    checkpoint: i64,
    history: VecDeque<Sent>,
    last_progress: Instant,
    pub stats: Stats,
}

impl Stream {
    pub fn new(
        ssrc: u32,
        payload_type: u8,
        clock_rate: u32,
        key: [u8; 16],
        iv_mask: [u8; 16],
    ) -> Self {
        Self {
            ssrc,
            receiver_ssrc: 0,
            payload_type,
            clock_rate,
            key,
            iv_mask,
            sequence: 0,
            octets: 0,
            next_id: 0,
            checkpoint: -1,
            history: VecDeque::new(),
            last_progress: Instant::now(),
            stats: Stats::default(),
        }
    }

    fn rtp_time(&self, start: Instant, at: Instant) -> u32 {
        let micros = at.saturating_duration_since(start).as_micros();
        (micros * u128::from(self.clock_rate) / 1_000_000) as u32
    }

    fn send_packet(&mut self, socket: &UdpSocket, index: usize, packet_id: usize) {
        let frame = &self.history[index];
        let count = frame.packet_count();
        if packet_id >= count {
            return;
        }
        let chunk = MAX_PACKET - HEADER_LEN;
        let from = packet_id * chunk;
        let data = &frame.encrypted[from..(from + chunk).min(frame.encrypted.len())];

        let mut p = Vec::with_capacity(HEADER_LEN + data.len());
        p.push(0x80);
        p.push(self.payload_type | if packet_id + 1 == count { 0x80 } else { 0 });
        p.extend(self.sequence.to_be_bytes());
        p.extend(frame.timestamp.to_be_bytes());
        p.extend(self.ssrc.to_be_bytes());
        p.push(0x40 | if frame.key { 0x80 } else { 0 });
        p.push(frame.id as u8);
        p.extend((packet_id as u16).to_be_bytes());
        p.extend(((count - 1) as u16).to_be_bytes());
        p.push(frame.referenced as u8);
        p.extend_from_slice(data);

        self.sequence = self.sequence.wrapping_add(1);
        self.stats.packets += 1;
        self.octets = self.octets.wrapping_add(data.len() as u32);
        // A lost or refused datagram is handled like any other loss.
        let _ = socket.send(&p);
        self.history[index].sent_at[packet_id] = Some(Instant::now());
    }

    /// `captured` is when the picture or sound happened, on the `start` clock.
    pub fn send_frame(
        &mut self,
        socket: &UdpSocket,
        mut data: Vec<u8>,
        key_frame: bool,
        start: Instant,
        captured: Instant,
    ) {
        let id = self.next_id;
        self.next_id += 1;

        let mut nonce = [0u8; 16];
        nonce[8..12].copy_from_slice(&(id as u32).to_be_bytes());
        for (n, mask) in nonce.iter_mut().zip(self.iv_mask) {
            *n ^= mask;
        }
        ctr::Ctr128BE::<aes::Aes128>::new(&self.key.into(), &nonce.into())
            .apply_keystream(&mut data);

        if self.checkpoint == id - 1 {
            self.last_progress = Instant::now();
        }
        let mut frame = Sent {
            id,
            referenced: if key_frame { id } else { id - 1 },
            key: key_frame,
            timestamp: self.rtp_time(start, captured),
            encrypted: data,
            sent_at: Vec::new(),
        };
        frame.sent_at = vec![None; frame.packet_count()];
        self.history.push_back(frame);
        if self.history.len() > MAX_IN_FLIGHT {
            self.history.pop_front();
        }
        self.stats.frames += 1;

        let index = self.history.len() - 1;
        for packet_id in 0..self.history[index].packet_count() {
            self.send_packet(socket, index, packet_id);
            if packet_id % 16 == 15 {
                std::thread::sleep(Duration::from_millis(1)); // don't burst
            }
        }
    }

    /// Lets the TV map frame timestamps to wall-clock time; required before it
    /// will play anything, and what keeps sound and picture together.
    pub fn send_report(&self, socket: &UdpSocket, start: Instant) {
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let seconds = unix.as_secs() + 2_208_988_800; // NTP counts from 1900
        let fraction = (u64::from(unix.subsec_nanos()) << 32) / 1_000_000_000;

        let mut p = vec![0x80, 200, 0, 6];
        p.extend(self.ssrc.to_be_bytes());
        p.extend(((seconds << 32) | fraction).to_be_bytes());
        p.extend(self.rtp_time(start, Instant::now()).to_be_bytes());
        p.extend((self.stats.packets as u32).to_be_bytes());
        p.extend(self.octets.to_be_bytes());
        let _ = socket.send(&p);
    }

    /// If nothing has been acknowledged for a while, resends the end of the
    /// oldest frame so the TV reports what it is missing.
    pub fn nudge(&mut self, socket: &UdpSocket) {
        if self.last_progress.elapsed() > Duration::from_millis(100) && !self.history.is_empty() {
            let last = self.history[0].packet_count() - 1;
            self.send_packet(socket, 0, last);
            self.last_progress = Instant::now();
        }
    }

    fn on_feedback(&mut self, socket: &UdpSocket, body: &[u8]) {
        self.stats.feedback += 1;
        // Only the low 8 bits of frame ids are sent.
        let newest = self.next_id - 1;
        let checkpoint = newest - i64::from((newest as u8).wrapping_sub(body[0]));
        if checkpoint > self.checkpoint {
            self.stats.acknowledged += (checkpoint - self.checkpoint) as u64;
            self.checkpoint = checkpoint;
            self.last_progress = Instant::now();
            self.history.retain(|f| f.id > checkpoint);
        }

        // Missing packets.
        for loss in body[4..].chunks_exact(4).take(usize::from(body[1])) {
            let id = self.checkpoint + i64::from(loss[0].wrapping_sub(self.checkpoint as u8));
            let Some(index) = self.history.iter().position(|f| f.id == id) else {
                continue;
            };
            let first = u16::from_be_bytes([loss[1], loss[2]]);
            let wanted: Vec<usize> = if first == 0xffff {
                (0..self.history[index].packet_count()).collect()
            } else {
                let more = (0..8).filter(|bit| loss[3] & (1 << bit) != 0);
                std::iter::once(usize::from(first))
                    .chain(more.map(|bit| usize::from(first) + bit + 1))
                    .collect()
            };
            for packet_id in wanted {
                // `None` for a packet number the frame does not have.
                let Some(&sent_at) = self.history[index].sent_at.get(packet_id) else {
                    continue;
                };
                if sent_at.is_some_and(|t| t.elapsed() < RESEND_AFTER) {
                    continue;
                }
                self.send_packet(socket, index, packet_id);
                self.stats.resent += 1;
            }
        }
    }
}

/// Handles one compound RTCP packet from the TV. Returns `true` if it asks for
/// a new key frame.
pub fn on_rtcp(socket: &UdpSocket, streams: &mut [&mut Stream], mut data: &[u8]) -> bool {
    let mut picture_lost = false;
    while data.len() >= 4 {
        let (subtype, packet_type) = (data[0] & 0x1f, data[1]);
        let length = usize::from(u16::from_be_bytes([data[2], data[3]])) * 4;
        let Some(body) = data.get(4..4 + length) else {
            break;
        };
        data = &data[4 + length..];

        let word = |at: usize| {
            body.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()))
        };
        if packet_type != 206 {
            continue;
        }
        let Some(stream) = streams
            .iter_mut()
            .find(|s| word(0) == Some(s.receiver_ssrc) && word(4) == Some(s.ssrc))
        else {
            continue;
        };
        if subtype == 1 {
            picture_lost = true;
        } else if subtype == 15 && body.len() >= 16 && &body[8..12] == b"CAST" {
            stream.on_feedback(socket, &body[12..]);
        }
    }
    picture_lost
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_requests_do_not_repeat_the_packet() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(socket.local_addr().unwrap()).unwrap();
        let mut stream = Stream::new(1, 127, 48_000, [0; 16], [0; 16]);
        let start = Instant::now();
        stream.send_frame(&socket, vec![0; 100], true, start, start);
        // Nothing acknowledged yet; all of frame 0 is missing.
        let request = [0xff, 1, 0, 0, 0, 0xff, 0xff, 0];

        stream.on_feedback(&socket, &request);
        assert_eq!(stream.stats.resent, 0, "it has only just been sent");

        std::thread::sleep(RESEND_AFTER);
        stream.on_feedback(&socket, &request);
        stream.on_feedback(&socket, &request);
        assert_eq!(stream.stats.resent, 1);
    }
}
