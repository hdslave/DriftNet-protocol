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

1. Connect the SP-16 and Mac by Ethernet on the same IPv4 subnet.
   Choose the wired address under **Ethernet input**. If several interfaces
   appear, match the IP shown in macOS Network settings. Permit UDP 5004
   and 5006 for the receiver. Keep this unencrypted stream on a trusted LAN.
2. In DriftOS open **UTILITY → AUDIO → NETWORK AUDIO**. Turn **SPANTE 16 TRACKS**
   off before editing the four numbers of the Mac IP. Then choose **MAC IP**.
   For multicast choose **MULTICAST** on both ends and select the wired
   interface on the Mac. An explicit `spante=` launch setting locks the
   destination on the SP-16. Remove it to use the menu.
3. Select **DAW · 16 channels → Spante 16** and **Start routing**.
   Check the 16 meters while playing. They show network audio before
   conversion. Use only one sender and one app feeding the virtual device.
4. Choose **Spante 16** for the DAW input and your physical interface for
   monitoring. Use 48 kHz and arm separate mono tracks with inputs 1–16.
   Grant audio input access to the DAW if prompted. Do not send the master
   back to the virtual device. Other applications playing into the virtual
   device will be mixed into the recording.
5. For a DAW with a single device selector, use a macOS aggregate device
   containing Spante 16 and the monitoring interface. Set both to 48 kHz
   and check how the aggregate numbers its input channels. Keep Spante
   itself pointed at Spante 16.

In FL Studio, use the input and output selectors under **Audio settings**.
Use each Mixer insert's mono input menu for a separate track.
See [Image-Line's audio settings](https://www.image-line.com/fl-studio-learning/fl-studio-online-manual/html/envsettings_audio.htm).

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
  generated tones on local UDP 5004/5006, checks meter activity and restarts
  the helper. Stop other Spante receivers first. The test source requests
  periodic scheduling. Append `--ordinary-source` to exercise a normal
  user-interactive sender. No device buffer setting is changed.
- After installation, verify the actual DAW input with a known 16-track
  project, first one track at a time and then together. Confirm that
  muting one strip silences only its matching DAW channel. Measure one-way
  latency against a recording clock shared by the reference and return.

Quit Spante and audio applications before removing both installed items
listed above. Restart macOS for CoreAudio to reload its devices.
See [Apple's Audio Server plug-in guide](https://developer.apple.com/documentation/coreaudio/creating-an-audio-server-driver-plug-in).
