// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
mod vban;
use crate::Args;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

pub const CH: usize = 16;
pub const BUS_CH: usize = 6;
pub const FULL: usize = CH + BUS_CH;
// Stereo layout (RTP payload type 97): every track flow carries four tracks
// as their true left and right channels, L1 R1 .. L4 R4. Tracks 1-8 use the
// two original ports and tracks 9-16 two auxiliary flows. The mono layout
// (payload type 96) carries (L + R) / 2 for eight tracks per flow.
pub const STEREO_CH: usize = 8;
// In the stereo layout the bus flow adds the unit's dry INPUT L/R (8 channels).
pub const INPUT_CH: usize = 2;
pub const STEREO_BUS_CH: usize = BUS_CH + INPUT_CH;
pub const STEREO: usize = 2 * CH + STEREO_BUS_CH;
const PT_MONO: u8 = 96;
const PT_STEREO: u8 = 97;
// The stereo layout at the SP-16 engine's own rate: its samples, unconverted.
// The RTP clock and the 48-frame packets count 44.1 kHz frames.
const PT_NATIVE: u8 = 98;
// One extra packet a tick: which flows it covers, then the XOR of their
// payloads. With it, any single lost packet is rebuilt exactly.
const PT_REPAIR: u8 = 99;
const REPAIR_FLOW: usize = 2 + AUX_FLOWS;
const REPAIR_TAG: u32 = 0x60000000;
const REPAIR_HEADER: usize = 12 + 4;
const REPAIR_SIZE: usize = REPAIR_HEADER + 3 * AUX_CH * MS;
const FLOWS: usize = REPAIR_FLOW + 1;
pub const NATIVE_RATE: u32 = 44100;
const AUX_CH: usize = 8;
pub type AuxFrames = [[f32; AUX_CH]; MS];
// Auxiliary flows follow the two track flows: bus, stereo tracks 9-12, 13-16.
pub const AUX_FLOWS: usize = 3;
const BUS: usize = 0;
// SSRC tags relative to the lower track flow.
const AUX_TAGS: [u32; AUX_FLOWS] = [0x40000000, 0x20000000, 0xa0000000];
pub const RATE: u32 = 48000;
pub const MS: usize = 48;
pub type Frame = [f32; CH];
const MAX_DEPTH: usize = MS * 110;
const SOURCE_GUARD: Duration = Duration::from_millis(100);
const RESTART_QUIET: Duration = Duration::from_millis(8);
const RESTART_PAIR_WINDOW: Duration = Duration::from_millis(4);
const PAIRED_PACKET_SIZE: usize = 12 + 3 * (CH / 2) * MS;

struct TrackHeader {
    seq: u16,
    ts: u32,
    ssrc: u32,
    flags: u8,
}

pub struct Datagram<'a> {
    flow: usize,
    bytes: &'a [u8],
    arrival: Instant,
}

fn open_socket(args: &Args, port: u16) -> io::Result<UdpSocket> {
    let ip = args.group;
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    if ip.is_multicast() {
        sock.set_reuse_address(true)?;
    }
    // A file write can briefly stall all six VBAN streams on the
    // same socket. Give capture more kernel space where supported.
    // Keep live queues small so playback cannot trail a long stall.
    let capture = args.vban && args.output.is_some();
    if !capture || sock.set_recv_buffer_size(4 * 1024 * 1024).is_err() {
        sock.set_recv_buffer_size(1024 * 1024)
            .or_else(|_| sock.set_recv_buffer_size(256 * 1024))?;
    }
    let bind = if ip.is_multicast() {
        Ipv4Addr::UNSPECIFIED
    } else {
        ip
    };
    sock.bind(&std::net::SocketAddr::from((bind, port)).into())?;
    if ip.is_multicast() {
        sock.join_multicast_v4(&ip, &args.interface)?;
    }
    Ok(sock.into())
}

pub fn interactive() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
        }
        // SAFETY: Darwin sys/qos.h defines QOS_CLASS_USER_INTERACTIVE as
        // 0x21. Relative priority 0 is valid. Affects only the calling thread.
        if unsafe { pthread_set_qos_class_self_np(0x21, 0) } != 0 {
            eprintln!("could not request interactive scheduling");
        }
    }
}

pub struct Receiver {
    vban: Option<Box<vban::Input>>,
    sockets: Vec<UdpSocket>,
    source: Option<Ipv4Addr>,
    capture: bool,
    next: usize,
    buf: Vec<u8>,
}

impl Receiver {
    // The ports in turn, from `first`. The repair port comes last: a packet
    // that has arrived must not be rebuilt only because it was not read yet.
    fn turn(&self, first: usize) -> impl Iterator<Item = usize> {
        let all = self.sockets.len();
        let audio = all.min(REPAIR_FLOW);
        (0..audio)
            .map(move |i| (first + i) % audio)
            .chain(audio..all)
    }

