# Spante for Mac

The package installs two parts of the same application.

| Installed item | Purpose |
| --- | --- |
| `/Applications/Spante.app` | Receives paired Ethernet audio and shows channel levels and timing. The receiver runs as an embedded helper while the route is active. |
| `/Library/Audio/Plug-Ins/HAL/Spante16.driver` | Publishes one CoreAudio device with 16 outputs feeding 16 inputs at 48 kHz. |

No background service, third-party loopback utility, kernel extension or
network access from the audio driver is required. The installer includes no
scripts that restart audio or change system defaults. Installing the shared
device requires local administrator approval. Restart macOS before using
the device, then click **Refresh devices** if needed. Local builds are ad hoc
signed and the package is unsigned. System policy can prevent loading them.

## Recording

1. Connect the SP-16 and Mac to the same trusted IPv4 subnet. Use Ethernet
   on both for consistent timing. In a compatible DriftOS build, **UTILITY →
   AUDIO → NETWORK AUDIO → SPANTE 16 TRACKS** defaults to **AUTO**.
2. Open **Spante** and allow local network access. Under **Auto**, select
   the SP-16. With **Spante 16** and the current device buffer the stream
   starts immediately. A different output or buffer requires **Start routing**.
   The meters show network audio before conversion.
3. Choose **Spante 16** for the DAW input and your physical interface for
   monitoring. Use 48 kHz and arm separate mono tracks with inputs 1–16.
   Grant audio input access to the DAW if prompted. Do not send the master
   back to the virtual device. Other applications playing into the virtual
   device will be mixed into the recording.
4. For a DAW with a single device selector, use a macOS aggregate device
   containing Spante 16 and the monitoring interface. Set both to 48 kHz
   and check how the aggregate numbers its input channels. Keep Spante
   itself pointed at Spante 16.

In FL Studio, use the input and output selectors under **Audio settings**.
Use each Mixer insert's mono input menu for a separate track.
See [Image-Line's audio settings](https://www.image-line.com/fl-studio-learning/fl-studio-online-manual/html/envsettings_audio.htm).

## Finding the SP-16

Auto needs UDP 52167 for discovery and control and UDP 5004 and 5006 for
audio. Check [local network access](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)
and firewall permissions if the unit is missing. Guest Wi-Fi, separate
VLANs and some access points block broadcasts. Use a trusted LAN. Any
local peer that can complete the handshake can request the stream.
There is no encryption or user authentication.

DriftOS sends one short announcement per second while available. The app
waits for its audio device and both sockets, then confirms the selected
unit by unicast. The sender streams to one Mac. The Mac filters both audio
ports by source IP. Stop releases the connection. A lost Mac expires after
four seconds without renewal. Select the unit again after a reboot or
address change. Use **OFF** on the SP-16 to disable discovery and audio.

For manual routing, select **Mac IP** in Spante. In DriftOS select **OFF**,
enter the four numbers from the Mac's Ethernet interface and switch to
**MAC IP**. Alternatively, choose **Multicast** at both ends and select
the wired interface on the Mac. Click **Start routing**. A launch override
such as `spante=off` locks the DriftOS setting until removed.

## Latency and recovery

The **Reserve** setting controls the Mac receive queue. **Device** can
request a CoreAudio buffer size for the selected device. **Current** preserves
the existing size. A specific size can change a shared device and remain in
effect afterwards. The actual frame count appears below the meters. At 48 kHz,
64 frames span 1.33 ms, 128 span 2.67 ms and 512 span 10.67 ms. Total latency
also includes the SP-16 audio period, sender buffering, resampling, Ethernet
and the DAW's monitors and effects.

The app requests a time constraint for its live network worker. The meter
reporter uses a two-slot queue and skips updates under load. The CoreAudio
callback never waits for network data. A shared sample clock aligns every
track. The virtual device matches writes and reads by sample position and
returns silence for an unwritten position. Its storage for past sample
positions does not impose a fixed playback delay.

Try 5 ms first. Check the counters throughout a busy take. Use 8 or 12 ms
if necessary. Try a smaller buffer only after repeatable clean runs.
A scheduling stall longer than the available audio can cause a gap at any
setting. Stop and restart to clear cumulative counters. See the
[measurement guide](../docs/link.md) for clock and packet diagnostics.

## Verification and removal

- `mac/build.sh` builds for the current Mac architecture, tests the actual
  driver bundle in a local host and runs a simulated receive-to-driver path.
  It then builds the installer. This does not load a system device.
- `mac/test.sh 5` tests silent CoreAudio playout for 15 seconds with 16
  generated tones, local discovery on UDP 52167 and media on UDP
  5004/5006. It checks selection, renewals, meter activity, Stop and helper
  restart. Use `--stall-ui` to hold the test UI for 4.5 seconds. Stop other
  Spante receivers first. The test source requests
  periodic scheduling. Append `--ordinary-source` to exercise a normal
  user-interactive sender. No device buffer setting is changed.
- After installation, verify the actual DAW input with a known 16-track
  project, first one track at a time and then together. Confirm that
  muting one strip silences only its matching DAW channel. Measure one-way
  latency against a recording clock shared by the reference and return.

Quit Spante and audio applications before removing both installed items
listed above. Restart macOS for CoreAudio to reload its devices.
See [Apple's Audio Server plug-in guide](https://developer.apple.com/documentation/coreaudio/creating-an-audio-server-driver-plug-in).
