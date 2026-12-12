// MIT OR Apache-2.0
import SwiftUI
import AppKit

private let mint = Color(red: 0.31, green: 0.91, blue: 0.76)
private let muted = Color(white: 0.69)
private let plate = Color(red: 0.113, green: 0.128, blue: 0.147)
private let canvas = Color(red: 0.065, green: 0.075, blue: 0.092)

struct MeterRack: View, Equatable {
    let values: [Double]

    var body: some View {
        HStack(spacing: 9) {
            ForEach(0..<16, id: \.self) { channel in
                VStack(spacing: 10) {
                    Canvas { context, size in
                        let db = 20 * log10(max(values[channel], 0.00001))
                        let step = size.height / 26
                        for index in 0..<26 {
                            let mark = Double(index - 25) * 2
                            let color: Color = mark >= -2 ? .red : mark >= -8 ? .orange : mint
                            let r = CGRect(x: 0, y: step * Double(25 - index), width: size.width, height: step - 1.6)
                            context.fill(Path(roundedRect: r, cornerRadius: 1),
                                         with: .color(db >= mark ? color : color.opacity(0.115)))
                        }
                    }
                    .accessibilityLabel("Track \(channel + 1)")
                    .accessibilityValue(values[channel] > 0 ? String(format: "%.1f dB", 20 * log10(values[channel])) : "Silent")
                    Text(String(format: "%02d", channel + 1))
                        .font(.system(size: 13, weight: .medium, design: .monospaced))
                        .foregroundStyle(values[channel] > 0.0001 ? mint : muted)
                }
                if channel == 7 { Divider().padding(.horizontal, 2) }
            }
        }
        .frame(height: 162)
    }
}

struct Content: View {
    @ObservedObject var bridge: Bridge
    @State private var confirmPeriod = false
    @State private var showHelp = false

    private var daw: Bool { bridge.route.mode == .daw }
    private var status: String {
        if !bridge.running {
            if bridge.scanning { return "Scanning" }
            if bridge.route.input == .auto { return bridge.samplers.isEmpty ? "Searching" : "Ready" }
            return "Stopped"
        }
        if bridge.missingPort != nil { return "8 tracks missing" }
        if !bridge.receiving { return "Waiting for audio" }
        return daw ? "Routing" : "Testing silently"
    }

    private func caption(_ text: String) -> some View {
        Text(text).font(.system(size: 10, weight: .bold)).tracking(1.0).foregroundStyle(muted)
    }

