// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
// The network worker owns the timeline and the resampler. The device callback
// only reads a bounded SPSC ring and publishes counters. No locks or allocation.
use crate::net::{self, CH, FULL, MS, RATE, STEREO, STEREO_CH};
use crate::Args;
#[cfg(feature = "live")]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Taps of the converter's filter.
const SINC: usize = 64;

#[derive(Default)]
struct Stats {
    frames: AtomicUsize,
    under: AtomicUsize,
    // The fewest frames a callback left queued since the worker last looked.
    low: AtomicUsize,
    quantum: AtomicUsize,
    prime: AtomicUsize,
    generation: AtomicUsize,
    drained_generation: AtomicUsize,
    next_callback_us: AtomicU64,
    // f64 bits: when the device will have played all it took, in microseconds.
    played_until_us: AtomicU64,
    stream_error: AtomicBool,
}

impl Stats {
    // The callback updates this deadline even while outputting silence.
    // A stalled audio device must not hold a discovery lease indefinitely.
    fn callback_stalled(&self, now_us: u64) -> bool {
        now_us.saturating_sub(self.next_callback_us.load(Ordering::Relaxed)) > 2_000_000
    }
}

struct Output<const N: usize = CH> {
    start: Instant,
    rate: u32,
    ring: Consumer<(usize, [f32; N])>,
    stats: Arc<Stats>,
    generation: usize,
    callbacks: u32,
    played_until: f64,
    shifted: i32,
    playing: bool,
    track: Option<usize>,
    preview: bool,
    bus: Option<usize>,
}

// Equal-power gain for 16 uncorrelated tracks. Keep ordinary levels linear
// and smoothly bound coincident peaks, with no lookahead or gain state.
fn preview_mix(samples: &[f32]) -> f32 {
    preview_limit(samples.iter().sum::<f32>())
}

// The same law for one side of the stereo track layout (every other channel).
fn preview_side(samples: &[f32], side: usize) -> f32 {
    preview_limit(samples[side..2 * CH].iter().step_by(2).sum::<f32>())
}

fn preview_limit(sum: f32) -> f32 {
    let x = sum * 0.25;
    let excess = x.abs() - 0.75;
    if excess <= 0.0 {
        x
    } else {
        (0.75 + excess / (1.0 + 4.0 * excess)).copysign(x)
    }
}

impl<const N: usize> Output<N> {
    fn drain(&mut self, dst: &mut [f32], channels: usize) {
        self.drain_at(dst, channels, self.start.elapsed().as_micros() as u64);
    }

    // Predict when the device has played everything it took so far. Each
    // callback moves the time on by exactly one period. Its wake-up can be
    // late or come in a pair, so it only nudges the prediction.
    fn follow_device(&mut self, now_us: u64, frames: usize) {
        let period = frames as f64 * 1e6 / f64::from(self.rate);
        let end = now_us as f64 + period;
        let predicted = self.played_until + period;
        let ahead = end - predicted;
        // Uneven delivery misses in both directions. A device that skipped
        // a period stays off by the same amount, so start over from there.
        self.shifted = if ahead.abs() < 0.25 * period {
            0
        } else if ahead > 0.0 {
            self.shifted.max(0) + 1
        } else {
            self.shifted.min(0) - 1
        };
        if self.callbacks == 0 || self.shifted.abs() >= 8 || ahead.abs() > 4.0 * period + 100_000.0
        {
            self.callbacks = 1;
            self.shifted = 0;
            self.played_until = end;
        } else {
            self.callbacks = (self.callbacks + 1).min(64);
            self.played_until = predicted + ahead / f64::from(self.callbacks);
        }
        self.stats
            .played_until_us
            .store(self.played_until.to_bits(), Ordering::Relaxed);
    }

    fn drain_at(&mut self, dst: &mut [f32], channels: usize, now_us: u64) {
        let frames = dst.len() / channels;
        self.stats.next_callback_us.store(
            now_us + frames as u64 * 1_000_000 / u64::from(self.rate),
            Ordering::Relaxed,
        );
        self.stats.quantum.store(frames, Ordering::Relaxed);
        self.follow_device(now_us, frames);
        // Snapshot availability before the generation. The producer publishes
        // each complete conversion in a single commit, after its generation.
        // A concurrent reset must not consume a sample from a later stream.
        let available = self.current_frames(self.ring.slots());
        // Prime at a sample boundary, even on a large device period.
        // Right-align the first available audio and keep the requested
        // reserve. Never discard a leading transient to shorten startup.
        let primed = self.playing;
        let requested = if primed {
            frames
        } else {
            let prime = self.stats.prime.load(Ordering::Relaxed);
            let ready = available.saturating_sub(prime).min(frames);
            if ready == 0 {
                dst.fill(0.0);
                return;
            }
            self.playing = true;
            ready
        };
        let got = available.min(requested);
        let start = (frames - requested) * channels;
        // The callback is the sole consumer. There can only be more readable
        // samples than in the snapshot, never fewer.
        let Ok(chunk) = self.ring.read_chunk(got) else {
            dst.fill(0.0);
            self.stats.stream_error.store(true, Ordering::Relaxed);
            return;
        };
        let (a, b) = chunk.as_slices();
        // Full stereo and full multichannel callbacks overwrite every sample.
        // Still clear startup padding, underruns and unused device channels.
        let writes_all =
            channels == 2 || (channels == N && self.track.is_none() && self.bus.is_none());
        if !writes_all || got * channels != dst.len() {
            dst.fill(0.0);
        }
        let (left, right) = dst[start..].split_at_mut(a.len() * channels);
        for (src, dest) in [(a, left), (b, right)] {
            for (out, (_, samples)) in dest.chunks_exact_mut(channels).zip(src) {
                if let Some(c) = self.track {
                    if N == STEREO {
                        out[..2].copy_from_slice(&samples[2 * c..2 * c + 2]);
                    } else {
                        out[..2].fill(samples[c]);
                    }
                } else if let Some(start) = self.bus {
                    out[..2].copy_from_slice(&samples[start..start + 2]);
                } else if channels >= CH {
                    let count = channels.min(N);
                    out[..count].copy_from_slice(&samples[..count]);
                } else if N == STEREO && self.preview {
                    out[0] = preview_side(&samples[..], 0);
                    out[1] = preview_side(&samples[..], 1);
                } else if N == STEREO {
                    for (side, out) in out[..2].iter_mut().enumerate() {
                        *out = samples[side..2 * CH].iter().step_by(2).sum::<f32>() / CH as f32;
                    }
                } else if self.preview {
                    out[..2].fill(preview_mix(&samples[..CH]));
                } else {
                    out[..2].fill(samples[..CH].iter().sum::<f32>() / CH as f32);
                }
            }
        }
        chunk.commit_all();
        if got < requested {
            self.stats.under.fetch_add(1, Ordering::Release);
            self.playing = false;
        } else if primed {
            self.stats.low.fetch_min(available - got, Ordering::Relaxed);
        }
        self.stats.frames.fetch_add(got, Ordering::Relaxed);
    }

    fn current_frames(&mut self, available: usize) -> usize {
        let generation = self.stats.generation.load(Ordering::Acquire);
        if self.generation == generation {
            return available;
        }
        // Acquire the tail again *after* the reset. The last write of the
        // old stream may have landed between the initial snapshot and the
        // generation load. If another reset races this one, retry next
        // callback in silence. Never spin or consume a newer generation.
        self.playing = false;
        // The queue starts over, so read the device's timeline afresh too.
        self.callbacks = 0;
        let available = self.ring.slots();
        if self.stats.generation.load(Ordering::Acquire) != generation {
            return 0;
        }
        let Ok(chunk) = self.ring.read_chunk(available) else {
            self.stats.stream_error.store(true, Ordering::Relaxed);
            return 0;
        };
        let (a, b) = chunk.as_slices();
        let stale = a
            .iter()
            .chain(b)
            .take_while(|(g, _)| *g != generation)
            .count();
        chunk.commit(stale);
        self.generation = generation;
        self.stats
            .drained_generation
            .store(generation, Ordering::Release);
        available - stale
    }
}

// One snapshot per 50 ms. Only the reporter formats text or writes to
// the GUI pipe. If the GUI is slow, keep the peaks until the next free slot.
struct Snapshot<const N: usize> {
    repaired: u64,
    pauses: u64,
    buses: Option<(u64, u64)>,
    sides: Option<(u64, u64)>,
    counters: [u64; 11],
    reserve_ms: Option<usize>,
    peaks: [f32; N],
}

