// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
mod live;
mod net;
#[cfg(target_os = "macos")]
mod schedule;

use clap::{ArgGroup, Parser};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(version,about="Receive DriftNet RTP/L24 or VBAN PCM audio",group(ArgGroup::new("sink").required(true).args(["output","live","null","list_devices"])))]
struct Args {
    /// Multicast group or local bind address (0.0.0.0 for unicast).
    #[arg(
        long,
        default_value = "239.16.0.16",
        default_value_if("vban", "true", "0.0.0.0")
    )]
    group: Ipv4Addr,
    /// Only accept audio from the selected sender on all enabled ports.
    #[arg(long)]
    source: Option<Ipv4Addr>,
    /// Local interface IPv4 address for multicast membership.
    #[arg(long, default_value = "0.0.0.0")]
    interface: Ipv4Addr,
    /// Emberline TRACKS or OUTPUTS on one VBAN socket (UDP 6980).
    #[arg(long, requires = "stereo", conflicts_with = "repair")]
    vban: bool,
    /// Listen to one named VBAN PCM stream instead (1-8 channels).
    #[arg(long, requires = "vban")]
    vban_stream: Option<String>,
    /// Answer local VBAN identification requests for Emberline SEND TO.
    #[arg(long, requires = "vban", conflicts_with_all = ["vban_stream", "source"])]
    vban_identify: bool,
    /// First UDP port (v0 16160, split 5004, VBAN 6980).
    #[arg(long, value_parser=clap::value_parser!(u16).range(1..=65533))]
    port: Option<u16>,
    /// DriftOS paired 8-channel streams, 1 ms, second port = first + 2.
    #[arg(long)]
    split: bool,
    /// Include the stereo master, post-FX return and headphones on port + 4.
    #[arg(long, requires = "split", conflicts_with = "list_devices")]
    buses: bool,
    /// 40 channels: true stereo tracks (9-16 on port + 6 and + 8) and the dry
    /// input on the bus flow, or a mono sender's tracks on both sides.
    #[arg(long, requires = "buses")]
    stereo: bool,
    /// Rebuild a lost packet from the sender's repair packets on port + 10.
    #[arg(long, requires = "stereo")]
    repair: bool,
    /// Monitor one stereo pair from the bus flow.
    #[arg(long, requires_all = ["buses", "preview"], conflicts_with = "track",
          value_parser = ["master", "fx", "phones", "input"])]
    bus: Option<String>,
    /// Capture all tracks as interleaved signed S32LE.
    #[arg(long, short)]
    output: Option<String>,
    /// Duration of capture or null test. Live runs until Ctrl-C unless specified.
    #[arg(long, value_parser=clap::value_parser!(u64).range(1..=86400))]
    seconds: Option<u64>,
    /// Output via CoreAudio.
    #[arg(long)]
    live: bool,
    /// Exercise the playout pipeline silently with a simulated device.
    #[arg(long)]
    null: bool,
    /// Exercise CoreAudio with the incoming samples, silencing the final output.
    #[arg(long, requires = "live")]
    silent: bool,
    /// Request a specific device buffer (can change the shared device setting).
    #[arg(long,requires="live",value_parser=clap::value_parser!(u32).range(32..=1024))]
    device_frames: Option<u32>,
    /// Device name substring.
    #[arg(long, requires = "live")]
    device: Option<String>,
    /// Require a unique, complete output device name.
    #[arg(long, requires = "device")]
    device_exact: bool,
    /// Stream bounded meter snapshots for the Mac app.
    #[arg(long, requires = "live")]
    meters: bool,
    #[arg(long)]
    list_devices: bool,
    #[arg(long, requires = "list_devices")]
    device_table: bool,
    /// Receive buffer budget in ms, including the reorder window.
    #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(2..=100))]
    latency_ms: u32,
    /// Let the live reserve grow up to this limit: by 1 ms after a late packet
    /// or when under 1 ms is left, by 2 ms after an underrun.
    #[arg(long, requires = "split", conflicts_with_all = ["output", "list_devices"],
          value_parser = clap::value_parser!(u32).range(3..=100))]
    max_latency_ms: Option<u32>,
    /// Monitor one track (1-16) on both stereo outputs, in stereo with --stereo.
    #[arg(long,requires="live",value_parser=clap::value_parser!(u8).range(1..=16))]
    track: Option<u8>,
    /// Use the louder, peak-protected monitor mix on a stereo device.
    #[arg(long, requires = "live", conflicts_with_all = ["multichannel", "silent"])]
    preview: bool,
    /// Fail unless all tracks can be routed separately.
    #[arg(long, requires = "live", conflicts_with = "track")]
    multichannel: bool,
}

const BYTES_PER_FRAME: usize = net::STEREO * size_of::<i32>();

