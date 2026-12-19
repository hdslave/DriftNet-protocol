// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
// VBAN PCM on one socket. Keep the common 48-frame timeline, playout
// clock and sample-rate converter shared with the RTP input.
use super::*;
use std::net::SocketAddr;

const HEADER: usize = 28;
const MAX_DATA: usize = 1436;
const BLOCK: usize = 3 * MS * AUX_CH;
const SILENCE: [u8; BLOCK] = [0; BLOCK];
const MASTER: usize = 5;
const BUSES: usize = 6;
const SINGLE: usize = 7;
const QUIET: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq)]
struct Format {
    pt: u8,
    single: bool,
    channels: usize,
    samples: usize,
    encoding: u8,
}

struct Packet<'a> {
    stream: usize,
    frame: u32,
    format: Format,
    data: &'a [u8],
}

impl<'a> Packet<'a> {
    fn parse(bytes: &'a [u8], wanted: Option<&[u8]>) -> Option<Self> {
        let header = bytes.get(..HEADER)?;
        if &header[..4] != b"VBAN" || bytes.len() > HEADER + MAX_DATA {
            return None;
        }
        // Exact byte checks reject non-audio subprotocols and compressed PCM.
        let pt = match header[4] {
            16 => PT_NATIVE,
            3 => PT_STEREO,
            _ => return None,
        };
        let samples = header[5] as usize + 1;
        let channels = header[6] as usize + 1;
        let encoding = header[7];
        let width = match encoding {
            1 => 2,
            2 => 3,
            3 | 4 => 4,
            _ => return None,
        };
        let data = &bytes[HEADER..];
        if channels > AUX_CH || data.len() != samples * channels * width {
            return None;
        }
        let name = header[8..24].split(|b| *b == 0).next()?;
        let stream = match wanted {
            Some(selected) if name == selected => SINGLE,
            Some(_) => return None,
            None => {
                if samples != MS || encoding != 2 {
                    return None;
                }
                match (name, channels) {
                    (b"SP16-T01-04", 8) => 0,
                    (b"SP16-T05-08", 8) => 1,
                    (b"SP16-T09-12", 8) => 3,
                    (b"SP16-T13-16", 8) => 4,
                    (b"SP16-MASTER", 2) => MASTER,
                    (b"SP16-BUSES", 6) => BUSES,
                    (b"SP16-OUTS", 8) => SINGLE,
                    _ => return None,
                }
            }
        };
        let format = Format {
            pt,
            single: stream == SINGLE,
            channels: if stream == SINGLE { channels } else { AUX_CH },
            samples,
            encoding,
        };
        Some(Self {
            stream,
            frame: u32::from_le_bytes(header[24..28].try_into().ok()?),
            format,
            data,
        })
    }
}

struct Session {
    addr: SocketAddr,
    format: Format,
    newest: u32,
    last: Instant,
}

// A named stream may have a different block size. Only its incomplete
// block is held here, never a growing queue of received packets.
struct Single {
    used: usize,
    tick: u32,
    next: Option<u32>,
    block: [u8; BLOCK],
}

impl Default for Single {
    fn default() -> Self {
        Self {
            used: 0,
            tick: 0,
            next: None,
            block: SILENCE,
        }
    }
}

pub(super) struct Input {
    pub(super) identify: bool,
    last_reply: Option<Instant>,
    name: Option<Vec<u8>>,
    session: Option<Session>,
    generation: u32,
    single: Single,
}

