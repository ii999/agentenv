// Disposable AppKit destination for macOS desktop credential-fill tests.
// Only this fixture reads back its own synthetic text; production
// credential-fill never reads control values. The report records lengths and
// match results so no harness or agent transcript has to carry the value.
//
// Arguments: --expected-file <path> --report <path>
// While <report>.swap exists, the API key field is replaced once by a new
// field with the same label, which changes its accessibility identity.
// While <report>.steal exists, the first edit of the API key field moves
// keyboard focus to the password field.
// While <report>.reference exists, each field also reports whether its
// content equals that file's text ("unchanged"), again without the content.
import AppKit

final class Fixture: NSObject, NSApplicationDelegate, NSTextFieldDelegate {
    private var window: NSWindow!
    private var apiKey = NSTextField(frame: NSRect(x: 20, y: 150, width: 460, height: 24))
    private var swapped = false
    private let password = NSSecureTextField(frame: NSRect(x: 20, y: 100, width: 460, height: 24))
    private let button = NSButton(frame: NSRect(x: 20, y: 50, width: 200, height: 30))
    private var expectedPath = ""
    private var reportPath = ""

    func applicationDidFinishLaunching(_ notification: Notification) {
        let arguments = CommandLine.arguments
        if let index = arguments.firstIndex(of: "--expected-file"), index + 1 < arguments.count {
            expectedPath = arguments[index + 1]
        }
        if let index = arguments.firstIndex(of: "--report"), index + 1 < arguments.count {
            reportPath = arguments[index + 1]
        }
        window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 500, height: 200),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false)
        window.title = "agentenv desktop fixture"
        apiKey.placeholderString = "API key"
        apiKey.setAccessibilityLabel("API key")
        apiKey.delegate = self
        password.placeholderString = "Password"
        password.setAccessibilityLabel("Password")
        password.delegate = self
        button.title = "Not a text input"
        button.bezelStyle = .rounded
        button.target = self
        button.action = #selector(report)
        for view in [apiKey, password, button] as [NSView] {
            window.contentView?.addSubview(view)
        }
        window.center()
        // Launched in the background (open -g), the fixture never activates
        // itself: the lab exercises filling an inactive application.
        window.makeKeyAndOrderFront(nil)
        // Focus and activation changes have no text delegate callback.
        Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in self?.report() }
        report()
    }

    func controlTextDidChange(_ notification: Notification) {
        if (notification.object as? NSTextField) === apiKey,
            FileManager.default.fileExists(atPath: reportPath + ".steal")
        {
            try? FileManager.default.removeItem(atPath: reportPath + ".steal")
            window.makeFirstResponder(password)
        }
        report()
    }

    private func swapIfRequested() {
        guard !swapped, FileManager.default.fileExists(atPath: reportPath + ".swap") else { return }
        swapped = true
        let replacement = NSTextField(frame: apiKey.frame)
        replacement.placeholderString = "API key"
        replacement.setAccessibilityLabel("API key")
        replacement.delegate = self
        apiKey.removeFromSuperview()
        window.contentView?.addSubview(replacement)
        apiKey = replacement
    }

    @objc func report() {
        guard !reportPath.isEmpty else { return }
        swapIfRequested()
        let expected = (try? String(contentsOfFile: expectedPath, encoding: .utf8)) ?? ""
        let reference = try? String(contentsOfFile: reportPath + ".reference", encoding: .utf8)
        func field(_ value: String) -> [String: Any] {
            var result: [String: Any] = [
                "length": value.unicodeScalars.count,
                "matches": !expected.isEmpty && value == expected,
            ]
            if let reference { result["unchanged"] = value == reference }
            return result
        }
        let responder = window.firstResponder
        var focused = "other"
        if let editor = responder as? NSText, let owner = editor.delegate as? NSTextField {
            focused = owner === apiKey ? "api_key" : owner === password ? "password" : "other"
        }
        let body: [String: Any] = [
            "pid": ProcessInfo.processInfo.processIdentifier,
            "active": NSApp.isActive,
            "focused": focused,
            "api_key": field(apiKey.stringValue),
            "password": field(password.stringValue),
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: body, options: [.sortedKeys]) else { return }
        let temporary = reportPath + ".tmp"
        if FileManager.default.createFile(atPath: temporary, contents: data) {
            _ = try? FileManager.default.replaceItemAt(
                URL(fileURLWithPath: reportPath), withItemAt: URL(fileURLWithPath: temporary))
            if !FileManager.default.fileExists(atPath: reportPath) {
                try? FileManager.default.moveItem(atPath: temporary, toPath: reportPath)
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

let app = NSApplication.shared
let delegate = Fixture()
app.delegate = delegate
app.setActivationPolicy(.regular)
app.run()
