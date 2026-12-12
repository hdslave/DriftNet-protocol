// MIT OR Apache-2.0
import AppKit

let dir = URL(fileURLWithPath: CommandLine.arguments[1])
for size in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let px = size * scale
        let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
                                  samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                                  bytesPerRow: 0, bitsPerPixel: 0)!
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        let scaleBy = CGFloat(px) / 1024
        NSGraphicsContext.current!.cgContext.scaleBy(x: scaleBy, y: scaleBy)
        let shape = NSBezierPath(roundedRect: NSRect(x: 86, y: 86, width: 852, height: 852), xRadius: 188, yRadius: 188)
        NSGradient(starting: NSColor(srgbRed: 0.13, green: 0.23, blue: 0.25, alpha: 1),
                   ending: NSColor(srgbRed: 0.035, green: 0.055, blue: 0.09, alpha: 1))!.draw(in: shape, angle: -85)
        for (i, h) in [120, 302, 500, 232, 386, 178, 310].enumerated() {
            NSColor(srgbRed: 0.22 + 0.04 * Double(i), green: 0.93, blue: 0.76, alpha: 1).setFill()
            NSBezierPath(roundedRect: NSRect(x: 210 + i * 90, y: 512 - h / 2, width: 64, height: h),
                         xRadius: 32, yRadius: 32).fill()
        }
        NSGraphicsContext.restoreGraphicsState()
        let name = "icon_\(size)x\(size)\(scale == 2 ? "@2x" : "").png"
        try rep.representation(using: .png, properties: [:])!.write(to: dir.appendingPathComponent(name))
    }
}
