// MIT OR Apache-2.0
import Foundation
import Darwin
import Combine

struct Endpoint: Hashable, Identifiable {
    var name: String
    var address: String
    var id: String { address }

    static func interfaces() -> [Endpoint] {
        var head: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&head) == 0 else { return [] }
        defer { freeifaddrs(head) }
        var items: [Endpoint] = []
        var cursor = head
        while let item = cursor?.pointee {
            cursor = item.ifa_next
            guard let address = item.ifa_addr, address.pointee.sa_family == AF_INET,
                  item.ifa_flags & UInt32(IFF_UP | IFF_LOOPBACK) == UInt32(IFF_UP) else { continue }
            let name = String(cString: item.ifa_name)
            var buffer = [CChar](repeating: 0, count: Int(NI_MAXHOST))
            if getnameinfo(address, socklen_t(address.pointee.sa_len), &buffer, socklen_t(buffer.count),
                           nil, 0, NI_NUMERICHOST) == 0 {
                let ip = String(cString: buffer)
                if !items.contains(where: { $0.address == ip }) {
                    items.append(Endpoint(name: name, address: ip))
                }
            }
        }
        return items.sorted { ($0.name.hasPrefix("en") ? 0 : 1, $0.name) <
                              ($1.name.hasPrefix("en") ? 0 : 1, $1.name) }
    }
}

struct Device: Identifiable, Equatable {
    let name: String
    let channels: Int
    let rate: Int
    var id: String { name }
    var label: String { "\(name)  ·  \(channels) ch  /  \(rate) Hz" }

    static func table(_ text: String) -> [Device] {
        let devices: [Device] = text.split(separator: "\n").compactMap {
            let row = $0.split(separator: "\t")
            guard row.count == 3, let n = Int(row[0]), let rate = Int(row[1]), n >= 2 else { return nil }
            return Device(name: String(row[2]), channels: n, rate: rate)
        }
        let groups = Dictionary(grouping: devices, by: { $0.name })
        return devices.filter { groups[$0.name]?.count == 1 }
    }
}

struct Meter {
    var left = 0, right = 0, under = 0, overflow = 0, missing = 0, late = 0, resets = 0
    var quantum = 0, ppm = 0, catchup = 0, frames = 0
    var peaks = [Double](repeating: 0, count: 16)
    var errors: Bool { under + overflow + missing + late + resets > 0 }

    static func parse(_ line: String) -> Meter? {
        let fields = line.split(separator: " ")
        guard fields.count == 28, fields.first == "M1" else { return nil }
        let n = fields[1...11].compactMap { Int($0) }
        let p = fields[12...].compactMap { Double($0) }
        guard n.count == 11, n.allSatisfy({ $0 >= 0 }), p.count == 16,
              p.allSatisfy({ $0.isFinite && $0 >= 0 }) else { return nil }
        return Meter(left: n[0], right: n[1], under: n[2], overflow: n[3], missing: n[4],
                     late: n[5], resets: n[6], quantum: n[7], ppm: n[8], catchup: n[9],
                     frames: n[10], peaks: p)
    }
}

enum Mode: String, CaseIterable { case daw = "DAW · 16 channels", silent = "Silent test" }

enum Input: String, CaseIterable { case auto = "Auto", manual = "Mac IP", multicast = "Multicast" }

struct Route {
    var mode: Mode = .daw
    var device = ""
    var ip = ""
    var input: Input = .auto
    var unit: Sampler?
    var multicast: Bool { input == .multicast }
    var reserve = 5
    var period = 0

    func arguments(devices: [Device]) -> [String]? {
        guard let output = devices.first(where: { $0.name == device }),
              mode == .silent || output.channels >= 16,
              input != .auto || unit != nil,
              !multicast || !ip.isEmpty else { return nil }
        var args = ["--split", "--live", "--meters", "--device-exact", "--device", device,
                    "--latency-ms", String(reserve), "--group",
                    multicast ? "239.16.0.16" : (input == .auto || ip.isEmpty ? "0.0.0.0" : ip)]
        if input == .auto, let unit { args += ["--source", unit.ip] }
        args += mode == .silent ? ["--silent"] : ["--multichannel"]
        if multicast { args += ["--interface", ip] }
        if period > 0 { args += ["--device-frames", String(period)] }
        return args
    }
}