impl Input {
    pub(super) fn new(name: Option<&str>) -> io::Result<Self> {
        if name.is_some_and(|n| n.is_empty() || n.len() > 16 || n.as_bytes().contains(&0)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "VBAN names must be 1–16 non-NUL bytes",
            ));
        }
        Ok(Self {
            identify: false,
            last_reply: None,
            name: name.map(|s| s.as_bytes().to_vec()),
            session: None,
            generation: 1,
            single: Single::default(),
        })
    }

    // PING0 only. Never advertise host/user details, learn an audio
    // source or block the receive loop on discovery traffic.
    #[cold]
    pub(super) fn service(
        &mut self,
        socket: &UdpSocket,
        addr: SocketAddr,
        at: Instant,
        bytes: &[u8],
    ) {
        let SocketAddr::V4(peer) = addr else { return };
        let ip = peer.ip();
        if !self.identify
            || bytes.len() != HEADER
            || &bytes[..8] != b"VBAN\x60\0\0\0"
            || peer.port() == 0
            || !(ip.is_private() || ip.is_link_local() || ip.is_loopback())
            || self
                .last_reply
                .is_some_and(|t| at.saturating_duration_since(t) < Duration::from_millis(500))
        {
            return;
        }
        self.last_reply = Some(at);
        let mut reply = [0u8; HEADER + 676];
        reply[..8].copy_from_slice(b"VBAN\x60\x80\0\0");
        reply[8..20].copy_from_slice(b"VBAN Service");
        reply[24..28].copy_from_slice(&bytes[24..28]);
        let payload = &mut reply[HEADER..];
        payload[12..16].copy_from_slice(&NATIVE_RATE.to_le_bytes());
        payload[16..20].copy_from_slice(&NATIVE_RATE.to_le_bytes());
        payload[20..24].copy_from_slice(&RATE.to_le_bytes());
        payload[164..172].copy_from_slice(b"DriftNet");
        payload[228..235].copy_from_slice(b"hdslave");
        payload[292..300].copy_from_slice(b"DriftNet");
        let _ = socket.send_to(&reply, addr);
    }

    pub(super) fn insert(&mut self, q: &mut Timeline, addr: SocketAddr, at: Instant, bytes: &[u8]) {
        let Some(p) = Packet::parse(bytes, self.name.as_deref()) else {
            q.invalid += 1;
            return;
        };
        // A frame counter is shared by the six streams. Do not combine
        // two senders on a shared LAN or carry a bus over a source change.
        if let Some(session) = &mut self.session {
            let delta = p.frame.wrapping_sub(session.newest) as i32;
            let elapsed = at.saturating_duration_since(session.last);
            // A duplicate of the first packet may surface far into a take.
            // Require a break in traffic before accepting a new zero counter.
            // Natural u32 wrap is a forward step, even on a delayed packet.
            let restart = addr.ip() == session.addr.ip()
                && elapsed >= RESTART_QUIET
                && ((p.frame == 0 && (delta < 0 || addr != session.addr))
                    || (addr == session.addr && delta > 127));
            // A blocked file write can leave the next datagram queued
            // for longer than QUIET. Keep contiguous counters, including
            // a pause between two streams sharing the same counter.
            let contiguous =
                addr == session.addr && p.format == session.format && matches!(delta, 0 | 1);
            if (elapsed >= QUIET && !contiguous) || restart {
                self.generation = self.generation.wrapping_add(1);
                self.single = Single::default();
                self.session = None;
                q.restart(false, at);
            } else if addr != session.addr
                || p.format != session.format
                || !(-127..=127).contains(&delta)
            {
                q.invalid += 1;
                return;
            } else if delta >= 0 {
                session.newest = p.frame;
                session.last = at;
            }
        }
        self.session.get_or_insert(Session {
            addr,
            format: p.format,
            newest: p.frame,
            last: at,
        });
        let stamp = Stamp {
            counter: p.frame,
            pt: p.format.pt,
            generation: self.generation,
            at,
        };
        match p.stream {
            0 | 1 => stamp.track(q, p.stream, p.data),
            SINGLE => self.single.insert(q, stamp, p),
            stream => stamp.aux(q, stream, p.data),
        }
    }
}

#[derive(Clone, Copy)]
struct Stamp {
    counter: u32,
    pt: u8,
    generation: u32,
    at: Instant,
}

impl Stamp {
    fn single(self, q: &mut Timeline, data: &[u8]) {
        self.track(q, 0, data);
        self.track(q, 1, &SILENCE);
        self.aux(q, SINGLE, data);
        self.aux(q, 3, &SILENCE);
        self.aux(q, 4, &SILENCE);
    }

    fn track(self, q: &mut Timeline, flow: usize, bytes: &[u8]) {
        q.insert_track::<true>(
            Datagram {
                flow,
                bytes,
                arrival: self.at,
            },
            TrackHeader {
                flags: self.pt | if self.counter == 0 { 0x80 } else { 0 },
                seq: self.counter as u16,
                ts: self.counter.wrapping_mul(MS as u32),
                ssrc: self.generation ^ if flow == 0 { 0 } else { 0x80000000 },
            },
        );
    }