fn meters<const N: usize>() -> Producer<Snapshot<N>> {
    let (tx, mut rx) = RingBuffer::<Snapshot<N>>::new(2);
    std::thread::spawn(move || {
        use std::io::Write;
        let stdout = io::stdout();
        loop {
            if let Ok(m) = rx.pop() {
                let mut line = String::from(if m.sides.is_some() {
                    "M6"
                } else if m.buses.is_some() {
                    "M3"
                } else if m.reserve_ms.is_some() {
                    "M2"
                } else {
                    "M1"
                });
                use std::fmt::Write as _;
                for value in m.counters {
                    let _ = write!(&mut line, " {value}");
                }
                for x in m.peaks {
                    let _ = write!(&mut line, " {x:.6}");
                }
                if let Some((received, missing)) = m.buses {
                    let _ = write!(
                        &mut line,
                        " {} {received} {missing}",
                        m.reserve_ms.unwrap_or(0)
                    );
                    if let Some((received, missing)) = m.sides {
                        let _ = write!(
                            &mut line,
                            " {received} {missing} {} {}",
                            m.repaired, m.pauses
                        );
                    }
                } else if let Some(ms) = m.reserve_ms {
                    let _ = write!(&mut line, " {ms}");
                }
                if writeln!(stdout.lock(), "{line}").is_err() {
                    return;
                }
            } else if rx.is_abandoned() {
                return;
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    });
    tx
}

// Tells a source that stood still from a network that was late. After a delay
// on the way, the packets catch up with the clock. When the sampler itself
// stops making audio for a moment, everything after it stays behind by that
// much for good, and no reserve could have covered it: the audio never was.
#[derive(Default)]
struct SourceWatch {
    session: u64,
    last: Option<u32>,
    media: i64,
    // The least lag of each of the last two seconds' tenths, newest first.
    floors: [Option<i64>; 20],
    current: Option<i64>,
    heard: u32,
    since_us: u64,
    rounds: u64,
    pauses: u64,
}

impl SourceWatch {
    const SHIFT_US: i64 = 1500; // more than any clock drifts in two seconds

    // True when the source has just been found to have stood still.
    fn observe(&mut self, newest: Option<u32>, rate: u32, session: u64, now_us: u64) -> bool {
        if self.session != session || newest.is_none() {
            *self = Self {
                session,
                rounds: self.rounds,
                pauses: self.pauses,
                ..Self::default()
            };
        }
        let (Some(ts), before) = (newest, self.last) else {
            return false;
        };
        if before == Some(ts) {
            return false;
        }
        self.media += i64::from(ts.wrapping_sub(before.unwrap_or(ts)) as i32);
        self.last = Some(ts);
        let lag = now_us as i64 - self.media * 1_000_000 / i64::from(rate);
        if self.heard == 0 {
            self.since_us = now_us;
        }
        self.heard += 1;
        self.current = Some(self.current.map_or(lag, |c| c.min(lag)));
        if now_us < self.since_us + 100_000 || self.heard < 20 {
            return false;
        }
        let floor = self.current.take();
        let usual = self.floors.iter().flatten().min().copied();
        self.heard = 0;
        self.rounds += 1;
        let paused = floor
            .zip(usual)
            .is_some_and(|(now, usual)| now > usual + Self::SHIFT_US);
        if paused {
            self.pauses += 1;
            self.floors = [None; 20];
        }
        self.floors.rotate_right(1);
        self.floors[0] = floor;
        paused
    }
}

struct AdaptiveReserve {
    max_ms: usize,
    late: u64,
    under: usize,
    // An underrun not yet known to be an interruption: when it was seen, the
    // packets and restarts until then, and the watch's rounds and pauses.
    unexplained: Option<(u64, u64, u64, u64, u64)>,
    // The same for a callback that nearly ran dry.
    near: Option<(u64, u64, u64, u64, u64)>,
    lost: u64,
    // No near misses before this: a loss or a new device buffer explains them.
    quiet_us: u64,
    quantum: usize,
    changed_us: u64,
    next_increase_us: u64,
}

// Which channels the converter can leave out. Once its whole history of a
// channel is zero, zeros in give exactly zeros out. Most sessions have
// channels like that, and converting is nearly all of the receiver's work.
struct Silence<const N: usize> {
    // Output routing is fixed for this stream. Meters still see every input.
    routed: std::ops::Range<usize>,
    // Packets of zeros in a row, up to HISTORY.
    quiet: [u8; N],
    active: [bool; N],
    #[cfg(test)]
    off: bool,
}

impl<const N: usize> Silence<N> {
    // The converter keeps two filter lengths and one packet.
    const HISTORY: u8 = (2 * SINC + MS).div_ceil(MS) as u8;

    fn new(out: &Output<N>) -> Self {
        let width = if N == STEREO { 2 } else { 1 };
        let routed = if let Some(track) = out.track {
            track * width..(track + 1) * width
        } else if let Some(bus) = out.bus {
            bus..bus + 2
        } else if out.preview {
            0..CH * width
        } else {
            0..N
        };
        let mut active = [false; N];
        active[routed.clone()].fill(true);
        Self {
            routed,
            quiet: [0; N],
            active,
            #[cfg(test)]
            off: false,
        }
    }

    // After the converter's reset.
    fn restart(&mut self) {
        self.quiet = [0; N];
        self.active[self.routed.clone()].fill(true);
    }

    fn update(&mut self, input: &[[f32; MS]; N], output: &mut [Vec<f32>]) -> &[bool] {
        #[cfg(test)]
        if self.off {
            return &self.active;
        }
        for c in self.routed.clone() {
            if input[c].iter().any(|&x| x != 0.0) {
                self.quiet[c] = 0;
                self.active[c] = true;
            } else if self.quiet[c] < Self::HISTORY {
                self.quiet[c] += 1;
            } else if self.active[c] {
                self.active[c] = false;
                output[c].fill(0.0);
            }
        }
        &self.active
    }
}

struct Worker<const N: usize = CH> {
    start: Instant,
    ring: Producer<(usize, [f32; N])>,
    stats: Arc<Stats>,
    timeline: net::Timeline,
    // One converter per stream rate, built up front: a session can start at
    // either without allocating on the network worker.
    asrc: [SincFixedIn<f32>; 2],
    native: bool,
    input: [[f32; MS]; N],
    output: Vec<Vec<f32>>,
    silence: Silence<N>,
    prime: usize,
    adaptive: Option<AdaptiveReserve>,
    watch: SourceWatch,
    rate: u32,
    device_ms: usize,
    reserve_ms: usize,
    budget_ms: usize,
    budget: usize,
    missing_run: [u8; 2],
    observed_under: usize,
    over_target_ms: u8,
    base: f64,
    correction: f64,
    applied: f64,
    smoothed: [f64; 2],
    fraction: f64,
    overflow: u64,
    catchup_ms: u64,
    peak_correction: f64,
    generation: usize,
    peaks: [f32; N],
}

impl<const N: usize> Worker<N> {
    fn new(args: &Args, rate: u32) -> io::Result<(Self, Output<N>)> {
        let base = rate as f64 / RATE as f64;
        // 44.1 kHz input is flat to 19 kHz at the higher cutoff. The images
        // it lets through come from content above 19 kHz and land higher.
        let converter = |input: u32, f_cutoff: f32| {
            let params = SincInterpolationParameters {
                sinc_len: SINC,
                f_cutoff,
                oversampling_factor: 256,
                interpolation: SincInterpolationType::Linear,
                window: WindowFunction::BlackmanHarris2,
            };
            SincFixedIn::new(f64::from(rate) / f64::from(input), 1.01, params, MS, N)
                .map_err(io::Error::other)
        };
        let asrc = [converter(RATE, 0.94)?, converter(net::NATIVE_RATE, 0.98)?];
        // The native converter makes the most frames per packet.
        let output = asrc[1].output_buffer_allocate(true);
        // The ring and callback count device frames. The reorder window
        // always counts 48 kHz network frames, even on a 44.1 kHz device.
        let device_ms = (rate / 1000) as usize;
        let max_ms = args.max_latency_ms.unwrap_or(args.latency_ms);
        if max_ms < args.latency_ms {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--max-latency-ms must be at least --latency-ms",
            ));
        }
        let prime = (args.latency_ms * rate).div_ceil(1000) as usize;
        let max_prime = (max_ms * rate).div_ceil(1000) as usize;
        let adaptive = args.max_latency_ms.map(|max_ms| AdaptiveReserve {
            max_ms: max_ms as usize,
            late: 0,
            under: 0,
            unexplained: None,
            near: None,
            lost: 0,
            quiet_us: 0,
            quantum: 0,
            changed_us: 0,
            next_increase_us: 0,
        });
        // Fit the largest requested reserve and two of the largest device
        // periods: another program can set up to 4096 frames.
        let capacity = (max_prime * 3)
            .max(rate as usize / 20)
            .max(max_prime + 2 * 4096);
        let (tx, rx) = RingBuffer::new(capacity);
        let stats = Arc::new(Stats {
            prime: AtomicUsize::new(prime),
            low: AtomicUsize::new(usize::MAX),
            ..Stats::default()
        });
        let start = Instant::now();
        let out = Output {
            start,
            rate,
            ring: rx,
            stats: stats.clone(),
            generation: 0,
            callbacks: 0,
            played_until: 0.0,
            shifted: 0,
            playing: false,
            track: args.track.map(|n| n as usize - 1),
            preview: args.preview,
            bus: {
                let first = if N == STEREO { 2 * CH } else { CH };
                match args.bus.as_deref() {
                    Some("master") => Some(first),
                    Some("fx") => Some(first + 2),
                    Some("phones") => Some(first + 4),
                    Some("input") if N == STEREO => Some(first + 6),
                    _ => None,
                }
            },
        };
        Ok((
            Self {
                start,
                ring: tx,
                stats,
                timeline: net::Timeline::from_args(args),
                asrc,
                native: false,
                input: [[0.0; MS]; N],
                output,
                silence: Silence::new(&out),
                prime,
                adaptive,
                watch: SourceWatch::default(),
                rate,
                device_ms,
                reserve_ms: args.latency_ms as usize,
                budget_ms: args.latency_ms as usize,
                budget: args.latency_ms as usize * MS,
                missing_run: [0; 2],
                observed_under: 0,
                over_target_ms: 0,
                base,
                correction: 0.0,
                applied: 0.0,
                smoothed: [0.0; 2],
                fraction: 0.0,
                overflow: 0,
                catchup_ms: 0,
                peak_correction: 0.0,
                generation: 0,
                peaks: [0.0; N],
            },
            out,
        ))
    }

    fn reset(&mut self) {
        self.generation += 1;
        self.stats
            .generation
            .store(self.generation, Ordering::Release);
        self.observed_under = self.stats.under.load(Ordering::Acquire);
        self.reset_filter();
    }

    // How long to wait for a late packet, in whole packets that fit the
    // reserve. A wait longer than the queued audio would empty the device.
    fn window(&self, ms: usize) -> usize {
        (ms * self.timeline.rate() as usize / 1000 / MS).max(2) * MS
    }

    // Count in the session's own frames. Its rate is known from the first
    // packet, and changes only with a restart.
    fn follow_rate(&mut self) {
        let native = self.timeline.rate() == net::NATIVE_RATE;
        if native != self.native {
            self.native = native;
            self.base = f64::from(self.rate) / f64::from(self.timeline.rate());
            self.budget = self.window(self.budget_ms);
            self.reset_filter();
        }
    }

    fn reset_filter(&mut self) {
        for asrc in &mut self.asrc {
            asrc.reset();
        }
        self.silence.restart();
        self.missing_run = [0; 2];
        self.over_target_ms = 0;
        self.smoothed = [0.0; 2];
        self.fraction = 0.0;
        self.correction = 0.0;
        self.applied = 0.0;
    }

    #[cfg(test)]
    fn pump(&mut self) -> io::Result<()> {
        // Halfway through a device period, the average of its phases.
        let until = f64::from_bits(self.stats.played_until_us.load(Ordering::Relaxed));
        let quantum = self.stats.quantum.load(Ordering::Relaxed) as f64;
        let half = quantum * 5e5 / f64::from(self.rate);
        self.pump_with((until - half).max(0.0) as u64, |_, _| Ok(()))
    }

    fn adjust_reserve(&mut self, now_us: u64) {
        let paused = self.watch.observe(
            self.timeline.newest(),
            self.timeline.rate(),
            self.timeline.restarts,
            now_us,
        );
        let (rounds, pauses) = (self.watch.rounds, self.watch.pauses);
        let lost = self.timeline.losses;
        let quantum = self.stats.quantum.load(Ordering::Relaxed);
        let Some(adaptive) = &mut self.adaptive else {
            return;
        };
        if self.reserve_ms >= adaptive.max_ms {
            return;
        }
        let under = self.stats.under.load(Ordering::Acquire);
        let packets = self.timeline.packets.iter().sum::<u64>();
        let restarts = self.timeline.restarts;
        let low = self.stats.low.swap(usize::MAX, Ordering::Relaxed);
        if adaptive.lost != lost {
            adaptive.lost = lost;
            adaptive.quiet_us = adaptive.quiet_us.max(now_us + 50_000);
            adaptive.near = None;
        }
        // A larger device buffer empties the queue once. That says nothing
        // about the network.
        if adaptive.quantum != quantum {
            if adaptive.quantum != 0 {
                adaptive.changed_us = now_us + 1_000_000;
                adaptive.quiet_us = now_us + 5_000_000;
                adaptive.near = None;
            }
            adaptive.quantum = quantum;
        }
        if now_us < adaptive.changed_us {
            adaptive.under = under;
            adaptive.unexplained = None;
        }
        if paused {
            // The queue is shorter by the pause until it has filled up again.
            adaptive.quiet_us = adaptive.quiet_us.max(now_us + 5_000_000);
            adaptive.near = None;
        }
        if adaptive.under != under {
            adaptive.unexplained = Some((now_us, packets, restarts, rounds, pauses));
            adaptive.near = None;
        }
        // Less than 1 ms to spare is a near miss. Growing the queue is not
        // audible, running dry is, so act before that. A packet that never
        // comes also drains the queue, for as long as the wait for it, and a
        // longer reserve would not bring it back. Give a step time to settle.
        if low < self.device_ms
            && adaptive.near.is_none()
            && now_us >= adaptive.quiet_us
            && now_us >= adaptive.next_increase_us + 4_000_000
        {
            adaptive.near = Some((now_us, packets, restarts, rounds, pauses));
        }
        let near = match adaptive.near {
            Some((since, _, session, ..)) if session != restarts || now_us > since + 600_000 => {
                adaptive.near = None;
                false
            }
            // The stream went on, and its source had not stood still.
            Some((_, seen, _, round, _)) => packets >= seen + 40 && rounds >= round + 2,
            None => false,
        };
        // The queue also runs dry when the sender stops. Only an underrun
        // that the same stream plays on from is an interruption that a
        // longer reserve could have covered, unless the source stood still.
        // That shows in the second round after it: the first may have begun
        // before.
        let resumed = adaptive
            .unexplained
            .is_some_and(|(_, seen, session, round, before)| {
                session == restarts
                    && packets >= seen + 4
                    && rounds >= round + 2
                    && pauses == before
            });
        let ended = adaptive
            .unexplained
            .is_some_and(|(since, _, session, _, before)| {
                session != restarts || pauses != before || now_us > since + 600_000
            });
        if resumed || ended {
            adaptive.unexplained = None;
        }
        let interrupted = adaptive.late != self.timeline.late || (resumed && !ended);
        adaptive.late = self.timeline.late;
        adaptive.under = under;
        if !(interrupted || near) || now_us < adaptive.next_increase_us {
            return;
        }
        adaptive.near = None;
        // Settle before reacting to another fault. Keep the new target
        // for the session so audio never has to skip ahead to shrink it.
        // Running dry silences every channel, and often happens again: take a
        // bigger step than for a late packet.
        adaptive.next_increase_us = now_us + 1_000_000;
        let step = if resumed && !ended { 2 } else { 1 };
        self.reserve_ms = (self.reserve_ms + step).min(adaptive.max_ms);
        self.prime = (self.reserve_ms * self.rate as usize).div_ceil(1000);
        self.stats.prime.store(self.prime, Ordering::Relaxed);
    }

    fn pump_with(
        &mut self,
        now_us: u64,
        mut retry: impl FnMut(&mut net::Timeline, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        self.adjust_reserve(now_us);
        if self.timeline.depth() > 0 {
            self.follow_rate();
        }
        let mut retried = false;
        let mut drained = false;
        while self.timeline.depth() >= MS {
            if !self.timeline.complete(MS) || (N >= FULL && self.timeline.wait_for_aux()) {
                // Once three successive packets on one port really missed
                // their deadlines, stop waiting a full reserve for that
                // port on every tick. Keep one packet for the staggered
                // return. A returning port may lag by more than one tick.
                // Reopen the full window on its first valid late packet.
                let absent = self.timeline.missing_half().is_some_and(|flow| {
                    if self.timeline.take_late_return(flow, self.budget) {
                        self.missing_run[flow] = 0;
                    }
                    self.missing_run[flow] >= 3
                });
                let budget = if absent { 2 * MS } else { self.budget };
                if self.timeline.depth() < budget {
                    break;
                }
                // Future packets can arrive early while the oldest pair is
                // still on its way. Borrow time only from callbacks already
                // covered by the ring, without extending the reserve.
                if self.timeline.split() && !absent && !retried && self.timeline.depth() == budget {
                    let next = self.stats.next_callback_us.load(Ordering::Relaxed);
                    let quantum = self.stats.quantum.load(Ordering::Relaxed);
                    let fill = self.ring.buffer().capacity() - self.ring.slots();
                    let current =
                        self.stats.drained_generation.load(Ordering::Acquire) == self.generation;
                    let covered = if current && fill >= quantum {
                        (quantum as f64 * 1e6 / f64::from(self.rate)) as u64
                    } else {
                        0
                    };
                    let limit = if self.timeline.early_tail() {
                        1750
                    } else {
                        1250
                    };
                    let spare = (next + covered).saturating_sub(now_us + 250).min(limit);
                    if spare > 0 {
                        retried = true;
                        let old = self.timeline.restarts;
                        retry(&mut self.timeline, spare)?;
                        if self.timeline.restarts != old {
                            self.reset();
                            // A marked packet can change both the rate and the
                            // reorder budget before this same pump continues.
                            self.follow_rate();
                            drained = false;
                            continue;
                        }
                    }
                }
                if self.timeline.align_live_start() {
                    continue;
                }
            }
            // One recovery per short callback, only after normal reordering.
            // A final half may precede the hole. Deliver it and keep it in
            // the ring when clearing the filter at the missing interval.
            let under = self.stats.under.load(Ordering::Acquire);
            if under != self.observed_under {
                self.observed_under = under;
                drained = self.ring.slots() == self.ring.buffer().capacity();
            }
            if drained && self.timeline.skip_drained_gap() {
                drained = false;
                self.reset_filter();
                continue;
            }
            let incomplete = self.timeline.missing_half();
            for (index, run) in self.missing_run.iter_mut().enumerate() {
                *run = if incomplete == Some(index) {
                    run.saturating_add(1)
                } else {
                    0
                };
            }
            let upper = if N == STEREO {
                self.timeline.take_stereo()
            } else {
                [None, None]
            };
            if N >= FULL {
                let first = if N == STEREO { 2 * CH } else { CH };
                let buses = self.timeline.take_buses();
                for (c, (plane, peak)) in self.input[first..]
                    .iter_mut()
                    .zip(&mut self.peaks[first..])
                    .enumerate()
                {
                    if let Some(frames) = &buses {
                        for (sample, frame) in plane.iter_mut().zip(frames) {
                            *sample = frame[c];
                            *peak = peak.max(sample.abs());
                        }
                    } else {
                        plane.fill(0.0);
                    }
                }
            }
            if N == STEREO {
                let (input, peaks) = (&mut self.input, &mut self.peaks);
                if self.timeline.stereo_layout() {
                    // Tracks 1-8 arrive as L/R pairs on the two track flows,
                    // tracks 9-16 on their own flows. A lost packet is silent.
                    for (half, frames) in upper.iter().enumerate() {
                        for (k, plane) in input[CH + half * STEREO_CH..][..STEREO_CH]
                            .iter_mut()
                            .enumerate()
                        {
                            for (i, sample) in plane.iter_mut().enumerate() {
                                *sample = frames.as_ref().map_or(0.0, |f| f[i][k]);
                            }
                        }
                    }
                    self.timeline.pop_ms(|i, samples| {
                        for (plane, &sample) in input.iter_mut().zip(samples) {
                            plane[i] = sample;
                        }
                    });
                } else {
                    // A mono sender: each track on both sides of its pair.
                    self.timeline.pop_ms(|i, mono| {
                        for (t, &m) in mono.iter().enumerate() {
                            input[2 * t][i] = m;
                            input[2 * t + 1][i] = m;
                        }
                    });
                }
                for (plane, peak) in input[..2 * CH].iter().zip(&mut peaks[..2 * CH]) {
                    *peak = plane.iter().fold(*peak, |p, x| p.max(x.abs()));
                }
            } else {
                self.timeline.pop_ms(|i, samples| {
                    for ((plane, peak), &sample) in
                        self.input.iter_mut().zip(&mut self.peaks).zip(samples)
                    {
                        plane[i] = sample;
                        *peak = peak.max(sample.abs());
                    }
                });
            }
            // Track the queue actually consumed by the soundcard. The pre-push
            // fill oscillates by one device callback about its mean.
            let pending = self.stats.drained_generation.load(Ordering::Acquire) != self.generation;
            let fill = self.ring.buffer().capacity() - self.ring.slots();
            let quantum = self.stats.quantum.load(Ordering::Relaxed);
            // Fill is sampled before the push, not at the callback. Between
            // pushes the device sees half a packet more on average. Center
            // the queue left after a callback on the requested latency.
            let packet = (MS as f64 * self.base) as usize;
            let target = self.prime + quantum.saturating_sub(packet / 2);
            // A delayed callback can drain several periods on waking.
            // Count sustained backlog only while the device is servicing
            // audio. Allow one packet of scheduling jitter. A full ring
            // always resets, even if the callback has stopped entirely.
            let high =
                !pending && quantum != 0 && fill > target * 2 + quantum.max(self.device_ms * 2);
            let sustained = high
                && now_us
                    <= self
                        .stats
                        .next_callback_us
                        .load(Ordering::Relaxed)
                        .saturating_add(1000);
            self.over_target_ms = if sustained {
                self.over_target_ms + 1
            } else {
                0
            };
            if !pending && !high && self.stats.frames.load(Ordering::Relaxed) > 0 {
                // Measure all audio between the network and the speaker, so
                // only clock drift can move the sum. Packets still in the
                // reorder queue count, so a burst or a lagging port is not
                // drift. So does the part of the last device period that is
                // still playing, which removes the callback sawtooth, and
                // the fraction of a frame held inside the converter.
                let held = self.timeline.depth().min(self.budget - MS);
                let until = f64::from_bits(self.stats.played_until_us.load(Ordering::Relaxed));
                let playing = ((until - now_us as f64) * f64::from(self.rate) / 1e6)
                    .clamp(-(quantum as f64), 2.0 * quantum as f64);
                let error = (fill as f64 + playing + self.fraction - target as f64) / self.base
                    + held as f64;
                for smooth in 0..2 {
                    let input = if smooth == 0 { error } else { self.smoothed[0] };
                    self.smoothed[smooth] += (input - self.smoothed[smooth]) * 0.01;
                }
                let filtered = self.smoothed[1];
                // After an adaptive step the queue takes a few seconds to
                // reach its new length. Wait for late packets that long only
                // once the audio to cover the wait is there.
                // A large clock difference keeps the queue a little short for
                // good. Five seconds are enough in any case.
                let filled = -(MS as f64) / 2.0;
                let settled = self
                    .adaptive
                    .as_ref()
                    .is_some_and(|a| now_us >= a.next_increase_us + 4_000_000);
                if self.budget_ms < self.reserve_ms
                    && (settled || error > filled && filtered > filled)
                {
                    self.budget_ms = self.reserve_ms;
                    self.budget = self.window(self.budget_ms);
                }
                // Normal drift stays within 1000 ppm. The 100 ms
                // filters smooth what is left of scheduling jitter. A sustained
                // error beyond 1.5 ms needs a faster response in either
                // direction. Use the same ratio for all tracks and keep
                // it inside the converter's [1/1.01, 1.01] range.
                let normal = (-filtered * 0.000015).clamp(-0.001, 0.001);
                let urgent = self.smoothed[0];
                let excess = (urgent.abs() - 1.5 * MS as f64).max(0.0);
                let desired = (normal - excess.copysign(urgent) * 0.00015).clamp(-0.0098, 0.01);
                self.correction += (desired - self.correction).clamp(-0.00008, 0.00008);
                self.peak_correction = self.peak_correction.max(self.correction.abs());
                if self.correction.abs() > 0.001 {
                    self.catchup_ms += 1;
                }
            }
            let active = self.silence.update(&self.input, &mut self.output);
            let before = std::mem::replace(&mut self.applied, self.correction);
            let asrc = &mut self.asrc[usize::from(self.native)];
            asrc.set_resample_ratio_relative(1.0 + self.correction, true)
                .map_err(io::Error::other)?;
            let (_, n) = asrc
                .process_into_buffer(&self.input, &mut self.output, Some(active))
                .map_err(io::Error::other)?;
            // The ratio ramps from the previous correction to this one.
            let expected = MS as f64 * self.base * (1.0 + (before + self.correction) * 0.5);
            self.fraction = (self.fraction + expected - n as f64).clamp(-1.0, 1.0);
            if self.ring.slots() < n || self.over_target_ms >= 12 {
                // Once for a stalled device, however long it stands still.
                let heard = self.stats.drained_generation.load(Ordering::Acquire);
                self.overflow += u64::from(heard == self.generation);
                self.reset();
                break;
            }
            let output = &self.output;
            let generation = self.generation;
            self.ring
                .write_chunk_uninit(n)
                .map_err(|_| io::Error::other("output ring reservation failed"))?
                .fill_from_iter(
                    (0..n).map(|i| (generation, std::array::from_fn(|c| output[c][i]))),
                );
        }
        Ok(())
    }

    fn publish(&mut self, tx: &mut Producer<Snapshot<N>>) -> io::Result<()> {
        if tx.is_abandoned() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "meter reader disconnected",
            ));
        }
        let q = &self.timeline;
        let counters = [
            q.packets[0],
            q.packets[1],
            self.stats.under.load(Ordering::Relaxed) as u64,
            self.overflow,
            q.missing,
            q.late,
            q.restarts,
            self.stats.quantum.load(Ordering::Relaxed) as u64,
            (self.peak_correction * 1e6).round() as u64,
            self.catchup_ms,
            self.stats.frames.load(Ordering::Relaxed) as u64,
        ];
        if tx
            .push(Snapshot {
                repaired: self.timeline.repaired,
                pauses: self.watch.pauses,
                counters,
                buses: self.timeline.bus_counters(),
                sides: self.timeline.stereo_progress(),
                reserve_ms: self.adaptive.as_ref().map(|_| self.reserve_ms),
                peaks: self.peaks,
            })
            .is_ok()
        {
            self.peaks.fill(0.0);
        }
        Ok(())
    }

    fn report(&mut self) {
        self.timeline.report();
        eprintln!("playout: out={} under={} overflow={} fifo={}f reorder={}f quantum={}f ratio={:.7} catchup_ms={} peak_ppm={:.0} peaks={:.3?}",
            self.stats.frames.load(Ordering::Relaxed),self.stats.under.load(Ordering::Relaxed),
            self.overflow, self.ring.buffer().capacity()-self.ring.slots(), self.timeline.depth(),
            self.stats.quantum.load(Ordering::Relaxed), self.base*(1.0+self.correction),self.catchup_ms,self.peak_correction * 1e6,self.peaks);
        self.peaks.fill(0.0);
    }

    fn receive(&mut self, args: &Args) -> io::Result<()> {
        let mut monitor = args.meters.then(meters);
        let mut rx = net::listen(args)?;
        net::ready()?;
        let start = Instant::now();
        let duration = args
            .seconds
            .or(args.null.then_some(25))
            .map(Duration::from_secs);
        let mut report = start;
        #[cfg(target_os = "macos")]
        let policy = if args.meters {
            let grant = crate::schedule::LivePolicy::request();
            if grant.is_none() {
                eprintln!("DriftNet scheduler fallback: interactive");
            }
            grant
        } else {
            None
        };
        loop {
            if duration.is_some_and(|d| start.elapsed() >= d) {
                break;
            }
            if self.stats.stream_error.load(Ordering::Relaxed) {
                return Err(io::Error::other("audio stream failed"));
            }
            let old = self.timeline.restarts;
            rx.receive(&mut self.timeline)?;
            if self.timeline.restarts != old {
                self.reset();
            }
            self.pump_with(self.start.elapsed().as_micros() as u64, |q, us| {
                rx.recover(q, us)
            })?;
            if let Some(tx) = monitor.as_mut() {
                if report.elapsed() >= Duration::from_millis(50) {
                    if start.elapsed() > Duration::from_secs(2)
                        && self
                            .stats
                            .callback_stalled(self.start.elapsed().as_micros() as u64)
                    {
                        return Err(io::Error::other(
                            "Audio device stopped responding. Refresh devices and reconnect.",
                        ));
                    }
                    self.publish(tx)?;
                    report = Instant::now();
                }
            } else if args.live && report.elapsed() >= Duration::from_secs(1) {
                self.report();
                report = Instant::now();
            }
        }
        #[cfg(target_os = "macos")]
        drop(policy);
        self.report();
        if self.stats.frames.load(Ordering::Relaxed) == 0
            || self.stats.under.load(Ordering::Relaxed) > 0
            || self.overflow > 0
            || self.timeline.missing > 0
            || self.timeline.late > 0
            || self.timeline.restarts > 0
            || self
                .timeline
                .bus_counters()
                .is_some_and(|(received, gaps)| received == 0 || gaps != 0)
            || (self.timeline.stereo_layout()
                && self
                    .timeline
                    .stereo_counters()
                    .is_some_and(|(received, gaps)| received == 0 || gaps != 0))
        {
            return Err(io::Error::other("no playout or discontinuous audio"));
        }
        Ok(())
    }
}