// Process output arrives in arbitrary chunks. Bound the partial line and
// batch complete snapshots so UI work cannot hold up the receiver.
struct Lines {
    var pending = Data()
    mutating func append(_ chunk: Data) -> [String] {
        pending.append(chunk)
        var output: [String] = []
        while let end = pending.firstIndex(of: 10) {
            output.append(String(decoding: pending[..<end], as: UTF8.self))
            pending.removeSubrange(...end)
        }
        if pending.count > 8192 { pending.removeAll() }
        return output
    }
}

// Track each port independently. A missing half should silence only
// those eight channels, even if the outage outlasts the control timeout.
struct FlowActivity {
    let start: TimeInterval
    private var lower = -Double.infinity
    private var upper = -Double.infinity
    init(start: TimeInterval) { self.start = start }

    mutating func record(_ next: Meter, after previous: Meter, at now: TimeInterval) {
        if next.left > previous.left { lower = now }
        if next.right > previous.right { upper = now }
    }

    func expired(at now: TimeInterval) -> Bool { now - max(start, lower, upper) > 7 }
    func active(at now: TimeInterval) -> Bool { now - max(lower, upper) < 0.35 }

    func missing(at now: TimeInterval) -> Int? {
        guard now - start > 0.35, active(at: now) else { return nil }
        if now - lower >= 0.35 { return 5004 }
        if now - upper >= 0.35 { return 5006 }
        return nil
    }
}

@MainActor final class Bridge: ObservableObject {
    @Published var route = Route()
    @Published var samplers: [Sampler] = []
    private var discovery: Discovery?
    private var requested = false
    private var activity: NSObjectProtocol?
    private var flow = FlowActivity(start: 0)
    @Published var devices: [Device] = []
    @Published var interfaces: [Endpoint] = []
    @Published var meter = Meter()
    @Published var message = ""
    @Published var running = false
    @Published var scanning = false
    @Published var receiving = false
    var eligible: [Device] { devices.filter { route.mode == .silent || $0.channels >= 16 } }
    var canStart: Bool { !scanning && route.arguments(devices: devices) != nil }
    private var process: Process?
    @Published private(set) var missingPort: Int?
    private let helper: URL
    private var sequence = 0
    private let defaults: UserDefaults

    init(helper: URL, defaults: UserDefaults = .standard, local: Bool = false) {
        self.helper = helper
        self.defaults = defaults
        discovery = Discovery(local: local, changed: { [weak self] units in
            DispatchQueue.main.async {
                guard let self else { return }
                self.samplers = units
                if !self.running, let current = self.route.unit, !units.contains(current) {
                    self.route.unit = nil
                }
            }
        }, busy: { [weak self] unit in
            DispatchQueue.main.async {
                guard let self, self.running, self.route.input == .auto, self.route.unit == unit else { return }
                self.stop()
                self.message = "Another Mac is connected to this SP-16."
            }
        })
        route.ip = defaults.string(forKey: "interface") ?? ""
        let reserve = defaults.integer(forKey: "reserve")
        if [2, 3, 4, 5, 6, 8, 10, 12, 20].contains(reserve) { route.reserve = reserve }
    }

    var discoveryAvailable: Bool { discovery != nil }

    func select(_ unit: Sampler) {
        guard !running, !scanning, route.input == .auto, samplers.contains(unit) else { return }
        route.unit = unit
        // One click for the bundled device. A physical device or a change
        // to the shared buffer always needs an explicit Start.
        if route.period == 0 && (route.device == "Spante 16" || route.mode == .silent) { start() }
    }

    func chooseDevice() {
        let saved = defaults.string(forKey: route.mode.rawValue) ?? ""
        let candidates = eligible
        if route.mode == .daw && candidates.contains(where: { $0.name == "Spante 16" }) {
            route.device = "Spante 16"
        } else if candidates.contains(where: { $0.name == saved }) {
            route.device = saved
        } else if route.mode == .silent {
            route.device = candidates.first?.name ?? ""
        } else {
            // Never select physical outputs automatically.
            route.device = ""
        }
    }

