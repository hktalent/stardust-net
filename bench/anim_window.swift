// 压测用屏幕动画发生器：一个 60fps 移动/变色的浮动小窗口，用来持续触发桌面更新。
import AppKit
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let w = NSWindow(contentRect: NSRect(x: 40, y: 40, width: 480, height: 320), styleMask: [.borderless], backing: .buffered, defer: false)
w.level = .floating
w.isOpaque = true
w.backgroundColor = .red
w.orderFrontRegardless()
let screen = NSScreen.main?.frame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
var i = 0
Timer.scheduledTimer(withTimeInterval: 1.0 / 60.0, repeats: true) { _ in
    i += 1
    let maxX = max(1.0, screen.width - 480)
    let maxY = max(1.0, screen.height - 320)
    w.setFrameOrigin(NSPoint(x: CGFloat((i * 37) % Int(maxX)), y: CGFloat((i * 23) % Int(maxY))))
    w.backgroundColor = NSColor(calibratedHue: CGFloat(i % 360) / 360.0, saturation: 0.7, brightness: 0.95, alpha: 1)
}
app.run()
