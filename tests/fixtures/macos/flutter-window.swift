import Cocoa
import FlutterMacOS

class ProbeFlutterViewController: FlutterViewController {
  override func mouseMoved(with event: NSEvent) {
    print("CONTROLLER mouseMoved x=\(event.locationInWindow.x) y=\(event.locationInWindow.y)")
    super.mouseMoved(with: event)
  }

  override func mouseEntered(with event: NSEvent) {
    print("CONTROLLER mouseEntered")
    super.mouseEntered(with: event)
  }

  override func mouseDragged(with event: NSEvent) {
    print("CONTROLLER mouseDragged")
    super.mouseDragged(with: event)
  }
}

class MainFlutterWindow: NSWindow {
  override func sendEvent(_ event: NSEvent) {
    if event.type == .mouseMoved {
      print("WINDOW mouseMoved accepts=\(acceptsMouseMovedEvents) key=\(isKeyWindow) active=\(NSApp.isActive)")
    }
    super.sendEvent(event)
  }

  override func awakeFromNib() {
    let flutterViewController = ProbeFlutterViewController()
    let windowFrame = self.frame
    self.contentViewController = flutterViewController
    self.setFrame(windowFrame, display: true)

    RegisterGeneratedPlugins(registry: flutterViewController)

    super.awakeFromNib()
    NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .leftMouseUp, .leftMouseDragged, .mouseMoved, .keyDown, .keyUp, .flagsChanged]) { event in
      print("NATIVE type=\(event.type.rawValue) t=\(event.timestamp) flags=\(event.modifierFlags.rawValue) x=\(event.locationInWindow.x) y=\(event.locationInWindow.y)")
      fflush(stdout)
      return event
    }
    print("INTERVAL \(NSEvent.doubleClickInterval)")
    if ProcessInfo.processInfo.environment["QRACER_FLUTTER_TEST_VISIBLE"] == "1" {
      level = .floating
      orderFrontRegardless()
    } else {
      orderBack(nil)
    }
  }
}