fn write_capture(
    out: &mut impl Write,
    timeline: &mut net::Timeline,
    pcm: &mut [u8; net::MS * BYTES_PER_FRAME],
) -> io::Result<()> {
    let stereo = timeline.stereo_counters().is_some();
    let extended = timeline.bus_counters().is_some();
    let channels = if stereo {
        net::STEREO
    } else if extended {
        net::FULL
    } else {
        net::CH
    };
    let stride = channels * size_of::<i32>();
    // Take auxiliary frames for the cursor before popping its millisecond.
    let lr = timeline.stereo_layout();
    let upper = if stereo {
        timeline.take_stereo()
    } else {
        [None, None]
    };
    let buses = if extended {
        timeline.take_buses()
    } else {
        None
    };
    let mut encode = |index: usize, frame: &net::Frame| {
        let start = index * stride;
        let dest = &mut pcm[start..start + stride];
        let mut samples = [0.0f32; net::STEREO];
        if stereo && lr {
            // Tracks 1-8 as L/R pairs, then tracks 9-16 from their flows.
            samples[..net::CH].copy_from_slice(frame);
            for (half, frames) in upper.iter().enumerate() {
                if let Some(f) = frames {
                    let at = net::CH + half * net::STEREO_CH;
                    samples[at..at + net::STEREO_CH].copy_from_slice(&f[index]);
                }
            }
        } else if stereo {
            for (t, &m) in frame.iter().enumerate() {
                samples[2 * t] = m;
                samples[2 * t + 1] = m;
            }
        } else {
            samples[..net::CH].copy_from_slice(frame);
        }
        // Buses, then the dry input in the stereo layout (absent: silent).
        let first = if stereo { 2 * net::CH } else { net::CH };
        if extended {
            if let Some(b) = &buses {
                samples[first..channels].copy_from_slice(&b[index][..channels - first]);
            }
        }
        for (slot, &sample) in dest
            .chunks_exact_mut(size_of::<i32>())
            .zip(&samples[..channels])
        {
            slot.copy_from_slice(&((sample * 2147483648.0) as i32).to_le_bytes());
        }
    };
    let frames = if timeline.split() && timeline.depth() >= net::MS {
        timeline.pop_ms(encode);
        net::MS
    } else {
        encode(0, &timeline.pop());
        1
    };
    out.write_all(&pcm[..frames * stride])
}

fn run_file(args: &Args, path: &str) -> io::Result<()> {
    let mut rx = net::listen(args)?;
    let mut out = BufWriter::with_capacity(128 * 1024, File::create(path)?);
    let mut timeline = net::Timeline::from_args(args);
    let mut pcm = [0; net::MS * BYTES_PER_FRAME];
    net::ready()?;
    let deadline = Instant::now() + Duration::from_secs(args.seconds.unwrap_or(25));
    while Instant::now() < deadline {
        rx.receive(&mut timeline)?;
        // Commit complete pairs immediately. An SSRC change should never
        // throw away a whole reorder window of already assembled stems.
        while timeline.depth() > net::MS * args.latency_ms as usize
            || args.split && timeline.complete(net::MS) && !timeline.wait_for_aux()
        {
            write_capture(&mut out, &mut timeline, &mut pcm)?;
        }
    }
    // A timed stop can land between the two sends for one timestamp.
    if timeline.awaited() != 0 && timeline.depth() > 0 {
        rx.recover(&mut timeline, 1_000)?;
    }
    while timeline.depth() > 0 {
        write_capture(&mut out, &mut timeline, &mut pcm)?;
    }
    out.flush()?;
    timeline.report();
    if timeline.packets[0] == 0 || args.split && timeline.packets[1] == 0 {
        return Err(io::Error::other("no audio on a required port"));
    }
    if timeline
        .bus_counters()
        .is_some_and(|(received, missing)| received == 0 || missing != 0)
    {
        return Err(io::Error::other(
            "capture retained with missing stereo buses",
        ));
    }
    if args.stereo && !timeline.stereo_layout() {
        return Err(io::Error::other(
            "capture retained: the sender used the mono track layout",
        ));
    }
    if timeline
        .stereo_counters()
        .is_some_and(|(received, missing)| received == 0 || missing != 0)
    {
        return Err(io::Error::other(
            "capture retained with missing stereo tracks 9-16",
        ));
    }
    if timeline.restarts != 0 || timeline.late != 0 || timeline.missing != 0 {
        return Err(io::Error::other("capture retained with discontinuities"));
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    if args.bus.as_deref() == Some("input") && !args.stereo {
        clap::Command::new("driftnet-rx")
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--bus input needs --stereo (the dry input travels only in the stereo layout)",
            )
            .exit();
    }
    if let Some(path) = args.output.as_deref() {
        return run_file(&args, path);
    }
    if args.null {
        return if args.stereo {
            live::run_null::<{ net::STEREO }>(&args)
        } else if args.buses {
            live::run_null::<{ net::FULL }>(&args)
        } else {
            live::run_null::<{ net::CH }>(&args)
        };
    }
    #[cfg(feature = "live")]
    {
        if args.stereo {
            live::run_live::<{ net::STEREO }>(&args)
        } else if args.buses {
            live::run_live::<{ net::FULL }>(&args)
        } else {
            live::run_live::<{ net::CH }>(&args)
        }
    }
    #[cfg(not(feature = "live"))]
    Err(io::Error::other(
        "rebuild with --features live for soundcard output",
    ))
}
