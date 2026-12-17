# DriftNet wire protocol v0

For DriftOS and DriftNet, use the [two-stream protocol](link.md).
This page describes the original single-stream test format.

Minimal license-free transport for 16 SP-16 tracks to a desktop receiver.
Deliberately not AES67 (no PTP, no SAP, no discovery), but the packet shape is
RTP + L24 so Wireshark decodes it and a future revision can grow PTP/SAP toward
standard receivers without changing the audio packing.

## Transport

- UDP multicast, group `239.16.0.16`, port `16160`, one flow, always 16 channels.
- No discovery, no negotiation, no control protocol in v0. The receiver joins
  the group and listens; everything else is fixed by this document.

## Packet format

12-byte RTP header (RFC 3550) + L24 payload (RFC 3190):

```
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|V=2|P|X|  CC   |M|     PT      |       sequence number         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                           timestamp                           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|              synchronization source (SSRC) identifier         |
+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
|                            payload ...                        |
```

- `V=2`, `P=0`, `X=0`, `CC=0`. `M` (marker) SHOULD be set on the first packet
  after a stream start/restart, else 0.
- `PT=96` (dynamic; the value carries no meaning in v0 beyond "DriftNet audio").
- `sequence number`: increments by 1 per packet, for loss detection.
- `timestamp`: sample count of the first frame in the packet on the sender's
  audio clock (48 kHz). Wraps mod 2^32; receivers MUST compare with wrapping
  arithmetic.
- `SSRC`: random per sender boot. A change means "new stream, resync".
- Payload: interleaved big-endian 24-bit samples, ch0..ch15 per frame
  (frame = 48 bytes). Sample count per packet is NOT fixed by this spec —
  receivers MUST derive it from the UDP length — but senders SHOULD use 24
  frames (0.5 ms, 1164 bytes on the wire, comfortably inside 1500-byte MTU).

## Audio

- 48 kHz, 16 channels, 24-bit. The sender's audio clock is the only clock;
  there is intentionally no PTP in v0.
- Transmitters reducing wider sources to 24-bit SHOULD TPDF-dither. (Test
  signals with ≤16 significant bits round-trip bit-exactly without dither.)

## Receiver behavior (normative for `rx/`)

- Join the group, filter by SSRC, order by sequence/timestamp.
- Buffer by timestamp; a packet arriving later than its playout time is dropped
  and counted. Missing packets render silence in v0 (concealment is future work).
- Resample the 16 channels as one group to the local output clock (no per-track
  drift allowed). Any packetization the sender emits must play correctly.
- Report, at minimum: packets received/lost/late, current buffer depth, resample
  ratio. (These feed the UI meters later.)

## What v0 leaves out (on purpose)

PTP/media-clock sync, SAP announcements, remote discovery, control (mute/solo
would be a second channel), encryption, redundancy, anything beyond 16ch/48k.
Each gets its own spec revision when a real use case demands it.
