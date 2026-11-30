import AppKit
import WebKit

// usage: snap <index.html> <mock.js> <out-prefix> <scenario>...
let args = CommandLine.arguments
let page = URL(fileURLWithPath: args[1])
let mock = try! String(contentsOfFile: args[2], encoding: .utf8)
let prefix = args[3]
var scenarios = Array(args.dropFirst(4))

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)

final class Shooter: NSObject, WKNavigationDelegate {
    var web: WKWebView!
    var name = ""
    func next() {
        guard !scenarios.isEmpty else { exit(0) }
        name = scenarios.removeFirst()
        let cfg = WKWebViewConfiguration()
        cfg.userContentController.addUserScript(WKUserScript(source: mock, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        cfg.userContentController.addUserScript(WKUserScript(source: "window.__scenario = '\(name)';", injectionTime: .atDocumentStart, forMainFrameOnly: true))
        web = WKWebView(frame: NSRect(x: 0, y: 0, width: 860, height: 520), configuration: cfg)
        web.appearance = NSAppearance(named: .darkAqua)
        web.navigationDelegate = self
        web.loadFileURL(page, allowingReadAccessTo: page.deletingLastPathComponent())
    }
    func webView(_ w: WKWebView, didFinish _: WKNavigation!) {
        let script = try! String(contentsOfFile: CommandLine.arguments[2].replacingOccurrences(of: "mock.js", with: "scenarios.js"), encoding: .utf8)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            w.evaluateJavaScript(script) { _, err in
                if let err { print("js error: \(err)") }
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.8) {
                    w.takeSnapshot(with: nil) { img, _ in
                        let rep = NSBitmapImageRep(data: img!.tiffRepresentation!)!
                        try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: "\(prefix)-\(self.name).png"))
                        print("wrote \(prefix)-\(self.name).png")
                        self.next()
                    }
                }
            }
        }
    }
}
let s = Shooter()
s.next()
app.run()
