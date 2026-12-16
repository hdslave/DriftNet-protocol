// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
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
    // Some macOS configurations cap socket buffers below 8 MiB.
    if sock.set_recv_buffer_size(1024 * 1024).is_err() {
        sock.set_recv_buffer_size(256 * 1024)?;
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
    sockets: Vec<UdpSocket>,
    source: Option<Ipv4Addr>,
    capture: bool,
    next: usize,
    buf: Vec<u8>,
}

impl Receiver {
    // Return whether the socket advanced, even when the datagram was
    // filtered out. A valid packet may already be queued behind it.
    fn read_port(&mut self, flow: usize, timeline: &mut Timeline) -> io::Result<bool> {
        match self.sockets[flow].recv_from(&mut self.buf) {
            Ok((len, addr)) => {
                self.next = (flow + 1) % self.sockets.len();
                if self.source.is_some_and(|ip| addr.ip() != ip) {
                    return Ok(true);
                }
                timeline.insert(Datagram {
                    flow,
                    arrival: Instant::now(),
                    bytes: &self.buf[..len],
                });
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

    // Wait only on the ports still needed for the front pair. Darwin poll
    // rounds timeouts to whole milliseconds, so use select for this deadline.
    #[cfg(unix)]
    pub fn recover(&mut self, timeline: &mut Timeline, us: u64) -> io::Result<()> {
        use rustix::event::{fd_set_insert, fd_set_num_elements, select, FdSetElement};
        use std::os::fd::AsRawFd;

        if self.sockets.len() < 2 {
            return Ok(());
        }
        let mut fds = [-1; 2 + AUX_FLOWS];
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
            let awaited = timeline.awaited();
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
        if self.sockets.len() < 2 {
            return Ok(());
        }
        let awaited = timeline.awaited();
        for flow in 0..self.sockets.len() {
            if awaited & (1 << flow) != 0 {
                self.read_port(flow, timeline)?;
            }
        }
        Ok(())
    }

    // A scheduling stall can leave a burst queued on both ports. Drain
    // already available halves before expiring a gap. Never wait for the
    // second port or let a busy socket starve playout or the stop deadline.
    pub fn receive(&mut self, timeline: &mut Timeline) -> io::Result<()> {
        let n = self.sockets.len();
        let mut fds: [PollFd; 2 + AUX_FLOWS] =
            std::array::from_fn(|i| PollFd::new(&self.sockets[i.min(n - 1)], PollFlags::IN));
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        match poll(&mut fds[..n], Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(()),
            Err(e) => return Err(e.into()),
            _ => (),
        }
        // During capture a late half may already be queued alongside a
        // new stream marker. Give that half a chance to complete its pair.
        let preferred = if self.capture {
            timeline.missing_half().unwrap_or(self.next)
        } else {
            self.next
        };
        let Some(first) = (0..n)
            .map(|i| (preferred + i) % n)
            .find(|&i| !fds[i].revents().is_empty())
        else {
            return Ok(());
        };
        if !self.read_port(first, timeline)? || n == 1 {
            return Ok(());
        }
        drain_available(timeline, self.capture, |q| {
            let preferred = self.next;
            for i in 0..n {
                if self.read_port((preferred + i) % n, q)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
}

// One packet has already been read. With one flow ahead a single
// complete pair does not mean the remaining halves are missing.
fn drain_available(
    timeline: &mut Timeline,
    capture: bool,
    mut read: impl FnMut(&mut Timeline) -> io::Result<bool>,
) -> io::Result<()> {
    for _ in 1..32 {
        // Give file capture a chance to write complete pairs before a
        // later packet in the same burst can reset the receive timeline.
        let ready = (capture || timeline.depth() == MS)
            && timeline.complete(MS)
            && !timeline.wait_for_aux();
        if ready || !read(timeline)? {
            break;
        }
    }
    Ok(())
}

pub fn listen(args: &Args) -> io::Result<Receiver> {
    interactive();
    let port = args.port.unwrap_or(if args.split { 5004 } else { 16160 });
    // Bus on port + 4, stereo tracks 9-16 on port + 6 and port + 8.
    let aux = if args.stereo {
        3
    } else {
        usize::from(args.buses)
    };
    if aux > 0 && usize::from(port) + 2 + 2 * aux > usize::from(u16::MAX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "first port too high for the stereo bus or track flows",
        ));
    }
    // The sender transmits the auxiliary flows first in every tick. Open
    // their ports first too, so a receiver that joins a running stream does
    // not start on a tick whose auxiliary packets it was too late to hear.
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
        sockets,
        source: args.source,
        capture: args.output.is_some(),
        next: 0,
        buf: vec![0; 65536],
    })
}

pub fn ready() -> io::Result<()> {
    if let Ok(path) = std::env::var("SPANTE_READY_FILE") {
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
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    frames: AuxFrames,
}

struct Aux {
    // Accepted (channels, payload type) forms: the bus flow has six channels
    // with mono tracks and eight, with the dry input, in the stereo layout.
    forms: [(usize, u8); 3],
    width: usize,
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
            width: forms[0].0,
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

    fn insert(&mut self, bytes: &[u8], width: usize) {
        self.width = width;
        let seq = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
        let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let ssrc = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
        let slot = &mut self.slots[usize::from(seq) % 128];
        if slot
            .as_ref()
            .is_some_and(|p| p.seq == seq && p.timestamp == timestamp && p.ssrc == ssrc)
        {
            return;
        }
        let mut frames = [[0.0; AUX_CH]; MS];
        for (frame, raw) in frames
            .iter_mut()
            .zip(bytes[12..].chunks_exact(3 * self.width))
        {
            for (out, s) in frame.iter_mut().zip(raw.chunks_exact(3)) {
                *out = l24(s);
            }
        }
        *slot = Some(AuxPacket {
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

pub struct Timeline {
    aux: [Option<Aux>; AUX_FLOWS],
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
        if args.stereo {
            for (aux, &tag) in timeline.aux.iter_mut().zip(&AUX_TAGS).skip(1) {
                let forms = [(STEREO_CH, PT_STEREO), (STEREO_CH, PT_NATIVE)];
                *aux = Some(Aux::new([forms[0], forms[1], forms[1]], tag));
            }
        }
        timeline
    }

    // Match all three RTP fields, including across sequence and timestamp wrap.
    // The upper stream can anchor auxiliary flows during a lower-port outage.
    fn aux_slot_at(&self, i: usize, ts: u32) -> Option<usize> {
        let aux = self.aux[i].as_ref()?;
        let source = if self.sources[0].last.is_some() { 0 } else { 1 };
        let (seq, stamp, _) = self.sources[source].last?;
        let ticks = (ts.wrapping_sub(stamp) as i32) / MS as i32;
        let expected = seq.wrapping_add(ticks as u16);
        let index = usize::from(expected) % aux.slots.len();
        let packet = aux.slots[index].as_ref()?;
        let tag = if source == 0 {
            aux.tag
        } else {
            aux.tag ^ 0x80000000
        };
        (packet.seq == expected
            && packet.timestamp == ts
            && packet.ssrc == self.sources[source].ssrc? ^ tag)
            .then_some(index)
    }

    fn aux_missing(&self, i: usize) -> bool {
        self.aux[i].is_some() && self.cursor.and_then(|ts| self.aux_slot_at(i, ts)).is_none()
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

    // Flow bits the front millisecond still needs: a missing track half,
    // or once the tracks are complete, any active auxiliary flow.
    pub fn awaited(&self) -> u8 {
        if self.complete(MS) {
            return self.aux_awaited();
        }
        match self.missing_half() {
            Some(flow) => 1 << flow,
            None if self.split => 3,
            None => 1,
        }
    }

    fn take_aux(&mut self, i: usize) -> Option<AuxFrames> {
        let slot = self.cursor.and_then(|ts| self.aux_slot_at(i, ts));
        let aux = self.aux[i].as_mut()?;
        if let Some(index) = slot {
            aux.received += 1;
            aux.consecutive_gaps = 0;
            return aux.slots[index].take().map(|p| p.frames);
        }
        aux.consecutive_gaps = aux.consecutive_gaps.saturating_add(1);
        aux.missing += MS as u64;
        None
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
        if f >= 2 {
            let i = f - 2;
            if let Some(width) = self.aux[i].as_ref().and_then(|a| a.accepts(b)) {
                let aux = self.aux[i].as_mut().unwrap();
                aux.insert(b, width);
                // A packet of this session that arrives behind the cursor is
                // late, like one of the first two flows. It also reopens the
                // reorder window, including when the flow always trails.
                let ts = u32::from_be_bytes(b[4..8].try_into().unwrap());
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
        let count = (b.len() - 12) / (3 * width);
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
        if changed && b[1] & 128 == 0 && !self.allow_unmarked_change(&d, ts, ssrc, seq) {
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
        let pt = b[1] & 0x7f;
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
            self.joined_mid_pair = self.split && f == 1 && b[1] & 128 == 0;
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
        let payload = &b[12 + overlap * width * 3..];
        let fresh = if self.split {
            self.decode::<8>(range, f, payload)
        } else {
            self.decode::<CH>(range, f, payload)
        };
        if !fresh {
            self.duplicates += 1;
        }
    }

    // Iterate the destination window directly. Each supported packet layout
    // has a fixed channel count, even when the legacy packet size varies.
    fn decode<const WIDTH: usize>(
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
                *out = l24(s);
            }
        }
        fresh
    }

    // Live playout has a fixed one-millisecond input block. Commit the
    // cursor and counters once for the entire block.
    pub fn pop_ms(&mut self, mut consume: impl FnMut(usize, &Frame)) {
        let flows = if self.split { 2 } else { 1 };
        let mut arrived = 0;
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

#[cfg(test)]
mod tests {
    use super::*;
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
        let args = Args::parse_from(["spante-rx", "--null", "--split", "--buses"]);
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

        let args = Args::parse_from(["spante-rx", "--null", "--split", "--buses", "--stereo"]);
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