    fn aux(self, q: &mut Timeline, stream: usize, data: &[u8]) {
        let ts = self.counter.wrapping_mul(MS as u32);
        let seq = self.counter as u16;
        // The two bus packets share one slot. A single named stream
        // supplies its own complete preview pair and silent bus channels.
        let (i, bit, offset, stride, width) = match stream {
            MASTER => (BUS, 1, 0, 2, 2),
            BUSES => (BUS, 2, 2, 6, 6),
            SINGLE => (BUS, 3, 0, AUX_CH, 2),
            3 | 4 => (stream - 2, 3, 0, AUX_CH, AUX_CH),
            _ => unreachable!(),
        };
        let ssrc = self.generation ^ AUX_TAGS[i];
        let Some(aux) = q.aux[i].as_mut() else {
            return;
        };
        if q.played && q.cursor.is_some_and(|t| (t.wrapping_sub(ts) as i32) > 0) {
            q.late += 1;
            aux.consecutive_gaps = 0;
            return;
        }
        let index = usize::from(seq) % aux.slots.len();
        let slot = &mut aux.slots[index];
        if slot
            .as_ref()
            .is_none_or(|p| (p.timestamp, p.ssrc) != (ts, ssrc))
        {
            *slot = Some(AuxPacket {
                parts: 0,
                pt: self.pt,
                seq,
                timestamp: ts,
                ssrc,
                frames: [[0.0; AUX_CH]; MS],
            });
        }
        let packet = slot.as_mut().unwrap();
        if packet.parts & bit != 0 {
            q.duplicates += 1;
            return;
        }
        packet.parts |= bit;
        for (row, raw) in packet.frames.iter_mut().zip(data.chunks_exact(stride * 3)) {
            for (out, s) in row[offset..offset + width]
                .iter_mut()
                .zip(raw.chunks_exact(3))
            {
                *out = l24_le(s);
            }
        }
    }
}

