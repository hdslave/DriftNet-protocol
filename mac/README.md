# Spante for Mac · 0.3.3

Record 16 separate mono tracks from a TORAIZ SP-16 in a Mac DAW over
Ethernet. One installer includes the receiver and its **Spante 16** virtual
audio device. A single SP-16 can feed one Mac in Auto mode.

## Updating from 0.3.1 or 0.3.2

Quit Spante and your DAW. Install the 0.3.3 package over the previous
version, restart the Mac once and keep the same DAW assignments. In
Finder, select **Applications → Spante**, press **Command-I** and check
that the version is **0.3.3**.

The Mac update works with existing DriftOS builds that support Spante
Auto. It prevents a network outage from adding a second stretch of
silence after the output buffer drains. It also keeps audio from the
previous connection out of a restarted stream. Audio lost during an
interruption stays missing. Check the recording before continuing a take.

For the matching sampler fix, use a DriftOS build containing
[the sender update](https://github.com/hdslave/DriftOS/commit/ab227e72eabbb120ebecfcf69e00a1b7faa650ac).
After a long mixer stall, the sender discards stale samples and starts
a fresh stream. The Mac installer leaves the SP-16 unchanged.

## Before installing

- Use an **Apple silicon Mac with macOS 14 or newer** for the downloadable
  package. Check **Apple menu → About This Mac**. The package is arm64.
- Use a [DriftOS build with Spante Auto](https://github.com/hdslave/DriftOS)
  on the SP-16. Check for **UTILITY → AUDIO → NETWORK AUDIO → SPANTE 16 TRACKS**.
  If the row is absent, the sampler build lacks this feature. Installing
  the Mac package does not change your sampler. Stock SP-16 software
  cannot send these streams.
- Use one trusted wired LAN with both devices on the same IPv4 subnet.
  A router with DHCP is the simplest starting point. Use a USB Ethernet
  adapter if your Mac needs one. Wi-Fi can add jitter or filter discovery.
  Audio is unencrypted. Any local peer that completes the handshake can
  request it. Use **OFF** on shared networks.
- This hardware preview has passed software tests. A physical SP-16,
  installation into the system audio service, live DAW recording and
  one-way latency still need verification. Test before a session.

## Install once

1. Download **Spante-0.3.3-macOS-arm64.pkg** and **SHA256SUMS.txt** from
   [the Spante 0.3.3 release](https://github.com/hdslave/Spante/releases/tag/v0.3.3).
   Choose the package under Assets. The source archives contain code.
2. To check the download, open Terminal and run the commands below if the
   file is in Downloads. Compare the complete result with the package entry
   in SHA256SUMS.txt. A mismatch means you should stop and download again.

   ```sh
   cd ~/Downloads
   shasum -a 256 Spante-0.3.3-macOS-arm64.pkg
   ```

3. Save your work and quit audio apps. Open the package in Finder, follow
   Installer and approve the shared device with an administrator account.
   The installer is **unsigned and unnotarized**. The app and device have
   local ad hoc signatures. macOS may block installation or loading. Only
   proceed if you trust the source and your Mac permits it. Keep system
   protections enabled. See [Apple’s guidance on downloaded apps](https://support.apple.com/en-us/102445).
4. Restart macOS once. In **Applications → Utilities → Audio MIDI Setup**,
   open the Audio Devices window and check for **Spante 16** with 16 input
   and 16 output channels at 48,000 Hz. Leave your usual speakers or audio
   interface as the Mac output.

## Connect and record

1. Plug the SP-16 and Mac into the same router or switch. On the sampler,
   leave **SPANTE 16 TRACKS** on **AUTO**. **DESTINATION** should show
   **DISCOVERABLE** when ready. A unit with no usable IP address can take
   a few extra seconds while it requests one.
2. Open **Applications → Spante**. Allow local network access if prompted.
   Keep **DAW · 16 channels**, **Spante 16**, **5 ms** reserve and **Current**
   device buffer. Under **Auto**, choose the SP-16. Selecting it starts the
   stream. With a manually chosen output or buffer, press **Start routing**.
3. Play a pattern. Look for **Routing**, an increasing **PAIRS** count and
   meter activity on the playing tracks. Each network track is the average
   of its post-fader left and right channels. Master effects and send
   returns are excluded. Global mute affects all tracks.
4. In your DAW select **Spante 16** as the **input**, and your physical
   interface or headphones as the **output**. Set the session to **48 kHz**.
   Grant the DAW audio input access if prompted. Never route a DAW master
   or monitor mix back to Spante 16. Other apps playing to this virtual
   device can enter the recording.
5. Create 16 mono audio tracks. Set track 1 to mono input 1, track 2 to
   mono input 2 and continue through input 16. Enable each mono input in
   the DAW settings if necessary. Arm the tracks and leave Spante open.
6. Solo one SP-16 track at a time and check the matching DAW meter. Play
   all 16 for a minute, make a short recording and check it before a take.
   Click **Stop** in Spante when finished. After a reboot or address change,
   select the SP-16 again.

If your DAW has a single device selector, use **Audio MIDI Setup → Audio
Devices → + → Create Aggregate Device**. Include Spante 16 and your
monitoring interface. Match both sample rates to 48 kHz, choose a reliable
clock source and configure drift correction for the unsynchronized devices
using [Apple’s aggregate settings guide](https://support.apple.com/guide/audio-midi-setup/ams094c7edb4/mac).
Select the aggregate in the DAW. Check its input numbering and route the
master to the physical output pair. Leave the Spante app on **Spante 16**.

In FL Studio, use the input and output selectors under **Audio settings**.
Use each Mixer insert’s mono input menu for a separate track.
See [Image-Line’s audio settings](https://www.image-line.com/fl-studio-learning/fl-studio-online-manual/html/envsettings_audio.htm).

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| No SP-16 appears | Check **AUTO**, both Ethernet links, and **System Settings → Privacy & Security → Local Network → Spante** where available. See [Apple’s local network guide](https://support.apple.com/guide/mac-help/mchla4f49138/mac). Allow UDP 52167 for discovery and control. Guest networks, separate VLANs and client isolation can block broadcasts. |
| **WAITING FOR IP** | Check the DHCP server and cable. Auto tries the system address first. On a unit with the system DHCP client available it can add a temporary wired address. Without a working DHCP path both devices need usable addresses on the same subnet. |
| **Spante 16** missing | Restart the Mac after installing and click **Refresh devices**. Verify the device in Audio MIDI Setup. Use **Silent test** with a stereo device to check network audio without playing it. This test cannot verify a DAW input. |
| Meters in Spante only | Confirm the DAW input, sample rate, permission and record arming. Check mono input numbering. Change **Silent test** to **DAW · 16 channels** before recording. |
| Tracks 1–8 or 9–16 missing | Check UDP 5004 for tracks 1–8 and UDP 5006 for tracks 9–16. Spante keeps the other eight tracks playing. When the connection returns, check that the warning clears and all playing tracks show meter activity. |
| Cannot connect or port busy | Quit duplicate receivers and stop any other Mac using this unit. Allow four seconds for an abandoned session to expire. If both audio ports stay silent for seven seconds, select the unit again. |
| No way to change the sampler setting | A `spante=` launch override locks the DriftOS setting. Remove it from the launch configuration to restore menu control. |
| Gaps or increasing counters | Use wired Ethernet, close unnecessary workloads and increase the reserve. Check the timing section below. |

If only discovery is blocked, choose **Mac IP** in Spante. Select the Mac’s
Ethernet interface. In DriftOS choose **OFF**, enter its address in **MAC IP
1–4**, then select **MAC IP**. Alternatively choose **Multicast** on both
ends for 239.16.0.16 and select the wired interface in Spante. Click **Start
routing**. Both manual modes need a working IP configuration and transmit
until disabled on the SP-16. Switch the sampler back to **AUTO** or **OFF**
after use.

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

Try **5 ms** first. Check the counters throughout a busy take. If you
hear gaps, try **8 ms**, then **12 ms**. If those settings still produce
underruns, try **20 ms** to prioritize recording continuity. Each increase
adds monitoring delay. In a loopback test with one group trailing by
2.5 ms and an additional 11 ms sender pause, only 20 ms stayed free of
underruns among these four settings. Your equipment may behave differently.

Try a shorter reserve only after repeatable clean runs. A scheduling
stall longer than the available audio can cause a gap at any setting.
**GAP FRAMES** and **LATE** are cumulative for the current stream.
After recovery, check whether they keep increasing. Stop and restart to
clear the counters. See the
[measurement guide](https://github.com/hdslave/Spante/blob/v0.3.3/docs/link.md) for clock and packet diagnostics.

## What gets installed and how to remove it

| Installed item | Purpose |
| --- | --- |
| `/Applications/Spante.app` | Native receiver with an embedded helper that runs while connected. |
| `/Library/Audio/Plug-Ins/HAL/Spante16.driver` | The shared Spante 16 CoreAudio device. Networking stays in the receiver. |

No third-party audio router or login service is needed. The package has
no installation scripts that restart audio or change the default device.
To uninstall, quit Spante and all audio apps. In Finder use **Go → Go to
Folder** to locate the two paths above. Move only those two items to the
Trash, approve the driver removal if prompted, and restart the Mac. Remove
any aggregate you created for Spante in Audio MIDI Setup if no longer needed.

## Developer checks

- `mac/build.sh` builds for the current Mac architecture, tests the actual
  driver bundle in a local host and runs a simulated receive-to-driver path.
  It then builds the installer. This does not load a system device.
- `mac/test.sh 5` tests silent CoreAudio playout for 15 seconds with 16
  generated tones, local discovery on UDP 52167 and media on UDP
  5004/5006. It checks selection, renewals, meter activity, Stop and helper
  restart. Use `--stall-ui` to hold the test UI for 4.5 seconds. Stop other
  Spante receivers first. Use `mac/test.sh 5 --flow-gap` to suppress
  the upper eight tracks for nine seconds and verify their return.
  Combine the two with `mac/test.sh 5 --flow-gap --stall-ui` to check
  renewals and the surviving inputs during the same interruption.
  The test source requests periodic scheduling. Append `--ordinary-source` to exercise a normal
  user-interactive sender. No device buffer setting is changed.
- After installation, verify the actual DAW input with a known 16-track
  project, first one track at a time and then together. Confirm that
  muting one strip silences only its matching DAW channel. Measure one-way
  latency against a recording clock shared by the reference and return.
