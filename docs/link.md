# Measuring the DriftNet link

[DriftOS](https://github.com/hdslave/DriftOS) sends DriftNet audio from the SP-16.
[DriftNet](https://github.com/hdslave/DriftNet) receives the streams on
the Mac and routes the tracks to the DriftNet SP-16 device.

## Automatic selection

Auto works on one IPv4 broadcast domain. Use a trusted LAN. The return
challenge checks reachability. It provides no user authentication or
encryption. With no existing address the SP-16 can use its system DHCP
client to add a temporary address. The Mac uses its existing network settings.

The control protocol uses ASCII datagrams with single spaces and no line
ending. The Mac binds UDP 52167. The SP-16 uses one ephemeral port on the
wired address. Each side replies to the source address and port. Both
identifiers below are 16 lowercase hex digits.

| Message | Direction and action |
| --- | --- |
| `DRIFTNET1 SP16 id` | The available unit broadcasts once per second. |
| `DRIFTNET1 SELECT id` | The Mac requests this unit after opening the required media ports and starting the device callback. |
| `DRIFTNET1 OFFER id key` | The unit reserves the peer for two seconds and sends its random challenge. |
| `DRIFTNET1 BUSY id` | Another peer holds the reservation or stream. |
| `DRIFTNET1 BUSES key` | The Mac requests the third flow before PLAY and on renewal. This optional message cannot start or renew a lease. |
| `DRIFTNET1 STEREO key` | The Mac requests the stereo layout: true L/R tracks, and with BUSES the dry input on the bus flow. Same timing and limits as BUSES. |
| `DRIFTNET1 NATIVE key` | The Mac accepts the stereo layout at the engine's own 44.1 kHz. Sent with STEREO, which an older sender goes by. |
| `DRIFTNET1 REPAIR key` | The Mac asks for a repair packet with every tick. Only for the native stereo layout. Same timing and limits as BUSES. |
| `DRIFTNET1 PLAY key` | The Mac confirms, then renews about once per second. Each PLAY holds the stream for four seconds, so a late renewal does not interrupt it. The unit streams to the validated peer. |
| `DRIFTNET1 STOP key` | The Mac releases the stream. Four seconds without renewal also release it. |

DriftNet 0.5.1 and the DriftOS builds after it use the word `DRIFTNET1`.
Earlier releases used another word. A current SP-16 broadcasts its
announcement under both, and a current Mac answers a unit in the word the unit
used, so current and earlier versions still find each other. No other part of
the protocol changed with the word.

The app passes `--source` to the receiver so only the selected address can
prime a flow or update its timeline. The unit pauses announcements
and address scans during a take. The audio callback never runs discovery,
DHCP, resampling or networking.

## Track and bus flows on one timeline

| Inputs | UDP | Encoding | Packet duration | Payload |
| --- | --- | --- | --- | --- |
| 1–8 | 5004 | RTP PT 96, L24/48000/8 | 1 ms | 1152 bytes |
| 9–16 | 5006 | RTP PT 96, L24/48000/8 | 1 ms | 1152 bytes |
| 17–22 (optional) | 5008 | RTP PT 96, L24/48000/6 | 1 ms | 864 bytes |

The bus payload contains master L/R, post-FX return L/R and headphone L/R
in that order. The network master defaults to the output of the master
DSI insert. Pre DSI taps its input. The selector leaves local audio, XY
and the other network channels unchanged. Global mute affects every channel.

DriftOS **Stereo Buses → Auto** enables this flow on request. Older peers
can keep using PLAY alone. Manual routes require **On**. The CLI uses
`--split --buses` for 22 channels and `--split` for 16. The test sender
uses `-s -B` for 22. Add `-H` to drop only the bus flow for nine seconds.

In split mode each packet contains the 12-byte RTP v2 header and 48 frames
of interleaved big-endian samples. The first packet has the marker bit set.
All flows have distinct SSRCs, aligned timestamps and a common
48 kHz sample clock. Each RTP timestamp advances by 48 modulo 2^32.
Each tick uses the same 16-bit sequence number on all three ports. Relative
to the lower track SSRC, the upper track SSRC flips bit 31 and the bus SSRC
flips bit 30. The receiver checks bus sequence, timestamp and SSRC against
a track flow. A bus packet cannot start or reset the track timeline.
Uncompressed audio takes 18.432 Mbit/s for 16 channels or 25.344 Mbit/s for
22 before headers.

### Stereo tracks

In the stereo layout every track arrives as its own left and right
channels, taken after its insert, pan, fader and mute. Nothing is folded
down or rebuilt. The bus flow also carries the unit's dry input.

The layout exists at two rates. At the **native** rate (payload type 98) the
packets and the RTP clock count the engine's own 44.1 kHz samples, sent
unchanged as 24-bit values as soon as each engine block is ready. The sender has
no converter, no drift correction and no packet deadlines. The receiver's
converter, which follows the Mac's clock anyway, also changes the rate, so the
sound is converted once. At **48 kHz** (payload type 97) the sender converts
first. DriftOS uses it for receivers that ask only for STEREO and with an external
clock. In simulation the native rate takes about 1.8 ms off the delay
from engine to device, with no more dropouts at the same reserve.

| Inputs | UDP | Encoding | Payload | Channels in order |
| --- | --- | --- | --- | --- |
| 1–8 | 5004 | RTP PT 98, L24/44100/8 | 1152 bytes | tracks 1–4: L1 R1 L2 R2 L3 R3 L4 R4 |
| 9–16 | 5006 | RTP PT 98, L24/44100/8 | 1152 bytes | tracks 5–8 |
| 33–40 (optional) | 5008 | RTP PT 98, L24/44100/8 | 1152 bytes | master L/R, FX return L/R, phones L/R, input L/R |
| 17–24 | 5010 | RTP PT 98, L24/44100/8 | 1152 bytes | tracks 9–12 |
| 25–32 | 5012 | RTP PT 98, L24/44100/8 | 1152 bytes | tracks 13–16 |

The dry input is the unit's INPUT L/R as the converter delivers it: before
the sampler's limiter, monitoring, effects and mutes. Global mute silences
tracks and buses but not the input. DriftOS processes each 64-frame engine
block with the input frames the converter delivered during the block before
it, so in any packet the input is one engine block (about 1.45 ms at
44.1 kHz) older than the tracks and buses.

At 48 kHz the table is the same with PT 97 and L24/48000/8.

The payload type marks the layout and rate, and each value keeps its meaning:

| PT | Layout | Requested with |
| --- | --- | --- |
| 96 | Mono at 48 kHz: tracks 1–8 on 5004 and 9–16 on 5006, plus the optional six-channel bus flow on 5008 | PLAY; BUSES adds 5008 |
| 97 | Stereo at 48 kHz: the channels and ports in the table above, in that order | STEREO; BUSES adds 5008 |
| 98 | Stereo at 44.1 kHz, the engine's own samples: the same channels, ports and packet size | NATIVE; BUSES adds 5008 |
| 99 | Repair packet on 5014 for a PT 98 tick, described below | REPAIR |

A different arrangement of channels, ports, rate or packet size never
reuses these values. It gets a new payload type and its own request word, so in
Auto a sender uses it only for a receiver that asked for it. A receiver
rejects a payload type it does not know instead of guessing at its
channels.

A session uses one layout on every flow and changes it only with a new
SSRC, which restarts the receiver.
A receiver without `--stereo` rejects PT 97 and 98 packets as invalid instead of
reading L/R pairs as mono tracks. Older senders use PT 96 on 5004 and 5006
and a six-channel bus. A stereo receiver plays their tracks the same on
both sides of each pair, leaves the input silent and waits for no other flow.

DriftOS **Stereo Tracks → Auto** selects the stereo layout when the Mac sends
`DRIFTNET1 STEREO key`, at the native rate if it also sends `DRIFTNET1 NATIVE key`.
Manual routes require **On** and use the native rate. Relative to the lower
track SSRC, the 5010 and 5012 SSRCs flip bit 29 and bits 31 and 29.
Sequence numbers and timestamps match the other flows. The sender transmits
the bus, then 5010 and 5012, then 5004 and 5006.

The receiver treats 5010 and 5012 like the bus packet. They can use the
existing reorder window, and after three consecutive misses the other
tracks proceed without them until a matching packet returns. A lost packet
silences only its four tracks for that millisecond. The receiver reports
`missing_frames` for 5010 and 5012. A lost 5004 or 5006 packet silences its
four tracks, as before.

### Repair packets

On a real SP-16 a single packet went missing now and then, up to ten in ten
minutes, with every other packet of the same tick intact. Each one cost
1.1 ms of four tracks. With `DRIFTNET1 REPAIR key` the sender adds one packet
per tick on 5014, after the others. Any one lost packet of the tick is then
rebuilt bit for bit, as soon as the rest has arrived.

| Bytes | Content |
| --- | --- |
| 0–11 | RTP header: PT 99, the tick's marker, sequence number and timestamp, SSRC = the lower track SSRC with bits 30 and 29 flipped |
| 12 | The flows covered, bit *f* for UDP 5004 + 2*f* |
| 13–15 | Zero |
| 16–1167 | The XOR of the covered flows' 1152-byte payloads |

Nothing waits for a repair packet. A complete tick plays at once, and a
missing packet is waited for within the reserve as before, so the repair only
has to arrive in that time. Two losses in one tick, or a lost repair packet,
leave the stream as it was without repair. An original that arrives after it
was rebuilt counts as a duplicate, not as late. The receiver needs `--repair`,
reports `rebuilt_packets`, and works without the packets if 5014 is taken. The
sixth packet brings the link to about 54 Mbit/s on the wire and a tick to 0.59 ms at
100 Mbit/s. The test sender adds it with `-P`; `-X n` drops one packet every
*n* ticks, each flow in turn.

The CLI uses `--split --buses --stereo` for 40 channels: track *n* on
channels 2*n*−1 and 2*n*, then master, FX return, headphones and the dry
input on 33–40. It follows either rate by the payload type. A capture keeps the
stream's rate: import native captures as 44.1 kHz. With `--track` it monitors that track in stereo;
`--preview --bus input` monitors the input. The preview mix sums the left
and right channels separately. The test sender uses `-s -B -N` for the native
rate or `-s -B -S` for 48 kHz; `-K` drops
5010 and 5012 for nine seconds.

At the native rate the five flows carry 42.3 Mbit/s of audio, about 45 Mbit/s on
the wire with RTP, UDP, IPv4 and Ethernet framing (46.08 and 49 at 48 kHz). This fits the SP-16's 100Base-TX link
with room for Web Display and control traffic. A set of
five packets takes about 0.49 ms to serialize at 100 Mbit/s.

The receiver accepts this fixed profile with a shared RTP time base. It does not negotiate arbitrary stream configurations. Use only
one sender per port set and destination. The original v0 test uses one port,
a single 16-channel payload and variable frame counts.

The DriftOS engine runs at 44.1 kHz. When streaming, it copies one 64-frame
post-fader block per track to a bounded single-producer queue. For a native
session a separate worker splits the blocks into 48-frame packets and sends them
at once. Engine blocks longer than 64 frames have their packets spread over the
block's length. The rest of this section describes the 48 kHz layouts, where the
worker converts all active channels together to 48 kHz and sends the packets. In
direct mode the worker paces against the unadjusted local oscillator
(`CLOCK_MONOTONIC_RAW` when available, otherwise `CLOCK_MONOTONIC`).
For each sleep it translates the remaining interval to a monotonic deadline,
then checks the media clock again. Engine and MIDI timing are unchanged.
In external clock mode timestamps count 48 kHz ticks from the TAI epoch modulo 2^32. This mode
requires a separately disciplined UTC system clock and correct offset.
Neither pacing mode changes the unit's clock.

The sender targets one packet per flow per millisecond. Direct unicast
sends all packets back to back in the same worker wake. Multicast
and externally clocked routes space the two track packets half a millisecond
apart. The optional bus packet goes just before the lower tracks, with no
extra wake. All packets for one tick carry the same presentation timestamp. Each subsequent direct pair
advances by 48 samples even if a delayed producer needs a new send deadline.
When enough audio is queued, the worker prepares the next pair during the
previous send's wake-up. It estimates the queue fill at the normal preparation
time so early conversion does not add a buffering target. If audio is still
pending the worker sleeps until the normal preparation slot. If an outstanding
pair is 20 ms overdue, the worker clears old converter history and starts a
fresh stream. Moving a send deadline cannot extend that timeout.
At startup and after a hard reset the sender can trim stale input to the
size of its priming buffer. It reports those blocks separately. A full
tap queue drops network blocks while the engine keeps running. An isolated
local UDP send error increments the error counter and leaves the session
intact. The controller checks for a sustained outage after 64 consecutive
failed sends. A successful send clears that condition.

The receiver polls both ports together. Packets are placed by timestamp.
In Auto, packets from other senders are discarded without ending the
bounded socket drain. Live playout advances the timeline in one-millisecond blocks.
At the reorder limit the network worker can wait for either or both missing
packets when the queued audio leaves enough time. It waits at most 1.25 ms,
or 1.75 ms if the newest pair still awaits its staggered second packet.
It leaves 250 µs for conversion before the predicted callback that needs
the samples. It can count one extra callback only when the ring already
holds enough frames to cover it. Complete pairs still go straight to playout.
No waiting happens in the callback. The controller accounts for sampling
the queue just before each 1 ms push, targeting the requested reserve
after a callback. At startup the first available frames can occupy the end
of a device callback. The prefix is silent, the first sample is retained
and the requested reserve stays queued. File capture commits complete
pairs as a single block. During a receive burst it checks first for a
queued packet that completes the oldest pair, then writes any complete
pairs at the front of the timeline before reading more. This preserves
those frames if a later packet restarts the stream. Capture reports a
failure if packets were late, a gap needed silence or the stream reset.
The partial file is retained.
A missing bus packet can use the existing reorder window. Only the six
(eight with `--stereo`) bus channels are zero-filled if it misses playback. After three consecutive
misses, complete track pairs proceed immediately until a matching bus
packet returns. M6 snapshots with `--stereo` add 40 peaks and, after the
bus counters, packets and missing frames on 5010 and 5012, the number of
rebuilt packets and how often the source stood still.
M3 meter snapshots include 22 peaks, the adaptive reserve
(0 for fixed), accepted bus packets and bus gap frames. The original
16-channel M1/M2 reports are unchanged.

A missing half becomes silence on only its own tracks (eight in the mono
layout, four in the stereo layout) when its reorder window expires. After three consecutive losses on the same port, the receiver
keeps one packet for the staggered return. A complete pair restores normal
reordering. If the returning port is behind, a valid packet that missed
the shortened window but falls within the configured reserve also reopens
the normal window for subsequent packets. The expired packet is discarded.
This lets either group recover while the other tracks keep playing.
If both flows disappear and the device runs out of samples, live playout
counts the missing pairs without queuing the same silence a second time.
It retains a surviving half and clears the rate converter's history at
the gap. File capture still preserves gaps on the recording timeline.
The clock controller counts frames waiting for their partner even after a
complete pair leaves the queue. This keeps a steady delay between ports
from driving the sample rate correction.

Discontinuities have a bounded memory cost. In paired mode the receiver
rejects an off-grid timestamp and remembers the previous source IDs for
100 ms across a source change so delayed packets from the previous session
cannot mix adjacent takes during that interval.
If both start markers are lost, the receiver can also restart after 8 ms
with neither old flow heard, once two consecutive pairs from the new sources
agree on timestamp and sequence progression. An unmarked source change on
only one port cannot interrupt an active partner.
All tracks go through the same rate converter and
clock correction. A lock-free ring separates it from CoreAudio.

## Choosing a buffer

Begin with `--latency-ms 5`. This is a receiver target. Actual latency also
includes the engine period and sender queue, conversion filter delays,
network transport and device buffering. At 48 kHz a callback of 512 frames
spans 10.67 ms. A callback of 64 frames spans 1.33 ms.

1. Check `quantum` on the chosen output. By default the device keeps its
   current setting. If the device supports it, explicitly request
   `--device-frames 128` and then `--device-frames 64`. This can change the
   shared CoreAudio device buffer and affect other applications. Check the
   reported quantum after each change.
2. Run all tracks for at least a minute with an active UI. Use
   `--live --silent --seconds 60` to exercise CoreAudio silently, then
   run the same settings while monitoring at a suitable level.
3. With the device buffer fixed, try 4, 3 and 2 ms. Repeat promising settings
   with the busiest project. Increase the buffer to 8 or 12 ms if necessary.
   Use the lowest repeatable setting with zero missing frames, late packets,
   underruns, overflows and resets. Check that all 16 peaks are active with
   a known signal. An idle channel can legitimately have a zero peak.
4. Measure actual one-way latency by recording the same transient from the
   hardware output and the Mac return against one recording clock. Compare
   the sample positions, allowing for converter and interface delays.

### Repeat the test on your own network

Start the sender with measurable audio on every track. Use a looping
pattern, exercise the display and leave the device buffer fixed. From the
repository root run the following command.

```sh
python3 proof/tune.py --seconds 60 --repeat 2 --latencies 5 4 3 2
```

This runs the silent CoreAudio path twice per setting with the app's worker
scheduling request and meter queue. Each run checks both
packet counts, continuity and activity on all 16 tracks. The logs are kept
under `proof/out/`. The recommended setting must pass every run without
extra clock correction. If every continuous trial needed extra correction,
the tool prints the lowest continuous setting and exits unsuccessfully.
Use `--device-frames 128` or `--device-frames 64` only if you intend to
change the shared CoreAudio buffer. The tuner checks the reported period
against the request. Omit the option to keep the device setting.
To check a larger receiver buffer, supply `--latencies 12 8 5`.
For multicast, also supply
`--group 239.16.0.16 --interface <Mac Ethernet IPv4>`. Use `--device` to
select a specific output. Check the sender's shutdown report separately.

## Reading the reports

- `packets` reports the accepted packet count on each port. A difference of
  one at the end of a timed run can be an in-flight pair. `missing_flow_frames`
  counts frames per absent flow at playout. Divide by 48 for full missing
  packets in the paired profile. When live monitoring joins a running stream
  between the two sends, `leading_partial=true` reports that playout began
  at the next complete pair after waiting for reordering. This only applies
  to an unmarked trailing half at startup. File capture retains partials.
- `interval_error_us` reports p99, p99.9 and maximum absolute packet interval
  error relative to RTP time, calculated separately per flow then combined.
  These values include receive scheduling. They cannot measure one-way delay.
- `fifo` is the ready-to-play device frame count, `reorder` counts network
  frames awaiting assembly, and `ratio` is the device-to-network rate ratio
  including drift correction. `under` counts short callbacks after priming.
  `overflow` is a queue reset to shed excess latency. A soft limit has
  to be exceeded for 12 consecutive 1 ms packets while the device is
  servicing callbacks. A delayed callback can catch up when it resumes.
  A full ring always triggers immediate recovery. This adds no buffering
  to normal playout.
- Normal clock correction stays within ±0.1%. If the smoothed queue error
  exceeds 1.5 ms, the receiver can lower the conversion ratio by up to
  0.98% or raise it by up to 1% to protect continuity. This can affect pitch.
  `peak_ppm` is the maximum absolute correction in parts per million.
  The correction measures all audio between the network and the device,
  including the part of the current device period still to be played, so
  the size of the device buffer does not modulate the pitch.
  `catchup_ms` counts input milliseconds outside the normal range in either
  direction.
  If this keeps climbing, check both clocks before relying on the link.
  Raw file capture bypasses this correction.
- The sender's shutdown report includes the real scheduling grant, send
  deadline error per packet, queue drops, restarts and socket errors.
  `clock` reports the timing source and `prepared_early` counts pairs
  prepared without a separate wake-up. `trimmed` counts old source blocks
  discarded during priming. `rebases`
  counts direct-mode schedule changes while waiting for audio. If it lost audio
  before transmission, more receiver buffering cannot restore that audio.

## Reproducible checks

From the repository root with a C compiler, Python 3 and Rust installed:

```sh
make -C tx
cargo build --manifest-path rx/Cargo.toml --release --locked --features live
cargo test --manifest-path rx/Cargo.toml --release --locked --features live
python3 proof/loopback.py --file --seconds 15 --latencies 5
python3 proof/loopback.py --coreaudio --seconds 60 --latencies 5 4 3 2
python3 proof/loopback.py --seconds 60 --latencies 5
```

The first loopback compares every captured byte with the original test
signal. The second opens the default output, runs the real callback and
zeros its final output. The last uses a 48-frame timer and all 16 output
channels. It can underrun if the timer thread is descheduled. No soundcard
is opened in that test. The harness exits nonzero if any trial fails.

To compare receiver settings independently of host scheduling, run

```sh
cargo test --manifest-path rx/Cargo.toml --release --locked jitter_sweep -- --ignored --nocapture
```

The sweep simulates 66 seconds per setting at 48 kHz with 64- and 128-frame
callbacks, both simultaneous packets and 500 µs spacing. The
standalone split test sender uses the same 500 µs spacing. The sweep
injects packets up to 3.1 ms late and counts discontinuities
and incorrect track levels. It prints results even for undersized buffers.
The regular tests require clean output at 4 and 5 ms for both callback sizes.
They include an isolated 3.1 ms delay on one port as well as delayed bursts.
A separate loss test removes packets from one flow and verifies continuity
on the other at callback sizes of 64, 128 and 512 frames.

The Docker v0 proof uses `./proof/run-proof.sh` with the selected Docker
context. It creates a unique network and output directory, removes its
containers and network, and preserves the logs and raw files in `proof/out/`.
All the loopback tests use generated audio. None validates the SP-16's
physical Ethernet, analog audio or synchronization to a PTP grandmaster.
