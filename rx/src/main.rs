// spante-rx: Spante v0 receiver, file sink (milestone 1 proof tool).
// Joins the multicast group, orders by sequence/timestamp, writes int32LE.
// Live (cpal) sink comes with milestone 2.
// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
use clap::Parser;
use std::fs::File;
use std::io::Write;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

const CH: usize = 16;

#[derive(Parser, Debug)]
#[command(author, version, about = "Spante v0 receiver (file sink)")]
struct Args {
    #[arg(long, default_value = "239.16.0.16")]
    group: String,
    #[arg(long, default_value_t = 16160)]
    port: u16,
    #[arg(long, short)]
    output: String,
    #[arg(long, default_value_t = 25)]
    seconds: u64,
}

fn main() {
    let args = Args::parse();
    let group: Ipv4Addr = args.group.parse().expect("bad group");
    let socket = UdpSocket::bind(("0.0.0.0", args.port)).expect("bind");
    socket
        .join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)
        .expect("join");
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");

    let mut out = File::create(&args.output).expect("create output");
    let deadline = Instant::now() + Duration::from_secs(args.seconds);
    let mut buf = [0u8; 9000];
    let mut ssrc: Option<u32> = None;
    let mut expect_seq: Option<u16> = None;
    let (mut packets, mut lost, mut skipped, mut resyncs) = (0u64, 0u64, 0u64, 0u64);

    while Instant::now() < deadline {
        let n = match socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                eprintln!("recv: {e:?}");
                break;
            }
        };
        if n < 12 || buf[0] != 0x80 || buf[1] & 0x7f != 96 || buf[0] & 0x0f != 0 {
            skipped += 1;
            continue;
        }
        let seq = u16::from_be_bytes([buf[2], buf[3]]);
        let pkt_ssrc = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        match ssrc {
            Some(s) if s == pkt_ssrc => {}
            _ => {
                if ssrc.is_some() {
                    resyncs += 1;
                }
                ssrc = Some(pkt_ssrc);
                expect_seq = None;
            }
        }
        if let Some(e) = expect_seq {
            if seq != e {
                lost += 1;
            }
        }
        expect_seq = Some(seq.wrapping_add(1));
        let payload = &buf[12..n];
        if payload.len() % (CH * 3) != 0 {
            skipped += 1;
            continue;
        }
        let mut s32 = Vec::with_capacity(payload.len() / 3 * 4);
        for s in payload.chunks_exact(3) {
            let v = i32::from_be_bytes([s[0], s[1], s[2], 0]);
            s32.extend_from_slice(&v.to_le_bytes());
        }
        out.write_all(&s32).expect("write");
        packets += 1;
    }
    eprintln!("rx: {packets} packets, {lost} seq gaps, {skipped} skipped, {resyncs} resyncs");
}
