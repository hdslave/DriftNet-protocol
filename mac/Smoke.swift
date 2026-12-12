// MIT OR Apache-2.0
// Exercise the bundled helper with a real, silenced CoreAudio stream.
// Only loopback test tones are sent. Never change the shared device buffer.
import SwiftUI
import AppKit

@main struct Smoke {
    @MainActor static func main() async throws {
        _ = NSApplication.shared
        let mock = Device.table("2\t48000\tStereo\n16\t48000\tLoop\n")
        var config = Route(device: "Stereo")
        precondition(config.arguments(devices: mock) == nil)
        config.device = "Loop"
        let args = config.arguments(devices: mock)!
        precondition(args.contains("--multichannel") && args.contains("--device-exact"))
        precondition(!args.contains("--silent") && !args.contains("--device-frames"))
        config.multicast = true
        precondition(config.arguments(devices: mock) == nil)
        config.ip = "10.0.1.5"
        let group = config.arguments(devices: mock)!
        precondition(group.contains("239.16.0.16") && group.contains("10.0.1.5"))
        precondition(Device.table("16\t48000\tLoop\n16\t48000\tLoop\n").isEmpty)
        var lines = Lines()
        precondition(lines.append(Data("M1 a".utf8)).isEmpty)
        precondition(lines.append(Data("b\nc\nd".utf8)) == ["M1 ab", "c"])
        precondition(Meter.parse("M1 garbage") == nil)
        let home = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
        let key = "SpanteTest-" + UUID().uuidString
        let settings = UserDefaults(suiteName: key)!
        defer { settings.removePersistentDomain(forName: key) }
        let helper = home.appendingPathComponent("out/Spante.app/Contents/MacOS/spante-rx")
        let b = Bridge(helper: helper, defaults: settings)
        b.refresh()
        for _ in 0..<100 where b.scanning { try await Task.sleep(nanoseconds: 50_000_000) }
        guard !b.devices.isEmpty else { fatalError("No outputs \(b.message)") }
        print("Devices", b.devices.map { $0.label })
        if b.eligible.isEmpty { precondition(!b.canStart) }
        let reserve = Int(CommandLine.arguments.dropFirst().first ?? "5") ?? 5
        guard (2...100).contains(reserve) else { exit(1) }
        print("Testing", reserve, "ms")
        b.route.reserve = reserve
        b.route.mode = .silent
        b.chooseDevice()
        b.interfaces = [Endpoint(name: "Loopback", address: "127.0.0.1")]
        b.route.ip = "127.0.0.1"
        b.start()
        defer { b.stop() }
        for _ in 0..<100 where b.meter.quantum == 0 && b.running { try await Task.sleep(nanoseconds: 50_000_000) }
        guard b.running && b.meter.quantum > 0 else { fatalError("No callback \(b.message)") }
        let source = Process()
        source.executableURL = home.appendingPathComponent("tx/spante-tx")
        source.arguments = ["-g", "127.0.0.1", "-p", "5004", "-s", "-d", "19"]
        if !CommandLine.arguments.contains("--ordinary-source") { source.arguments?.append("-R") }
        try source.run()
        defer { if source.isRunning { source.terminate() } }
        var renderedView: NSView?
        var captured = false
        var maxPeaks = [Double](repeating: 0, count: 16)
        // End the measurement while the source is still running. A stopped
        // transmitter intentionally drains the last partial device buffer.
        let start = ProcessInfo.processInfo.systemUptime
        var step = 0
        while ProcessInfo.processInfo.systemUptime - start < 15.1 {
            step += 1
            try await Task.sleep(nanoseconds: 100_000_000)
            maxPeaks = zip(maxPeaks, b.meter.peaks).map(max)
            if step == 30 && b.receiving {
                let view = NSHostingView(rootView: Content(bridge: b).environment(\.colorScheme, .dark))
                renderedView = view
                view.appearance = NSAppearance(named: .darkAqua)
                view.frame = CGRect(origin: .zero, size: view.fittingSize)
                view.layoutSubtreeIfNeeded()
                if let image = view.bitmapImageRepForCachingDisplay(in: view.bounds) {
                    view.cacheDisplay(in: view.bounds, to: image)
                    try image.representation(using: .png, properties: [:])?
                        .write(to: home.appendingPathComponent("out/Spante.png"))
                    captured = true
                }
            }
        }
        let report = b.meter
        print("Scheduler", b.message.isEmpty ? "no fallback reported" : b.message)
        let stillSending = source.isRunning
        defer { withExtendedLifetime(renderedView) {} }
        print("Pairs", min(report.left, report.right), "frames", report.frames, "quantum", report.quantum,
              "under", report.under, "overflow", report.overflow, "missing", report.missing, "late", report.late,
              "resets", report.resets, "extra ms", report.catchup, "peak ppm", report.ppm)
        print("All 16 peaks", maxPeaks)
        print("Rendered window", captured)
        guard stillSending && b.running && b.receiving && min(report.left, report.right) >= 14900 && report.frames > 0 &&
              maxPeaks.allSatisfy({ $0 > 0.79 && $0 < 0.81 }) else { print("Lost stream", b.running, b.message); b.stop(); exit(1) }
        b.stop()
        source.waitUntilExit()
        try await Task.sleep(nanoseconds: 300_000_000)
        precondition(!b.running && !b.receiving)
        b.start()
        try await Task.sleep(nanoseconds: 500_000_000)
        guard b.running && !b.receiving && b.meter.quantum > 0 else { fatalError("Restart failed \(b.message)") }
        b.stop()
        print("PASS — selection, meter activity, stop and restart")
        if report.errors { print("FAIL — discontinuous playout"); exit(2) }
        print("PASS — continuous playout")
    }
}