fn pcm(s: &[u8], encoding: u8) -> f32 {
    match encoding {
        1 => f32::from(i16::from_le_bytes([s[0], s[1]])) / 32768.0,
        2 => l24_le(s),
        3 => i32::from_le_bytes(s.try_into().unwrap()) as f32 / 2147483648.0,
        _ => {
            let f = f32::from_le_bytes(s.try_into().unwrap());
            if f.is_finite() {
                f.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }
    }
}

impl Single {
    fn insert(&mut self, q: &mut Timeline, stamp: Stamp, p: Packet<'_>) {
        let Format {
            channels,
            samples,
            encoding,
            ..
        } = p.format;
        if samples == MS {
            self.tick = p.frame;
        } else if let Some(next) = self.next {
            let gap = p.frame.wrapping_sub(next) as i32;
            if gap < 0 {
                q.late += 1;
                return;
            }
            if gap > 0 {
                // Discard the partial block. Never splice unrelated packets.
                q.missing += gap as u64 * samples as u64 + self.used as u64;
                self.used = 0;
                q.restart(false, stamp.at);
            }
        }
        self.next = Some(p.frame.wrapping_add(1));
        if samples == MS && channels == AUX_CH && encoding == 2 {
            stamp.single(q, p.data);
            return;
        }
        let stride = p.data.len() / samples;
        let width = stride / channels;
        for raw in p.data.chunks_exact(stride) {
            let start = self.used * 3 * AUX_CH;
            let row = &mut self.block[start..start + 3 * AUX_CH];
            if encoding == 2 {
                row[..stride].copy_from_slice(raw);
            } else {
                for (out, s) in row.chunks_exact_mut(3).zip(raw.chunks_exact(width)) {
                    let x = pcm(s, encoding);
                    let y = (x * 8388608.0).round().clamp(-8388608.0, 8388607.0) as i32;
                    out.copy_from_slice(&y.to_le_bytes()[..3]);
                }
            }
            if channels == 1 {
                row.copy_within(..3, 3);
            }
            self.used += 1;
            if self.used == MS {
                Stamp {
                    counter: self.tick,
                    ..stamp
                }
                .single(q, &self.block);
                self.used = 0;
                self.tick = self.tick.wrapping_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    const STREAMS: [(&str, usize, usize); 6] = [
        ("SP16-MASTER", 2, 32),
        ("SP16-T01-04", 8, 0),
        ("SP16-T05-08", 8, 8),
        ("SP16-T09-12", 8, 16),
        ("SP16-T13-16", 8, 24),
        ("SP16-BUSES", 6, 34),
    ];

    fn timeline() -> Timeline {
        let args = Args::parse_from(["rx", "--null", "--split", "--buses", "--stereo", "--vban"]);
        assert_eq!(args.group, Ipv4Addr::UNSPECIFIED);
        Timeline::from_args(&args)
    }
    fn sender() -> SocketAddr {
        (Ipv4Addr::LOCALHOST, 32001).into()
    }

    fn block(name: &str, n: u32, frames: usize, channels: usize, format: u8) -> Vec<u8> {
        let mut b = vec![0; HEADER];
        b[..4].copy_from_slice(b"VBAN");
        b[4..8].copy_from_slice(&[16, (frames - 1) as u8, (channels - 1) as u8, format]);
        b[8..8 + name.len()].copy_from_slice(name.as_bytes());
        b[24..].copy_from_slice(&n.to_le_bytes());
        b
    }

    fn packet(stream: usize, n: u32) -> Vec<u8> {
        let (name, channels, first) = STREAMS[stream];
        let mut b = block(name, n, MS, channels, 2);
        for f in 0..MS {
            for c in first..first + channels {
                let value = ((c as i32 - 21) * 100_000) + f as i32;
                b.extend_from_slice(&value.to_le_bytes()[..3]);
            }
        }
        b
    }

    fn read(q: &mut Timeline) -> [f32; STEREO] {
        let mut samples = [0.0; STEREO];
        let hi = q.take_stereo();
        let buses = q.take_buses().unwrap();
        for (i, packet) in hi.iter().enumerate() {
            samples[16 + 8 * i..24 + 8 * i].copy_from_slice(&packet.unwrap()[47]);
        }
        samples[32..].copy_from_slice(&buses[47]);
        q.pop_ms(|i, frame| {
            if i == 47 {
                samples[..16].copy_from_slice(frame);
            }
        });
        samples
    }

    #[test]
    fn identification_is_opt_in_rate_limited_and_separate_from_audio() {
        let local = (Ipv4Addr::LOCALHOST, 0);
        let server = UdpSocket::bind(local).unwrap();
        let client = UdpSocket::bind(local).unwrap();
        server.set_nonblocking(true).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let peer = client.local_addr().unwrap();
        let mut input = Input::new(None).unwrap();
        let now = Instant::now();
        let request = b"VBAN\x60\0\0\0VBAN Service\0\0\0\0\x11\x22\x33\x44";
        input.service(&server, peer, now, request);
        input.identify = true;
        input.service(&server, peer, now, &request[..27]);
        input.service(&server, (Ipv4Addr::BROADCAST, 6980).into(), now, request);
        let mut reply = [0u8; 705];
        assert!(input.last_reply.is_none());
        input.service(&server, peer, now, request);
        assert_eq!(client.recv(&mut reply).unwrap(), 704);
        assert_eq!(&reply[..8], b"VBAN\x60\x80\0\0");
        assert_eq!(&reply[8..28], &request[8..]);
        assert_eq!(&reply[HEADER + 164..HEADER + 173], b"DriftNet\0");
        input.service(&server, peer, now + Duration::from_millis(200), request);
        let later = now + Duration::from_secs(2);
        input.service(&server, peer, later, &reply[..HEADER]);
        assert_eq!(input.last_reply, Some(now));
        input.service(&server, peer, later, request);
        assert_eq!(client.recv(&mut reply).unwrap(), 704);
        assert!(input.session.is_none());
    }

    #[test]
    fn upper_tracks_recover_after_loss_and_ignore_duplicates() {
        let mut input = Input::new(None).unwrap();
        let mut q = timeline();
        let at = Instant::now();
        for n in 0..5 {
            for stream in [0, 1, 2, 4, 5] {
                input.insert(&mut q, sender(), at, &packet(stream, n));
            }
            if n == 4 {
                for _ in 0..2 {
                    input.insert(&mut q, sender(), at, &packet(3, n));
                }
            }
            assert_eq!(q.wait_for_aux(), n < 3);
            let hi = q.take_stereo();
            assert_eq!(hi[0].is_some(), n == 4);
            assert!(hi[1].is_some() && q.take_buses().is_some());
            q.pop_ms(|_, _| {});
        }
        assert_eq!(q.duplicates, 1);
        assert_eq!(q.stereo_counters(), Some((6, 192)));
    }

    #[test]
    fn emberline_interleaving_reorder_and_counter_wrap() {
        let mut input = Input::new(None).unwrap();
        let mut q = timeline();
        let at = Instant::now();
        for n in [u32::MAX, 0, 1] {
            for stream in [5, 2, 1, 4, 3, 0] {
                input.insert(&mut q, sender(), at, &packet(stream, n));
            }
            assert!(q.complete(MS) && !q.wait_for_aux());
            assert_eq!(q.rate(), 44100);
            for (ch, s) in read(&mut q).into_iter().enumerate() {
                assert_eq!(s, ((ch as i32 - 21) * 100_000 + 47) as f32 / 8388608.0);
            }
        }
        assert_eq!(q.invalid + q.late + q.missing + q.restarts, 0);
    }

    #[test]
    fn separate_master_and_buses_wait_and_preserve_the_survivor() {
        for lost in [0, 5] {
            let mut input = Input::new(None).unwrap();
            let mut q = timeline();
            let at = Instant::now();
            for n in 0..3 {
                for stream in 0..6 {
                    if n != 1 || stream != lost {
                        input.insert(&mut q, sender(), at, &packet(stream, n));
                    }
                }
                assert_eq!(q.wait_for_aux(), n == 1);
                let frame = read(&mut q);
                assert_eq!(frame[32] == 0.0, n == 1 && lost == 0);
                assert_eq!(frame[39] == 0.0, n == 1 && lost == 5);
            }
            assert_eq!(q.bus_counters(), Some((2, 48)));
        }
    }

    #[test]
    fn reject_invalid_packets_and_mixed_sources_before_the_timeline() {
        let mut input = Input::new(None).unwrap();
        let mut q = timeline();
        let at = Instant::now();
        let mut p = packet(1, 10);
        for end in 0..p.len() {
            input.insert(&mut q, sender(), at, &p[..end]);
        }
        let corruptions = [(0, 0), (4, 0x30), (5, 48), (6, 255), (7, 0x12), (8, 0)];
        for (pos, bad) in corruptions {
            let old = p[pos];
            p[pos] = bad;
            input.insert(&mut q, sender(), at, &p);
            p[pos] = old;
        }
        assert_eq!(q.depth(), 0);
        assert_eq!(q.invalid, (p.len() + corruptions.len()) as u64);
        input.insert(&mut q, sender(), at, &p);
        let foreign = (Ipv4Addr::new(127, 0, 0, 2), 32001).into();
        input.insert(&mut q, foreign, at, &packet(2, 10));
        assert!(!q.complete(MS));
        let mut wrong = packet(2, 10);
        wrong[4] = 3;
        input.insert(&mut q, sender(), at, &wrong);
        assert!(!q.complete(MS));
        input.insert(&mut q, sender(), at, &packet(2, 10));
        assert!(q.complete(MS));
        input.insert(&mut q, foreign, at + QUIET, &wrong);
        assert!(!q.complete(MS));
        assert_eq!((q.rate(), q.restarts), (48000, 1));
    }

    #[test]
    fn outputs_and_named_pcm_are_mapped_to_the_first_pairs() {
        for encoding in 1..=4 {
            let mut q = timeline();
            let mut input = Input::new(Some("Stream1")).unwrap();
            let at = Instant::now();
            for n in 0..3 {
                let mut packet = block("Stream1", n, 64, 2, encoding);
                packet[4] = 3;
                for _ in 0..64 {
                    for value in [-0.5f32, 0.25] {
                        match encoding {
                            1 => packet.extend_from_slice(&((value * 32768.) as i16).to_le_bytes()),
                            2 => packet
                                .extend_from_slice(&((value * 8388608.) as i32).to_le_bytes()[..3]),
                            3 => packet
                                .extend_from_slice(&((value * 2147483648.) as i32).to_le_bytes()),
                            _ => packet.extend_from_slice(&value.to_le_bytes()),
                        }
                    }
                }
                input.insert(&mut q, sender(), at, &packet);
            }
            assert_eq!(q.depth(), 192);
            for _ in 0..4 {
                let samples = read(&mut q);
                assert_eq!(samples[..2], [-0.5, 0.25]);
                assert_eq!(samples[32..34], samples[..2]);
                assert!(samples[2..32].iter().all(|&s| s == 0.0));
            }
        }
        let mut input = Input::new(None).unwrap();
        let mut q = timeline();
        let mut bytes = packet(1, 123);
        bytes[8..24].fill(0);
        bytes[8..17].copy_from_slice(b"SP16-OUTS");
        input.insert(&mut q, sender(), Instant::now(), &bytes);
        let samples = read(&mut q);
        assert!(samples[..8].iter().all(|&s| s != 0.0));
        assert!(samples[8..32]
            .iter()
            .chain(&samples[34..])
            .all(|&s| s == 0.0));
        assert_eq!(samples[32..34], samples[..2]);
        assert!(Input::new(Some("12345678901234567")).is_err());
        assert!(Input::new(Some("")).is_err());
        assert_eq!(pcm(&f32::NAN.to_le_bytes(), 4), 0.0);
    }

    #[test]
    fn a_reader_stall_is_not_a_sender_restart() {
        let mut input = Input::new(None).unwrap();
        let mut q = timeline();
        let now = Instant::now();
        for n in 1..=3 {
            for stream in 0..6 {
                // Stop between two packets of one tick, then between ticks.
                let pauses = u32::from(n == 2 && stream >= 3) + 2 * u32::from(n == 3);
                input.insert(&mut q, sender(), now + QUIET * pauses, &packet(stream, n));
            }
            assert_eq!(q.restarts, 0);
            assert!(q.complete(MS) && !q.wait_for_aux());
            read(&mut q);
        }
        // A different counter after prolonged silence is a new session.
        input.insert(&mut q, sender(), now + QUIET * 3, &packet(1, 1000));
        assert_eq!(q.restarts, 1);
    }

    #[test]
    fn stale_zero_does_not_restart_an_active_take() {
        let mut input = Input::new(None).unwrap();
        let mut q = timeline();
        let now = Instant::now();
        for i in 0..6 {
            input.insert(&mut q, sender(), now, &packet(i, 900));
        }
        input.insert(&mut q, sender(), now, &packet(0, 0));
        assert_eq!((q.restarts, q.invalid, q.awaited()), (0, 1, 0));
        input.insert(&mut q, sender(), now + RESTART_QUIET, &packet(1, 0));
        assert_eq!(q.restarts, 1);
        assert!(q.wait_for_aux());
    }

    #[test]
    fn reset_retires_old_bus_and_rejects_late_source_packets() {
        let mut q = timeline();
        let mut input = Input::new(None).unwrap();
        let now = Instant::now();
        let next = (Ipv4Addr::LOCALHOST, 32002).into();
        for stream in 0..6 {
            input.insert(&mut q, sender(), now, &packet(stream, 500));
        }
        input.insert(&mut q, next, now + RESTART_QUIET, &packet(1, 0));
        input.insert(&mut q, sender(), now + RESTART_QUIET, &packet(2, 501));
        assert_eq!(q.restarts, 1);
        assert!(!q.complete(MS));
        assert!(q.wait_for_aux());
        for stream in [5, 4, 3, 2, 0] {
            input.insert(&mut q, next, now + RESTART_QUIET, &packet(stream, 0));
        }
        assert_eq!(q.awaited(), 0);
        assert_eq!(q.invalid, 1);
        assert_eq!(q.depth(), 48);
    }

    #[test]
    fn single_socket_recovers_the_last_missing_stream() {
        let mut q = timeline();
        let args = Args::parse_from([
            "rx",
            "--null",
            "--split",
            "--buses",
            "--stereo",
            "--vban",
            "--group",
            "127.0.0.1",
        ]);
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = sock.local_addr().unwrap();
        sock.set_nonblocking(true).unwrap();
        let mut rx = Receiver {
            sockets: vec![sock],
            vban: Some(Box::new(Input::new(None).unwrap())),
            source: args.source,
            capture: false,
            next: 0,
            buf: vec![0; 65536],
        };
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        for i in 0..5 {
            tx.send_to(&packet(i, 12345), addr).unwrap();
        }
        rx.receive(&mut q).unwrap();
        assert!(q.wait_for_aux());
        tx.send_to(&packet(5, 12345), addr).unwrap();
        rx.recover(&mut q, 10_000).unwrap();
        assert_eq!(q.awaited(), 0);
        assert!(q.complete(MS));
    }
}
