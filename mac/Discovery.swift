// MIT OR Apache-2.0
import Foundation
import Darwin

struct Sampler: Identifiable, Hashable {
    let id: String
    let ip: String
    let port: UInt16
    var label: String { "SP-16   ·   \(ip)" }
}

// Only control messages ever pass through here. Keep the socket on a
// utility queue so a hidden window or a busy UI cannot starve renewals.
final class ControlPort {
    static let service: UInt16 = 52167
    private let fd: Int32
    let port: UInt16
    private var buffer = [UInt8](repeating: 0, count: 96)

    init?(port: UInt16 = service, local: Bool = false) {
        let socket = Darwin.socket(AF_INET, SOCK_DGRAM, 0)
        guard socket >= 0 else { return nil }
        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr.s_addr = local ? INADDR_LOOPBACK.bigEndian : 0
        var length = socklen_t(addr.sin_len)
        let ok = withUnsafeMutablePointer(to: &addr) { storage in
            storage.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(socket, $0, length) == 0 && getsockname(socket, $0, &length) == 0
            }
        }
        guard ok, fcntl(socket, F_SETFD, FD_CLOEXEC) == 0,
              fcntl(socket, F_SETFL, O_NONBLOCK) == 0 else { Darwin.close(socket); return nil }
        self.fd = socket
        self.port = UInt16(bigEndian: addr.sin_port)
    }

    deinit { Darwin.close(fd) }

    func send(_ text: String, to peer: Sampler) {
        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = peer.port.bigEndian
        guard inet_pton(AF_INET, peer.ip, &addr.sin_addr) == 1 else { return }
        let length = socklen_t(addr.sin_len)
        text.utf8CString.withUnsafeBytes { data in
            withUnsafePointer(to: &addr) { storage in
                storage.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    _ = sendto(fd, data.baseAddress, data.count - 1, 0, $0, length)
                }
            }
        }
    }

    func read() -> (String, String, UInt16)? {
        var addr = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let count = withUnsafeMutablePointer(to: &addr) { storage in
            storage.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                recvfrom(fd, &buffer, 96, 0, $0, &length)
            }
        }
        guard count >= 0 else { return nil }
        var ip = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
        guard inet_ntop(AF_INET, &addr.sin_addr, &ip, socklen_t(ip.count)) != nil else { return nil }
        return (String(decoding: buffer.prefix(count), as: UTF8.self), String(cString: ip), UInt16(bigEndian: addr.sin_port))
    }
}

final class Discovery {
    private let queue = DispatchQueue(label: "Spante.Discovery", qos: .utility)
    private let socket: ControlPort
    private let timer: DispatchSourceTimer
    private let changed: ([Sampler]) -> Void
    private let busy: (Sampler) -> Void
    private var seen = [Sampler: TimeInterval]()
    private var published = [Sampler]()
    private var selected: Sampler?
    private var key: String?
    private var nextSend: TimeInterval = 0

    init?(local: Bool, changed: @escaping ([Sampler]) -> Void, busy: @escaping (Sampler) -> Void) {
        guard let socket = ControlPort(local: local) else { return nil }
        self.socket = socket
        self.changed = changed
        self.busy = busy
        timer = DispatchSource.makeTimerSource(queue: queue)
        timer.setEventHandler { [weak self] in self?.tick() }
        cadence(pending: false)
        timer.resume()
    }

    deinit { timer.cancel() }

    private func cadence(pending: Bool) {
        // One bounded wake per second at rest and while streaming. Poll
        // faster only while waiting for the first unicast response.
        let interval = DispatchTimeInterval.milliseconds(pending ? 80 : 1000)
        timer.schedule(deadline: .now() + interval, repeating: interval, leeway: .milliseconds(pending ? 10 : 80))
    }

    func begin(_ unit: Sampler) {
        queue.async {
            self.selected = unit
            self.key = nil
            self.nextSend = 0
            self.cadence(pending: true)
            self.tick()
        }
    }

    func end() {
        queue.sync {
            if let peer = selected, let key {
                socket.send("SPANTE1 STOP " + key, to: peer)
                seen[peer] = ProcessInfo.processInfo.systemUptime
            }
            selected = nil
            key = nil
            cadence(pending: false)
        }
    }

    private static func token(_ s: String) -> Bool {
        s.utf8.count == 16 && s.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    private func tick() {
        let now = ProcessInfo.processInfo.systemUptime
        for _ in 0..<24 {
            guard let (text, ip, port) = socket.read() else { break }
            let parts = text.components(separatedBy: " ")
            guard parts.count >= 3, parts[0] == "SPANTE1", Self.token(parts[2]), port > 0 else { continue }
            let peer = Sampler(id: parts[2], ip: ip, port: port)
            if parts[1] == "SP16", parts.count == 3 {
                if seen.count < 32 || seen[peer] != nil { seen[peer] = now }
                // If the link was interrupted, repeat the challenge for
                // this exact sender. A reboot requires a fresh selection.
                if peer == selected && key != nil {
                    key = nil
                    nextSend = 0
                    cadence(pending: true)
                }
            } else if peer == selected && key == nil {
                if parts[1] == "OFFER", parts.count == 4, Self.token(parts[3]) {
                    key = parts[3]
                    nextSend = 0
                    cadence(pending: false)
                } else if parts[1] == "BUSY", parts.count == 3 {
                    selected = nil
                    cadence(pending: false)
                    busy(peer)
                }
            }
        }
        if let peer = selected, now >= nextSend {
            socket.send(key.map { "SPANTE1 PLAY " + $0 } ?? "SPANTE1 SELECT " + peer.id, to: peer)
            nextSend = now + 0.7
        }
        seen = seen.filter { $0.key == selected || now - $0.value < 4.0 }
        let devices = seen.keys.sorted { ($0.ip, $0.id, $0.port) < ($1.ip, $1.id, $1.port) }
        if devices != published {
            published = devices
            changed(devices)
        }
    }
}
