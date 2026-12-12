# Spante

Stream all 16 TORAIZ SP-16 tracks over wired Ethernet from a Spante-enabled
DriftOS build to a Mac. The Mac receiver can monitor the mix on stereo outputs,
solo one track, feed 16 discrete outputs, or save a 16-channel file.

The direct link uses RTP/L24. It needs no clock server. The paired stream format
supports an externally synchronized sender, with the clock requirements described
[below](#clock-and-session-descriptions). AES67 interoperability and physical
SP-16 latency still need validation.

## Direct link

Use an isolated wired network or a direct Ethernet cable with both endpoints
on the same IPv4 subnet. Audio is unencrypted. Use the Mac's Ethernet IPv4
address as the destination to keep the stream off unrelated interfaces.

1. Build the Mac receiver from this directory and list the devices.

   ```sh
   cargo build --manifest-path rx/Cargo.toml --locked --release --features live
   rx/target/release/spante-rx --list-devices
   ```

2. Start the receiver. For a first check, use `--silent` to run the CoreAudio
   callback without making a sound. Omit `--silent` for monitoring.

   ```sh
   rx/target/release/spante-rx --split --group 0.0.0.0 --live --silent --latency-ms 5
   ```

3. In a DriftOS build that includes the sender, set `spante=<Mac Ethernet IPv4>`
   and optionally `spante_interface=eth0` in the launch configuration. Replace
   the placeholder with the actual address. The sender defaults to off. The
   same options work as command-line arguments prefixed with `--`. Use the
   normal sampler engine. The standalone diagnostic test tone bypasses it.

4. Play all tracks, exercise track mutes, change screens and watch the
   counters. Use Ctrl-C to stop. See the [measurement guide](docs/link.md)
   for timing, loss handling and checks. To test a running sender with
   all tracks active, stop the receiver and run `python3 proof/tune.py`.
   This silently compares 5, 4, 3 and 2 ms twice each.

The wire carries post-fader mono tracks in numerical order. Stereo sources
are folded down using (L + R) / 2. This feed excludes master processing, send
returns and the physical output level. The track mute and global mute apply.

## Routing

Append `--device "name substring"` to choose an output. The receiver uses its
current sample rate and defaults to its current buffer size. Use an F32 device.
With 16 or more outputs, tracks go to channels 1–16. With 2–15 outputs the first
stereo pair gets the mono average. Extra outputs are silent.

- Use `--track 7` to monitor track 7 on both sides.
- Use `--multichannel` to require 16 separate outputs. A DAW needs a multichannel
  loopback device or an interface with internal routing. This CLI does not
  install a virtual audio driver.
- Capture the network samples before resampling with the following command.
  Import as 48 kHz, 16 interleaved channels, signed 32-bit little endian.
  The top 24 bits contain the received samples. The output file is replaced.

  ```sh
  rx/target/release/spante-rx --split --group 0.0.0.0 --seconds 60 -o tracks.raw
  ```

For multicast, use `spante=239.16.0.16`. On the SP-16 this selects `eth0`
unless you set `spante_interface`. On the Mac replace `--group 0.0.0.0` with
`--group 239.16.0.16 --interface <Mac Ethernet IPv4>`. Permit UDP ports
5004 and 5006 on that interface. Both streams use the same destination.

## Clock and session descriptions

Each flow carries eight channels at 48 kHz and 24 bits, with 48 frames per
packet. Both have the same RTP timestamps. For session descriptions, run
`python3 tools/sdp.py --source <sender IPv4> --destination <destination IPv4> --out out/sdp`.
Without clock arguments this makes no PTP claim.

For an external PTPv2 setup only, the sender's system UTC clock must already
be disciplined by that grandmaster. Set DriftOS `spante_tai_offset` to the
actual TAI minus UTC offset in seconds and generate the two SDP files with
`--grandmaster <eight-octet-hyphenated-ID> --domain <number>`. This aligns
the 48 kHz RTP grid to TAI with zero media-clock offset. The sender does not
provide a PTP daemon, verify lock or discover the grandmaster. The Mac receiver
remains asynchronous. See [RFC 7273](https://www.rfc-editor.org/rfc/rfc7273.html#section-5.5).

## Development

The original [single-flow protocol](docs/protocol-v0.md) remains the default
when `--split` is omitted. `tx/` is the standalone test source. The actual
engine tap and sender are in DriftOS. See [tests and tuning](docs/link.md)
for local loopback and Docker checks. Windows output and a graphical mixer
remain untested or unimplemented.

## License

Spante is MIT OR Apache-2.0. See LICENSE-MIT and LICENSE-APACHE.
DriftOS is a separate project with its own license.