    func refresh() {
        guard !running && !scanning else { return }
        scanning = true
        message = ""
        interfaces = Endpoint.interfaces()
        if !interfaces.contains(where: { $0.address == route.ip }) {
            route.ip = interfaces.count == 1 ? interfaces[0].address : ""
        }
        let path = helper
        DispatchQueue.global(qos: .userInitiated).async {
            let p = Process(), output = Pipe()
            p.executableURL = path
            p.arguments = ["--list-devices", "--device-table"]
            p.standardOutput = output
            var devices: [Device] = []
            var errorText = ""
            do {
                try p.run()
                let data = output.fileHandleForReading.readDataToEndOfFile()
                p.waitUntilExit()
                if p.terminationStatus != 0 { errorText = "CoreAudio device search failed." }
                devices = Device.table(String(decoding: data, as: UTF8.self))
            } catch { errorText = error.localizedDescription }
            DispatchQueue.main.async { [devices, errorText] in
                self.devices = devices
                self.chooseDevice()
                self.message = errorText
                self.scanning = false
            }
        }
    }

    func start() {
        guard !running, !scanning, let args = route.arguments(devices: devices) else { return }
        defaults.set(route.device, forKey: route.mode.rawValue)
        defaults.set(route.ip, forKey: "interface")
        defaults.set(route.reserve, forKey: "reserve")

        let p = Process(), output = Pipe()
        p.executableURL = helper
        p.arguments = args
        p.standardOutput = output
        p.standardError = output
        message = ""
        do { try p.run() } catch { message = error.localizedDescription; return }
        sequence += 1
        let run = sequence
        process = p
        running = true
        requested = false
        flow = FlowActivity(start: ProcessInfo.processInfo.systemUptime)
        missingPort = nil
        activity = ProcessInfo.processInfo.beginActivity(options: .userInitiatedAllowingIdleSystemSleep,
                                                         reason: "Receiving SP-16 audio")
        meter = Meter()
        DispatchQueue.global(qos: .utility).async {
            var lines = Lines()
            let pipe = output.fileHandleForReading
            while true {
                let chunk = pipe.availableData
                if chunk.isEmpty { break }
                let batch = lines.append(chunk)
                if batch.isEmpty { continue }
                // Keep at most one batch pending. Only this pipe reader
                // can wait on the UI. The helper drops meter updates from
                // its two-slot queue and continues playout independently.
                DispatchQueue.main.sync {
                    if self.sequence == run { self.handle(batch) }
                }
            }
            p.waitUntilExit()
            DispatchQueue.main.async {
                guard self.sequence == run else { return }
                if self.message.isEmpty { self.message = "Receiver stopped. Check the audio device and UDP ports." }
                self.stop()
            }
        }
    }

    private func handle(_ lines: [String]) {
        var newest: Meter?
        for line in lines {
            if let next = Meter.parse(line) {
                newest = next
            } else if line.hasPrefix("Spante scheduler fallback") {
                message = "Real-time scheduling unavailable. Using interactive priority."
            } else if line.hasPrefix("Error:") || line.contains("panicked") {
                message = String(line.prefix(220))
            }
        }
        if let next = newest {
            let now = ProcessInfo.processInfo.systemUptime
            flow.record(next, after: meter, at: now)
            if route.input == .auto, let unit = route.unit {
                if !requested && next.quantum > 0 {
                    // Start the connection timeout only once the device is ready.
                    requested = true
                    flow = FlowActivity(start: now)
                    discovery?.begin(unit)
                } else if requested && flow.expired(at: now) {
                    stop()
                    route.unit = nil
                    message = "No audio from the SP-16. Check Ethernet and local network access, then select it again."
                    return
                }
            }
            let missing = flow.missing(at: now)
            if missing != missingPort { missingPort = missing }
            let active = flow.active(at: now) && next.frames > 0
            if receiving != active { receiving = active }
            meter = next
        }
    }

    func stop() {
        if requested { discovery?.end(); requested = false }
        if let activity { ProcessInfo.processInfo.endActivity(activity); self.activity = nil }
        sequence += 1
        if let p = process, p.isRunning { p.terminate() }
        process = nil
        running = false
        receiving = false
        missingPort = nil
        meter.peaks = Array(repeating: 0, count: 16)
    }
}