pub fn run_null<const N: usize>(args: &Args) -> io::Result<()> {
    let (mut worker, mut out) = Worker::<N>::new(args, RATE)?;
    // Match a small device callback. Absolute deadlines avoid timer drift.
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            net::interactive();
            let mut buf = vec![0.0; MS * N];
            let mut deadline = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                deadline += Duration::from_millis(1);
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                out.drain(&mut buf, N);
            }
        });
        let result = worker.receive(args);
        stop.store(true, Ordering::Relaxed);
        result
    })
}

#[cfg(feature = "live")]
pub fn run_live<const N: usize>(args: &Args) -> io::Result<()> {
    let host = cpal::default_host();
    if args.list_devices {
        for dev in host.output_devices().map_err(io::Error::other)? {
            if let Ok(cfg) = dev.default_output_config() {
                if args.device_table {
                    if let Ok(name) = dev.name() {
                        if !name.contains(['\t', '\n', '\r'])
                            && cfg.sample_format() == cpal::SampleFormat::F32
                        {
                            println!("{}\t{}\t{}", cfg.channels(), cfg.sample_rate().0, name);
                        }
                    }
                    continue;
                }
                println!(
                    "{} ({}ch, {} Hz, {:?})",
                    dev.name().unwrap_or_default(),
                    cfg.channels(),
                    cfg.sample_rate().0,
                    cfg.sample_format()
                );
            }
        }
        return Ok(());
    }
    let device = match args.device.as_deref() {
        Some(name) if args.device_exact => {
            let mut matches = host
                .output_devices()
                .map_err(io::Error::other)?
                .filter(|d| d.name().is_ok_and(|n| n == name));
            let first = matches.next();
            if matches.next().is_some() {
                return Err(io::Error::other(
                    "duplicate device names, rename one in Audio MIDI Setup",
                ));
            }
            first
        }
        Some(name) => host
            .output_devices()
            .map_err(io::Error::other)?
            .find(|d| d.name().is_ok_and(|n| n.contains(name))),
        None => host.default_output_device(),
    }
    .ok_or_else(|| io::Error::other("no matching output, see --list-devices"))?;
    let cfg = device.default_output_config().map_err(io::Error::other)?;
    let channels = cfg.channels() as usize;
    if args.preview && channels != 2 {
        return Err(io::Error::other("preview requires a stereo output"));
    }
    if cfg.sample_format() != cpal::SampleFormat::F32
        || channels < 2
        || args.multichannel && channels < N
        // Sixteen outputs would carry eight stereo tracks and drop the rest.
        || N == STEREO && !args.silent && (CH..N).contains(&channels)
    {
        return Err(io::Error::other(format!(
            "need an F32 device with stereo or the requested {N} outputs"
        )));
    }
    let rate = cfg.sample_rate().0;
    let (mut worker, mut out) = Worker::<N>::new(args, rate)?;
    let stats = worker.stats.clone();
    eprintln!(
        "{}: {} Hz, {} outputs, {} ms target, {}",
        device.name().unwrap_or_default(),
        rate,
        channels,
        args.latency_ms,
        if args.track.is_some() {
            "solo"
        } else if let Some(bus) = &args.bus {
            bus
        } else if channels >= CH {
            "separate tracks"
        } else if args.preview {
            "stereo preview mix"
        } else {
            "mono sum to stereo"
        }
    );
    let mut config = cfg.config();
    if let Some(frames) = args.device_frames {
        config.buffer_size = cpal::BufferSize::Fixed(frames);
    }
    let silent = args.silent;
    let stream = device
        .build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                out.drain(data, channels);
                if silent {
                    data.fill(0.0);
                }
            },
            move |_| stats.stream_error.store(true, Ordering::Relaxed),
            None,
        )
        .map_err(io::Error::other)?;
    stream.play().map_err(io::Error::other)?;
    worker.receive(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn pair(rate: u32, ms: &str) -> (Worker, Output) {
        let args = Args::parse_from(["driftnet-rx", "--split", "--null", "--latency-ms", ms]);
        Worker::<CH>::new(&args, rate).unwrap()
    }

    fn bus_tick(q: &mut net::Timeline, n: u32) {
        let mut bytes = [0u8; 12 + MS * net::BUS_CH * 3];
        bytes[0] = 0x80;
        bytes[1] = 96;
        bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        bytes[4..8].copy_from_slice(&n.wrapping_mul(MS as u32).to_be_bytes());
        bytes[8..12].copy_from_slice(&0x40000001u32.to_be_bytes());
        for (i, sample) in bytes[12..].chunks_exact_mut(3).enumerate() {
            sample[0] = (CH + i % net::BUS_CH + 1) as u8;
        }
        net::inject(q, 2, &bytes);
    }

    // Stereo tracks 9-16, four per flow as L/R pairs. Output channel c of the
    // stereo layout reads (c + 1) / 128.
    fn upper_tick(q: &mut net::Timeline, half: usize, n: u32, ssrc: u32) {
        upper_tick_pt(q, half, n, ssrc, 97);
    }

    fn upper_tick_pt(q: &mut net::Timeline, half: usize, n: u32, ssrc: u32, pt: u8) {
        let mut bytes = [0u8; 12 + MS * STEREO_CH * 3];
        bytes[0] = 0x80;
        bytes[1] = pt;
        bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        bytes[4..8].copy_from_slice(&n.wrapping_mul(MS as u32).to_be_bytes());
        bytes[8..12].copy_from_slice(&ssrc.to_be_bytes());
        for (i, sample) in bytes[12..].chunks_exact_mut(3).enumerate() {
            sample[0] = (CH + half * STEREO_CH + i % STEREO_CH + 1) as u8;
        }
        net::inject(q, 3 + half, &bytes);
    }

    const UPPER_SSRC: [u32; 2] = [0x20000001, 0xa0000001];

    // The stereo-layout bus flow: six bus channels and the dry input,
    // reading (17 + k) / 128 on channel k.
    fn stereo_bus_tick(q: &mut net::Timeline, n: u32) {
        stereo_bus_tick_pt(q, n, 97);
    }

    fn stereo_bus_tick_pt(q: &mut net::Timeline, n: u32, pt: u8) {
        let mut bytes = [0u8; 12 + MS * net::STEREO_BUS_CH * 3];
        bytes[0] = 0x80;
        bytes[1] = pt;
        bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        bytes[4..8].copy_from_slice(&n.wrapping_mul(MS as u32).to_be_bytes());
        bytes[8..12].copy_from_slice(&0x40000001u32.to_be_bytes());
        for (i, sample) in bytes[12..].chunks_exact_mut(3).enumerate() {
            sample[0] = (CH + i % net::STEREO_BUS_CH + 1) as u8;
        }
        net::inject(q, 2, &bytes);
    }

    // Expected test-signal level on output channel c of an N-channel layout.
    fn expected<const N: usize>(c: usize) -> f32 {
        if N == STEREO && c >= 2 * CH {
            (c - CH + 1) as f32 / 128.0
        } else {
            (c + 1) as f32 / 128.0
        }
    }

    fn stereo_worker(extra: &[&'static str]) -> (Worker<STEREO>, Output<STEREO>) {
        let mut argv = vec![
            "driftnet-rx",
            "--null",
            "--split",
            "--buses",
            "--stereo",
            "--latency-ms",
            "4",
        ];
        argv.extend(extra);
        Worker::<STEREO>::new(&Args::parse_from(argv), RATE).unwrap()
    }

    #[test]
    fn stereo_layout_carries_true_left_and_right_and_silences_only_a_lost_flow() {
        let (mut w, mut out) = stereo_worker(&[]);
        let mut audio = [0.0; STEREO * MS];
        // 300-399: tracks 13-16 lost. 450-459: their packet carries the wrong
        // SSRC tag and must be ignored. 500-509: tracks 5-8 lost.
        let lost13 = |t: u32| (300..400).contains(&t) || (450..460).contains(&t);
        let lost5 = |t: u32| (500..510).contains(&t);
        for tick in 0..600u32 {
            stereo_bus_tick(&mut w.timeline, tick);
            upper_tick(&mut w.timeline, 0, tick, UPPER_SSRC[0]);
            if !(300..400).contains(&tick) {
                let ssrc = if (450..460).contains(&tick) {
                    0x40000001
                } else {
                    UPPER_SSRC[1]
                };
                upper_tick(&mut w.timeline, 1, tick, ssrc);
            }
            for f in 0..2 {
                if f == 0 || !lost5(tick) {
                    net::stereo_packet(&mut w.timeline, f, tick);
                }
                w.pump().unwrap();
            }
            out.drain_at(&mut audio, STEREO, u64::from(tick) * 1000);
            let edge = |f: &dyn Fn(u32) -> bool| f(tick) != f(tick.saturating_sub(6));
            if tick < 20 || edge(&lost13) || edge(&lost5) {
                continue;
            }
            for frame in audio.chunks_exact(STEREO) {
                for (c, &sample) in frame.iter().enumerate() {
                    let silent = (lost13(tick) && (24..32).contains(&c))
                        || (lost5(tick) && (8..16).contains(&c));
                    let want = if silent { 0.0 } else { expected::<STEREO>(c) };
                    assert!(
                        (sample - want).abs() < 0.0001,
                        "tick {tick}, channel {c}, {sample}"
                    );
                }
            }
        }
        let (received, missing) = w.timeline.stereo_counters().unwrap();
        assert_eq!(missing, 110 * MS as u64);
        assert!(received >= 2 * 600 - 110 - 8, "{received}");
        assert_eq!(
            (w.timeline.missing, w.timeline.restarts, w.timeline.late),
            (10 * MS as u64, 0, 0)
        );
        assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_mono_sender_plays_each_track_on_both_sides_without_waiting() {
        let (mut w, mut out) = stereo_worker(&[]);
        let mut audio = [0.0; STEREO * MS];
        for tick in 0..200u32 {
            bus_tick(&mut w.timeline, tick);
            for f in 0..2 {
                net::test_packet(&mut w.timeline, f, tick);
                w.pump().unwrap();
            }
            // Nothing waits for the absent stereo flows: one tick in, one out.
            assert_eq!(w.timeline.depth(), 0, "tick {tick}");
            out.drain_at(&mut audio, STEREO, u64::from(tick) * 1000);
            if tick > 20 {
                for frame in audio.chunks_exact(STEREO) {
                    for (c, &x) in frame.iter().enumerate() {
                        // A six-channel bus has no input: 39-40 stay silent.
                        let want = if c < 2 * CH {
                            (c / 2 + 1) as f32 / 128.0
                        } else if c < 2 * CH + net::BUS_CH {
                            expected::<STEREO>(c)
                        } else {
                            0.0
                        };
                        assert!((x - want).abs() < 0.0001, "tick {tick}, channel {c}, {x}");
                    }
                }
            }
        }
        assert!(!w.timeline.stereo_layout());
        assert_eq!(w.timeline.stereo_counters(), Some((0, 0)));
        assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stereo_solo_preview_and_mix_keep_tracks_in_stereo() {
        for mode in [None, Some("7"), Some("mix")] {
            let mut argv = vec![
                "driftnet-rx",
                "--live",
                "--split",
                "--buses",
                "--stereo",
                "--latency-ms",
                "4",
            ];
            match mode {
                Some("mix") => argv.push("--preview"),
                Some(track) => argv.extend(["--track", track]),
                None => {}
            }
            let (mut w, mut out) = Worker::<STEREO>::new(&Args::parse_from(argv), RATE).unwrap();
            let mut data = [0.0; 2 * MS];
            for tick in 0..20u32 {
                stereo_bus_tick(&mut w.timeline, tick);
                for (half, &ssrc) in UPPER_SSRC.iter().enumerate() {
                    upper_tick(&mut w.timeline, half, tick, ssrc);
                }
                for f in 0..2 {
                    net::stereo_packet(&mut w.timeline, f, tick);
                }
                w.pump().unwrap();
                out.drain_at(&mut data, 2, u64::from(tick) * 1000);
            }
            let side = |s: usize| (0..CH).map(|t| (2 * t + s + 1) as f32 / 128.0).sum::<f32>();
            let (left, right) = match mode {
                Some("mix") => (preview_limit(side(0)), preview_limit(side(1))),
                Some(_) => (13.0 / 128.0, 14.0 / 128.0),
                None => (side(0) / CH as f32, side(1) / CH as f32),
            };
            for frame in data.chunks_exact(2) {
                assert!((frame[0] - left).abs() < 0.0001, "{mode:?} {frame:?}");
                assert!((frame[1] - right).abs() < 0.0001, "{mode:?} {frame:?}");
            }
        }
    }

    #[test]
    fn buses_follow_tracks_through_reordering_rollover_and_bus_outage() {
        let args = Args::parse_from([
            "driftnet-rx",
            "--null",
            "--split",
            "--buses",
            "--latency-ms",
            "4",
            "--max-latency-ms",
            "8",
        ]);
        let (mut w, mut out) = Worker::<FULL>::new(&args, RATE).unwrap();
        let mut audio = [0.0; FULL * MS];
        for tick in 0..2000u32 {
            let n = u32::MAX.wrapping_sub(1000).wrapping_add(tick);
            let present = !(700..900).contains(&tick);
            if present && tick % 2 == 0 {
                bus_tick(&mut w.timeline, n);
            }
            for f in 0..2 {
                net::test_packet(&mut w.timeline, f, n);
                w.pump().unwrap();
            }
            if present && tick % 2 != 0 {
                bus_tick(&mut w.timeline, n);
                w.pump().unwrap();
            }
            out.drain_at(&mut audio, FULL, u64::from(tick) * 1000);
            if tick > 30 {
                for frame in audio.chunks_exact(FULL) {
                    for (c, &sample) in frame.iter().enumerate() {
                        if c >= CH && ((700..730).contains(&tick) || (900..930).contains(&tick)) {
                            continue;
                        }
                        let expected = if c >= CH && !present {
                            0.0
                        } else {
                            (c + 1) as f32 / 128.0
                        };
                        assert!(
                            (sample - expected).abs() < 0.0001,
                            "tick {tick}, channel {c}, sample {sample}"
                        );
                    }
                }
            }
        }
        assert_eq!(w.timeline.bus_counters(), Some((1800, 200 * MS as u64)));
        assert_eq!(
            (w.timeline.missing, w.timeline.restarts, w.timeline.late),
            (0, 0, 0)
        );
        assert_eq!(
            (w.budget, w.stats.under.load(Ordering::Relaxed)),
            (4 * MS, 0)
        );
    }

    #[test]
    fn losing_buses_does_not_interrupt_tracks_at_small_callback_sizes() {
        for reserve in ["2", "4", "5"] {
            for quantum in [64, 128] {
                let args = Args::parse_from([
                    "driftnet-rx",
                    "--null",
                    "--split",
                    "--buses",
                    "--latency-ms",
                    reserve,
                ]);
                let (mut w, mut out) = Worker::<FULL>::new(&args, RATE).unwrap();
                let mut data = vec![0.0; quantum * FULL];
                let mut next = 0;
                for callback in 0..48000 / quantum {
                    let now = callback * quantum;
                    while next * MS <= now {
                        // Start on a 16-track sender. After a gap the bus
                        // always arrives after the track pair for its tick.
                        for f in 0..2 {
                            net::test_packet(&mut w.timeline, f, next as u32);
                            w.pump().unwrap();
                        }
                        if (100..400).contains(&next) || next >= 700 {
                            bus_tick(&mut w.timeline, next as u32);
                            w.pump().unwrap();
                        }
                        next += 1;
                    }
                    out.drain_at(&mut data, FULL, (now * 1_000_000 / 48000) as u64);
                    if callback > 20 {
                        for frame in data.chunks_exact(FULL) {
                            for (i, x) in frame.iter().enumerate() {
                                if i < CH || now > 740 * MS {
                                    assert!((x - (i+1) as f32 / 128.0).abs() < 0.0001,
                                        "reserve {reserve}, quantum {quantum}, tick {next}, channel {i}, sample {x}");
                                }
                            }
                        }
                    }
                }
                assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
                assert_eq!(w.overflow + w.timeline.missing + w.timeline.restarts, 0);
            }
        }
    }

    #[test]
    fn all_stereo_previews_keep_left_and_right_separate() {
        for (name, start) in [("master", CH), ("fx", CH + 2), ("phones", CH + 4)] {
            let args = Args::parse_from([
                "driftnet-rx",
                "--live",
                "--split",
                "--buses",
                "--preview",
                "--bus",
                name,
            ]);
            let (mut w, mut out) = Worker::<FULL>::new(&args, RATE).unwrap();
            let mut audio = [0.0; 2 * MS];
            for n in 0..50 {
                bus_tick(&mut w.timeline, n);
                for f in 0..2 {
                    net::test_packet(&mut w.timeline, f, n);
                }
                w.pump().unwrap();
                out.drain(&mut audio, 2);
            }
            for (i, &sample) in audio.iter().enumerate() {
                assert!((sample - (start + i % 2 + 1) as f32 / 128.0).abs() < 0.0001);
            }
        }
    }

    // Run the built CoreAudio plug-in in a local host. The simulated
    // 64-frame output callback feeds the ordinary HAL WriteMix path.
    #[test]
    #[ignore = "requires the Mac driver bundle and its local test host"]
    fn paired_network_to_driver() {
        // Accept original track-pair fixtures and full DriftOS wire order
        // (bus, tracks 9-12, tracks 13-16, lower, upper). The source generates
        // 200 + 50*c Hz tones. Without a fixture, drive all 40 channels.
        const TRACK_BYTES: usize = 12 + 8 * MS * 3;
        const BUS_BYTES: usize = 12 + net::BUS_CH * MS * 3;
        const STEREO_BUS_BYTES: usize = 12 + net::STEREO_BUS_CH * MS * 3;
        let input = std::env::var_os("DRIFTNET_TEST_RTP").map(|path| std::fs::read(path).unwrap());
        match input.as_ref().map(Vec::len) {
            None => network_to_driver::<STEREO>(None, 0),
            Some(len) if len == 5000 * 2 * TRACK_BYTES => {
                network_to_driver::<FULL>(input.as_deref(), 2 * TRACK_BYTES)
            }
            Some(len) if len == 5000 * (2 * TRACK_BYTES + BUS_BYTES) => {
                network_to_driver::<FULL>(input.as_deref(), 2 * TRACK_BYTES + BUS_BYTES)
            }
            Some(len) if len == 5000 * (4 * TRACK_BYTES + STEREO_BUS_BYTES) => {
                network_to_driver::<STEREO>(input.as_deref(), 4 * TRACK_BYTES + STEREO_BUS_BYTES)
            }
            _ => panic!("expected exactly 5000 ticks of RTP data"),
        }
    }

    fn network_to_driver<const N: usize>(input: Option<&[u8]>, stride: usize) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        const TRACK_BYTES: usize = 12 + 8 * MS * 3;
        let bus_bytes = 12
            + MS * 3
                * if N == STEREO {
                    net::STEREO_BUS_CH
                } else {
                    net::BUS_CH
                };
        let out_dir = std::path::PathBuf::from(
            std::env::var_os("DRIFTNET_DRIVER_OUT")
                .expect("run mac/build.sh in DriftNet to supply the driver and test host"),
        );
        let mut host = Command::new(out_dir.join("driver-probe"))
            .arg(out_dir.join("DriftNet.driver"))
            .arg("--frames")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let extended = input.is_none() || stride != 2 * TRACK_BYTES;
        let mut argv = vec!["driftnet-rx", "--null", "--split", "--buses"];
        if N == STEREO {
            argv.push("--stereo");
        }
        let (mut w, mut out) = Worker::<N>::new(&Args::parse_from(argv), RATE).unwrap();
        let mut data = vec![0.0; 64 * N];
        let mut buffer = vec![0u8; 64 * N * 4];
        let mut queued = 0;
        let mut rising = [0usize; N];
        let mut last = [0f32; N];
        let mut counted = 0usize;
        // The host expects five seconds at 48 kHz. Native packets hold more
        // output frames, so fewer of them fill it.
        let (mut ticks, mut blocks, mut frames) = (0u32, 0, 0u64);
        for n in 0..5000u32 {
            if blocks == 3750 {
                break;
            }
            ticks += 1;
            let base = n as usize * stride;
            if let Some(packets) = input {
                if extended {
                    net::inject(&mut w.timeline, 2, &packets[base..base + bus_bytes]);
                }
                if N == STEREO {
                    for half in 0..2 {
                        let at = base + bus_bytes + half * TRACK_BYTES;
                        net::inject(&mut w.timeline, 3 + half, &packets[at..at + TRACK_BYTES]);
                    }
                }
            } else {
                if N == STEREO {
                    stereo_bus_tick(&mut w.timeline, n);
                } else {
                    bus_tick(&mut w.timeline, n);
                }
                for (half, &ssrc) in UPPER_SSRC.iter().enumerate() {
                    upper_tick(&mut w.timeline, half, n, ssrc);
                }
            }
            for f in [0, 1] {
                if let Some(packets) = input {
                    let offset = base + stride - (2 - f) * TRACK_BYTES;
                    net::inject(&mut w.timeline, f, &packets[offset..offset + TRACK_BYTES]);
                } else if N == STEREO {
                    net::stereo_packet(&mut w.timeline, f, n);
                } else {
                    net::test_packet(&mut w.timeline, f, n);
                }
                w.pump().unwrap();
            }
            let due = u64::from(ticks) * MS as u64 * 48_000 / u64::from(w.timeline.rate());
            queued += (due - frames) as usize;
            frames = due;
            if queued < 64 {
                continue;
            }
            queued -= 64;
            blocks += 1;
            out.drain(&mut data, N);
            if n > 100 {
                for frame in data.chunks_exact(N) {
                    for (track, &x) in frame.iter().enumerate() {
                        if !extended && track >= CH {
                            assert_eq!(x, 0.0);
                        } else if input.is_none() {
                            assert!((x - expected::<N>(track)).abs() < 0.0001);
                        }
                        rising[track] += usize::from(last[track] <= 0.0 && x > 0.0);
                        last[track] = x;
                    }
                    counted += 1;
                }
            }
            for (x, bytes) in data.iter().zip(buffer.chunks_exact_mut(4)) {
                bytes.copy_from_slice(&x.to_ne_bytes());
            }
            host.stdin.as_mut().unwrap().write_all(&buffer).unwrap();
        }
        // An older two-port fixture may finish while a third flow was absent.
        if extended {
            assert_eq!(w.timeline.bus_counters(), Some((u64::from(ticks), 0)));
        }
        if N == STEREO {
            assert_eq!(
                w.timeline.stereo_counters(),
                Some((2 * u64::from(ticks), 0))
            );
        }
        assert!(host.wait().unwrap().success());
        assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
        assert_eq!(
            w.overflow + w.timeline.missing + w.timeline.late + w.timeline.restarts,
            0
        );
        assert_eq!(w.timeline.packets, [u64::from(ticks); 2]);
        if input.is_some() {
            for (c, n) in rising[..if extended { N } else { CH }].iter().enumerate() {
                let hz = *n as f64 * f64::from(RATE) / counted as f64;
                assert!(
                    (hz - (200 + 50 * c) as f64).abs() < 1.5,
                    "track {} measured {hz} Hz",
                    c + 1
                );
            }
        }
    }

    #[test]
    fn silent_output_is_alive_until_callbacks_stop() {
        let (w, mut out) = pair(RATE, "5");
        assert!(w.stats.callback_stalled(2_000_001));
        let mut buf = [1.0; CH * 48];
        out.drain_at(&mut buf, CH, 3_000_000);
        assert!(buf.iter().all(|x| *x == 0.0));
        assert!(!w.stats.callback_stalled(5_001_000));
        assert!(w.stats.callback_stalled(5_001_001));
    }

    #[test]
    fn slow_or_closed_meter_reader_cannot_stall_the_receiver() {
        let (mut worker, _) = pair(RATE, "5");
        let (mut tx, mut rx) = RingBuffer::new(1);
        worker.peaks[0] = 0.25;
        worker.publish(&mut tx).unwrap();
        worker.peaks[15] = 0.75;
        worker.publish(&mut tx).unwrap();
        assert_eq!(rx.pop().unwrap().peaks[0], 0.25);
        worker.publish(&mut tx).unwrap();
        assert_eq!(rx.pop().unwrap().peaks[15], 0.75);
        drop(rx);
        assert_eq!(
            worker.publish(&mut tx).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn preview_gain_preserves_quiet_mix_and_bounds_correlated_peaks() {
        let args = Args::parse_from(["driftnet-rx", "--split", "--live", "--preview"]);
        let (mut worker, mut out) = Worker::<CH>::new(&args, RATE).unwrap();
        let mut one = [0.0; CH];
        one[15] = 0.5;
        for frame in [one, [0.125; CH], [1.0; CH], [-1.0; CH], [0.0; CH], one] {
            worker.ring.push((0, frame)).unwrap();
        }
        for _ in 0..out.stats.prime.load(Ordering::Relaxed) {
            worker.ring.push((0, [0.0; CH])).unwrap();
        }
        let mut stereo = [f32::NAN; 10];
        out.drain(&mut stereo, 2);
        assert_eq!(stereo[..4], [0.125, 0.125, 0.5, 0.5]);
        assert!(stereo[4] > 0.75 && stereo[4] < 1.0);
        assert_eq!(stereo[4], stereo[5]);
        assert_eq!(stereo[6..8], [-stereo[4]; 2]);
        assert_eq!(stereo[8..], [0.0; 2]);
        out.track = Some(15);
        out.drain(&mut stereo[..2], 2);
        assert_eq!(stereo[..2], [0.5; 2]);
        assert_eq!(worker.stats.under.load(Ordering::Relaxed), 0);
        assert!(Args::try_parse_from(["rx", "--live", "--preview", "--multichannel"]).is_err());
        assert!(Args::try_parse_from(["rx", "--live", "--preview", "--silent"]).is_err());
    }

    #[test]
    fn preview_clears_startup_and_underrun_padding() {
        let args = Args::parse_from(["driftnet-rx", "--split", "--live", "--preview"]);
        let (mut worker, mut out) = Worker::<CH>::new(&args, RATE).unwrap();
        let prime = out.stats.prime.load(Ordering::Relaxed);
        for _ in 0..=prime {
            worker.ring.push((0, [0.125; CH])).unwrap();
        }
        let mut first = [f32::NAN; 6];
        out.drain(&mut first, 2);
        assert_eq!(first, [0.0, 0.0, 0.0, 0.0, 0.5, 0.5]);
        let mut last = vec![f32::NAN; (prime + 1) * 2];
        out.drain(&mut last, 2);
        assert!(last[..prime * 2].iter().all(|&x| x == 0.5));
        assert_eq!(last[prime * 2..], [0.0; 2]);
        assert_eq!(worker.stats.under.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn stereo_solo_separate_tracks_and_clean_restart() {
        let (mut worker, mut out) = pair(RATE, "3");
        let frame = std::array::from_fn(|i| (i + 1) as f32 / 32.0);
        for _ in 0..200 {
            worker.ring.push((0, frame)).unwrap();
        }
        let mut stereo = [0.0; 2];
        out.drain(&mut stereo, 2);
        assert_eq!(stereo, [8.5 / 32.0; 2]);
        out.track = Some(15);
        out.drain(&mut stereo, 2);
        assert_eq!(stereo, [0.5; 2]);
        out.track = None;
        let mut surround = [1.0; 18];
        out.drain(&mut surround, 18);
        assert_eq!(surround[..CH], frame);
        assert_eq!(surround[16..], [0.0, 0.0]);
        worker.reset();
        out.drain(&mut surround, 18);
        assert_eq!(surround, [0.0; 18]);
        assert_eq!(out.ring.slots(), 0);
    }

    #[test]
    fn short_callback_zeros_only_the_missing_tail_then_reprimes() {
        let (mut w, mut out) = pair(RATE, "2");
        for i in 0..160 {
            w.ring.push((0, [i as f32; CH])).unwrap();
        }
        let mut data = [f32::NAN; 64 * CH];
        out.drain(&mut data, CH);
        out.drain(&mut data, CH);
        out.drain(&mut data, CH);
        for (i, frame) in data.chunks_exact(CH).enumerate() {
            let expected = if i < 32 { (128 + i) as f32 } else { 0.0 };
            assert_eq!(frame, [expected; CH]);
        }
        out.drain(&mut data, CH);
        assert_eq!(data, [0.0; 64 * CH]);
        assert_eq!(w.stats.under.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn startup_preserves_the_first_sample_and_exact_reserve_with_a_large_callback() {
        for rate in [44_100, 48_000, 96_000] {
            let (mut w, mut out) = pair(rate, "5");
            let reserve = w.prime;
            let mut buf = vec![1.0; 512 * CH];
            for i in 0..reserve {
                w.ring.push((0, [(i + 1) as f32; CH])).unwrap();
            }
            out.drain(&mut buf, CH);
            assert!(buf.iter().all(|&x| x == 0.0));
            for i in reserve..reserve + 120 {
                w.ring.push((0, [(i + 1) as f32; CH])).unwrap();
            }
            out.drain(&mut buf, CH);
            assert!(buf[..392 * CH].iter().all(|&x| x == 0.0));
            assert_eq!(buf[392 * CH], 1.0);
            assert_eq!(buf[512 * CH - 1], 120.0);
            assert_eq!(out.ring.slots(), reserve);
            for i in reserve + 120..reserve + 632 {
                w.ring.push((0, [(i + 1) as f32; CH])).unwrap();
            }
            out.drain(&mut buf, CH);
            assert_eq!(buf[0], 121.0);
            assert_eq!(buf[512 * CH - 1], 632.0);
            assert_eq!(out.ring.slots(), reserve);
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn final_old_commit_between_tail_snapshot_and_reset_is_never_played() {
        let (mut w, mut out) = pair(RATE, "2");
        for _ in 0..64 {
            w.ring.push((0, [-1.0; CH])).unwrap();
        }
        // Pause the callback just after it reads the producer's tail.
        let snapshot = out.ring.slots();
        for _ in 0..48 {
            w.ring.push((0, [-1.0; CH])).unwrap();
        }
        w.reset();
        assert_eq!(out.current_frames(snapshot), 0);
        for i in 0..192 {
            w.ring.push((1, [i as f32; CH])).unwrap();
        }
        let mut data = [0.0; 64 * CH];
        out.drain(&mut data, CH);
        for (i, frame) in data.chunks_exact(CH).enumerate() {
            assert_eq!(frame, [i as f32; CH]);
        }
    }

    #[test]
    fn restart_across_wrap_keeps_the_first_sample_of_the_new_stream() {
        let (mut w, mut out) = pair(RATE, "2");
        // Wrap the physical read cursor, then leave an incomplete old callback.
        let mut buf = [0.0; 64 * CH];
        for _ in 0..36 {
            for _ in 0..64 {
                w.ring.push((0, [0.25; CH])).unwrap();
            }
            out.drain(&mut buf, CH);
        }
        w.reset();
        for i in 0..192 {
            w.ring.push((1, [i as f32; CH])).unwrap();
        }
        out.drain(&mut buf, CH);
        for (i, frame) in buf.chunks_exact(CH).enumerate() {
            assert_eq!(frame, [i as f32; CH]);
        }
        assert_eq!(out.ring.slots(), 128);
        assert_eq!(w.stats.drained_generation.load(Ordering::Acquire), 1);
        assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn hold_a_skewed_second_flow_then_conceal_only_the_missing_half() {
        let (mut worker, _out) = pair(RATE, "5");
        for n in 0..4 {
            net::test_packet(&mut worker.timeline, 0, n);
            worker.pump().unwrap();
        }
        assert_eq!(worker.timeline.missing, 0);
        net::test_packet(&mut worker.timeline, 1, 0);
        worker.pump().unwrap();
        assert_eq!(worker.timeline.depth(), 3 * MS);
        for n in 4..6 {
            net::test_packet(&mut worker.timeline, 0, n);
            worker.pump().unwrap();
        }
        assert_eq!(worker.timeline.missing, MS as u64);
    }

    // Two independent clocks. No timer sleeps or dependence on the host scheduler.
    #[test]
    fn all_channels_stay_aligned_through_opposite_clock_offsets() {
        for (rate, ppm, quantum) in [
            (48000, 250, 64),
            (44100, -250, 64),
            (96000, 250, 64),
            (48000, -500, 128),
            (48000, 500, 512),
            (44100, -500, 512),
            (96000, 500, 512),
            (48000, -250, 1024),
        ] {
            let (mut w, mut out) = pair(rate, "5");
            let mut owed = 0i64;
            let mut buf = vec![0.0; quantum * CH];
            for n in 0..20_000 {
                for flow in [1, 0] {
                    net::test_packet(&mut w.timeline, flow, n);
                    w.pump().unwrap();
                }
                owed += i64::from(rate) * (1_000_000 + ppm);
                while owed >= quantum as i64 * 1_000_000_000 {
                    owed -= quantum as i64 * 1_000_000_000;
                    out.drain(&mut buf, CH);
                    if n > 100 {
                        for (channel, sample) in buf[..CH].iter().enumerate() {
                            let expected = (channel + 1) as f32 / 128.0;
                            assert!((sample - expected).abs() < 0.0001);
                        }
                    }
                }
            }
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
            assert_eq!(w.overflow, 0, "rate {rate} ppm {ppm} quantum {quantum}");
            assert_eq!(w.timeline.missing, 0);
            assert!(w.stats.frames.load(Ordering::Relaxed) > rate as usize * 19);
            assert!(w.correction * ppm as f64 > 0.0);
            assert_eq!(w.catchup_ms, 0, "rate {rate} ppm {ppm} quantum {quantum}");
        }
    }

    // Two independent sample clocks. A sustained fault in either
    // direction must recover without discarding or replaying a block.
    #[test]
    fn sustained_clock_slew_does_not_force_a_playout_reset() {
        for (quantum, speed) in [(64, -1), (128, -1), (512, -1), (64, 1), (128, 1), (512, 1)] {
            let (mut w, mut out) = pair(RATE, "4");
            let mut buf = vec![0.0; quantum * CH];
            let mut owed = 0i64;
            let mut peak: f64 = 0.0;
            for n in 0..25_000u32 {
                let ppm = speed
                    * match n {
                        0..=4999 => 0,
                        5000..=6999 => 10_000,
                        7000..=9999 => 7_000,
                        10000..=14999 => 4_000,
                        15000..=17999 => 2_000,
                        _ => 0,
                    };
                for f in 0..2 {
                    net::test_packet(&mut w.timeline, f, n);
                    w.pump().unwrap();
                }
                owed += MS as i64 * (1_000_000 - ppm);
                while owed >= quantum as i64 * 1_000_000 {
                    owed -= quantum as i64 * 1_000_000;
                    out.drain(&mut buf, CH);
                }
                if n >= 5000 {
                    peak = peak.max(w.smoothed[1].abs());
                }
            }
            let under = w.stats.under.load(Ordering::Relaxed);
            eprintln!("quantum={quantum} direction={speed} under={under} overflow={} peak_error_ms={:.3} final_error_ms={:.3} extra_ms={}", w.overflow,peak/48.0,w.smoothed[1]/48.0,w.catchup_ms);
            assert_eq!((under, w.overflow), (0, 0));
            assert!(w.catchup_ms > 0);
            assert!(peak < 4.0 * MS as f64);
            assert!(w.smoothed[1].abs() < MS as f64);
        }
    }

    #[test]
    fn callback_pause_preserves_queued_tracks_but_a_real_backlog_resets() {
        for quantum in [48, 64, 128] {
            let (mut w, mut out) = pair(RATE, "5");
            let mut audio = vec![0.0; CH * quantum];
            let mut due = 0;
            for n in 0..400 {
                for flow in 0..2 {
                    net::test_packet(&mut w.timeline, flow, n);
                }
                w.pump_with(u64::from(n) * 1000, |_, _| Ok(())).unwrap();
                assert_eq!(w.overflow, 0, "packet {n}, quantum {quantum}");
                due += MS;
                // Model a timer that wakes late, then catches up without
                // missing a single callback on the audio timeline.
                if (200..214).contains(&n) || (300..334).contains(&n) {
                    continue;
                }
                while due >= quantum {
                    due -= quantum;
                    out.drain_at(&mut audio, CH, u64::from(n) * 1000);
                    if n > 100 {
                        for frame in audio.chunks_exact(CH) {
                            for (c, x) in frame.iter().enumerate() {
                                assert!((x - (c + 1) as f32 / 128.0).abs() < 0.0001);
                            }
                        }
                    }
                }
            }
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
            assert_eq!(w.catchup_ms, 0);
            for n in 400..435 {
                for flow in 0..2 {
                    net::test_packet(&mut w.timeline, flow, n);
                }
                w.pump_with(u64::from(n) * 1000, |_, _| Ok(())).unwrap();
            }
            assert_eq!(w.overflow, 0);
            // The device resumes at normal speed without catching up.
            // The excess delay must still be bounded.
            for n in 435..450 {
                for flow in 0..2 {
                    net::test_packet(&mut w.timeline, flow, n);
                }
                w.pump_with(u64::from(n) * 1000, |_, _| Ok(())).unwrap();
                due += MS;
                while due >= quantum {
                    due -= quantum;
                    out.drain_at(&mut audio, CH, u64::from(n) * 1000);
                }
            }
            assert_eq!(w.overflow, 1);
            assert_eq!(w.generation, 1);
        }
    }

    // A real outage drains the callback. Synthesizing the same silence a
    // second time delays the return and can overflow the ring repeatedly.
    #[test]
    fn drained_device_recovers_both_ports_without_a_second_gap() {
        for quantum in [64, 128, 512] {
            for (gap, last_half) in [
                (25, None),
                (40, None),
                (90, None),
                (40, Some(0)),
                (40, Some(1)),
            ] {
                let (mut w, mut out) = pair(RATE, "5");
                let mut audio = vec![0.0; CH * quantum];
                let mut due = 0;
                let resume = 200 + gap;
                for n in 0..resume + 300 {
                    if !(200..resume).contains(&n) {
                        for f in 0..2 {
                            if n == 199 && last_half == Some(f) {
                                continue;
                            }
                            net::test_packet(&mut w.timeline, f, n);
                            w.pump_with(u64::from(n) * 1000, |_, _| Ok(())).unwrap();
                        }
                    }
                    due += MS;
                    if due < quantum {
                        continue;
                    }
                    due -= quantum;
                    out.drain_at(&mut audio, CH, u64::from(n) * 1000);
                    // Allow the normal reserve, filter and one full callback.
                    if n >= resume + 7 + quantum.div_ceil(MS) as u32 {
                        for frame in audio.chunks_exact(CH) {
                            for (i, x) in frame.iter().enumerate() {
                                assert!(
                                    (x - (i + 1) as f32 / 128.0).abs() < 0.0001,
                                    "{gap} ms gap, {quantum} frames, tick {n}, channel {i}"
                                );
                            }
                        }
                    }
                }
                assert_eq!(w.stats.under.load(Ordering::Relaxed), 1);
                let lost = 2 * gap + u32::from(last_half.is_some());
                assert_eq!(w.timeline.missing, u64::from(lost) * MS as u64);
                assert_eq!((w.overflow, w.catchup_ms, w.timeline.late), (0, 0, 0));
            }
        }
    }

    #[test]
    fn live_playout_recovers_when_the_new_stream_has_no_start_markers() {
        for quantum in [64, 128, 512] {
            let (mut w, mut out) = pair(RATE, "5");
            let start = Instant::now();
            let mut audio = vec![0.0; quantum * CH];
            let mut due = 0;
            let mut recovered = None;
            for tick in 0..260u32 {
                let old = w.timeline.restarts;
                let restarted = tick >= 200;
                let timestamp = (if restarted { tick - 200 } else { tick }) * MS as u32;
                for flow in [1, 0] {
                    let mut bytes = [0; 12 + 3 * (CH / 2) * MS];
                    bytes[0] = 0x80;
                    bytes[1] = if tick == 0 { 0xe0 } else { 96 };
                    bytes[2..4].copy_from_slice(&(tick as u16).to_be_bytes());
                    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
                    bytes[11] = 1 + flow as u8 + if restarted { 2 } else { 0 };
                    for (i, sample) in bytes[12..].chunks_exact_mut(3).enumerate() {
                        sample[0] = (flow * 8 + i % 8 + 1) as u8 + if restarted { 32 } else { 0 };
                    }
                    net::inject_at(
                        &mut w.timeline,
                        flow,
                        &bytes,
                        start + Duration::from_millis(tick.into()),
                    );
                }
                if w.timeline.restarts != old {
                    w.reset();
                    recovered = Some(tick);
                }
                w.pump_with(u64::from(tick) * 1000, |_, _| Ok(())).unwrap();
                due += MS;
                while due >= quantum {
                    due -= quantum;
                    out.drain_at(&mut audio, CH, u64::from(tick) * 1000);
                    if tick >= 215 + quantum.div_ceil(MS) as u32 {
                        for frame in audio.chunks_exact(CH) {
                            for (c, &sample) in frame.iter().enumerate() {
                                assert!((sample - (c + 33) as f32 / 128.0).abs() < 0.0001);
                            }
                        }
                    }
                }
            }
            assert_eq!(recovered, Some(208));
            assert_eq!((w.generation, w.overflow, w.timeline.missing), (1, 0, 0));
        }
    }

    #[test]
    fn stopped_callback_never_exceeds_ring_capacity() {
        let (mut w, mut out) = pair(RATE, "5");
        let mut audio = [0.0; MS * CH];
        for n in 0..300 {
            for flow in 0..2 {
                net::test_packet(&mut w.timeline, flow, n);
            }
            w.pump_with(u64::from(n) * 1000, |_, _| Ok(())).unwrap();
            if n < 20 {
                out.drain_at(&mut audio, CH, u64::from(n) * 1000);
            }
            if w.overflow > 0 {
                // The callback took about 16 of these packets.
                let full = (w.ring.buffer().capacity() / MS) as u32 + 16;
                assert!((full - 2..=full).contains(&n), "packet {n} of {full}");
                return;
            }
        }
        panic!("missing hard capacity reset");
    }

    #[test]
    fn sustained_loss_on_either_port_keeps_the_other_in_tune_and_recovers() {
        for missing in 0..2 {
            for quantum in [64, 128, 512] {
                let (mut w, mut out) = pair(RATE, "5");
                let mut audio = vec![0.0; CH * quantum];
                let mut due = 0;
                for n in 0..3500 {
                    for flow in 0..2 {
                        if flow == missing && (500..2500).contains(&n) {
                            continue;
                        }
                        net::test_packet(&mut w.timeline, flow, n);
                        w.pump().unwrap();
                    }
                    due += MS;
                    while due >= quantum {
                        due -= quantum;
                        out.drain_at(&mut audio, CH, u64::from(n) * 1000);
                        if n > 100 {
                            let healthy = (1 - missing) * 8;
                            for frame in audio.chunks_exact(CH) {
                                assert!(
                                    (frame[healthy] - (healthy + 1) as f32 / 128.0).abs() < 0.0001
                                );
                                if n > 2600 {
                                    let c = missing * 8;
                                    assert!((frame[c] - (c + 1) as f32 / 128.0).abs() < 0.0001);
                                }
                            }
                        }
                    }
                }
                assert_eq!(w.timeline.missing, 2000 * MS as u64);
                assert_eq!((w.overflow, w.catchup_ms, w.timeline.late), (0, 0, 0));
                assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
                assert_eq!(w.missing_run, [0; 2]);
            }
        }
    }

    #[test]
    fn a_returning_flow_can_lag_behind_the_surviving_tracks() {
        for delayed in 0..2 {
            for (reserve, delay) in [(5, 2), (5, 3), (8, 5), (12, 8)] {
                for quantum in [48, 64, 128, 512] {
                    let (mut w, mut out) = pair(RATE, &reserve.to_string());
                    let mut audio = vec![0.0; CH * quantum];
                    let mut due = 0;
                    for n in 0..2500 {
                        let now = u64::from(n) * 1000;
                        net::test_packet(&mut w.timeline, 1 - delayed, n);
                        w.pump_with(now, |_, _| Ok(())).unwrap();
                        if n < 400 || n >= 1000 + delay {
                            let stamp = if n < 400 { n } else { n - delay };
                            net::test_packet(&mut w.timeline, delayed, stamp);
                            w.pump_with(now + 200, |_, _| Ok(())).unwrap();
                        }
                        due += MS;
                        while due >= quantum {
                            due -= quantum;
                            out.drain_at(&mut audio, CH, now + 300);
                            if n > 100 {
                                for frame in audio.chunks_exact(CH) {
                                    for (c, sample) in frame.iter().enumerate() {
                                        if c / 8 != delayed || n > 1100 {
                                            assert!(
                                                (sample - (c + 1) as f32 / 128.0).abs() < 0.0001,
                                                "channel {c} at {n} ms, delay {delay}, quantum {quantum}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
                    assert_eq!((w.overflow, w.catchup_ms, w.timeline.restarts), (0, 0, 0));
                    assert!(w.timeline.late <= u64::from(delay));
                    assert_eq!(w.timeline.missing, (600 + w.timeline.late) * MS as u64);
                }
            }
        }
    }

    #[test]
    fn genuine_loss_keeps_the_unaffected_flow_playing() {
        for quantum in [64, 128, 512] {
            let (mut worker, mut out) = pair(RATE, "5");
            let mut buf = vec![0.0; quantum * CH];
            let mut due = 0;
            let mut losses = 0;
            for n in 0..10_000 {
                for flow in 0..2 {
                    if flow == 1 && n % 251 == 190 {
                        losses += 1;
                        continue;
                    }
                    net::test_packet(&mut worker.timeline, flow, n);
                    worker
                        .pump_with(u64::from(n) * 1000, |q, us| {
                            assert_eq!(q.missing_half(), Some(1));
                            assert!(us <= 1750);
                            Ok(())
                        })
                        .unwrap();
                }
                due += MS;
                while due >= quantum {
                    due -= quantum;
                    out.drain_at(&mut buf, CH, u64::from(n) * 1000);
                    if n > 100 {
                        assert!(
                            buf.chunks_exact(CH)
                                .all(|frame| (frame[7] - 0.0625).abs() < 0.0001),
                            "quantum {quantum} ms {n}"
                        );
                    }
                }
            }
            assert_eq!(worker.timeline.missing, losses * MS as u64);
            assert_eq!(worker.stats.under.load(Ordering::Relaxed), 0);
        }
    }

    type JitterResult = (usize, u64, u64, u64, usize);

    // Two or three separately delayed packets per millisecond, including a sequence wrap.
    // Count partial output blocks as well as short or missing network input.
    fn jitter_trial<const N: usize>(
        ms: &str,
        quantum: usize,
        stagger: u32,
        ppm: i64,
        batches: bool,
        max_ms: Option<&str>,
    ) -> (JitterResult, usize) {
        let mut args = vec!["driftnet-rx", "--split", "--null", "--latency-ms", ms];
        if N >= FULL {
            args.push("--buses");
        }
        if N == STEREO {
            args.push("--stereo");
        }
        if let Some(max_ms) = max_ms {
            args.extend(["--max-latency-ms", max_ms]);
        }
        let (mut w, mut out) = Worker::<N>::new(&Args::parse_from(args), RATE).unwrap();
        let inject_tick = |q: &mut net::Timeline, flow: usize, n| {
            if flow == 2 && N == STEREO {
                stereo_bus_tick(q, n);
            } else if flow == 2 {
                bus_tick(q, n);
            } else if flow > 2 {
                upper_tick(q, flow - 3, n, UPPER_SSRC[flow - 3]);
            } else if N == STEREO {
                net::stereo_packet(q, flow, n);
            } else {
                net::test_packet(q, flow, n);
            }
        };
        let mut events = Vec::new();
        // Keep transmitting beyond the last callback even with a slower clock.
        for n in 0..67_010u32 {
            let flows = match N {
                STEREO => 5,
                FULL => 3,
                _ => 2,
            };
            for f in 0..flows {
                let delay = match (n + f as u32) % 3000 {
                    0 | 1 => 3100,
                    2..=4 => 2300,
                    5..=34 => 1500,
                    // An isolated delayed half surrounded by on-time traffic.
                    1500 if f == 1 => 3100,
                    2000 if f == 2 => 3100,
                    2500 if f == 3 => 3100,
                    2700 if f == 4 => 3100,
                    _ => (n * 43 + f as u32 * 7) % 150,
                };
                let arrival = n * 1000 + stagger * u32::from(f == 1) + delay;
                // A receiver scheduling delay can make several datagrams
                // available to the worker on the same wake.
                let wake = if batches && (arrival / 1000) % 3000 < 4 {
                    (arrival / 3_000_000) * 3_000_000 + 4000
                } else {
                    arrival
                };
                events.push((wake, f, n));
            }
        }
        events.sort_unstable();
        let mut next = 0;
        let mut bad = 0;
        let mut buf = vec![0.0; quantum * N];
        for callback in 0..67 * 48000 / quantum {
            let now = (callback * quantum) as u64 * 1_000_000_000_000
                / (48000 * (1_000_000 + ppm) as u64);
            while next < events.len() && u64::from(events[next].0) <= now {
                let (ts, flow, n) = events[next];
                inject_tick(&mut w.timeline, flow, n);
                next += 1;
                while next < events.len() && events[next].0 == ts {
                    let (_, f, index) = events[next];
                    inject_tick(&mut w.timeline, f, index);
                    next += 1;
                }
                w.pump_with(u64::from(ts), |q, wait| {
                    while let Some(&(arrival, f, index)) = events.get(next) {
                        if (q.complete(MS) && !q.wait_for_aux())
                            || u64::from(arrival) > (u64::from(ts) + wait).min(now)
                        {
                            break;
                        }
                        inject_tick(q, f, index);
                        next += 1;
                    }
                    Ok(())
                })
                .unwrap();
            }
            out.drain_at(&mut buf, N, now);
            if callback > 20
                && buf
                    .iter()
                    .enumerate()
                    .any(|(i, sample)| (sample - expected::<N>(i % N)).abs() > 0.0001)
            {
                bad += 1;
            }
        }
        // Report auxiliary gaps (silent buses, mono tracks) as missing frames.
        let mut aux_gaps = 0;
        if N >= FULL {
            let (received, gaps) = w.timeline.bus_counters().unwrap();
            assert!(received > 66_900);
            aux_gaps += gaps;
        }
        if N == STEREO {
            let (received, gaps) = w.timeline.stereo_counters().unwrap();
            assert!(received > 2 * 66_900);
            aux_gaps += gaps;
        }
        (
            (
                w.stats.under.load(Ordering::Relaxed),
                w.timeline.late,
                w.timeline.missing + aux_gaps,
                w.overflow,
                bad,
            ),
            w.budget / MS,
        )
    }

    #[test]
    fn all_22_channels_cover_independent_bursts_and_sequence_wrap() {
        for quantum in [64, 128] {
            for stagger in [0, 500] {
                let (errors, reserve) =
                    jitter_trial::<FULL>("4", quantum, stagger, 0, false, Some("8"));
                assert_eq!(errors, (0, 0, 0, 0, 0));
                assert!((4..=5).contains(&reserve), "{quantum} {stagger}: {reserve}");
            }
        }
    }

    // The owner's target: 16 stereo tracks and three buses at a fixed 4 ms
    // reserve, with no underruns, gaps, late packets or mono fallbacks.
    #[test]
    fn all_40_channels_hold_a_fixed_4_ms_reserve_through_independent_bursts() {
        for quantum in [64, 128] {
            for stagger in [0, 500] {
                assert_eq!(
                    jitter_trial::<STEREO>("4", quantum, stagger, 0, false, None),
                    ((0, 0, 0, 0, 0), 4),
                    "{quantum} frames, {stagger} us stagger"
                );
                // Adaptive adds 1 ms where those bursts leave less than that.
                let (errors, reserve) =
                    jitter_trial::<STEREO>("4", quantum, stagger, 0, false, Some("8"));
                assert_eq!(errors, (0, 0, 0, 0, 0), "adaptive, {quantum} {stagger}");
                assert!((4..=5).contains(&reserve), "{quantum} {stagger}: {reserve}");
            }
        }
    }

    // With a 250 ppm clock difference the device callback slides through
    // every phase of the packet grid, and some 3.1 ms bursts then miss a
    // fixed 4 ms reserve in either profile. The 5010/5012 flows must add nothing:
    // 40 channels do no worse than the 22-channel profile.
    #[test]
    fn stereo_tracks_track_the_22_channel_profile_under_drift_and_stalls() {
        for quantum in [64, 128] {
            for stagger in [0, 500] {
                for ppm in [250, -250] {
                    let (stereo, _) =
                        jitter_trial::<STEREO>("4", quantum, stagger, ppm, false, None);
                    let (full, _) = jitter_trial::<FULL>("4", quantum, stagger, ppm, false, None);
                    assert!(
                        stereo.0 <= full.0
                            && stereo.1 <= full.1
                            && stereo.2 <= full.2
                            && stereo.3 == 0
                            && stereo.4 <= full.4,
                        "{ppm} ppm, {quantum} frames, {stagger} us: {stereo:?} vs {full:?}"
                    );
                }
                // Batched worker stalls. Each flow here has its own delay
                // windows, so five flows add independent late packets to wait
                // for. Allow at most one more adaptive step than 22 channels.
                let (full, full_ms) =
                    jitter_trial::<FULL>("4", quantum, stagger, 250, true, Some("8"));
                let (stereo, ms) =
                    jitter_trial::<STEREO>("4", quantum, stagger, 250, true, Some("8"));
                let context = format!("{stereo:?} {ms} ms vs {full:?} {full_ms} ms");
                assert!(ms <= full_ms + 1 && stereo.0 <= full.0 + 1, "{context}");
                assert!(
                    stereo.1 <= full.1 && stereo.2 <= full.2 + MS as u64,
                    "{context}"
                );
                // Wrong-output blocks include side-only mono fallbacks.
                assert!(stereo.4 <= full.4 + 6 && stereo.3 == 0, "{context}");
            }
        }
    }

    #[test]
    fn four_and_five_ms_absorb_reordering_and_3100_us_bursts() {
        for quantum in [64, 128] {
            for ms in ["4", "5"] {
                for offset in [0, 500] {
                    assert_eq!(
                        jitter_trial::<CH>(ms, quantum, offset, 0, false, None).0,
                        (0, 0, 0, 0, 0),
                        "{ms} ms, {quantum} frames, {offset} us stagger"
                    );
                }
            }
        }
    }

    #[test]
    fn adaptive_reserve_absorbs_repeated_bursts() {
        for quantum in [64, 128] {
            for stagger in [0, 500] {
                let (errors, reserve) =
                    jitter_trial::<CH>("4", quantum, stagger, 0, false, Some("8"));
                assert_eq!(errors, (0, 0, 0, 0, 0));
                assert!((4..=5).contains(&reserve), "{quantum} {stagger}: {reserve}");
                let ((under, late, missing, overflow, bad), reserve) =
                    jitter_trial::<CH>("4", quantum, stagger, 250, true, Some("8"));
                assert!((6..=7).contains(&reserve), "{quantum} {stagger}: {reserve}");
                assert!(under <= 2 && late <= 1 && missing <= MS as u64 && bad <= 6);
                assert_eq!(overflow, 0);
            }
        }
    }

    #[test]
    fn adaptive_reserve_is_bounded_and_ignores_packet_loss_without_late_arrivals() {
        let args = Args::parse_from([
            "driftnet-rx",
            "--split",
            "--null",
            "--latency-ms",
            "4",
            "--max-latency-ms",
            "6",
        ]);
        let (mut w, out) = Worker::<CH>::new(&args, 44_100).unwrap();
        w.timeline.missing = MS as u64;
        w.adjust_reserve(0);
        assert_eq!((w.budget, w.prime), (4 * MS, 177));

        // The wait for late packets grows only once the queue has.
        w.timeline.late = 1;
        w.adjust_reserve(10);
        assert_eq!((w.reserve_ms, w.budget, w.prime), (5, 4 * MS, 221));
        w.timeline.late = 2;
        w.adjust_reserve(11);
        w.adjust_reserve(2_000_000);
        assert_eq!(w.reserve_ms, 5);

        // An underrun counts once the same stream has played on for two rounds.
        w.stats.under.store(1, Ordering::Release);
        w.adjust_reserve(3_000_000);
        assert_eq!(w.reserve_ms, 5);
        w.timeline.packets = [2, 2];
        w.watch.rounds += 2;
        w.adjust_reserve(3_002_000);
        assert_eq!((w.reserve_ms, w.prime), (6, 265));
        w.stats.under.store(2, Ordering::Release);
        w.adjust_reserve(5_000_000);
        w.timeline.packets = [4, 4];
        w.watch.rounds += 2;
        w.adjust_reserve(5_002_000);
        assert_eq!((w.reserve_ms, w.prime), (6, 265));
        assert_eq!(out.stats.prime.load(Ordering::Relaxed), 265);
    }

    // Play `seconds` of a running stereo stream on simulated clocks. `delay`
    // gives each packet's lateness in microseconds, or None for a loss.
    fn stereo_play(
        w: &mut Worker<STEREO>,
        out: &mut Output<STEREO>,
        ticks: std::ops::Range<u32>,
        quantum: usize,
        delay: impl Fn(usize, u32) -> Option<u64>,
    ) {
        let mut events = Vec::new();
        for n in ticks.clone() {
            for flow in [2, 3, 4, 0, 1] {
                if let Some(late) = delay(flow, n) {
                    events.push((u64::from(n) * 1000 + late, flow, n));
                }
            }
        }
        events.sort_by_key(|e| e.0);
        let mut events = events.into_iter().peekable();
        let mut buf = vec![0.0; quantum * STEREO];
        let mut callback = u64::from(ticks.start) * 48 / quantum as u64;
        while callback * quantum as u64 / 48 < u64::from(ticks.end) {
            let now = callback * quantum as u64 * 1000 / 48;
            while let Some((at, flow, n)) = events.next_if(|e| e.0 <= now) {
                let q = &mut w.timeline;
                match flow {
                    2 => stereo_bus_tick(q, n),
                    3 | 4 => upper_tick(q, flow - 3, n, UPPER_SSRC[flow - 3]),
                    _ => net::stereo_packet(q, flow, n),
                }
                w.pump_with(at, |_, _| Ok(())).unwrap();
            }
            w.pump_with(now, |_, _| Ok(())).unwrap();
            out.drain_at(&mut buf, STEREO, now);
            callback += 1;
        }
    }

    #[test]
    fn late_packets_on_any_port_raise_the_adaptive_reserve() {
        for port in [0, 1, 2, 3, 4] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "8"]);
            stereo_play(&mut w, &mut out, 0..3000, 64, |flow, n| {
                Some(if flow == port && n % 1000 == 500 {
                    6000
                } else {
                    0
                })
            });
            assert!(w.reserve_ms > 4 && w.timeline.late > 0, "flow {port}");
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "flow {port}");
        }
    }

    #[test]
    fn stopping_the_sender_does_not_raise_the_adaptive_reserve() {
        let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "8"]);
        for take in 0..4 {
            // One second of audio, then one second of silence.
            let start = take * 2000;
            stereo_play(&mut w, &mut out, start..start + 2000, 64, |_, n| {
                (n < start + 1000).then_some(0)
            });
        }
        assert_eq!(w.stats.under.load(Ordering::Relaxed), 4);
        assert_eq!(w.reserve_ms, 4);
    }

    #[test]
    fn a_loss_soon_after_an_adaptive_step_costs_one_flow_not_every_channel() {
        for quantum in [64, 128, 256] {
            for after in [20, 200, 800, 1200, 1600, 2500] {
                let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "8"]);
                stereo_play(&mut w, &mut out, 0..6000, quantum, |flow, n| {
                    match (flow, n) {
                        (1, 1500) => Some(6000),
                        (1, _) if n == 1500 + after => None,
                        _ => Some(u64::from(n) * 43 % 150),
                    }
                });
                let context = format!("{quantum} frames, {after} ms after the step");
                assert_eq!((w.reserve_ms, w.budget), (5, 5 * MS), "{context}");
                assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "{context}");
                assert_eq!(w.timeline.missing, 2 * MS as u64, "{context}");
            }
        }
    }

    // Frames that never came, on any port.
    fn gaps<const N: usize>(w: &Worker<N>) -> u64 {
        let q = &w.timeline;
        q.missing
            + q.bus_counters().map_or(0, |(_, gaps)| gaps)
            + q.stereo_counters().map_or(0, |(_, gaps)| gaps)
    }

    // A native session on simulated clocks. `quantum` gives the device buffer
    // at a time, or 0 while the device stands still, in microseconds.
    fn device_play(
        w: &mut Worker<STEREO>,
        out: &mut Output<STEREO>,
        ticks: u32,
        flows: &[usize],
        quantum: impl Fn(u64) -> usize,
        delay: impl Fn(u32) -> u64,
    ) {
        let mut events = Vec::new();
        for n in 0..ticks {
            for &flow in flows {
                events.push((u64::from(n) * 160_000 / 147 + delay(n), flow, n));
            }
        }
        events.sort_by_key(|e| e.0);
        let mut events = events.into_iter().peekable();
        let mut frames = 0;
        loop {
            let now = frames * 1000 / 48;
            while let Some((at, flow, n)) = events.next_if(|e| e.0 <= now) {
                net::inject(&mut w.timeline, flow, &net::noise_packet(flow, n, 0, 0));
                w.pump_with(at, |_, _| Ok(())).unwrap();
            }
            if events.peek().is_none() {
                return;
            }
            match quantum(now) {
                0 => frames += 48,
                size => {
                    out.drain_at(&mut vec![0.0; size * STEREO], STEREO, now);
                    frames += size as u64;
                }
            }
        }
    }

    // Measured on an SP-16 whose audio engine stopped for 11 to 36 ms at a
    // time: the missing audio was never made. Raising the reserve only adds delay.
    #[test]
    fn a_sampler_that_stands_still_does_not_raise_the_reserve() {
        let all = [2, 3, 4, 0, 1, 5];
        let stops = [
            (4000, 20),
            (8500, 15),
            (14_000, 11),
            (17_000, 36),
            (26_000, 19),
            (33_000, 4),
        ];
        for quantum in [64, 128, 512] {
            for start in ["4", "8"] {
                let mut args = vec!["driftnet-rx", "--split", "--null", "--buses", "--stereo"];
                args.extend(["--repair", "--latency-ms", start, "--max-latency-ms", "20"]);
                let play = |delay: &dyn Fn(u32) -> u64| {
                    let (mut w, mut out) =
                        Worker::<STEREO>::new(&Args::parse_from(args.clone()), RATE).unwrap();
                    device_play(&mut w, &mut out, 42_000, &all, |_| quantum, delay);
                    let under = w.stats.under.load(Ordering::Relaxed);
                    (w.reserve_ms, w.watch.pauses, under)
                };
                let jitter = |n: u32| u64::from(n) * 7919 % 2000;
                // The source stops: everything after it is later for good.
                let (reserve, pauses, under) = play(&|n| {
                    let stopped = stops.iter().filter(|s| n >= s.0).map(|s| s.1).sum::<u64>();
                    stopped * 1000 + jitter(n)
                });
                let context = format!("{quantum} frames, {start} ms");
                assert!(under >= 3, "{context}: {under} underruns");
                assert_eq!(
                    (reserve.to_string().as_str(), pauses),
                    (start, 6),
                    "{context}"
                );
                // The network stops: the same packets come in one burst.
                let (reserve, pauses, under) = play(&|n| {
                    let at = |n: u32| u64::from(n) * 160_000 / 147;
                    let held = stops
                        .iter()
                        .find(|s| n >= s.0 && at(n) < at(s.0) + s.1 * 1000);
                    held.map_or(0, |s| at(s.0) + s.1 * 1000 - at(n))
                        .max(jitter(n))
                });
                assert!(under >= 1, "{context}: {under} underruns");
                assert!(reserve > 8, "{context}: {reserve} ms after a late network");
                assert_eq!(pauses, 0, "{context}");
            }
        }
    }

    #[test]
    fn preview_only_converts_routed_channels_and_meters_every_input() {
        for (extra, routed) in [
            (vec!["--track", "16"], 30..32),
            (vec!["--bus", "input"], 38..40),
            (vec![], 0..32),
        ] {
            let mut argv = vec![
                "driftnet-rx",
                "--split",
                "--buses",
                "--stereo",
                "--live",
                "--preview",
            ];
            argv.extend(extra);
            let args = Args::parse_from(argv);
            let (mut w, mut out) = Worker::<STEREO>::new(&args, RATE).unwrap();
            let (mut reference, mut full) = Worker::<STEREO>::new(&args, RATE).unwrap();
            reference.silence.routed = 0..STEREO;
            reference.silence.restart();
            let mut buf = [0.0; MS * 2];
            let mut expected = buf;
            for n in 0..80 {
                if n == 40 {
                    w.reset();
                    reference.reset();
                }
                for f in [2, 3, 4, 0, 1] {
                    let p = net::noise_packet(f, n, 0, 0);
                    net::inject(&mut w.timeline, f, &p);
                    net::inject(&mut reference.timeline, f, &p);
                }
                let now = u64::from(n) * 160_000 / 147;
                w.pump_with(now, |_, _| Ok(())).unwrap();
                reference.pump_with(now, |_, _| Ok(())).unwrap();
                out.drain_at(&mut buf, 2, now);
                full.drain_at(&mut expected, 2, now);
                assert_eq!(buf, expected);
                assert_eq!(w.peaks, reference.peaks);
                assert!(w.peaks.iter().all(|&peak| peak > 0.0));
                for (c, &active) in w.silence.active.iter().enumerate() {
                    assert_eq!(active, routed.contains(&c));
                }
            }
            assert!(buf.iter().any(|&s| s != 0.0));
        }
    }

    // Channels start and stop at any sample, for any time, at both rates.
    #[test]
    fn leaving_out_silent_channels_changes_no_sample() {
        for native in [true, false] {
            let play = |off: bool| {
                let (mut w, mut out) = stereo_worker(&["--repair"]);
                w.silence.off = off;
                let (mut heard, mut left_out) = (Vec::new(), 0usize);
                let mut buf = vec![0.0; 128 * STEREO];
                let mut seed = 99u32;
                let mut random = move |n: u32| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 8) % n
                };
                // Samples left before channel c changes between sound and silence.
                let mut left = [0u32; STEREO];
                let mut sounds = [false; STEREO];
                let mut callback = 0u64;
                for n in 0..4000u32 {
                    let at = if native {
                        u64::from(n) * 160_000 / 147
                    } else {
                        u64::from(n) * 1000
                    };
                    while callback * 128 * 1000 / 48 <= at {
                        let now = callback * 128 * 1000 / 48;
                        out.drain_at(&mut buf, STEREO, now);
                        heard.extend(buf.iter().map(|x| x.to_bits()));
                        callback += 1;
                    }
                    let mut planes = [[0.0f32; MS]; STEREO];
                    for (c, plane) in planes.iter_mut().enumerate() {
                        for x in plane.iter_mut() {
                            if left[c] == 0 {
                                sounds[c] = !sounds[c];
                                left[c] = 1 + random([40, 400, 9000][c % 3]);
                            }
                            left[c] -= 1;
                            if sounds[c] {
                                *x = (random(1 << 24) as f32 - 8388608.0) / 8388608.0;
                            }
                        }
                    }
                    for flow in [2, 3, 4, 0, 1] {
                        let mut p = net::noise_packet(flow, n, 0, 0);
                        p[1] = p[1] & 128 | if native { 98 } else { 97 };
                        let first = [0, 8, 32, 16, 24][flow];
                        for (i, s) in p[12..].chunks_exact_mut(3).enumerate() {
                            let x = (planes[first + i % 8][i / 8] * 8388608.0) as i32;
                            s.copy_from_slice(&x.to_be_bytes()[1..]);
                        }
                        net::inject(&mut w.timeline, flow, &p);
                    }
                    w.pump_with(at, |_, _| Ok(())).unwrap();
                    left_out += w.silence.active.iter().filter(|a| !**a).count();
                    if n == 2500 {
                        w.reset(); // as after a stall: everything starts over
                    }
                }
                (heard, left_out)
            };
            let (reference, none) = play(true);
            let (heard, left_out) = play(false);
            assert_eq!(none, 0);
            assert!(left_out > 4000, "{left_out}");
            assert!(reference.iter().filter(|x| **x != 0).count() > 1_000_000);
            assert!(heard == reference, "native {native}");
        }
    }

    #[test]
    fn near_misses_count_without_a_flow_that_never_comes() {
        for flows in [
            &[2, 3, 4, 0, 1][..],
            &[3, 4, 0, 1],
            &[2, 4, 0, 1],
            &[2, 3, 4, 0],
        ] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "12"]);
            device_play(&mut w, &mut out, 64_000, flows, |_| 128, growing_delay);
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "{flows:?}");
            assert!(
                (6..=9).contains(&w.reserve_ms),
                "{flows:?}: {}",
                w.reserve_ms
            );
        }
    }

    #[test]
    fn every_device_buffer_plays_and_changing_it_is_not_a_network_fault() {
        let all = [2, 3, 4, 0, 1, 5];
        for quantum in [512, 1024, 2048, 4096] {
            for start in ["4", "20"] {
                let mut args = vec!["driftnet-rx", "--split", "--null", "--buses", "--stereo"];
                args.extend(["--repair", "--latency-ms", start, "--max-latency-ms", "20"]);
                let (mut w, mut out) =
                    Worker::<STEREO>::new(&Args::parse_from(args), RATE).unwrap();
                device_play(&mut w, &mut out, 10_000, &all, |_| quantum, |_| 0);
                let faults = (w.stats.under.load(Ordering::Relaxed), w.overflow, gaps(&w));
                assert_eq!(faults, (0, 0, 0), "{quantum} frames, {start} ms");
                assert_eq!(w.reserve_ms.to_string(), start, "{quantum} frames");
            }
        }
        for (a, b) in [(512, 1024), (64, 512), (512, 128)] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "20", "--repair"]);
            let turn = |t: u64| if t / 5_000_000 % 2 == 0 { a } else { b };
            device_play(&mut w, &mut out, 40_000, &all, turn, |n| {
                u64::from(n) * 43 % 150
            });
            assert_eq!(w.reserve_ms, 4, "{a} and {b} frames");
        }
    }

    #[test]
    fn a_stalled_device_counts_as_one_reset() {
        for ms in [300, 1500] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "20"]);
            let stall = 4_000_000..4_000_000 + ms * 1000;
            let quantum = |t: u64| if stall.contains(&t) { 0 } else { 512 };
            device_play(&mut w, &mut out, 8_000, &[2, 3, 4, 0, 1], quantum, |_| 0);
            assert_eq!(w.overflow, 1, "{ms} ms");
        }
    }

    // Packets bunch up a little more each second, as on a Mac that gets busy.
    fn growing_delay(n: u32) -> u64 {
        let worst = u64::from(n / 1000).min(60) * 100;
        worst.saturating_sub(u64::from(n % 500) * 1000)
    }

    #[test]
    fn a_near_miss_raises_the_reserve_before_anything_is_lost() {
        for quantum in [64, 144, 512] {
            let play = |extra: &[&'static str]| {
                let (mut w, mut out) = stereo_worker(extra);
                stereo_play(&mut w, &mut out, 0..70_000, quantum, |_, n| {
                    Some(growing_delay(n))
                });
                (
                    w.stats.under.load(Ordering::Relaxed),
                    gaps(&w) + w.timeline.late,
                    w.reserve_ms,
                )
            };
            let (under, _, _) = play(&[]);
            assert!(under > 0, "{quantum}: the fixed reserve should run dry");
            let (under, lost, reserve) = play(&["--max-latency-ms", "12"]);
            eprintln!("{quantum} frames: reserve {reserve} ms");
            assert_eq!((under, lost), (0, 0), "{quantum} frames, {reserve} ms");
            assert!((6..=8).contains(&reserve), "{quantum} frames, {reserve} ms");
        }
    }

    #[test]
    fn steady_audio_and_lost_packets_are_not_near_misses() {
        for quantum in [64, 144, 512] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "12"]);
            stereo_play(&mut w, &mut out, 0..60_000, quantum, |flow, n| {
                (flow as u32 != n / 700 % 5 || n % 700 != 350).then_some(u64::from(n) * 43 % 1500)
            });
            assert!(gaps(&w) > 0);
            assert_eq!(w.reserve_ms, 4, "{quantum} frames");
        }
    }

    #[test]
    fn single_losses_on_any_port_are_repaired_without_a_gap_or_a_longer_reserve() {
        for quantum in [64usize, 144, 512] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "12", "--repair"]);
            let mut buf = vec![0.0; quantum * STEREO];
            let (mut n, mut callback, mut lost) = (0u32, 0u64, 0);
            while n < 20_000 {
                // 44.1 kHz packets: one every 160 / 147 ms.
                let at = u64::from(n) * 160_000 / 147;
                while callback * quantum as u64 * 1000 / 48 <= at {
                    let now = callback * quantum as u64 * 1000 / 48;
                    w.pump_with(now, |_, _| Ok(())).unwrap();
                    out.drain_at(&mut buf, STEREO, now);
                    callback += 1;
                }
                for flow in [2, 3, 4, 0, 1, 5] {
                    if n % 50 == 20 && flow == (n / 50 % 6) as usize {
                        lost += u64::from(flow != 5);
                    } else {
                        net::inject(&mut w.timeline, flow, &net::noise_packet(flow, n, 0, 0));
                    }
                }
                w.pump_with(at, |_, _| Ok(())).unwrap();
                n += 1;
            }
            assert_eq!(
                (w.timeline.repaired, gaps(&w)),
                (lost, 0),
                "{quantum} frames"
            );
            assert_eq!(w.timeline.late, 0, "{quantum} frames");
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "{quantum} frames");
            assert_eq!(w.reserve_ms, 4, "{quantum} frames");
        }
    }

    // The residual, in dB, of a tone after the best-fitting sine near `w`.
    fn distortion(y: &[f32], w: f64) -> f64 {
        let fit = |w: f64| {
            let (mut cc, mut ss, mut cs, mut yc, mut ys, mut yy) = (0., 0., 0., 0., 0., 0.);
            for (i, &v) in y.iter().enumerate() {
                let ((s, c), v) = ((w * i as f64).sin_cos(), f64::from(v));
                cc += c * c;
                ss += s * s;
                cs += c * s;
                yc += v * c;
                ys += v * s;
                yy += v * v;
            }
            let d = cc * ss - cs * cs;
            let (a, b) = ((yc * ss - ys * cs) / d, (ys * cc - yc * cs) / d);
            ((yy - a * yc - b * ys).max(0.0) / yy).max(1e-16)
        };
        let (mut lo, mut hi) = (w * (1.0 - 5e-5), w * (1.0 + 5e-5));
        for _ in 0..50 {
            let (a, b) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
            if fit(a) < fit(b) {
                hi = b;
            } else {
                lo = a;
            }
        }
        10.0 * fit((lo + hi) / 2.0).log10()
    }

    // The correction must follow the two clocks, not the device callback.
    // Any ripple in it modulates the pitch of every channel. A 10 kHz tone
    // near full scale shows it best.
    #[test]
    fn clock_correction_adds_no_audible_modulation() {
        const TONE: f64 = 2.0 * std::f64::consts::PI * 10_000.0 / 48_000.0;
        for quantum in [64, 128, 512] {
            for ppm in [0u64, 20, 250] {
                for (jitter, limit) in [(0, -95.0), (100, -65.0)] {
                    let (mut w, mut out) = pair(RATE, "4");
                    let mut buf = vec![0.0; quantum * CH];
                    let mut played = Vec::new();
                    let (mut n, mut arrival, mut seed) = (0u32, 0u64, 1u64);
                    for callback in 0..25 * 48_000 / quantum as u64 {
                        let now = callback * quantum as u64 * 1_000_000_000_000
                            / (48_000 * (1_000_000 + ppm));
                        while arrival <= now {
                            let mut bytes = [0u8; 12 + MS * 8 * 3];
                            bytes[..2].copy_from_slice(&[0x80, 96]);
                            bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
                            bytes[4..8].copy_from_slice(&(n * MS as u32).to_be_bytes());
                            for (i, sample) in bytes[12..].chunks_exact_mut(3).enumerate() {
                                let at = f64::from(n) * MS as f64 + (i / 8) as f64;
                                let v = ((TONE * at).sin() * 0.9 * 8_388_607.0).round() as i32;
                                sample.copy_from_slice(&v.to_be_bytes()[1..]);
                            }
                            for flow in 0..2 {
                                bytes[11] = flow as u8 + 1;
                                net::inject(&mut w.timeline, flow, &bytes);
                            }
                            w.pump_with(arrival, |_, _| Ok(())).unwrap();
                            n += 1;
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                            arrival = u64::from(n) * 1000
                                + if jitter > 0 { (seed >> 33) % jitter } else { 0 };
                        }
                        out.drain_at(&mut buf, CH, now);
                        played.extend(buf.chunks_exact(CH).map(|frame| frame[0]));
                    }
                    let mut levels: Vec<f64> = (18..25)
                        .map(|s| {
                            let pitch = TONE / (1.0 + ppm as f64 * 1e-6);
                            distortion(&played[s * 48_000 - 24_000..][..4800], pitch)
                        })
                        .collect();
                    levels.sort_by(f64::total_cmp);
                    let worst = levels[levels.len() - 1];
                    let context =
                        format!("{quantum} frames, {ppm} ppm, {jitter} us: {worst:.1} dB");
                    eprintln!("{context}");
                    assert!(worst < limit, "{context}");
                    assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "{context}");
                }
            }
        }
    }

    // Virtual machines and busy Macs deliver device callbacks late or two at
    // a time. The device still plays at a steady rate, so the correction
    // must stay near zero and no audio may be lost.
    #[test]
    fn uneven_callback_delivery_is_not_clock_drift() {
        for quantum in [128u64, 256, 512] {
            for pattern in [
                [0, 0, 0, 0],
                [1000, 0, 1000, 0],
                [900, 0, 400, 0],
                [0, 0, 0, 900],
            ] {
                let (mut w, mut out) = pair(RATE, "20");
                let mut buf = vec![0.0; quantum as usize * CH];
                let mut n = 0;
                for callback in 0..20 * 48_000 / quantum {
                    // Lateness in thousandths of a period.
                    let late = quantum * pattern[callback as usize % 4] / 48;
                    let now = callback * quantum * 1000 / 48 + late;
                    while n * 1000 <= now {
                        for flow in 0..2 {
                            net::test_packet(&mut w.timeline, flow, n as u32);
                        }
                        w.pump_with(n * 1000, |_, _| Ok(())).unwrap();
                        n += 1;
                    }
                    out.drain_at(&mut buf, CH, now);
                    if callback == 10 * 48_000 / quantum {
                        // Settled: the reserve can start a period off.
                        w.peak_correction = 0.0;
                        w.catchup_ms = 0;
                    }
                }
                let context = format!("{quantum} frames, {pattern:?}");
                assert!(
                    w.peak_correction < 100e-6,
                    "{context}: {}",
                    w.peak_correction
                );
                assert_eq!((w.catchup_ms, w.overflow), (0, 0), "{context}");
                assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "{context}");
            }
        }
    }

    // Run 25 simulated seconds. `device` maps a callback's number to when it
    // runs, in microseconds. Returns the worker after the last packet.
    fn steady_play(extra: &[&str], quantum: u64, device: impl Fn(u64) -> u64) -> Worker<CH> {
        let mut argv = vec!["driftnet-rx", "--null", "--split", "--latency-ms", "4"];
        argv.extend(extra);
        let (mut w, mut out) = Worker::<CH>::new(&Args::parse_from(argv), RATE).unwrap();
        let mut buf = vec![0.0; quantum as usize * CH];
        let (mut n, mut callback) = (0u64, 0);
        loop {
            let now = device(callback);
            while n * 1000 <= now {
                if n == 25_000 {
                    return w;
                }
                // One late packet a second, for the adaptive reserve.
                let late = w.adaptive.is_some() && n % 1000 == 500;
                for flow in 0..2 {
                    if !(late && flow == 1) {
                        net::test_packet(&mut w.timeline, flow, n as u32);
                    }
                    if late && n > 6 && flow == 0 {
                        net::test_packet(&mut w.timeline, 1, n as u32 - 6);
                    }
                }
                w.pump_with(n * 1000, |_, _| Ok(())).unwrap();
                n += 1;
            }
            out.drain_at(&mut buf, CH, now);
            callback += 1;
        }
    }

    #[test]
    fn a_device_that_skips_periods_is_not_chased_as_drift() {
        for (quantum, skipped) in [(256, 4), (512, 1), (512, 4), (1024, 4)] {
            let w = steady_play(&[], quantum, |c| {
                let lost = if c * quantum > 480_000 { skipped } else { 0 };
                (c + lost) * quantum * 1000 / 48
            });
            eprintln!(
                "{quantum} frames, {skipped} skipped: extra {} ms, peak {:.0} ppm, resets {}",
                w.catchup_ms,
                w.peak_correction * 1e6,
                w.overflow
            );
            assert!(w.catchup_ms < 1200, "{quantum} {skipped}: {}", w.catchup_ms);
            assert!(w.smoothed[1].abs() < 12.0, "{quantum} {skipped}");
        }
    }

    #[test]
    fn the_wait_for_late_packets_grows_even_with_a_fast_device_clock() {
        let w = steady_play(&["--max-latency-ms", "6"], 64, |c| {
            c * 64 * 1_000_000_000 / (48 * 1_000_500)
        });
        assert_eq!((w.reserve_ms, w.budget), (6, 6 * MS));
    }

    // Packets of 48 engine frames on simulated clocks. `delay` is in
    // microseconds, None for a lost packet. Returns the last block played.
    fn native_play(
        w: &mut Worker<STEREO>,
        out: &mut Output<STEREO>,
        seconds: u32,
        quantum: usize,
        delay: impl Fn(usize, u32) -> Option<u64>,
        mut check: impl FnMut(u32, &[f32]),
    ) {
        let at = |n: u32| u64::from(n) * 48 * 1_000_000 / 44_100;
        let mut events = Vec::new();
        for n in 0..seconds * 44_100 / 48 {
            for flow in [2, 3, 4, 0, 1] {
                if let Some(late) = delay(flow, n) {
                    events.push((at(n) + late, flow, n));
                }
            }
        }
        events.sort_by_key(|e| e.0);
        let mut events = events.into_iter().peekable();
        let mut buf = vec![0.0; quantum * STEREO];
        for callback in 0..u64::from(seconds) * 48_000 / quantum as u64 {
            let now = callback * quantum as u64 * 1000 / 48;
            while let Some((t, flow, n)) = events.next_if(|e| e.0 <= now) {
                let q = &mut w.timeline;
                match flow {
                    2 => stereo_bus_tick_pt(q, n, 98),
                    3 | 4 => upper_tick_pt(q, flow - 3, n, UPPER_SSRC[flow - 3], 98),
                    _ => net::native_packet(q, flow, n),
                }
                w.pump_with(t, |_, _| Ok(())).unwrap();
            }
            w.pump_with(now, |_, _| Ok(())).unwrap();
            out.drain_at(&mut buf, STEREO, now);
            check((now / 1000) as u32, &buf);
        }
    }

    #[test]
    fn native_rate_plays_every_channel_at_its_own_level_without_drift() {
        for quantum in [64, 128, 512] {
            let (mut w, mut out) = stereo_worker(&["--max-latency-ms", "8"]);
            native_play(
                &mut w,
                &mut out,
                6,
                quantum,
                |_, _| Some(0),
                |ms, block| {
                    if ms > 60 {
                        for frame in block.chunks_exact(STEREO) {
                            for (c, &x) in frame.iter().enumerate() {
                                let want = expected::<STEREO>(c);
                                assert!((x - want).abs() < 0.0001, "{ms} ms, channel {c}: {x}");
                            }
                        }
                    }
                },
            );
            assert_eq!(w.timeline.rate(), 44_100);
            assert_eq!((w.catchup_ms, w.overflow, w.reserve_ms), (0, 0, 4));
            // The device runs at 48 kHz: only the rate ratio, no correction.
            assert!(w.correction.abs() < 20e-6, "{quantum}: {}", w.correction);
            assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn native_rate_survives_a_loss_on_any_flow_with_one_gap() {
        for quantum in [64, 128, 256] {
            for lost in 0..5 {
                for ms in ["3", "4", "5"] {
                    let mut argv = vec!["driftnet-rx", "--null", "--split", "--buses", "--stereo"];
                    argv.extend(["--latency-ms", ms]);
                    let (mut w, mut out) =
                        Worker::<STEREO>::new(&Args::parse_from(argv), RATE).unwrap();
                    native_play(
                        &mut w,
                        &mut out,
                        4,
                        quantum,
                        |flow, n| {
                            let gone = flow == lost && n >= 1000 && n % 500 == 0;
                            (!gone).then_some(u64::from(n) * 43 % 150)
                        },
                        |_, _| (),
                    );
                    let context = format!("{quantum} frames, flow {lost}, {ms} ms");
                    assert_eq!(w.stats.under.load(Ordering::Relaxed), 0, "{context}");
                    assert_eq!((w.timeline.late, w.overflow), (0, 0), "{context}");
                    let gaps = w.timeline.missing
                        + w.timeline.bus_counters().unwrap().1
                        + w.timeline.stereo_counters().unwrap().1;
                    assert_eq!(gaps, 6 * MS as u64, "{context}");
                }
            }
        }
    }

    // The sender passes 48-frame packets on as 64-frame engine blocks appear:
    // one, one, then two at a time. That pattern, the device buffer and the
    // two clocks must not reach the pitch.
    #[test]
    fn native_rate_adds_no_audible_modulation() {
        const TONE: f64 = 2.0 * std::f64::consts::PI * 10_000.0;
        for quantum in [64usize, 512] {
            for ppm in [0.0, 30.0, -150.0] {
                let (mut w, mut out) = stereo_worker(&[]);
                let engine = 44_100.0 * (1.0 + ppm * 1e-6);
                let mut buf = vec![0.0; quantum * STEREO];
                let mut played = Vec::new();
                let (mut n, mut seed) = (0u32, 1u64);
                let mut jitter = 0.0;
                for callback in 0..25 * 48_000 / quantum {
                    let now = (callback * quantum) as f64 / 48_000.0;
                    loop {
                        let blocks = ((n + 1) * 48).div_ceil(64);
                        let due = f64::from(blocks * 64) / engine + jitter;
                        if due > now {
                            break;
                        }
                        let mut bytes = [0u8; 12 + MS * 8 * 3];
                        bytes[..2].copy_from_slice(&[0x80, 98]);
                        bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
                        bytes[4..8].copy_from_slice(&(n * MS as u32).to_be_bytes());
                        for (i, sample) in bytes[12..].chunks_exact_mut(3).enumerate() {
                            let at = f64::from(n) * MS as f64 + (i / 8) as f64;
                            let v = (TONE * at / engine).sin() * 0.9 * 8_388_607.0;
                            sample.copy_from_slice(&(v.round() as i32).to_be_bytes()[1..]);
                        }
                        for (flow, tag) in [(2, 0x40), (3, 0x20), (4, 0xa0), (0, 0), (1, 0x80)] {
                            bytes[8] = tag;
                            bytes[11] = 1;
                            net::inject(&mut w.timeline, flow, &bytes);
                        }
                        w.pump_with((due * 1e6) as u64, |_, _| Ok(())).unwrap();
                        n += 1;
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        jitter = ((seed >> 33) % 100) as f64 * 1e-6;
                    }
                    out.drain_at(&mut buf, STEREO, (now * 1e6) as u64);
                    played.extend(buf.chunks_exact(STEREO).map(|frame| frame[0]));
                }
                for second in 18..25 {
                    let part = &played[second * 48_000 - 24_000..][..4800];
                    let db = distortion(part, TONE / 48_000.0);
                    let context = format!("{quantum} frames, {ppm} ppm: {db:.1} dB");
                    eprintln!("native {context}");
                    assert!(db < -65.0, "{context}");
                }
                assert_eq!(w.stats.under.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn one_silent_stereo_port_stops_the_progress_the_app_watches() {
        for lost in [None, Some(3), Some(4)] {
            let (mut w, mut out) = stereo_worker(&[]);
            native_play(
                &mut w,
                &mut out,
                2,
                128,
                |flow, n| (Some(flow) != lost || n < 400).then_some(0),
                |_, _| (),
            );
            let (progress, gaps) = w.timeline.stereo_progress().unwrap();
            let (received, _) = w.timeline.stereo_counters().unwrap();
            if lost.is_some() {
                assert_eq!(progress, 800);
                assert!(received > 2000 && gaps > 0);
            } else {
                assert_eq!((progress, gaps), (received, 0));
            }
        }
    }

    #[test]
    fn a_restart_during_recovery_uses_the_new_rate_for_the_first_packet() {
        let (mut w, _out) = stereo_worker(&[]);
        for n in 0..4 {
            net::stereo_packet(&mut w.timeline, 0, n);
        }
        w.stats.next_callback_us.store(1000, Ordering::Relaxed);
        w.pump_with(0, |q, _| {
            for f in [2, 3, 4, 0, 1] {
                net::inject(q, f, &net::noise_packet(f, 0, 0, 0));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(w.timeline.restarts, 1);
        assert_eq!(w.timeline.depth(), 0);
        assert!(w.native);
        assert_eq!(w.budget, 3 * MS);
        assert_eq!(w.generation, 1);
    }

    #[test]
    fn a_receiver_follows_the_stream_rate_across_sessions() {
        let (mut w, mut out) = stereo_worker(&[]);
        let mut buf = vec![0.0; 48 * STEREO];
        let mut now = 0u64;
        for (session, pt) in [98u8, 97, 96, 98, 96, 97].into_iter().enumerate() {
            let rate = if pt == 98 { 44_100 } else { 48_000 };
            let tag = (session as u32 + 1) << 8;
            let first = now;
            for n in 0..800u32 {
                let old = w.timeline.restarts;
                let due = first + u64::from(n) * 48 * 1_000_000 / rate;
                while now < due {
                    out.drain_at(&mut buf, STEREO, now);
                    now += 1000;
                }
                let width = |flow: usize| if flow == 2 && pt == 96 { 6 } else { 8 };
                let flows: &[usize] = if pt == 96 {
                    &[2, 0, 1]
                } else {
                    &[2, 3, 4, 0, 1]
                };
                for &flow in flows {
                    let mut bytes = vec![0u8; 12 + 48 * width(flow) * 3];
                    bytes[0] = 0x80;
                    bytes[1] = pt | if n == 0 { 0x80 } else { 0 };
                    bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
                    bytes[4..8].copy_from_slice(&(n * 48).to_be_bytes());
                    let flip = [0, 0x8000_0000, 0x4000_0000, 0x2000_0000, 0xa000_0000u32][flow];
                    bytes[8..12].copy_from_slice(&((tag | 1) ^ flip).to_be_bytes());
                    for sample in bytes[12..].chunks_exact_mut(3) {
                        sample[0] = session as u8 + 1;
                    }
                    net::inject(&mut w.timeline, flow, &bytes);
                }
                if w.timeline.restarts != old {
                    w.reset();
                }
                w.pump_with(due, |_, _| Ok(())).unwrap();
            }
            assert_eq!(u64::from(w.timeline.rate()), rate, "session {session}");
            let level = (session + 1) as f32 / 128.0;
            for (c, &x) in buf[..STEREO].iter().enumerate() {
                let want = if pt == 96 && c >= 38 { 0.0 } else { level };
                assert!(
                    (x - want).abs() < 0.0001,
                    "session {session}, channel {c}: {x}"
                );
            }
            assert!(w.catchup_ms < 100, "session {session}: {}", w.catchup_ms);
        }
        assert_eq!(w.overflow, 0);
    }

    #[test]
    #[ignore = "prints a timing sweep, including deliberately undersized buffers"]
    fn jitter_sweep() {
        eprintln!("ms frames (underruns, late, missing flow frames, overflows, bad output blocks)");
        for quantum in [64, 128] {
            for ms in ["2", "3", "4", "5"] {
                for offset in [0, 500] {
                    for (ppm, batches) in [(0, false), (250, false), (-250, false), (250, true)] {
                        eprintln!(
                            "{ms} {quantum} {offset}us {ppm}ppm batch={batches} {:?}",
                            jitter_trial::<CH>(ms, quantum, offset, ppm, batches, None)
                        );
                        if ms == "4" {
                            eprintln!(
                                "adaptive {quantum} {offset}us {ppm}ppm batch={batches} {:?}",
                                jitter_trial::<CH>(ms, quantum, offset, ppm, batches, Some("8"))
                            );
                        }
                    }
                }
            }
        }
    }
}
