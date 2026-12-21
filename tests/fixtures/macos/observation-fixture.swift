import Cocoa
#if FLUTTER_PROBE
import FlutterMacOS
#endif

enum Fixture {
    static var window: NSWindow!
    static var cover: NSPanel?
    static func start() {
        print("PROBE_START"); fflush(stdout)
        window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 800, height: 600),
                          styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "Observation runtime fixture"
        let initialFrame = window.frame
        #if FLUTTER_PROBE
        print("PROBE_ENGINE_START"); fflush(stdout)
        let path = ProcessInfo.processInfo.environment["PROBE_ASSET_BUNDLE"]
            ?? (Bundle.main.privateFrameworksPath! + "/App.framework")
        let project = FlutterDartProject(precompiledDartBundle: Bundle(path: path))
        window.contentViewController = FlutterViewController(project: project)
        #else
        let label = NSTextField(labelWithString: "Observation fixture — native surface")
        label.frame = NSRect(x: 30, y: 100, width: 600, height: 40)
        window.contentView?.addSubview(label)
        if ProcessInfo.processInfo.environment["PROBE_NO_AX"] == "1" {
            window.setAccessibilityElement(false)
            window.contentView?.setAccessibilityElement(false)
            label.setAccessibilityElement(false)
            window.setAccessibilityChildren([])
            window.contentView?.setAccessibilityChildren([])
        }
        #endif
        window.orderBack(nil)
        window.setFrame(initialFrame, display: true)
        window.contentView?.layoutSubtreeIfNeeded()
        if ProcessInfo.processInfo.environment["PROBE_COVER"] == "1" {
            DispatchQueue.main.asyncAfter(deadline: .now() + 4) {
                let panel = NSPanel(contentRect: window.frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
                panel.backgroundColor = .black
                panel.isOpaque = true
                panel.ignoresMouseEvents = true
                panel.order(.above, relativeTo: window.windowNumber)
                cover = panel
            }
        }
        print("PROBE_READY pid=\(ProcessInfo.processInfo.processIdentifier) window=\(window.windowNumber)")
        fflush(stdout)
    }
}

#if FLUTTER_PROBE
class Delegate: FlutterAppDelegate {
    override func applicationDidFinishLaunching(_ notification: Notification) {
        DispatchQueue.main.async { Fixture.start() }
    }
}
#else
class Delegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) { Fixture.start() }
}
#endif
let app = NSApplication.shared
let delegate = Delegate()
app.setActivationPolicy(.accessory)
app.delegate = delegate
app.run()