    // Return whether the socket advanced, even when the datagram was
    // filtered out. A valid packet may already be queued behind it.
    fn read_port(&mut self, flow: usize, timeline: &mut Timeline) -> io::Result<bool> {
        match self.sockets[flow].recv_from(&mut self.buf) {
            Ok((len, addr)) => {
                // A repair always goes last. It must not also send the
                // next round back to port zero, starving later audio ports.
                if flow != REPAIR_FLOW {
                    self.next = (flow + 1) % self.sockets.len().min(REPAIR_FLOW);
                }
                if self.source.is_some_and(|ip| addr.ip() != ip) {
                    return Ok(true);
                }
                let arrival = Instant::now();
                let bytes = &self.buf[..len];
                if let Some(input) = &mut self.vban {
                    if bytes.get(4).is_some_and(|b| b & 0xe0 == 0x60) {
                        input.service(&self.sockets[flow], addr, arrival, bytes);
                    } else {
                        input.insert(timeline, addr, arrival, bytes);
                    }
                } else {
                    timeline.insert(Datagram {
                        flow,
                        arrival,
                        bytes,
                    });
                }
                Ok(true)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn awaited(&self, timeline: &Timeline) -> u8 {
        let bits = timeline.awaited();
        if self.vban.is_some() {
            u8::from(bits != 0)
        } else {
            bits
        }
    }

    // Wait only on the ports still needed for the front pair. Darwin poll
    // rounds timeouts to whole milliseconds, so use select for this deadline.
    #[cfg(unix)]
    pub fn recover(&mut self, timeline: &mut Timeline, us: u64) -> io::Result<()> {
        use rustix::event::{fd_set_insert, fd_set_num_elements, select, FdSetElement};
        use std::os::fd::AsRawFd;

        if self.sockets.len() < 2 && self.vban.is_none() {
            return Ok(());
        }
        let mut fds = [-1; FLOWS];
        for (fd, socket) in fds.iter_mut().zip(&self.sockets) {
            *fd = socket.as_raw_fd();
        }
        let bound = fds.iter().copied().max().unwrap_or(-1) + 1;
        let mut set = [FdSetElement::default(); 32];
        if fd_set_num_elements(1, bound) > set.len() {
            return Ok(());
        }
        let end = Instant::now() + Duration::from_micros(us);
        let session = timeline.restarts;
        for _ in 0..8 {
            let left = end.saturating_duration_since(Instant::now());
            let awaited = self.awaited(timeline);
            if left.is_zero() || timeline.restarts != session || awaited == 0 {
                break;
            }
            let timeout = Timespec {
                tv_sec: left.as_secs() as i64,
                tv_nsec: left.subsec_nanos().into(),
            };
            set.fill(FdSetElement::default());
            for (flow, &fd) in fds.iter().enumerate() {
                if fd >= 0 && awaited & (1 << flow) != 0 {
                    fd_set_insert(&mut set, fd);
                }
            }
            // SAFETY: the set contains only open sockets held by self
            // and has space for every descriptor through the largest.
            match unsafe { select(bound, Some(&mut set), None, None, Some(&timeout)) } {
                Ok(0) | Err(rustix::io::Errno::INTR) => break,
                Err(e) => return Err(e.into()),
                Ok(_) => {
                    for flow in 0..self.sockets.len() {
                        if awaited & (1 << flow) != 0 {
                            self.read_port(flow, timeline)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn recover(&mut self, timeline: &mut Timeline, _us: u64) -> io::Result<()> {
        if self.sockets.len() < 2 && self.vban.is_none() {
            return Ok(());
        }
        let awaited = self.awaited(timeline);
        for flow in 0..self.sockets.len() {
            if awaited & (1 << flow) != 0 {
                self.read_port(flow, timeline)?;
            }
        }
        Ok(())
    }

    // One bit per socket. On a wired link the six packets of a tick can
    // wake us separately. Avoid probing every idle socket on every wake.
    fn readable(&self, wait_ns: i32) -> io::Result<u8> {
        let n = self.sockets.len();
        let mut fds: [PollFd; FLOWS] =
            std::array::from_fn(|i| PollFd::new(&self.sockets[i.min(n - 1)], PollFlags::IN));
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: wait_ns.into(),
        };
        match poll(&mut fds[..n], Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => Ok(0),
            Err(e) => Err(e.into()),
            Ok(_) => Ok(fds[..n].iter().enumerate().fold(0, |mask, (i, fd)| {
                mask | (u8::from(!fd.revents().is_empty()) << i)
            })),
        }
    }

    // Drain queued packets before expiring a gap. Take one per ready port
    // per round so a backlog on audio ports cannot starve repair packets.
    pub fn receive(&mut self, timeline: &mut Timeline) -> io::Result<()> {
        let mut ready = self.readable(20_000_000)?;
        // During capture a late half may already be queued alongside a
        // new stream marker. Give that half a chance to complete its pair.
        let preferred = if self.capture {
            timeline.missing_half().unwrap_or(self.next)
        } else {
            self.next
        };
        let Some(first) = self.turn(preferred).find(|&i| ready & (1 << i) != 0) else {
            return Ok(());
        };
        if !self.read_port(first, timeline)? {
            return Ok(());
        }
        if self.vban.is_some() {
            // All six streams share the socket. Consume the rest of a ready
            // tick without polling six times or waiting for an absent stream.
            drain_available(timeline, self.capture, |q| self.read_port(0, q))?;
            return Ok(());
        }
        if self.sockets.len() == 1 {
            return Ok(());
        }
        ready &= !(1 << first);
        let complete = drain_available(timeline, self.capture, |q| {
            if ready == 0 {
                // A single tick cannot expire a gap. The next blocking poll
                // also returns immediately if another packet arrived.
                if q.depth() <= MS {
                    return Ok(false);
                }
                ready = self.readable(0)?;
            }
            let Some(flow) = self.turn(self.next).find(|&i| ready & (1 << i) != 0) else {
                return Ok(false);
            };
            ready &= !(1 << flow);
            self.read_port(flow, q)
        })?;
        // A complete tick leaves room for one last read within the limit.
        // Take its repair if already queued so the next loss does not have
        // to drain a backlog of obsolete repairs. Never wait for one.
        if complete && ready & (1 << REPAIR_FLOW) != 0 {
            self.read_port(REPAIR_FLOW, timeline)?;
        }
        Ok(())
    }
}

// One packet has already been read. With one flow ahead a single
// complete pair does not mean the remaining halves are missing.
// True when a complete tick stopped the drain before its packet limit.
fn drain_available(
    timeline: &mut Timeline,
    capture: bool,
    mut read: impl FnMut(&mut Timeline) -> io::Result<bool>,
) -> io::Result<bool> {
    for _ in 1..32 {
        // Give file capture a chance to write complete pairs before a
        // later packet in the same burst can reset the receive timeline.
        let ready = (capture || timeline.depth() == MS)
            && timeline.complete(MS)
            && !timeline.wait_for_aux();
        if ready {
            return Ok(true);
        }
        if !read(timeline)? {
            break;
        }
    }
    Ok(false)
}

pub fn listen(args: &Args) -> io::Result<Receiver> {
    interactive();
    if args.vban {
        let mut input = vban::Input::new(args.vban_stream.as_deref())?;
        input.identify = args.vban_identify && !args.group.is_multicast();
        let port = args.port.unwrap_or(6980);
        let socket = open_socket(args, port)?;
        socket.set_nonblocking(true)?;
        eprintln!("listening for VBAN on {} UDP {port}", args.group);
        return Ok(Receiver {
            vban: Some(Box::new(input)),
            sockets: vec![socket],
            source: args.source,
            capture: args.output.is_some(),
            next: 0,
            buf: vec![0; 65536],
        });
    }
    let port = args.port.unwrap_or(if args.split { 5004 } else { 16160 });
    // Bus on port + 4, stereo tracks 9-16 on port + 6 and port + 8.
    let aux = if args.stereo {
        3
    } else {
        usize::from(args.buses)
    };
    let highest = 2 + 2 * aux + 2 * usize::from(args.repair);
    if aux > 0 && usize::from(port) + highest > usize::from(u16::MAX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "first port too high for the stereo bus or track flows",
        ));
    }
    // The sender transmits the auxiliary flows first in every tick. Open
    // their ports first too, so a receiver that joins a running stream does
    // not start on a tick whose auxiliary packets it was too late to hear.
    let repair = args
        .repair
        .then(|| open_socket(args, port + 2 * REPAIR_FLOW as u16));
    let mut extra = Vec::new();
    for i in (0..aux).rev() {
        let aux_port = port + 4 + 2 * i as u16;
        extra.insert(0, open_socket(args, aux_port)?);
        eprintln!(
            "{} on UDP {aux_port}",
            ["stereo buses", "stereo tracks 9-12", "stereo tracks 13-16"][i]
        );
    }
    let mut sockets = Vec::new();
    let upper = args
        .split
        .then(|| open_socket(args, port + 2))
        .transpose()?;
    sockets.push(open_socket(args, port)?);
    sockets.extend(upper);
    sockets.extend(extra);
    match repair {
        // Audio does not depend on it. Without the port, carry on as before.
        Some(Err(e)) => eprintln!("no repair packets: {e}"),
        Some(Ok(socket)) => sockets.push(socket),
        None => (),
    }
    for socket in &sockets {
        socket.set_nonblocking(true)?;
    }
    eprintln!(
        "listening on {} UDP {}{}",
        args.group,
        port,
        if args.split {
            format!(" and {}", port + 2)
        } else {
            String::new()
        }
    );
    Ok(Receiver {
        vban: None,
        sockets,
        source: args.source,
        capture: args.output.is_some(),
        next: 0,
        buf: vec![0; 65536],
    })
}

pub fn ready() -> io::Result<()> {
    if let Ok(path) = std::env::var("DRIFTNET_READY_FILE") {
        std::fs::write(path, "ready")?;
    }
    Ok(())
}

#[derive(Default)]
struct Source {
    ssrc: Option<u32>,
    last: Option<(u16, u32, Instant)>,
    last_late_ts: Option<u32>,
}

struct RestartPacket {
    bytes: [u8; PAIRED_PACKET_SIZE],
    arrival: Instant,
    timestamp: u32,
    ssrc: u32,
    sequence: u16,
}

struct RestartPair {
    arrival: Instant,
    timestamp: u32,
    sources: [u32; 2],
    sequences: [u16; 2],
}

// Only used after both old flows have gone quiet and a new source appears
// without a start marker. Keep one candidate datagram per port.
#[derive(Default)]
struct RestartProbe {
    packets: [Option<RestartPacket>; 2],
    previous: Option<RestartPair>,
}

impl RestartProbe {
    fn observe(
        &mut self,
        d: &Datagram,
        timestamp: u32,
        ssrc: u32,
        sequence: u16,
    ) -> Option<[RestartPacket; 2]> {
        self.packets[d.flow] = Some(RestartPacket {
            bytes: d.bytes.try_into().ok()?,
            arrival: d.arrival,
            timestamp,
            ssrc,
            sequence,
        });
        let [Some(lower), Some(upper)] = self.packets.each_ref() else {
            return None;
        };
        if lower.timestamp != upper.timestamp
            || lower.ssrc == upper.ssrc
            || lower.arrival.max(upper.arrival) - lower.arrival.min(upper.arrival)
                > RESTART_PAIR_WINDOW
        {
            return None;
        }
        let pair = RestartPair {
            arrival: lower.arrival.max(upper.arrival),
            timestamp,
            sources: [lower.ssrc, upper.ssrc],
            sequences: [lower.sequence, upper.sequence],
        };
        let confirmed = self.previous.as_ref().is_some_and(|previous| {
            pair.sources == previous.sources
                && pair.timestamp == previous.timestamp.wrapping_add(MS as u32)
                && pair.sequences == previous.sequences.map(|seq| seq.wrapping_add(1))
                && pair.arrival.saturating_duration_since(previous.arrival) <= RESTART_PAIR_WINDOW
        });
        self.previous = Some(pair);
        let packets = std::mem::take(&mut self.packets);
        match packets {
            [Some(lower), Some(upper)] if confirmed => Some([lower, upper]),
            _ => None,
        }
    }
}

// Absolute deviation of the observed inter-packet interval from the RTP interval.
// Separate clocks per flow. Saturate the last 25 us bin but preserve the true max.
struct Jitter {
    bins: Vec<u64>,
    n: u64,
    max: u64,
}

impl Jitter {
    fn add(&mut self, us: u64) {
        self.n += 1;
        self.max = self.max.max(us);
        self.bins[(us / 25).min(2000) as usize] += 1;
    }

    fn percentile(&self, permille: u64) -> u64 {
        let mut sum = 0;
        for (i, count) in self.bins.iter().enumerate() {
            sum += count;
            if sum * 1000 >= self.n * permille {
                return if i == 2000 {
                    self.max
                } else {
                    self.max.min(i as u64 * 25 + 24)
                };
            }
        }
        self.max
    }
}

#[derive(Default)]
struct Slot {
    samples: Frame,
    mask: u8,
}

// Auxiliary datagrams (buses and stereo tracks 9-16) can precede either track
// port. Keep them off the track timeline so a lost packet, delayed source or
// unrelated clock cannot advance the tracks or trigger a restart. 128 ticks
// cover the full reorder window.
struct AuxPacket {
    // Complete on RTP. VBAN sends the master (1) and the six other
    // channels (2) separately, and either part can arrive first.
    parts: u8,
    pt: u8,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    frames: AuxFrames,
}

struct Aux {
    // Accepted (channels, payload type) forms: the bus flow has six channels
    // with mono tracks and eight, with the dry input, in the stereo layout.
    forms: [(usize, u8); 3],
    tag: u32,
    slots: Box<[Option<AuxPacket>]>,
    received: u64,
    missing: u64,
    consecutive_gaps: u8,
}

impl Aux {
    fn new(forms: [(usize, u8); 3], tag: u32) -> Self {
        Self {
            forms,
            tag,
            slots: (0..128).map(|_| None).collect(),
            received: 0,
            missing: 0,
            consecutive_gaps: 0,
        }
    }

    // The channel count of an acceptable datagram, if any.
    fn accepts(&self, bytes: &[u8]) -> Option<usize> {
        let pt = *bytes.get(1)? & 0x7f;
        let size = |width: usize| 12 + 3 * width * MS;
        self.forms
            .iter()
            .find(|&&(width, form)| bytes[0] == 0x80 && bytes.len() == size(width) && pt == form)
            .map(|&(width, _)| width)
    }

    fn insert(&mut self, bytes: &[u8], width: usize, layout: Option<u8>) {
        let pt = bytes[1] & 0x7f;
        let seq = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
        let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let ssrc = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
        let slot = &mut self.slots[usize::from(seq) % 128];
        if slot.as_ref().is_some_and(|p| {
            (p.pt == pt || Some(p.pt) == layout)
                && p.seq == seq
                && p.timestamp == timestamp
                && p.ssrc == ssrc
        }) {
            return;
        }
        let mut frames = [[0.0; AUX_CH]; MS];
        for (frame, raw) in frames.iter_mut().zip(bytes[12..].chunks_exact(3 * width)) {
            for (out, s) in frame.iter_mut().zip(raw.chunks_exact(3)) {
                *out = l24(s);
            }
        }
        *slot = Some(AuxPacket {
            parts: 3,
            pt,
            seq,
            timestamp,
            ssrc,
            frames,
        });
    }
}

fn l24(s: &[u8]) -> f32 {
    i32::from_be_bytes([s[0], s[1], s[2], 0]) as f32 / 2147483648.0
}

fn l24_le(s: &[u8]) -> f32 {
    i32::from_le_bytes([0, s[0], s[1], s[2]]) as f32 / 2147483648.0
}

struct Repair {
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    // Flow bits: covered by this packet, and rebuilt from it.
    covers: u8,
    rebuilt: u8,
    // When, until its original arrives.
    at: Option<Instant>,
    // Most ticks play without a loss. Keep the bytes packed until needed.
    payload: [u8; REPAIR_SIZE - REPAIR_HEADER],
}

impl Repair {
    // Samples come from 24-bit integers, which f32 holds exactly, so this
    // returns the bits that were on the wire.
    fn mix(row: &mut [i32; AUX_CH], samples: &[f32]) {
        for (x, s) in row.iter_mut().zip(samples) {
            *x ^= (s * 8388608.0) as i32;
        }
    }

    fn sample(x: i32) -> f32 {
        (x << 8) as f32 / 2147483648.0
    }
}

pub struct Timeline {
    aux: [Option<Aux>; AUX_FLOWS],
    repairs: Option<Box<[Option<Repair>]>>,
    pub repaired: u64,
    // Packets lost from ports that otherwise deliver. A port that stays
    // silent counts three, not one per tick.
    pub losses: u64,
    gap_run: [u8; 2],
    // Track layout of the current session, from its payload type. A session
    // never mixes layouts; a restart clears it.
    layout: Option<u8>,
    accept_stereo: bool,
    split: bool,
    sources: [Source; 2],
    retired: [Option<(u32, Instant)>; 2],
    restart_probe: RestartProbe,
    frames: VecDeque<Slot>,
    cursor: Option<u32>,
    played: bool,
    joined_mid_pair: bool,
    pub leading_partial: bool,
    pub packets: [u64; 2],
    pub missing: u64,
    pub late: u64,
    pub invalid: u64,
    pub restarts: u64,
    pub duplicates: u64,
    jitter: Jitter,
}

impl Timeline {
    pub fn new(split: bool) -> Self {
        Self {
            split,
            aux: Default::default(),
            repairs: None,
            repaired: 0,
            losses: 0,
            gap_run: [0; 2],
            layout: None,
            accept_stereo: false,
            sources: Default::default(),
            retired: [None; 2],
            restart_probe: RestartProbe::default(),
            frames: VecDeque::with_capacity(MAX_DEPTH),
            cursor: None,
            played: false,
            joined_mid_pair: false,
            leading_partial: false,
            packets: [0; 2],
            missing: 0,
            late: 0,
            invalid: 0,
            restarts: 0,
            duplicates: 0,
            jitter: Jitter {
                bins: vec![0; 2001],
                n: 0,
                max: 0,
            },
        }
    }

    pub fn from_args(args: &Args) -> Self {
        let mut timeline = Self::new(args.split);
        if args.buses || args.stereo {
            let mono = (BUS_CH, PT_MONO);
            let forms = if args.stereo {
                [mono, (STEREO_BUS_CH, PT_STEREO), (STEREO_BUS_CH, PT_NATIVE)]
            } else {
                [mono; 3]
            };
            timeline.aux[BUS] = Some(Aux::new(forms, AUX_TAGS[BUS]));
        }
        timeline.accept_stereo = args.stereo;
        if args.repair {
            timeline.repairs = Some((0..128).map(|_| None).collect());
        }
        if args.stereo {
            for (aux, &tag) in timeline.aux.iter_mut().zip(&AUX_TAGS).skip(1) {
                let forms = [(STEREO_CH, PT_STEREO), (STEREO_CH, PT_NATIVE)];
                *aux = Some(Aux::new([forms[0], forms[1], forms[1]], tag));
            }
        }
        timeline
    }

    // The sequence number at `ts` and the session's lower track SSRC. The
    // upper stream can anchor the other flows during a lower-port outage.
    fn anchor(&self, ts: u32) -> Option<(u16, u32)> {
        let source = if self.sources[0].last.is_some() { 0 } else { 1 };
        let (seq, stamp, _) = self.sources[source].last?;
        let delta = ts.wrapping_sub(stamp) as i32;
        if delta % MS as i32 != 0 {
            return None;
        }
        let ticks = delta / MS as i32;
        let ssrc = self.sources[source].ssrc? ^ if source == 0 { 0 } else { 0x80000000 };
        Some((seq.wrapping_add(ticks as u16), ssrc))
    }

    // Match all three RTP fields, including across sequence and timestamp wrap.
    fn aux_slot_at(&self, i: usize, ts: u32) -> Option<usize> {
        let aux = self.aux[i].as_ref()?;
        let (expected, ssrc) = self.anchor(ts)?;
        let index = usize::from(expected) % aux.slots.len();
        let packet = aux.slots[index].as_ref()?;
        (Some(packet.pt) == self.layout
            && packet.seq == expected
            && packet.timestamp == ts
            && packet.ssrc == ssrc ^ aux.tag)
            .then_some(index)
    }

    fn insert_repair(&mut self, b: &[u8], arrival: Instant) {
        // Four stereo track flows, with or without buses. Other masks
        // would XOR the wrong set of channels into the missing packet.
        let valid = b.len() == REPAIR_SIZE
            && b[0] == 0x80
            && b[1] & 0x7f == PT_REPAIR
            && matches!(b[12], 0x1b | 0x1f)
            && b[13..REPAIR_HEADER] == [0; 3];
        let Some(repairs) = self.repairs.as_mut().filter(|_| valid) else {
            self.invalid += 1;
            return;
        };
        let seq = u16::from_be_bytes(b[2..4].try_into().unwrap());
        let timestamp = u32::from_be_bytes(b[4..8].try_into().unwrap());
        let ssrc = u32::from_be_bytes(b[8..12].try_into().unwrap());
        let slot = &mut repairs[usize::from(seq) % 128];
        // A copy must not forget what the first one rebuilt.
        if slot
            .as_ref()
            .is_some_and(|r| (r.seq, r.timestamp, r.ssrc) == (seq, timestamp, ssrc))
        {
            return;
        }
        *slot = Some(Repair {
            seq,
            timestamp,
            ssrc,
            covers: b[12],
            rebuilt: 0,
            at: None,
            payload: b[REPAIR_HEADER..].try_into().unwrap(),
        });
        self.rebuild(timestamp, arrival);
    }

    // Rebuild the one packet still missing at `ts`, if its repair packet and
    // all the others are here. Nothing waits for a repair packet: a complete
    // tick plays at once, and a missing packet is waited for as always.
    fn rebuild(&mut self, ts: u32, arrival: Instant) {
        let Some((seq, ssrc)) = self.repairs.as_ref().and_then(|_| self.anchor(ts)) else {
            return;
        };
        let index = usize::from(seq) % 128;
        let Some(repair) = self.repairs.as_ref().and_then(|r| r[index].as_ref()) else {
            return;
        };
        if repair.seq != seq
            || repair.timestamp != ts
            || repair.ssrc != ssrc ^ REPAIR_TAG
            || repair.rebuilt != 0
        {
            return;
        }
        // Never a tick that has played. One track flow at least is here.
        let offset = self.cursor.map_or(-1, |now| ts.wrapping_sub(now) as i32);
        if offset < 0 || offset as usize + MS > self.frames.len() {
            return;
        }
        let range = offset as usize..offset as usize + MS;
        let mut here = self.frames[range.start].mask;
        for i in 0..AUX_FLOWS {
            here |= u8::from(self.aux_slot_at(i, ts).is_some()) << (2 + i);
        }
        let covers = repair.covers;
        let missing = covers & !here;
        if missing.count_ones() != 1 || !self.stereo_layout() {
            return;
        }
        let flow = missing.trailing_zeros() as usize;
        if flow >= 2 && self.aux[flow - 2].is_none() {
            return;
        }
        let repair = self.repairs.as_mut().unwrap()[index].as_mut().unwrap();
        repair.rebuilt = missing;
        repair.at = Some(arrival);
        let mut xor = [[0; AUX_CH]; MS];
        for (out, s) in xor
            .as_flattened_mut()
            .iter_mut()
            .zip(repair.payload.chunks_exact(3))
        {
            *out = i32::from_be_bytes([0, s[0], s[1], s[2]]);
        }
        let aux_seq = usize::from(seq);
        for f in (0..REPAIR_FLOW).filter(|f| covers & here & (1 << f) != 0) {
            if f < 2 {
                for (i, slot) in self.frames.range(range.clone()).enumerate() {
                    Repair::mix(&mut xor[i], &slot.samples[f * AUX_CH..(f + 1) * AUX_CH]);
                }
            } else if let Some(packet) = self.aux[f - 2]
                .as_ref()
                .and_then(|a| a.slots[aux_seq % a.slots.len()].as_ref())
            {
                for (i, frame) in packet.frames.iter().enumerate() {
                    Repair::mix(&mut xor[i], frame);
                }
            }
        }
        if flow < 2 {
            for (slot, xor) in self.frames.range_mut(range).zip(&xor) {
                slot.mask |= missing;
                for (out, &x) in slot.samples[flow * AUX_CH..].iter_mut().zip(xor) {
                    *out = Repair::sample(x);
                }
            }
            self.packets[flow] += 1;
        } else if let Some(aux) = self.aux[flow - 2].as_mut() {
            let index = aux_seq % aux.slots.len();
            aux.slots[index] = Some(AuxPacket {
                parts: 3,
                pt: self.layout.unwrap(),
                seq,
                timestamp: ts,
                ssrc: ssrc ^ aux.tag,
                frames: std::array::from_fn(|i| std::array::from_fn(|c| Repair::sample(xor[i][c]))),
            });
        }
        self.repaired += 1;
    }

    // The original of a packet that was rebuilt already. It is neither late
    // nor needed. If it was only overtaken by its repair packet, it was not
    // lost either: count those the audio would have missed.
    fn already_rebuilt(
        &mut self,
        flow: usize,
        seq: u16,
        ts: u32,
        ssrc: u32,
        arrival: Instant,
    ) -> bool {
        let tag = match flow {
            0 => 0,
            1 => 0x80000000,
            _ => AUX_TAGS[flow - 2],
        };
        // Only in the current session. One that comes back from the last
        // must meet the checks for a retired source, or its port is lost.
        if self.repairs.is_none() || self.anchor(ts) != Some((seq, ssrc ^ tag)) {
            return false;
        }
        let Some(repair) = self
            .repairs
            .as_mut()
            .and_then(|r| r[usize::from(seq) % 128].as_mut())
            .filter(|r| {
                r.rebuilt & (1 << flow) != 0
                    && (r.seq, r.timestamp, r.ssrc) == (seq, ts, ssrc ^ tag ^ REPAIR_TAG)
            })
        else {
            return false;
        };
        let at = repair.at.take();
        if at.is_some_and(|t| arrival.saturating_duration_since(t) < Duration::from_millis(2)) {
            self.repaired -= 1;
        }
        true
    }

    fn aux_missing(&self, i: usize) -> bool {
        let Some(aux) = &self.aux[i] else {
            return false;
        };
        self.cursor
            .and_then(|ts| self.aux_slot_at(i, ts))
            .and_then(|index| aux.slots[index].as_ref())
            .is_none_or(|packet| packet.parts != 3)
    }

    // Auxiliary flows still worth waiting for at the cursor, as flow bits.
    // An active flow can use the tracks' existing reorder budget. Never
    // repeatedly hold tracks for a disconnected port or a legacy sender.
    fn aux_awaited(&self) -> u8 {
        let mut bits = 0;
        for (i, aux) in self.aux.iter().enumerate() {
            if i != BUS && !self.stereo_layout() {
                continue;
            }
            if aux.as_ref().is_some_and(|a| a.consecutive_gaps < 3) && self.aux_missing(i) {
                bits |= 1 << (2 + i);
            }
        }
        bits
    }

    pub fn wait_for_aux(&self) -> bool {
        self.aux_awaited() != 0
    }

    // A late auxiliary packet may be the last input needed to repair a
    // track half. Listen for both during the same bounded wait.
    pub fn awaited(&self) -> u8 {
        let tracks = if self.complete(MS) {
            0
        } else {
            match self.missing_half() {
                Some(flow) => 1 << flow,
                None if self.split => 3,
                None => 1,
            }
        };
        let bits = tracks | self.aux_awaited();
        let repair = u8::from(bits != 0 && self.repairs.is_some());
        bits | repair << REPAIR_FLOW
    }

    fn take_aux(&mut self, i: usize) -> Option<AuxFrames> {
        let slot = self.cursor.and_then(|ts| self.aux_slot_at(i, ts));
        let aux = self.aux[i].as_mut()?;
        let packet = slot.and_then(|index| aux.slots[index].take());
        if packet.as_ref().is_some_and(|p| p.parts == 3) {
            aux.received += 1;
            aux.consecutive_gaps = 0;
            return packet.map(|p| p.frames);
        }
        aux.consecutive_gaps = aux.consecutive_gaps.saturating_add(1);
        self.losses += u64::from(aux.consecutive_gaps <= 3);
        aux.missing += MS as u64;
        // Keep the arriving VBAN half even when its peer ran out of time.
        packet.map(|p| p.frames)
    }

    // Call before popping the millisecond these frames belong to.
    pub fn take_buses(&mut self) -> Option<AuxFrames> {
        self.take_aux(BUS)
    }

    // True when the current session sends tracks as left/right pairs.
    pub fn stereo_layout(&self) -> bool {
        matches!(self.layout, Some(PT_STEREO | PT_NATIVE))
    }

    // Frames per second of the current session.
    pub fn rate(&self) -> u32 {
        if self.layout == Some(PT_NATIVE) {
            NATIVE_RATE
        } else {
            RATE
        }
    }

    // Tracks 9-12 and 13-16 in the stereo layout. A mono session has none
    // and counts no gaps.
    pub fn take_stereo(&mut self) -> [Option<AuxFrames>; 2] {
        if !self.stereo_layout() {
            return [None, None];
        }
        [self.take_aux(1), self.take_aux(2)]
    }

    // The newest track packet: its RTP time in frames.
    pub fn newest(&self) -> Option<u32> {
        let mut times = self.sources.iter().filter_map(|s| Some(s.last?.1));
        let first = times.next()?;
        Some(times.fold(
            first,
            |a, b| if b.wrapping_sub(a) as i32 > 0 { b } else { a },
        ))
    }

    pub fn bus_counters(&self) -> Option<(u64, u64)> {
        self.aux[BUS].as_ref().map(|b| (b.received, b.missing))
    }

    // Packets and silent frames on the tracks 9-16 stereo flows, summed.
    pub fn stereo_counters(&self) -> Option<(u64, u64)> {
        let sides = self.aux[1..].iter().flatten();
        self.aux[1]
            .is_some()
            .then(|| sides.fold((0, 0), |(r, m), a| (r + a.received, m + a.missing)))
    }

    // As stereo_counters, but with twice the packets of the weaker flow. The
    // count stands still as soon as either port is silent.
    pub fn stereo_progress(&self) -> Option<(u64, u64)> {
        let (_, missing) = self.stereo_counters()?;
        let least = self.aux[1..].iter().flatten().map(|a| a.received).min();
        Some((2 * least.unwrap_or(0), missing))
    }

    pub fn split(&self) -> bool {
        self.split
    }

    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    pub fn early_tail(&self) -> bool {
        self.split && self.frames.back().is_some_and(|slot| slot.mask == 1)
    }

    // A late packet proves that its port has returned. Only signal once
    // and only within the normal reserve. Never play it after its deadline.
    pub fn take_late_return(&mut self, flow: usize, budget: usize) -> bool {
        self.sources[flow]
            .last_late_ts
            .take()
            .zip(self.cursor)
            .is_some_and(|(ts, cursor)| (cursor.wrapping_sub(ts) as usize) < budget)
    }

    pub fn missing_half(&self) -> Option<usize> {
        match self.frames.front()?.mask {
            1 if self.split => Some(1),
            2 if self.split => Some(0),
            _ => None,
        }
    }

    // Live playout only, once the device has already run out of audio.
    // Keep any surviving half and every later sample on the original grid.
    pub fn skip_drained_gap(&mut self) -> bool {
        if !self.split || !self.played {
            return false;
        }
        let count = self.frames.iter().take_while(|s| s.mask == 0).count() / MS * MS;
        if count == 0 {
            return false;
        }
        self.frames.drain(..count);
        self.cursor = self.cursor.map(|c| c.wrapping_add(count as u32));
        self.missing += 2 * count as u64;
        let stereo = self.stereo_layout();
        for (i, aux) in self.aux.iter_mut().enumerate() {
            if let Some(aux) = aux.as_mut().filter(|_| i == BUS || stereo) {
                aux.missing += count as u64;
            }
        }
        true
    }

    // A listener joining between staggered sends can see only the trailing
    // half of a timestamp. Wait out reordering first. Never trim a marked
    // stream start, a later gap, or a file capture.
    pub fn align_live_start(&mut self) -> bool {
        if self.played
            || !self.joined_mid_pair
            || self.restarts != 0
            || self.depth() < 2 * MS
            || !self.frames.iter().take(MS).all(|s| s.mask == 2)
            || !self.frames.iter().skip(MS).take(MS).all(|s| s.mask == 3)
        {
            return false;
        }
        self.frames.drain(..MS);
        self.cursor = self.cursor.map(|c| c.wrapping_add(MS as u32));
        self.played = true;
        self.leading_partial = true;
        true
    }

    pub fn complete(&self, count: usize) -> bool {
        let mask = if self.split { 3 } else { 1 };
        self.frames.len() >= count && self.frames.iter().take(count).all(|s| s.mask == mask)
    }

    pub fn report(&self) {
        if let Some((received, missing)) = self.bus_counters() {
            eprintln!("buses: packets={received} missing_frames={missing}");
        }
        if let Some((received, missing)) = self.stereo_counters() {
            eprintln!(
                "stereo: layout={} tracks_9_16_packets={received} missing_frames={missing}",
                match self.layout {
                    Some(PT_NATIVE) => "native",
                    Some(PT_STEREO) => "lr",
                    _ => "mono",
                }
            );
        }
        if self.repairs.is_some() {
            eprintln!("repair: rebuilt_packets={}", self.repaired);
        }
        eprintln!("rx: packets={:?} missing_flow_frames={} late={} invalid={} duplicates={} resets={} leading_partial={} interval_error_us p99={} p999={} max={}",
            self.packets,self.missing,self.late,self.invalid,self.duplicates,self.restarts,self.leading_partial,
            self.jitter.percentile(990),self.jitter.percentile(999),self.jitter.max);
    }

    #[cold]
    fn restart(&mut self, retire_sources: bool, now: Instant) {
        if retire_sources && self.split {
            for (retired, source) in self.retired.iter_mut().zip(&self.sources) {
                if let Some(old) = source.ssrc {
                    *retired = Some((old, now));
                }
            }
        }
        self.frames.clear();
        self.layout = None;
        self.sources = Default::default();
        self.restart_probe = RestartProbe::default();
        self.gap_run = [0; 2];
        self.cursor = None;
        self.played = false;
        self.restarts += 1;
    }

    #[cold]
    fn allow_unmarked_change(&mut self, d: &Datagram, ts: u32, ssrc: u32, seq: u16) -> bool {
        let last = if self.split {
            self.sources
                .iter()
                .filter_map(|source| source.last)
                .map(|(_, _, t)| t)
                .max()
        } else {
            self.sources[d.flow].last.map(|(_, _, t)| t)
        };
        let Some(quiet) = last.map(|t| d.arrival.saturating_duration_since(t)) else {
            return true;
        };
        if quiet >= SOURCE_GUARD {
            return true;
        }
        if self.split && quiet >= RESTART_QUIET {
            if let Some(packets) = self.restart_probe.observe(d, ts, ssrc, seq) {
                self.restart(true, d.arrival);
                for (flow, packet) in packets.iter().enumerate() {
                    self.insert(Datagram {
                        flow,
                        bytes: &packet.bytes,
                        arrival: packet.arrival,
                    });
                }
            }
        } else {
            self.invalid += 1;
        }
        false
    }

    // Keep the playout cursor in wrapping RTP time. A new SSRC retires both flows
    // together. A discontinuity never allocates a timestamp-sized silence gap.
    pub fn insert(&mut self, d: Datagram) {
        let f = d.flow;
        let b = d.bytes;
        if f == REPAIR_FLOW {
            self.insert_repair(b, d.arrival);
            return;
        }
        if f >= 2 {
            let i = f - 2;
            if let Some(width) = self.aux[i].as_ref().and_then(|a| a.accepts(b)) {
                let seq = u16::from_be_bytes(b[2..4].try_into().unwrap());
                let ts = u32::from_be_bytes(b[4..8].try_into().unwrap());
                let ssrc = u32::from_be_bytes(b[8..12].try_into().unwrap());
                if self.already_rebuilt(f, seq, ts, ssrc, d.arrival) {
                    self.duplicates += 1;
                    return;
                }
                let aux = self.aux[i].as_mut().unwrap();
                aux.insert(b, width, self.layout);
                // A packet of this session that arrives behind the cursor is
                // late, like one of the first two flows. It also reopens the
                // reorder window, including when the flow always trails.
                let behind = self.cursor.map(|now| now.wrapping_sub(ts) as usize);
                if behind.is_some_and(|n| n < 100 * MS) && self.aux_slot_at(i, ts).is_some() {
                    if self.played && behind != Some(0) {
                        self.late += 1;
                    }
                    let aux = self.aux[i].as_mut().unwrap();
                    if aux.consecutive_gaps >= 3 {
                        aux.consecutive_gaps = 0;
                    }
                }
                self.rebuild(ts, d.arrival);
                return;
            }
            self.invalid += 1;
            return;
        }
        let width = if self.split { 8 } else { CH };
        if b.len() <= 12
            || b[0] != 0x80
            || (b[1] & 0x7f != PT_MONO
                && !(self.accept_stereo && matches!(b[1] & 0x7f, PT_STEREO | PT_NATIVE)))
            || (b.len() - 12) % (3 * width) != 0
            || (self.split && b.len() != PAIRED_PACKET_SIZE)
            || b.len() > 12 + 256 * CH * 3
        {
            self.invalid += 1;
            return;
        }
        let seq = u16::from_be_bytes(b[2..4].try_into().unwrap());
        let ts = u32::from_be_bytes(b[4..8].try_into().unwrap());
        let ssrc = u32::from_be_bytes(b[8..12].try_into().unwrap());
        let header = TrackHeader {
            seq,
            ts,
            ssrc,
            flags: b[1],
        };
        self.insert_track::<false>(d, header);
    }

    // RTP retains its header for source validation. VBAN has already
    // validated the source and passes little-endian PCM directly.
    fn insert_track<const LE: bool>(&mut self, d: Datagram, header: TrackHeader) {
        let TrackHeader {
            seq,
            ts,
            ssrc,
            flags,
        } = header;
        let f = d.flow;
        let width = if self.split { 8 } else { CH };
        let data = if LE { d.bytes } else { &d.bytes[12..] };
        debug_assert!(!LE || (self.split && data.len() == 3 * width * MS));
        if !LE && self.already_rebuilt(f, seq, ts, ssrc, d.arrival) {
            // The port works. Keep its place in the stream up to date.
            self.sources[f].ssrc = Some(ssrc);
            self.sources[f].last = Some((seq, ts, d.arrival));
            self.duplicates += 1;
            return;
        }
        let count = data.len() / (3 * width);
        let diff = ts.wrapping_sub(self.cursor.unwrap_or(ts)) as i32;
        // A new session rotates both SSRCs. A delayed packet on the
        // other port can otherwise fill the new pair before its peer
        // arrives, even when the two takes use identical timestamps.
        if self.retired[f].is_some_and(|(old, t)| {
            ssrc == old && d.arrival.saturating_duration_since(t) < SOURCE_GUARD
        }) {
            self.invalid += 1;
            return;
        }
        let changed = self.sources[f].ssrc.is_some_and(|s| s != ssrc);
        if !LE && changed && flags & 128 == 0 && !self.allow_unmarked_change(&d, ts, ssrc, seq) {
            return;
        }
        // Ten seconds behind is not a late packet. RTP time wraps every 25
        // hours, so this is how a long sleep looks from here.
        let jumped = diff > (MAX_DEPTH - count) as i32 || diff < -10 * RATE as i32;
        if changed || jumped {
            self.restart(changed, d.arrival);
        } else if self.split && diff % MS as i32 != 0 {
            // Relative alignment survives arbitrary RTP start times and
            // u32 rollover. Never interleave two different sample grids.
            self.invalid += 1;
            return;
        }
        // One layout per session. A sender switches only with a new SSRC.
        let pt = flags & 0x7f;
        if self.layout.is_none() && pt == PT_MONO {
            // The counts describe the current session. Mono has no such flows.
            for aux in self.aux[1..].iter_mut().flatten() {
                (aux.received, aux.missing) = (0, 0);
            }
        }
        if *self.layout.get_or_insert(pt) != pt {
            self.invalid += 1;
            return;
        }
        if self.cursor.is_none() {
            self.joined_mid_pair = self.split && f == 1 && flags & 128 == 0;
        }
        let session_rate = self.rate();
        let cursor = self.cursor.get_or_insert(ts);
        let mut offset = ts.wrapping_sub(*cursor) as i32;
        if offset < 0 {
            if !self.played && offset >= -(MAX_DEPTH as i32 - self.frames.len() as i32) {
                for _ in offset..0 {
                    self.frames.push_front(Slot::default());
                }
                *cursor = ts;
                offset = 0;
            } else {
                self.late += 1;
                if offset <= -(count as i32) {
                    if self.split {
                        self.sources[f].last_late_ts = Some(ts);
                    }
                    return;
                }
            }
        }
        let source = &mut self.sources[f];
        source.last_late_ts = None;
        source.ssrc = Some(ssrc);
        if let Some((prev, stamp, t)) = source.last {
            if seq == prev.wrapping_add(1) {
                let actual = d.arrival.saturating_duration_since(t).as_micros() as u64;
                let expected =
                    u64::from(ts.wrapping_sub(stamp)) * 1_000_000 / u64::from(session_rate);
                self.jitter.add(actual.abs_diff(expected));
            }
        }
        source.last = Some((seq, ts, d.arrival));
        self.packets[f] += 1;
        let end = (offset + count as i32) as usize;
        if end > self.frames.len() {
            self.frames.resize_with(end, Slot::default);
        }
        let range = offset.max(0) as usize..end;
        let overlap = offset.min(0).unsigned_abs() as usize;
        let payload = &data[overlap * width * 3..];
        let fresh = if self.split {
            self.decode::<8, LE>(range, f, payload)
        } else {
            self.decode::<CH, LE>(range, f, payload)
        };
        if !fresh {
            self.duplicates += 1;
        }
        if !LE {
            self.rebuild(ts, d.arrival);
        }
    }

    // Iterate the destination window directly. Each supported packet layout
    // has a fixed channel count, even when the legacy packet size varies.
    fn decode<const WIDTH: usize, const LE: bool>(
        &mut self,
        range: std::ops::Range<usize>,
        flow: usize,
        payload: &[u8],
    ) -> bool {
        let bit = 1 << flow;
        let channels = flow * WIDTH..(flow + 1) * WIDTH;
        let mut fresh = false;
        for (slot, raw) in self
            .frames
            .range_mut(range)
            .zip(payload.chunks_exact(WIDTH * 3))
        {
            if slot.mask & bit != 0 {
                continue;
            }
            slot.mask |= bit;
            fresh = true;
            for (out, s) in slot.samples[channels.clone()]
                .iter_mut()
                .zip(raw.chunks_exact(3))
            {
                *out = if LE { l24_le(s) } else { l24(s) };
            }
        }
        fresh
    }

    // Live playout has a fixed one-millisecond input block. Commit the
    // cursor and counters once for the entire block.
    pub fn pop_ms(&mut self, mut consume: impl FnMut(usize, &Frame)) {
        let flows = if self.split { 2 } else { 1 };
        let mut arrived = 0;
        let mask = self.frames[0].mask;
        for (flow, run) in self.gap_run[..flows as usize].iter_mut().enumerate() {
            *run = if mask & (1 << flow) == 0 {
                run.saturating_add(1)
            } else {
                0
            };
            self.losses += u64::from((1..=3).contains(run));
        }
        for (i, slot) in self.frames.drain(..MS).enumerate() {
            arrived += u64::from(slot.mask.count_ones());
            consume(i, &slot.samples);
        }
        self.missing += flows * MS as u64 - arrived;
        self.cursor = self.cursor.map(|c| c.wrapping_add(MS as u32));
        self.played = true;
    }

    pub fn pop(&mut self) -> Frame {
        let slot = self.frames.pop_front().unwrap();
        self.played = true;
        self.cursor = self.cursor.map(|c| c.wrapping_add(1));
        self.missing += (if self.split { 2 } else { 1 }) - u64::from(slot.mask.count_ones());
        slot.samples
    }
}

#[cfg(test)]
pub fn test_packet(q: &mut Timeline, flow: usize, n: u32) {
    test_packet_pt(q, flow, n, PT_MONO);
}

// Tracks 1-8 as L/R pairs: channel c of the stereo layout reads (c + 1) / 128.
#[cfg(test)]
pub fn stereo_packet(q: &mut Timeline, flow: usize, n: u32) {
    test_packet_pt(q, flow, n, PT_STEREO);
}

#[cfg(test)]
pub fn native_packet(q: &mut Timeline, flow: usize, n: u32) {
    test_packet_pt(q, flow, n, PT_NATIVE);
}

#[cfg(test)]
fn test_packet_pt(q: &mut Timeline, flow: usize, n: u32, pt: u8) {
    let mut bytes = [0; 12 + MS * 8 * 3];
    bytes[0] = 0x80;
    bytes[1] = pt;
    bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
    bytes[4..8].copy_from_slice(&n.wrapping_mul(MS as u32).to_be_bytes());
    bytes[11] = flow as u8 + 1;
    for (i, s) in bytes[12..].chunks_exact_mut(3).enumerate() {
        s[0] = (flow * 8 + i % 8 + 1) as u8;
    }
    inject(q, flow, &bytes);
}

#[cfg(test)]
pub fn inject(q: &mut Timeline, flow: usize, bytes: &[u8]) {
    inject_at(q, flow, bytes, Instant::now());
}

#[cfg(test)]
pub fn inject_at(q: &mut Timeline, flow: usize, bytes: &[u8], arrival: Instant) {
    q.insert(Datagram {
        flow,
        bytes,
        arrival,
    });
}

// The payload of one packet of a tick: eight channels of 24-bit noise with
// both extremes, different on every flow.
#[cfg(test)]
pub fn noise(flow: usize, n: u32) -> [u8; 3 * AUX_CH * MS] {
    let mut x = (n + 1).wrapping_mul(0x9e37_79b9) ^ (flow as u32 + 1).wrapping_mul(0x85eb_ca6b);
    let mut out = [0; 3 * AUX_CH * MS];
    for (i, s) in out.chunks_exact_mut(3).enumerate() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        let value = match i % 97 {
            0 => 0x80_0000,
            1 => 0x7f_ffff,
            2 => 0xff_ffff,
            3 => 0,
            _ => x,
        };
        s.copy_from_slice(&value.to_be_bytes()[1..]);
    }
    out
}

// Packet `flow` of tick `n` in a native session, or its repair packet.
#[cfg(test)]
pub fn noise_packet(flow: usize, n: u32, first_seq: u16, first_ts: u32) -> Vec<u8> {
    let tags = [
        0,
        0x80000000,
        AUX_TAGS[0],
        AUX_TAGS[1],
        AUX_TAGS[2],
        REPAIR_TAG,
    ];
    let pt = if flow == REPAIR_FLOW {
        PT_REPAIR
    } else {
        PT_NATIVE
    };
    let mut bytes = vec![0x80, pt | if n == 0 { 128 } else { 0 }];
    bytes.extend(first_seq.wrapping_add(n as u16).to_be_bytes());
    bytes.extend(
        first_ts
            .wrapping_add(n.wrapping_mul(MS as u32))
            .to_be_bytes(),
    );
    bytes.extend((0x1234_5678u32 ^ tags[flow]).to_be_bytes());
    if flow < REPAIR_FLOW {
        bytes.extend(noise(flow, n));
    } else {
        bytes.extend([0x1f, 0, 0, 0]);
        let mut xor = [0; 3 * AUX_CH * MS];
        for f in 0..REPAIR_FLOW {
            for (x, b) in xor.iter_mut().zip(noise(f, n)) {
                *x ^= b;
            }
        }
        bytes.extend(xor);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repair_timeline() -> Timeline {
        use clap::Parser;
        Timeline::from_args(&Args::parse_from([
            "driftnet-rx",
            "--split",
            "--null",
            "--buses",
            "--stereo",
            "--repair",
        ]))
    }

    // Every channel of the front tick, exactly as `noise` sent it.
    fn pop_exact(q: &mut Timeline, n: u32, what: &str) {
        assert!(
            q.complete(MS) && !q.wait_for_aux(),
            "{what}: tick {n} incomplete"
        );
        let want = |flow: usize, i: usize, c: usize| l24(&noise(flow, n)[3 * (i * AUX_CH + c)..]);
        let upper = q.take_stereo();
        let buses = q.take_buses();
        for (flow, frames) in [(2, buses), (3, upper[0]), (4, upper[1])] {
            let frames = frames.unwrap_or_else(|| panic!("{what}: tick {n} flow {flow}"));
            for (i, frame) in frames.iter().enumerate() {
                for (c, &x) in frame.iter().enumerate() {
                    assert_eq!(x, want(flow, i, c), "{what}: tick {n} flow {flow}");
                }
            }
        }
        q.pop_ms(|i, frame| {
            for (c, &x) in frame.iter().enumerate() {
                assert_eq!(x, want(c / 8, i, c % 8), "{what}: tick {n} channel {c}");
            }
        });
    }

    #[test]
    fn one_lost_packet_is_rebuilt_exactly_on_every_flow_in_any_order() {
        let orders = [[2, 3, 4, 0, 1, 5], [5, 1, 0, 4, 3, 2], [0, 5, 2, 1, 4, 3]];
        for (seq, ts) in [(0, 0), (0xfffe, 0u32.wrapping_sub(3 * MS as u32))] {
            for order in orders {
                for lost in 0..REPAIR_FLOW {
                    let what = format!("{order:?} without {lost} from {seq}");
                    let mut q = repair_timeline();
                    for n in 0..8 {
                        for flow in order {
                            if !(flow == lost && n % 3 != 0) {
                                inject(&mut q, flow, &noise_packet(flow, n, seq, ts));
                            }
                        }
                    }
                    for n in 0..8 {
                        pop_exact(&mut q, n, &what);
                    }
                    assert_eq!(q.repaired, 5, "{what}");
                    assert_eq!((q.missing, q.late, q.invalid, q.restarts), (0, 0, 0, 0));
                    assert_eq!(q.bus_counters(), Some((8, 0)), "{what}");
                    assert_eq!(q.stereo_counters(), Some((16, 0)), "{what}");
                }
            }
        }
    }

    #[test]
    fn an_original_after_its_repair_is_a_duplicate_not_a_late_packet() {
        for lost in 0..REPAIR_FLOW {
            for played in [false, true] {
                let mut q = repair_timeline();
                // A scheduler pause between injections must not consume
                // the two milliseconds separating reordering from loss.
                let start = Instant::now();
                for n in 0..3 {
                    for flow in (0..FLOWS).filter(|&f| f != lost || n != 1) {
                        inject_at(
                            &mut q,
                            flow,
                            &noise_packet(flow, n, 7, 99),
                            start + Duration::from_millis(n.into()),
                        );
                    }
                }
                if played {
                    for n in 0..3 {
                        pop_exact(&mut q, n, "played");
                    }
                }
                // Overtaken by the repair packet, or really late, and a copy.
                let now = start + Duration::from_millis(if played { 6 } else { 2 });
                for _ in 0..2 {
                    inject_at(&mut q, lost, &noise_packet(lost, 1, 7, 99), now);
                    inject_at(
                        &mut q,
                        REPAIR_FLOW,
                        &noise_packet(REPAIR_FLOW, 1, 7, 99),
                        now,
                    );
                }
                let repaired = u64::from(played);
                assert_eq!(
                    (q.repaired, q.late, q.duplicates),
                    (repaired, 0, 2),
                    "{lost} {played}"
                );
                if !played {
                    for n in 0..3 {
                        pop_exact(&mut q, n, "queued");
                    }
                }
                // The stream goes on from there on every port.
                for flow in 0..FLOWS {
                    inject_at(
                        &mut q,
                        flow,
                        &noise_packet(flow, 3, 7, 99),
                        now + Duration::from_millis(1),
                    );
                }
                pop_exact(&mut q, 3, "next");
                assert_eq!(
                    (q.repaired, q.late, q.restarts),
                    (repaired, 0, 0),
                    "{lost} {played}"
                );
            }
        }
    }

    // Packet `flow` of tick `n` in session `s`, each with its own samples.
    fn session_packet(s: u32, flow: usize, n: u32) -> Vec<u8> {
        let mut p = noise_packet(flow, n + s * 100_000, 0, 0);
        p[1] = (p[1] & 0x7f) | if n == 0 { 128 } else { 0 };
        p[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        p[4..8].copy_from_slice(&(n * MS as u32).to_be_bytes());
        p[11] ^= s as u8 + 1;
        p
    }

    // A rebuilt packet's original can turn up in the next session. It must
    // not take its port back to the old one.
    #[test]
    fn a_rebuilt_packet_from_the_last_session_does_not_cost_the_port() {
        for lost in 0..2 {
            for case in ["before the start packet", "start packet lost", "after it"] {
                let mut q = repair_timeline();
                let begin = Instant::now();
                let put = |q: &mut Timeline, s: u32, f: usize, n: u32, us: u64| {
                    let at = begin + Duration::from_micros(us);
                    inject_at(q, f, &session_packet(s, f, n), at);
                };
                for n in 0..20 {
                    for f in [2, 3, 4, 0, 1, 5] {
                        if f != lost || n != 19 {
                            put(&mut q, 0, f, n, u64::from(n) * 1000);
                        }
                    }
                }
                while q.depth() >= MS {
                    q.take_stereo();
                    q.take_buses();
                    q.pop_ms(|_, _| ());
                }
                assert_eq!(q.repaired, 1);
                for f in [2, 3, 4, 1 - lost] {
                    put(&mut q, 1, f, 0, 22_000);
                }
                if case == "after it" {
                    put(&mut q, 1, lost, 0, 22_050);
                }
                put(&mut q, 0, lost, 19, 22_100);
                if case == "before the start packet" {
                    put(&mut q, 1, lost, 0, 22_200);
                }
                put(&mut q, 1, 5, 0, 22_300);
                let mut silent = 0;
                for n in 1..1000 {
                    for f in [2, 3, 4, 0, 1, 5] {
                        put(
                            &mut q,
                            1,
                            f,
                            n,
                            22_000 + u64::from(n) * 1000 + f as u64 * 10,
                        );
                    }
                    while q.depth() >= 8 * MS || q.complete(MS) && !q.wait_for_aux() {
                        silent += q.take_stereo().iter().filter(|f| f.is_none()).count();
                        silent += usize::from(q.take_buses().is_none());
                        silent += usize::from(!q.complete(MS));
                        q.pop_ms(|_, _| ());
                    }
                }
                let what = format!("port {lost}, {case}");
                assert_eq!((silent, q.restarts, q.missing), (0, 1, 0), "{what}");
                assert!(q.repaired <= 2, "{what}: {} repaired", q.repaired);
            }
        }
    }

    fn repair_receiver(capture: bool) -> Receiver {
        Receiver {
            vban: None,
            sockets: (0..FLOWS)
                .map(|_| {
                    let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                    s.set_nonblocking(true).unwrap();
                    s
                })
                .collect(),
            source: Some(Ipv4Addr::LOCALHOST),
            capture,
            next: 0,
            buf: vec![0; 65536],
        }
    }

    #[test]
    fn complete_ticks_do_not_leave_the_repair_port_a_burst_behind() {
        for capture in [true, false] {
            let mut rx = repair_receiver(capture);
            let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mut q = repair_timeline();
            // A stalled reader wakes to a dozen ticks. If it leaves the
            // first six repair packets queued after their ticks played, the
            // seventh repair cannot reach the gap within the drain limit.
            for n in 0..13 {
                for f in [2, 3, 4, 0, 1, REPAIR_FLOW] {
                    if n != 6 || f != 0 {
                        tx.send_to(
                            &noise_packet(f, n, 0, 0),
                            rx.sockets[f].local_addr().unwrap(),
                        )
                        .unwrap();
                    }
                }
            }
            for n in 0..13 {
                if q.depth() < MS || !q.complete(MS) || q.wait_for_aux() {
                    rx.receive(&mut q).unwrap();
                }
                pop_exact(&mut q, n, "backlog");
            }
            assert_eq!(q.repaired, 1);
        }
    }

    #[test]
    fn capture_keeps_up_with_rotating_losses_in_a_burst() {
        let mut rx = repair_receiver(true);
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut q = repair_timeline();
        let mut n = 0;
        for end in [20, 40, 60, 80, 100] {
            for tick in n..end {
                for f in [2, 3, 4, 0, 1, REPAIR_FLOW] {
                    if tick % 7 != 6 || f != (tick / 7 % 6) as usize {
                        tx.send_to(
                            &noise_packet(f, tick, 0, 0),
                            rx.sockets[f].local_addr().unwrap(),
                        )
                        .unwrap();
                    }
                }
            }
            while n < end {
                rx.receive(&mut q).unwrap();
                while q.depth() > 4 * MS || q.complete(MS) && !q.wait_for_aux() {
                    pop_exact(&mut q, n, "rotating losses");
                    n += 1;
                }
                assert!(
                    n == end || rx.readable(20_000_000).unwrap() != 0,
                    "stalled at {n}"
                );
            }
        }
        assert_eq!(q.late, 0);
    }

    #[test]
    fn a_backlog_on_the_audio_ports_cannot_starve_a_queued_repair() {
        let mut rx = repair_receiver(false);
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut q = repair_timeline();
        for f in [2, 4, 0, 1] {
            inject(&mut q, f, &noise_packet(f, 0, 0, 0));
        }
        // The front tick lacks flow 3. Its repair and more audio than the
        // 32-packet drain limit are already queued on separate sockets.
        let send = |f: usize, n| {
            tx.send_to(
                &noise_packet(f, n, 0, 0),
                rx.sockets[f].local_addr().unwrap(),
            )
            .unwrap();
        };
        send(REPAIR_FLOW, 0);
        for n in 1..=7 {
            for f in 0..REPAIR_FLOW {
                send(f, n);
            }
        }
        rx.receive(&mut q).unwrap();
        assert_eq!(q.repaired, 1);
        pop_exact(&mut q, 0, "queued repair");
    }

    #[test]
    fn recovery_waits_for_a_late_side_that_can_unlock_a_track_repair() {
        let mut q = repair_timeline();
        for flow in [2, 4, 1, REPAIR_FLOW] {
            inject(&mut q, flow, &noise_packet(flow, 0, 0, 0));
        }
        // The lower track packet was lost. A late side packet is enough to
        // reconstruct it, even if nothing else arrives during the last wait.
        assert_ne!(q.awaited() & (1 << 3), 0);
        inject(&mut q, 3, &noise_packet(3, 0, 0, 0));
        pop_exact(&mut q, 0, "late side");
        assert_eq!(q.repaired, 1);
    }

    #[test]
    fn a_side_packet_must_use_the_track_layout_even_when_it_arrives_first() {
        for flow in 2..REPAIR_FLOW {
            let mut q = repair_timeline();
            let mut other_rate = noise_packet(flow, 0, 0, 0);
            other_rate[1] = PT_STEREO;
            other_rate[12..].fill(0);
            inject(&mut q, flow, &other_rate);
            for f in [2, 3, 4, 0, 1].into_iter().filter(|&f| f != flow) {
                inject(&mut q, f, &noise_packet(f, 0, 0, 0));
            }
            assert!(q.wait_for_aux(), "flow {flow}");
            inject(&mut q, flow, &noise_packet(flow, 0, 0, 0));
            inject(&mut q, flow, &other_rate); // cannot displace the correct packet either
            pop_exact(&mut q, 0, "correct rate");
        }
    }

    #[test]
    fn a_repair_packet_never_invents_audio() {
        let send = |q: &mut Timeline, lost: &[usize], bad: &dyn Fn(&mut Vec<u8>)| {
            for n in 0..2 {
                for flow in (0..FLOWS).filter(|f| n != 1 || !lost.contains(f)) {
                    let mut packet = noise_packet(flow, n, 0, 0);
                    if flow == REPAIR_FLOW && n == 1 {
                        bad(&mut packet);
                    }
                    inject(q, flow, &packet);
                }
            }
            pop_exact(q, 0, "before");
        };
        // Two losses in one tick are more than one packet can repair.
        for lost in [[0, 1], [0, 3], [1, 2], [3, 4]] {
            let mut q = repair_timeline();
            send(&mut q, &lost, &|_| ());
            assert_eq!(q.repaired, 0, "{lost:?}");
        }
        // Without the repair packet nothing changes.
        let mut q = repair_timeline();
        send(&mut q, &[3, REPAIR_FLOW], &|_| ());
        assert_eq!((q.repaired, q.awaited()), (0, 1 << 3 | 1 << REPAIR_FLOW));
        // Nor with one from another session, tick or format, or one that
        // does not cover the lost flow.
        type Change = fn(&mut Vec<u8>);
        let changes: [Change; 9] = [
            |p| p[8] ^= 1,
            |p| p[3] ^= 1,
            |p| p[7] ^= 48,
            |p| p[1] = PT_NATIVE,
            |p| p.truncate(REPAIR_SIZE - 3),
            |p| p[12] = 0x17,
            |p| p[12] = 0xff,
            |p| p[12] = 0x08, // not a native flow set
            |p| p[13] = 1,    // reserved
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut q = repair_timeline();
            send(&mut q, &[3], change);
            assert_eq!(q.repaired, 0, "change {i}");
        }
        // A tick that has played stays as it was.
        let mut q = repair_timeline();
        send(&mut q, &[3, REPAIR_FLOW], &|_| ());
        assert_eq!(q.take_stereo()[0], None);
        q.take_buses();
        q.pop_ms(|_, _| ());
        inject(&mut q, REPAIR_FLOW, &noise_packet(REPAIR_FLOW, 1, 0, 0));
        assert_eq!((q.repaired, q.depth()), (0, 0));
        // A sender without buses covers four flows.
        let mut q = repair_timeline();
        for flow in [3, 0, 1] {
            inject(&mut q, flow, &noise_packet(flow, 0, 0, 0));
        }
        let mut packet = noise_packet(REPAIR_FLOW, 0, 0, 0);
        packet[12] = 0x1b;
        for (x, b) in packet[REPAIR_HEADER..].iter_mut().zip(noise(2, 0)) {
            *x ^= b;
        }
        inject(&mut q, REPAIR_FLOW, &packet);
        assert_eq!(q.repaired, 1);
        let frames = q.take_stereo()[1].unwrap();
        assert_eq!(frames[5][6], l24(&noise(4, 0)[3 * (5 * 8 + 6)..]));
    }
    fn send(q: &mut Timeline, flow: usize, ssrc: u32, seq: u16, ts: u32, level: u8) {
        send_at(q, flow, ssrc, seq, ts, level, Instant::now());
    }

    fn send_at(
        q: &mut Timeline,
        flow: usize,
        ssrc: u32,
        seq: u16,
        ts: u32,
        level: u8,
        arrival: Instant,
    ) {
        let mut bytes = [0; 12 + MS * 8 * 3];
        bytes[0] = 0x80;
        bytes[1] = if seq == 0 { 0xe0 } else { 96 };
        bytes[2..4].copy_from_slice(&seq.to_be_bytes());
        bytes[4..8].copy_from_slice(&ts.to_be_bytes());
        bytes[8..12].copy_from_slice(&ssrc.to_be_bytes());
        for s in bytes[12..].chunks_exact_mut(3) {
            s[0] = level;
        }
        q.insert(Datagram {
            flow,
            bytes: &bytes,
            arrival,
        });
    }

    #[test]
    fn bus_must_match_track_source_sequence_and_time_even_when_lower_port_is_missing() {
        use clap::Parser;
        let args = Args::parse_from(["driftnet-rx", "--null", "--split", "--buses"]);
        for track_port in 0..2 {
            let mut q = Timeline::from_args(&args);
            let mut b = [0; 12 + MS * BUS_CH * 3];
            b[0] = 0x80;
            b[1] = 96;
            b[2..4].copy_from_slice(&123u16.to_be_bytes());
            b[4..8].copy_from_slice(&456u32.to_be_bytes());
            b[8..12].copy_from_slice(&0x40000001u32.to_be_bytes());
            b[12] = 64;
            inject(&mut q, 2, &b[..b.len() - 1]);
            assert_eq!(q.invalid, 1);
            for byte in [3, 7, 8] {
                let mut wrong = b;
                wrong[byte] ^= 1;
                inject(&mut q, 2, &wrong);
            }
            assert_eq!(q.depth(), 0);
            send(
                &mut q,
                track_port,
                [1, 0x80000001][track_port],
                123,
                456,
                12,
            );
            assert!(q.aux_missing(BUS));
            // An unrelated marker on the bus port cannot reset the pair.
            b[1] |= 128;
            inject(&mut q, 2, &b);
            inject(&mut q, 2, &b);
            assert_eq!(q.restarts, 0);
            assert_eq!(q.depth(), MS);
            assert_eq!(q.take_buses().unwrap()[0][0], 0.5);
            assert_eq!(q.bus_counters(), Some((1, 0)));
        }
    }

    #[test]
    fn dropped_start_markers_recover_on_two_aligned_new_pairs() {
        for first in [0, 1] {
            let start = Instant::now();
            let mut q = Timeline::new(true);
            let second = 1 - first;
            for flow in [first, second] {
                send_at(&mut q, flow, 11 + flow as u32, 0, 240, 16, start);
            }
            q.pop_ms(|_, frame| assert_eq!(*frame, [0.125; CH]));
            let restart_ts = u32::MAX - 47;
            for (tick, stamp) in [(8, restart_ts), (9, 0)] {
                for flow in [first, second] {
                    send_at(
                        &mut q,
                        flow,
                        21 + flow as u32,
                        tick as u16,
                        stamp,
                        32 + 16 * flow as u8,
                        start + Duration::from_millis(tick),
                    );
                }
                assert_eq!(q.restarts, u64::from(tick == 9));
            }
            // An old in-flight packet from either port must not overwrite
            // a sample or trigger a second reset after the new pair.
            for flow in [second, first] {
                send_at(
                    &mut q,
                    flow,
                    11 + flow as u32,
                    1,
                    0,
                    8,
                    start + Duration::from_millis(10),
                );
            }
            assert!(q.complete(MS));
            q.pop_ms(|_, frame| {
                assert_eq!(frame[..8], [0.25; 8]);
                assert_eq!(frame[8..], [0.375; 8]);
            });
            assert_eq!((q.restarts, q.missing), (1, 0));
        }
    }

    #[test]
    fn unmarked_source_change_cannot_interrupt_a_live_partner() {
        let start = Instant::now();
        let mut q = Timeline::new(true);
        for flow in 0..2 {
            send_at(&mut q, flow, 11 + flow as u32, 0, 0, 16, start);
        }
        q.pop_ms(|_, _| {});
        for tick in 1..=160u32 {
            let timestamp = tick * MS as u32;
            let arrival = start + Duration::from_millis(tick.into());
            send_at(&mut q, 0, 11, tick as u16, timestamp, 16, arrival);
            send_at(&mut q, 1, 22, tick as u16, timestamp, 96, arrival);
            q.pop_ms(|_, frame| {
                assert_eq!(frame[..8], [0.125; 8]);
                assert_eq!(frame[8..], [0.0; 8]);
            });
        }
        assert_eq!(q.restarts, 0);
        assert_eq!(q.packets, [161, 1]);
    }

    #[test]
    fn live_join_only_trims_an_unmarked_leading_high_half() {
        for seq in [0, 70] {
            let mut q = Timeline::new(true);
            send(&mut q, 1, 2, seq, 0, 8);
            send(&mut q, 0, 1, seq + 1, 48, 2);
            assert!(!q.align_live_start());
            send(&mut q, 1, 2, seq + 1, 48, 8);
            assert_eq!(q.align_live_start(), seq != 0);
            assert_eq!(q.leading_partial, seq != 0);
            if seq == 0 {
                assert_eq!(q.pop()[0], 0.0);
                assert_eq!(q.missing, 1);
                continue;
            }
            assert_eq!(q.depth(), MS);
            assert_eq!(q.pop()[0], 2.0 / 128.0);
            for _ in 1..MS {
                q.pop();
            }
            send(&mut q, 1, 2, seq + 2, 96, 8);
            send(&mut q, 0, 1, seq + 3, 144, 2);
            send(&mut q, 1, 2, seq + 3, 144, 8);
            assert!(!q.align_live_start());
            assert_eq!(q.pop()[0], 0.0);
            assert_eq!(q.missing, 1);
        }
    }

    #[test]
    fn drain_backlogged_second_port_before_concealing_a_burst() {
        // Model an already queued burst. Sending on localhost does not
        // guarantee the kernel has delivered all ten before the first poll.
        let mut q = Timeline::new(true);
        for n in 0..10 {
            test_packet(&mut q, 0, n);
        }
        test_packet(&mut q, 1, 0);
        let mut available = 1..10;
        drain_available(&mut q, false, |q| {
            if let Some(n) = available.next() {
                test_packet(q, 1, n);
                Ok(true)
            } else {
                Ok(false)
            }
        })
        .unwrap();
        assert!(q.complete(10 * MS));
        assert_eq!(q.packets, [10, 10]);
    }

    #[test]
    fn capture_writes_a_complete_pair_before_reading_past_it_in_a_burst() {
        let mut q = Timeline::new(true);
        test_packet(&mut q, 0, 0);
        test_packet(&mut q, 1, 0);
        test_packet(&mut q, 0, 1);
        assert_eq!(q.depth(), 2 * MS);
        drain_available(&mut q, true, |_| {
            panic!("read before the writer could consume the pair")
        })
        .unwrap();
        q.pop_ms(|_, _| {});
        drain_available(&mut q, true, |q| {
            test_packet(q, 1, 1);
            Ok(true)
        })
        .unwrap();
        assert!(q.complete(MS));
        assert_eq!(q.packets, [2, 2]);
    }

    #[test]
    fn a_busy_port_has_a_bounded_drain() {
        let mut q = Timeline::new(true);
        test_packet(&mut q, 0, 0);
        drain_available(&mut q, false, |q| {
            test_packet(q, 0, q.packets[0] as u32);
            Ok(true)
        })
        .unwrap();
        assert_eq!(q.packets, [32, 0]);
    }

    #[test]
    fn foreign_audio_is_drained_without_priming_or_resetting_either_flow() {
        let mut rx = Receiver {
            vban: None,
            sockets: (0..2)
                .map(|_| {
                    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                    socket.set_nonblocking(true).unwrap();
                    socket
                })
                .collect(),
            source: Some(Ipv4Addr::new(192, 0, 2, 1)),
            capture: false,
            next: 0,
            buf: vec![0; 65536],
        };
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut q = Timeline::new(true);
        let mut packet = [0u8; 12 + MS * 8 * 3];
        packet[0] = 128;
        packet[1] = 96;
        for flow in 0..2 {
            let socket = &rx.sockets[flow];
            tx.send_to(&packet, socket.local_addr().unwrap()).unwrap();
            let mut event = [PollFd::new(socket, PollFlags::IN)];
            assert_eq!(
                poll(
                    &mut event,
                    Some(&Timespec {
                        tv_sec: 1,
                        tv_nsec: 0
                    })
                )
                .unwrap(),
                1
            );
            // A rejected datagram must still tell the bounded drain to
            // continue. Poll readiness instead of assuming UDP was queued.
            assert!(rx.read_port(flow, &mut q).unwrap());
        }
        assert_eq!(q.packets, [0, 0]);
        assert_eq!(q.depth(), 0);
    }

    #[test]
    fn delayed_packets_are_recovered_from_either_udp_socket() {
        let sockets: Vec<_> = (0..2)
            .map(|_| {
                let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                s.set_nonblocking(true).unwrap();
                s
            })
            .collect();
        let mut rx = Receiver {
            vban: None,
            sockets,
            source: Some(Ipv4Addr::LOCALHOST),
            capture: false,
            next: 0,
            buf: vec![0; 65536],
        };
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut q = Timeline::new(true);
        let mut packet = [0u8; 12 + MS * 8 * 3];
        packet[0] = 128;
        packet[1] = 96;
        packet[12] = 16;
        tx.send_to(&packet, rx.sockets[0].local_addr().unwrap())
            .unwrap();
        rx.receive(&mut q).unwrap();
        assert_eq!(q.missing_half(), Some(1));
        packet[12] = 32;
        tx.send_to(&packet, rx.sockets[1].local_addr().unwrap())
            .unwrap();
        rx.recover(&mut q, 10_000).unwrap();
        assert!(q.complete(MS));
        let x = q.pop();
        assert_eq!((x[0], x[8]), (0.125, 0.25));
        assert_eq!(q.missing, 0);

        for _ in 1..MS {
            q.pop();
        }
        // The next pair is entirely missing while a newer one sits in the queue.
        send(&mut q, 0, 0, 2, 2 * MS as u32, 48);
        send(&mut q, 1, 0, 2, 2 * MS as u32, 64);
        assert_eq!(q.depth(), 2 * MS);
        assert_eq!(q.missing_half(), None);
        assert!(!q.complete(MS));
        packet[2..4].copy_from_slice(&1u16.to_be_bytes());
        packet[4..8].copy_from_slice(&(MS as u32).to_be_bytes());
        // Use the current sources for this gap. Each socket must deliver
        // its own half before recovery can finish.
        for (flow, level) in [16, 32].into_iter().enumerate() {
            packet[12] = level;
            tx.send_to(&packet, rx.sockets[flow].local_addr().unwrap())
                .unwrap();
        }
        rx.recover(&mut q, 10_000).unwrap();
        assert!(q.complete(MS));
        let x = q.pop();
        assert_eq!((x[0], x[8]), (0.125, 0.25));
        assert_eq!(q.missing, 0);
    }

    #[test]
    fn swapped_flows_duplicates_and_wrap() {
        let mut q = Timeline::new(true);
        let ts = u32::MAX - 47;
        send(&mut q, 1, 2, 65535, ts, 0x80);
        send(&mut q, 1, 2, 65535, ts, 0x40);
        send(&mut q, 1, 2, 0, 0, 0x20);
        send(&mut q, 0, 1, 0, 0, 0x40);
        send(&mut q, 0, 1, 65535, ts, 0x10);
        assert!(q.complete(96));
        for _ in 0..48 {
            let x = q.pop();
            assert_eq!(x[..8], [0.125; 8]);
            assert_eq!(x[8..], [-1.0; 8]);
        }
        assert_eq!(q.pop()[15], 0.25);
        assert_eq!((q.duplicates, q.late, q.missing, q.restarts), (1, 0, 0, 0));
    }

    #[test]
    fn conceal_only_the_missing_half_and_drop_late_data() {
        let mut q = Timeline::new(true);
        send(&mut q, 1, 2, 1, 48, 0x40);
        for _ in 0..MS {
            let x = q.pop();
            assert_eq!(x[..8], [0.0; 8]);
            assert_eq!(x[8..], [0.5; 8]);
        }
        send(&mut q, 0, 1, 1, 48, 0x40);
        assert_eq!((q.depth(), q.late, q.missing), (0, 1, 48));
    }

    #[test]
    fn legacy_packet_overlap_keeps_original_samples_and_decodes_the_new_tail() {
        let mut q = Timeline::new(false);
        let mut packet = [0; 12 + 6 * CH * 3];
        packet[0] = 128;
        packet[1] = 96;
        for (timestamp, level) in [(100u32, 16), (102, 32)] {
            packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
            for sample in packet[12..].chunks_exact_mut(3) {
                sample[0] = level;
            }
            inject(&mut q, 0, &packet);
            if timestamp == 100 {
                for _ in 0..4 {
                    assert_eq!(q.pop(), [0.125; CH]);
                }
            }
        }
        assert_eq!(q.depth(), 4);
        assert_eq!(q.pop(), [0.125; CH]);
        assert_eq!(q.pop(), [0.125; CH]);
        assert_eq!(q.pop(), [0.25; CH]);
        assert_eq!(q.pop(), [0.25; CH]);
        assert_eq!((q.late, q.missing, q.duplicates), (1, 0, 0));
    }

    #[test]
    fn only_a_recent_valid_packet_reopens_its_own_port_across_wrap() {
        let mut q = Timeline::new(true);
        let before = u32::MAX - 47;
        send(&mut q, 0, 1, 0, before, 16);
        for _ in 0..MS {
            q.pop();
        }
        send(&mut q, 1, 2, 1, before - 1, 32);
        assert!(!q.take_late_return(1, 5 * MS));
        send(&mut q, 1, 2, 1, before - 240, 32);
        assert!(!q.take_late_return(1, 5 * MS));
        send(&mut q, 1, 2, 1, before, 32);
        assert!(!q.take_late_return(0, 5 * MS));
        assert!(q.take_late_return(1, 5 * MS));
        assert!(!q.take_late_return(1, 5 * MS));
        assert_eq!(q.depth(), 0);
        assert_eq!((q.invalid, q.late), (1, 2));
    }

    #[test]
    fn a_delayed_half_from_the_previous_session_cannot_enter_the_new_take() {
        for first in 0..2 {
            let mut q = Timeline::new(true);
            send(&mut q, 0, 1, 0, 0, 0x10);
            send(&mut q, 1, 2, 0, 0, 0x20);
            for _ in 0..MS {
                q.pop();
            }
            let second = 1 - first;
            send(&mut q, first, 3 + first as u32, 0, 48, 0x40);
            send(&mut q, second, 1 + second as u32, 1, 48, 0x10);
            assert!(!q.complete(MS));
            send(&mut q, second, 3 + second as u32, 0, 48, 0x40);
            // A delayed duplicate of the old marker must not reset us again.
            send(&mut q, first, 1 + first as u32, 0, 0, 0x10);
            assert!(q.complete(MS));
            assert_eq!((q.restarts, q.invalid), (1, 2));
            assert_eq!(q.pop(), [0.5; CH]);
        }
    }

    #[test]
    fn reject_split_packets_that_would_shift_one_group_by_a_sample() {
        let mut q = Timeline::new(true);
        send(&mut q, 0, 1, 0, 10, 0x40);
        send(&mut q, 1, 2, 0, 11, 0x10);
        send(&mut q, 1, 2, 0, 10, 0x40);
        assert_eq!(q.invalid, 1);
        assert_eq!(q.depth(), MS);
        for _ in 0..MS {
            assert_eq!(q.pop(), [0.5; CH]);
        }
    }

    #[test]
    fn reject_invalid_packets_bound_discontinuities_and_restart_cleanly() {
        let mut q = Timeline::new(true);
        for size in [0, 12, 13, 1163, 1165, 9000] {
            let mut bytes = vec![0; size];
            if size >= 12 {
                bytes[0] = 128;
                bytes[1] = 96;
            }
            q.insert(Datagram {
                flow: 0,
                bytes: &bytes,
                arrival: Instant::now(),
            });
        }
        assert_eq!(q.invalid, 6);
        send(&mut q, 0, 1, 0, 0, 0x40);
        send(&mut q, 0, 1, 1, 1_000_000_000, 0x20);
        assert_eq!(q.depth(), MS);
        send(&mut q, 0, 3, 0, 1, 0x10);
        assert_eq!(q.restarts, 2);
        assert_eq!(q.pop()[2], 0.125);
    }

    // Asleep for more than half of the RTP clock's range, the stream seems to
    // go back in time. It must play again, not count as late forever.
    #[test]
    fn a_stream_returns_after_half_the_timestamp_range() {
        for jump in [1 << 20, 1 << 30, 1 << 31, 3 << 30] {
            let mut q = Timeline::new(true);
            for f in 0..2 {
                send(&mut q, f, f as u32 + 1, 0, 0, 1);
            }
            q.pop_ms(|_, _| ());
            let ticks = jump / MS as u32;
            for n in 0..3 {
                for f in 0..2 {
                    let ts = (ticks + n) * MS as u32;
                    send(&mut q, f, f as u32 + 1, (ticks + n) as u16, ts, 1);
                }
            }
            assert!(q.complete(3 * MS), "{jump}");
            assert_eq!((q.restarts, q.late), (1, 0), "{jump}");
        }
    }

    #[test]
    fn stereo_layout_needs_a_stereo_receiver_and_never_mixes_within_a_session() {
        use clap::Parser;
        // A 16- or 22-channel receiver must not read L/R pairs as mono tracks.
        let mut q = Timeline::new(true);
        stereo_packet(&mut q, 0, 0);
        assert_eq!((q.invalid, q.depth()), (1, 0));

        let args = Args::parse_from(["driftnet-rx", "--null", "--split", "--buses", "--stereo"]);
        let mut q = Timeline::from_args(&args);
        stereo_packet(&mut q, 0, 0);
        assert!(q.stereo_layout());
        // The same session cannot switch to mono on either port.
        test_packet(&mut q, 1, 0);
        test_packet(&mut q, 0, 1);
        assert_eq!(q.invalid, 2);
        stereo_packet(&mut q, 1, 0);
        assert!(q.complete(MS));
        // A restart with a new source takes the new layout.
        send(&mut q, 0, 77, 0, 4800, 16);
        assert_eq!(q.restarts, 1);
        assert!(!q.stereo_layout());
    }
}