    private func counter(_ title: String, _ value: String, bad: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            caption(title)
            Text(value).font(.system(size: 14, weight: .medium, design: .monospaced))
                .foregroundStyle(bad ? Color.orange : .white).lineLimit(1).minimumScaleFactor(0.72)
        }.frame(maxWidth: .infinity, alignment: .leading)
    }

    private var header: some View {
        HStack(spacing: 12) {
            Image(systemName: "waveform").font(.system(size: 24, weight: .semibold)).foregroundStyle(mint)
            Text("Spante").font(.system(size: 26, weight: .bold))
            Text("SP-16  /  MAC").font(.system(size: 11, weight: .medium, design: .monospaced)).foregroundStyle(muted)
            Spacer()
            Circle().fill(bridge.receiving && bridge.missingPort == nil ? mint : bridge.running ? .orange : .gray).frame(width: 8, height: 8)
            Text(status).font(.system(size: 13, weight: .medium))
            Button {
                if bridge.running { bridge.stop() }
                else if bridge.route.period > 0 { confirmPeriod = true }
                else { bridge.start() }
            } label: {
                Text(bridge.running ? "Stop" : (daw ? "Start routing" : "Start test"))
                    .font(.system(size: 13, weight: .bold)).frame(width: 114, height: 33)
                    .background(bridge.running ? Color.orange : mint, in: RoundedRectangle(cornerRadius: 7))
                    .foregroundColor(.black)
            }
            .buttonStyle(.plain)
            .disabled(!bridge.running && !bridge.canStart)
            .opacity(!bridge.running && !bridge.canStart ? 0.42 : 1)
        }
    }

    private var input: some View {
        VStack(alignment: .leading, spacing: 10) {
            caption("01    ETHERNET INPUT")
            Picker("Route", selection: $bridge.route.input) {
                ForEach(Input.allCases, id: \.self) { input in Text(input.rawValue).tag(input) }
            }.labelsHidden().pickerStyle(.segmented)
            if bridge.route.input == .auto {
                Menu {
                    ForEach(bridge.samplers, id: \.self) { unit in
                        Button(unit.label) { bridge.select(unit) }
                    }
                } label: {
                    Text(bridge.route.unit?.label ?? (bridge.samplers.isEmpty ? "Looking for an SP-16…" : "Select your SP-16"))
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .disabled(bridge.samplers.isEmpty)
                Text(bridge.running ? (bridge.receiving ? "Receiving via Ethernet   ·   Auto" : "Connecting to SP-16…") :
                     (bridge.samplers.isEmpty ? "Use the same LAN and set DriftOS to AUTO." : "Select an SP-16 to start."))
                    .font(.system(size: 12, weight: .medium)).foregroundStyle(mint)
            } else {
                HStack {
                    Picker("Network interface", selection: $bridge.route.ip) {
                        Text(bridge.route.multicast ? "Select interface" : "All interfaces").tag("")
                        ForEach(bridge.interfaces) { port in
                            Text("\(port.name)    \(port.address)").tag(port.address)
                        }
                    }.labelsHidden().frame(maxWidth: .infinity)
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(bridge.route.ip, forType: .string)
                    } label: { Image(systemName: "doc.on.doc") }
                    .help("Copy Mac IP address").disabled(bridge.route.ip.isEmpty)
                }
                Text(bridge.route.multicast ? "DriftOS   →   MULTICAST   ·   239.16.0.16" :
                     (bridge.route.ip.isEmpty ? "Choose a wired address to show the Mac IP." : "DriftOS   →   MAC IP   ·   \(bridge.route.ip)"))
                    .font(.system(size: 12, weight: .medium)).foregroundStyle(mint)
            }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }

    private var output: some View {
        VStack(alignment: .leading, spacing: 10) {
            caption("02    COREAUDIO OUTPUT")
            Picker("Destination", selection: $bridge.route.mode) {
                ForEach(Mode.allCases, id: \.self) { mode in Text(mode.rawValue).tag(mode) }
            }.labelsHidden().pickerStyle(.segmented)
                .onChange(of: bridge.route.mode) { bridge.chooseDevice() }
            Picker("Device", selection: $bridge.route.device) {
                Text(bridge.eligible.isEmpty ? "No compatible device" : "Select output").tag("")
                ForEach(bridge.eligible) { device in Text(device.label).tag(device.id) }
            }.labelsHidden().frame(maxWidth: .infinity)
            HStack(spacing: 6) {
                Text("Reserve")
                Picker("Receiver reserve", selection: $bridge.route.reserve) {
                    ForEach([2,3,4,5,6,8,10,12,20], id: \.self) { n in Text("\(n) ms").tag(n) }
                }.labelsHidden().frame(width: 77)
                Text("Device")
                Picker("Device buffer", selection: $bridge.route.period) {
                    Text("Current").tag(0)
                    ForEach([64,128,256,512], id: \.self) { n in Text("\(n) f").tag(n) }
                }.labelsHidden().frame(width: 86)
            }.font(.system(size: 12)).foregroundStyle(muted)
        }.frame(maxWidth: .infinity, alignment: .leading)
    }

    private var notice: some View {
        HStack(spacing: 10) {
            if !bridge.discoveryAvailable && bridge.route.input == .auto {
                Text("Discovery port 52167 is busy. Close any other copy of Spante and reopen the app.").foregroundStyle(.orange)
            } else if let port = bridge.missingPort {
                let tracks = port == 5004 ? "1–8" : "9–16"
                Text("Tracks \(tracks) are missing. Check UDP \(port). The other eight tracks are still receiving.")
                    .foregroundStyle(.orange)
            } else if !bridge.message.isEmpty {
                Text(bridge.message).foregroundStyle(.orange).lineLimit(2)
            } else if daw && bridge.eligible.isEmpty && !bridge.scanning {
                Text("Spante 16 isn’t available. Run the Spante installer, restart macOS and refresh devices. Silent test works now.")
            } else if bridge.running && bridge.route.period != 0 && bridge.meter.quantum != 0 && bridge.route.period != bridge.meter.quantum {
                Text("Device period differs from the request. Check the actual frame count below.").foregroundStyle(.orange)
            } else if bridge.running && bridge.meter.errors {
                Text("Audio interruptions detected. Check Ethernet and CPU load, then try a larger reserve.").foregroundStyle(.orange)
            } else if bridge.running && bridge.meter.catchup > 0 {
                Text("Extra clock correction detected. Check device sample rates and scheduling.").foregroundStyle(.orange)
            } else {
                Text(daw ? "Choose the same device as your DAW input. Monitor through a separate output." :
                        "Silent test runs the receiver and CoreAudio callback with muted output.")
            }
            Spacer(minLength: 0)
        }.font(.system(size: 12)).foregroundStyle(muted).frame(height: 32)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            header
            HStack(alignment: .top, spacing: 23) {
                input
                Divider()
                output
            }
            .disabled(bridge.running || bridge.scanning)
            .padding(18).frame(height: 155)
            .background(plate, in: RoundedRectangle(cornerRadius: 12))
            notice
            VStack(alignment: .leading, spacing: 16) {
                HStack {
                    caption("NETWORK TRACKS")
                    Spacer()
                    Text("L24   /   48 kHz   /   UDP 5004 + 5006").font(.system(size: 11, design: .monospaced)).foregroundStyle(muted)
                }
                MeterRack(values: bridge.meter.peaks).equatable()
                Divider()
                HStack(spacing: 12) {
                    counter("PAIRS", String(min(bridge.meter.left, bridge.meter.right)))
                    counter("DEVICE", bridge.meter.quantum > 0 ? "\(bridge.meter.quantum) f" : "—")
                    counter("UNDERRUNS", String(bridge.meter.under), bad: bridge.meter.under > 0)
                    counter("GAP FRAMES", String(bridge.meter.missing), bad: bridge.meter.missing > 0)
                    counter("LATE", String(bridge.meter.late), bad: bridge.meter.late > 0)
                    counter("RESETS", String(bridge.meter.resets + bridge.meter.overflow), bad: bridge.meter.resets + bridge.meter.overflow > 0)
                    counter("PEAK PPM", String(bridge.meter.ppm), bad: bridge.meter.catchup > 0)
                }
            }.padding(18).background(plate, in: RoundedRectangle(cornerRadius: 12))
            HStack {
                Button("Routing guide") { showHelp = true }
                Spacer()
                Button { bridge.refresh() } label: { Label("Refresh devices", systemImage: "arrow.clockwise") }
                    .disabled(bridge.running || bridge.scanning)
            }
        }
        .padding(24).frame(width: 790).background(canvas)
        .tint(mint).preferredColorScheme(.dark)
        .onAppear { bridge.refresh() }
        .onDisappear { bridge.stop() }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.willTerminateNotification)) { _ in bridge.stop() }
        .alert("Change the shared CoreAudio buffer?", isPresented: $confirmPeriod) {
            Button("Cancel", role: .cancel) {}
            Button("Use \(bridge.route.period) frames") { bridge.start() }
        } message: {
            Text("This may affect other apps and remain in effect after you stop. Choose Current to leave it unchanged.")
        }
        .sheet(isPresented: $showHelp) {
            VStack(alignment: .leading, spacing: 14) {
                Text("Record all 16 tracks").font(.title2.bold())
                Text("1. Connect both devices to the same trusted wired network. Allow local network access on this Mac.")
                Text("2. Open Spante and select your SP-16 under Auto. The bundled Spante 16 device is selected automatically. DriftOS defaults to AUTO in Utility → Audio → Network Audio.")
                Text("3. Start with 5 ms of reserve. Use 8 or 12 ms if you hear gaps. The reserve is only part of total latency.")
                Text("4. Set your DAW input to Spante 16 at 48 kHz. Choose separate speakers or headphones for output. Assign mono inputs 1–16 to 16 separate tracks and arm them. Monitor only through the DAW.")
                Text("Use Silent test to check the network without sending audio to a DAW or speakers.").foregroundStyle(muted)
                HStack {
                    Text("Spante 16 comes with the Spante installer.").foregroundStyle(muted)
                    Spacer()
                    Button("Done") { showHelp = false }.keyboardShortcut(.defaultAction)
                }
            }.padding(26).frame(width: 485).fixedSize(horizontal: false, vertical: true)
        }
    }
}

#if !SMOKE
final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

@main struct Spante: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @StateObject private var bridge = Bridge(helper: Bundle.main.executableURL!.deletingLastPathComponent().appendingPathComponent("spante-rx"))
    var body: some Scene {
        Window("Spante", id: "spante") {
            Content(bridge: bridge)
        }.windowResizability(.contentSize)
    }
}
#endif
