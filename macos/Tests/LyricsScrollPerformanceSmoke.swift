import AppKit
import SwiftUI

private final class ScrollProbePanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

/// Measure the real row translation independently of NSScrollView's motion.
/// Counts are for one line change, not compositor frames or a wall-time budget.
@main struct LyricsScrollPerformanceSmoke {
    @MainActor static func main() {
        guard #available(macOS 15, *) else { print("SKIP: native lyric renderer requires macOS 15"); return }
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        app.finishLaunching()
        app.setActivationPolicy(.prohibited)
        Task { @MainActor in
            do { try await run(); exit(0) }
            catch { FileHandle.standardError.write(Data("FAIL: \(error)\n".utf8)); exit(1) }
        }
        app.run()
    }

    @MainActor private static func run() async throws {
        func require(_ condition: Bool, _ message: String) throws {
            if !condition { throw NSError(domain: "LyricsScroll", code: 1, userInfo: [NSLocalizedDescriptionKey: message]) }
        }
        UserDefaults.standard.setVolatileDomain([
            "appLanguage": "zh-Hans", "uiFontFamily": "", "uiFontWeight": 400,
            "staggerLyricMotion": true, "lyricStaggerMilliseconds": 550,
            "lyricLineMoveMilliseconds": 620, "lyricsFontScalePercent": 100
        ], forName: UserDefaults.argumentDomain)
        let document = LyricsDocument((0..<40).map {
            String(format: "[00:%02d]", $0) + "第 \($0) 行，原生滚动性能测试"
        }.joined(separator: "\n"))
        func fixture(_ position: UInt64) -> some View {
            LyricsView(document: document, positionMs: position, loading: false, connected: true,
                       compact: false, canSeek: true, seek: { _ in }, checkReduceMotion: false, checkVoiceOver: false)
                .appTypography().environment(\.colorScheme, .dark)
        }
        let host = NSHostingView(rootView: fixture(12_000))
        let panel = ScrollProbePanel(contentRect: NSRect(x: 20, y: 20, width: 650, height: 750),
            styleMask: [.nonactivatingPanel, .borderless], backing: .buffered, defer: false)
        panel.isReleasedWhenClosed = false
        panel.alphaValue = 0
        panel.ignoresMouseEvents = true
        panel.contentView = host
        panel.orderBack(nil)
        defer { panel.orderOut(nil); panel.contentView = nil; panel.close() }
        try await Task.sleep(for: .milliseconds(750))
        host.layoutSubtreeIfNeeded()
        func views(_ root: NSView) -> [NSView] { [root] + root.subviews.flatMap(views) }
        let children = views(host)
        guard let clip = children.compactMap({ $0 as? NSScrollView }).first?.contentView,
              let row = children.compactMap({ $0 as? LyricsViewportRowView }).first(where: { $0.lineID == 17 })
        else { throw NSError(domain: "LyricsScroll", code: 2, userInfo: [NSLocalizedDescriptionKey: "Missing live lyric row"]) }

        func documentY() -> CGFloat {
            if let source = row.layer?.presentation(), let target = host.layer?.presentation() {
                return source.convert(CGPoint.zero, to: target).y + clip.bounds.minY
            }
            return row.convert(.zero, to: host).y + clip.bounds.minY
        }
        let rest = documentY(), origin = clip.bounds.minY
        func sample(for duration: TimeInterval) async throws -> [CGFloat] {
            let start = ProcessInfo.processInfo.systemUptime
            var values = [CGFloat]()
            repeat {
                try await Task.sleep(for: .milliseconds(8))
                try require(row.window === panel && row.lineID == 17, "Row was detached or recycled")
                values.append(documentY() - rest)
            } while ProcessInfo.processInfo.systemUptime - start < duration
            return values
        }
        var wave: LyricsFollowWave?
        LyricsViewCheckEvents.wave = { wave = $0 }
        defer { LyricsViewCheckEvents.wave = nil }
        NativeLyricsReflowBenchmark.reset()
        host.rootView = fixture(13_000)
        let offsets = try await sample(for: 1.4)
        let counts = NativeLyricsReflowBenchmark.snapshot()
        let draws = Int(counts["rendererDraws"] ?? 0), layouts = Int(counts["layoutCallbacks"] ?? 0)
        let peak = offsets.max() ?? 0
        print("One follow: peak=\(peak)pt rendererDraws=\(draws) layoutCallbacks=\(layouts)")
        try require(clip.bounds.minY > origin + 30 && (20...38).contains(peak), "Missing scroll or stagger")
        try require(wave == nil && abs(documentY() - rest) < 2, "Follow wave did not settle")
        // The old per-row timeline typically issued >500 draws and >900 parses.
        try require(draws < 160 && layouts < 300, "Steady-width scroll repeatedly redrew or parsed glyphs")

        host.rootView = fixture(14_000)
        try await Task.sleep(for: .milliseconds(350))
        let before = documentY() - rest
        try require(wave?.duration == 0.62 && wave?.span == 0.55 && before > 15, "Expected active stagger during resize")
        NotificationCenter.default.post(name: NSWindow.willStartLiveResizeNotification, object: panel)
        // Keep typography and line breaks fixed to isolate the 180 ms handoff.
        panel.setContentSize(NSSize(width: 636, height: 750))
        host.layoutSubtreeIfNeeded()
        let tail = try await sample(for: 0.30)
        NotificationCenter.default.post(name: NSWindow.didEndLiveResizeNotification, object: panel)
        try require(tail.contains { $0 > before * 0.2 && $0 < before * 0.8 }, "Resize snapped the stagger to zero")
        try require(abs(documentY() - rest) < 2 && wave == nil, "Resize did not release the stagger")
        try require(!panel.isKeyWindow && !panel.isMainWindow && panel.alphaValue == 0 && NSApp.activationPolicy() == .prohibited,
                    "Fixture must remain invisible and inactive")
        print("PASS: stagger, stable text rendering, interrupted follow and resize settling")
    }
}
