# DriftNet protocol

The DriftNet protocol sends 16 post-fader tracks, in mono or stereo, and three optional stereo buses from a TORAIZ SP-16 running
[DriftOS](https://github.com/hdslave/DriftOS) over wired Ethernet.
This repository contains the [protocol](docs/link.md), the Rust receiver
used by DriftNet, a test sender and tools to check timing and channel order.

## VBAN / Emberline

The second transport uses [VBAN PCM](https://vb-audio.com/Voicemeeter/VBANProtocol_Specifications.pdf)
on UDP 6980. The [Emberline profile](https://github.com/spember16/ember16/blob/efce729ab3488308ddd0e9a2957e758a3898fb2a/juce/app/Vban.h)
sends one 48-frame little-endian PCM24 packet per stream and tick. Frame
counters align the streams through reordering and wrap. DriftOS sends at
44.1 kHz. The receiver also accepts 48 kHz. DriftOS sends Master first,
then the four track groups in ascending order, then Buses. DriftNet maps
by name even when the packets arrive out of order.

| Stream | DriftNet channels |
| --- | --- |
| SP16-T01-04 / SP16-T05-08 | 1–8 / 9–16 |
| SP16-T09-12 / SP16-T13-16 | 17–24 / 25–32 |
| SP16-MASTER | 33–34 |
| SP16-BUSES | 35–40, FX return, phones, dry input |
| SP16-OUTS alone | 1–8, first pair mirrored to 33–34 |

Use `--split --buses --stereo --vban` for the profile. The default bind
address is 0.0.0.0. For a single named stream add `--vban-stream=Stream1`.
This path accepts 1–8 channels of PCM16/24/32 or float32 in blocks up to
256 frames and 1,436 data bytes. It converts to 24-bit audio and groups
frames into 48-frame blocks. Stop or change of source discards any
incomplete final block. Specify `--source` to restrict the sender IP.

Auto discovery uses the same challenge and lease on UDP 52167 with the
distinct word `DRIFTNETVBAN1`. Native capability requests and repair packets
are disabled on VBAN. Plain VBAN senders and receivers use a direct IP
address or multicast. With a blank stream name and no source filter,
`--vban-identify` enables local PING0 replies for Emberline **SEND TO**.
Use the default unicast bind to receive broadcast requests. Replies carry
the name DriftNet and the request counter, at most twice a second. They
never select an audio source. Multicast disables replies.

After building the test sender and release receiver, run
`python3 proof/loopback.py --vban --file --seconds 4 --latencies 2 8`.
The independent test sender also accepts `-V` for the six-stream profile.

## Record on a Mac

[Download DriftNet for Mac](https://github.com/hdslave/DriftNet/releases/latest).
One installer includes the app and the **DriftNet SP-16** CoreAudio device.
The [setup guide](https://github.com/hdslave/DriftNet/blob/main/mac/README.md)
covers installation, Auto discovery and DAW input assignments.

The direct link uses two track streams and an optional bus stream at 48 kHz,
or five streams with [stereo tracks](#stereo-tracks). It needs
no clock server. [External synchronization](#clock-and-session-descriptions)
is optional. Physical SP-16 latency and AES67 interoperability still need
validation. Use a trusted wired LAN. The streams are unencrypted.

## Command-line receiver

Use an isolated wired network or a direct Ethernet cable with both endpoints
on the same IPv4 subnet. Audio is unencrypted. Use the Mac's Ethernet IPv4
address as the destination to keep the stream off unrelated interfaces.

1. Build the Mac receiver from this directory and list the devices.

   ```sh
   cargo build --manifest-path rx/Cargo.toml --locked --release --features live
   rx/target/release/driftnet-rx --list-devices
   ```

2. Start the receiver. For a first check, use `--silent` to run the CoreAudio
   callback without making a sound. Omit `--silent` for monitoring.

   ```sh
   rx/target/release/driftnet-rx --split --group 0.0.0.0 --live --silent --latency-ms 5
   ```

3. In a DriftOS build that includes the sender, set `driftnet=<Mac Ethernet IPv4>`
   and optionally `driftnet_interface=eth0` in the launch configuration. Replace
   the placeholder with the actual address. The SP-16 defaults to Auto
   discovery. An explicit destination overrides the Utility setting and
   sends directly without an Auto selection. The same options work as
   command-line arguments prefixed with `--`. Use the
   normal sampler engine. The standalone diagnostic test tone bypasses it.

4. Play all tracks, exercise track mutes, change screens and watch the
   counters. Use Ctrl-C to stop. See the [measurement guide](docs/link.md)
   for timing, loss handling and checks. To test a running sender with
   all tracks active, stop the receiver and run `python3 proof/tune.py`.
   This silently compares 5, 4, 3 and 2 ms twice each.

The original layout carries post-fader mono tracks in numerical order. Stereo
sources are folded down using (L + R) / 2. The stereo layout below keeps them. This feed excludes master processing, send
returns and the physical output level. The track mute and global mute apply.

### Optional stereo buses

The two original track flows keep their channel numbers. With compatible
DriftOS and DriftNet builds, Auto can also deliver these stereo pairs.

| Inputs | Signal |
| --- | --- |
| 17–18 | Master, post DSI by default. Choose **Network Master → Pre DSI** in DriftOS for the signal entering the master insert. |
| 19–20 | Send FX return after processing and return level |
| 21–22 | Headphone mix including cue and preview |

For manual IP or multicast, set **Utility → Audio → Network Audio → Stereo Buses**
to **On** in DriftOS. Add `--buses` to the receiver's `--split` command.
Use `--live --multichannel` with 22 outputs, or `--live --preview --bus master`
with a stereo device. Use `fx` or `phones` in place of `master` to listen to
the other pairs. Capture with `--buses` writes 22 interleaved channels.

### Stereo tracks

With **Utility → Audio → Network Audio → Stereo Tracks** on **Auto** (or **On**
for manual routes), DriftOS sends every track as its own left and right
channels, without folding them down, and adds the unit's dry input. It sends the
engine's own 44.1 kHz samples and the receiver converts them to the device's rate.
Add `--buses --stereo` to the receiver for 40 channels.

| Inputs | Signal |
| --- | --- |
| 1–32 | Track *n* left on input 2*n*−1, right on 2*n* |
| 33–34 | Master |
| 35–36 | Send FX return |
| 37–38 | Headphone mix |
| 39–40 | Dry INPUT L/R, before any effect |

No released DriftOS build sends this layout yet. DriftOS 0.0.6-alpha sends the
two mono track streams.

A sender without the stereo layout still plays, with each track the same on
both sides and the input silent. `--track 7` monitors track 7 in stereo and
`--preview --bus input` the input. Permit UDP 5010 and 5012 as well. All five
flows need about 45 Mbit/s on the wire, which the SP-16's 100 Mbit/s link
carries. Add `--repair` to rebuild lost packets from a sixth flow on UDP 5014,
for about 54 Mbit/s in all. See [stereo tracks](docs/link.md#stereo-tracks).

## Routing

With the split live receiver, add `--latency-ms 4 --max-latency-ms 8` to
start at 4 ms and let the reserve grow for the session. It adds 1 ms when a
callback leaves less than 1 ms queued, before anything is lost, and after a
late packet on any port. An interruption adds 2 ms. It grows at most once per
second. Stopping the sender and lost packets do not count, nor does a source
that stood still: its packets stay late by the pause instead of catching up.
Omitting
`--max-latency-ms` selects a fixed reserve.

Append `--device "name substring"` to choose an output. The receiver uses its
current sample rate and defaults to its current buffer size. Use an F32 device.
With 16 or more outputs, tracks go to channels 1–16. `--stereo` needs 40
outputs, or a two-channel device. With 2–15 outputs the first stereo pair gets
the average of the tracks. Extra outputs are silent.

- On a two-channel device, `--preview` mixes the tracks at one quarter of
  their summed level and rounds off peaks above 0.75. Start with low volume.
- Use `--track 7` to monitor track 7, in stereo with `--stereo`.
- Use `--multichannel` to require 16 separate outputs, 22 with `--buses` or 40
  with `--stereo`. A DAW needs a multichannel
  loopback device or an interface with internal routing. This CLI does not
  install a virtual audio driver.
- Capture the network samples before resampling with the following command.
  Import as 48 kHz, 16 interleaved channels, signed 32-bit little endian.
  With `--stereo` there are 40 channels, at 44.1 kHz from a native sender.
  The top 24 bits contain the received samples. The output file is replaced.

  ```sh
  rx/target/release/driftnet-rx --split --group 0.0.0.0 --seconds 60 -o tracks.raw
  ```

For multicast, use `driftnet=239.16.0.16`. On the SP-16 this selects `eth0`
unless you set `driftnet_interface`. On the Mac replace `--group 0.0.0.0` with
`--group 239.16.0.16 --interface <Mac Ethernet IPv4>`. Permit UDP ports
5004 and 5006, plus 5008 for the buses, 5010 and 5012 for stereo tracks and 5014 for repair
packets. All streams use the same destination.

## Clock and session descriptions

The track flows carry eight channels each and the optional bus flow carries
six. All use 24-bit samples at 48 kHz, 48 frames per packet and matching
RTP timestamps. For session descriptions, run
`python3 tools/sdp.py --source <sender IPv4> --destination <destination IPv4> --out out/sdp`.
Append `--buses` for the third SDP file. Without clock arguments this makes no PTP claim.

For an external PTPv2 setup only, the sender's system UTC clock must already
be disciplined by that grandmaster. Set DriftOS `driftnet_tai_offset` to the
actual TAI minus UTC offset in seconds and generate the SDP files with
`--grandmaster <eight-octet-hyphenated-ID> --domain <number>`. This aligns
the 48 kHz RTP grid to TAI with zero media-clock offset. The sender does not
provide a PTP daemon, verify lock or discover the grandmaster. The Mac receiver
remains asynchronous. See [RFC 7273](https://www.rfc-editor.org/rfc/rfc7273.html#section-5.5).

## Development

The original [single-flow protocol](docs/protocol-v0.md) remains the default
when `--split` is omitted. `tx/` is the standalone test source. The actual
engine tap and sender are in DriftOS. See [tests and tuning](docs/link.md)
for local loopback and Docker checks. The Mac app controls routing and metering.
Mix the individual tracks in the DAW.

## License

The DriftNet protocol code is MIT OR Apache-2.0. See LICENSE-MIT and LICENSE-APACHE.
DriftOS is a separate project with its own license.

Made and maintained by [hdslave](https://github.com/hdslave).
