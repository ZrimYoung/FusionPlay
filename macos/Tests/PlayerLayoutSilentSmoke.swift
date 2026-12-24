import AppKit
import SwiftUI

@main struct PlayerLayoutSilentSmoke {
    @MainActor static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited); app.finishLaunching(); app.setActivationPolicy(.prohibited)
        Task { @MainActor in
            do { try await check(); exit(0) }
            catch { FileHandle.standardError.write(Data("FAIL: \(error)\n".utf8)); exit(1) }
        }
        app.run()
    }
    @MainActor private static func check() async throws {
        let defaults = UserDefaults.standard
        guard let domain = Bundle.main.bundleIdentifier, domain == "tech.zrim.fusionplay.narrow-ui-check" else {
            throw NSError(domain: "Unexpected test bundle", code: 1)
        }
        defaults.removePersistentDomain(forName: domain)
        defaults.register(defaults: ["appLanguage": "en", "playerShowsTransport": false, "playerShowsProgress": true,
            "playerLyricsDisplayMode": "never", "playerWindowPinned": false, "playerControlsAlwaysVisible": true,
            "playerShowsLyricsButton": true, "lyricsPageShowsArtwork": true, "lyricsPageShowsTrackInfo": true,
            NarrowPlayerLayout.storageKey: NarrowPlayerLayout.squarePaged.rawValue])
        defer { defaults.removePersistentDomain(forName: domain) }
        let root = URL(fileURLWithPath: ProcessInfo.processInfo.environment["FUSIONPLAY_NARROW_CHECK_ROOT"]!)
        let output = URL(fileURLWithPath: ProcessInfo.processInfo.environment["FUSIONPLAY_NARROW_CHECK_OUTPUT"]!)
        let state = Snapshot(phase: .playing, title: "A long synthetic song title for silent layout checks",
            artist: "A synthetic artist", album: "A synthetic album", trackId: "silent-layout", artworkUrl: "",
            lyricsText: "[00:00]A quiet morning\n[00:06]A new line to read\n[00:12]Another line",
            durationMs: 180_000, positionMs: 8_000, controlsAvailable: true, volume: 50,
            message: "", address: "", output: "", queueMs: 0, outputLatencyMs: 0, scheduleErrorMs: 0,
            underruns: 0, droppedFrames: 0, resyncs: 0)
        let image = NSImage(size: NSSize(width: 512, height: 512), flipped: false) { rect in
            NSGradient(starting: .systemIndigo, ending: .systemPink)?.draw(in: rect, angle: 45); return true
        }
        let model = ReceiverModel.preview(state, artwork: image, root: root)
        let motion = PlayerResponsiveMotionDriver(animationsEnabled: false)
        let host = NSHostingView(rootView: PlayerView(model: model, responsiveMotion: motion).appTypography())
        let window = NSPanel(contentRect: NSRect(x: 0, y: 0, width: 420, height: 700),
            styleMask: [.nonactivatingPanel, .titled, .resizable, .fullSizeContentView], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false; window.alphaValue = 0; window.contentView = host
        defer { window.contentView = nil; window.close() }
        func require(_ value: Bool, _ text: String) throws {
            if !value { throw NSError(domain: "SilentPlayerLayout", code: 1, userInfo: [NSLocalizedDescriptionKey: text]) }
        }
        func settle() async throws {
            try? await Task.sleep(nanoseconds: 450_000_000)
            host.layoutSubtreeIfNeeded()
            try require(window.alphaValue == 0 && !window.isVisible && !window.isKeyWindow
                && NSApp.activationPolicy() == .prohibited
                && NSWorkspace.shared.frontmostApplication?.processIdentifier != getpid(),
                "Silent check displayed a window or changed foreground focus")
        }
        func snapshot() throws -> PlayerAppearanceCheckSnapshot {
            guard let value = PlayerAppearanceCheckState.latest else { throw NSError(domain: "No live view state", code: 1) }
            return value
        }
        func capture(_ name: String) throws {
            host.layoutSubtreeIfNeeded()
            guard let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
                throw NSError(domain: "No offscreen bitmap", code: 1)
            }
            host.cacheDisplay(in: host.bounds, to: bitmap)
            try bitmap.representation(using: .png, properties: [:])?.write(to: output.appendingPathComponent(name + ".png"))
        }
        try await settle()
        var value = try snapshot()
        try require(value.cover && !value.transport && value.progress, "Legacy shared preferences were not preserved")
        try require(!value.lyricsArtwork && !value.lyricsInfo, "Album-only lyric header leaked into cover mode")
        defaults.set(true, forKey: "coverPlayerShowsTransport"); defaults.set(false, forKey: "coverPlayerShowsProgress")
        try await settle(); value = try snapshot()
        try require(value.cover && value.transport && !value.progress, "Cover-specific display did not update live")
        defaults.set(NarrowPlayerLayout.ipadPaged.rawValue, forKey: NarrowPlayerLayout.storageKey)
        try await settle(); value = try snapshot()
        try require(!value.cover && !value.transport && value.progress, "Album mode inherited cover overrides")
        try require(value.lyricsArtwork && value.lyricsInfo, "Album lyric header preferences disappeared")
        defaults.set(false, forKey: "albumPlayerShowsProgress"); defaults.set(true, forKey: "albumPlayerShowsTransport")
        try await settle()
        defaults.set(NarrowPlayerLayout.squarePaged.rawValue, forKey: NarrowPlayerLayout.storageKey)
        try await settle(); value = try snapshot()
        try require(value.cover && value.transport && !value.progress, "Cover preference was lost on switching back")
        defaults.set(NarrowPlayerLayout.ipadPaged.rawValue, forKey: NarrowPlayerLayout.storageKey)
        try await settle(); value = try snapshot()
        try require(!value.cover && value.transport && !value.progress, "Album preference was lost on switching back")
        try require(defaults.object(forKey: "playerShowsTransport") as? Bool == false
            && defaults.object(forKey: "playerShowsProgress") as? Bool == true, "Legacy preferences were overwritten")
        defaults.set(true, forKey: "albumPlayerShowsProgress")
        for size in [NSSize(width: 284, height: 634), NSSize(width: 547, height: 634), NSSize(width: 420, height: 870)] {
            window.setContentSize(size); try await settle()
            try capture("silent-album-\(Int(size.width))-\(Int(size.height))")
        }
        // The bottom grip changes the narrow layout, not the current song's
        // visibility in a wide window. Keep the exact same track throughout.
        func grip(in view: NSView) -> CoverLyricsResizeGrip? {
            if let grip = view as? CoverLyricsResizeGrip { return grip }
            for child in view.subviews { if let found = grip(in: child) { return found } }
            return nil
        }
        func resize(_ width: CGFloat, _ height: CGFloat) async throws {
            window.setContentSize(NSSize(width: width, height: height))
            try await settle()
            try require(motion.key?.compact == (width < 600), "Layout did not cross the expected breakpoint")
        }
        func lyricsVisible(_ visible: Bool, _ reason: String) throws {
            guard let node = motion.targetPoseForCheck?[.lyrics] else { throw NSError(domain: "Missing lyrics node", code: 1) }
            let onScreen = node.opacity > 0.5 && node.frame.intersects(host.bounds) && node.frame.height > 1
            try require(onScreen == visible && model.lyricsAvailable, reason)
        }
        defaults.set(NarrowPlayerLayout.original.rawValue, forKey: NarrowPlayerLayout.storageKey)
        defaults.set("automatic", forKey: LyricsDisplayMode.storageKey)
        try await settle()
        try lyricsVisible(true, "Automatic stacked lyrics missing")
        try require(grip(in: host)?.accessibilityPerformDecrement() == true, "Cannot collapse lyrics")
        try await settle()
        try lyricsVisible(false, "Collapsed cover still has a lyric strip")
        try await resize(880, 700)
        try lyricsVisible(true, "Collapsing a compact cover hid automatic wide lyrics on the same song")
        try await resize(420, 420)
        try lyricsVisible(false, "Returning to the compact cover lost the collapsed layout")
        try await resize(600, 640)
        try lyricsVisible(true, "Repeated expansion lost automatic lyrics at the breakpoint")
        defaults.set("never", forKey: LyricsDisplayMode.storageKey)
        try await settle()
        try lyricsVisible(false, "Never mode showed wide lyrics")
        try await resize(420, 420)
        try require(grip(in: host)?.accessibilityPerformIncrement() == true, "Cannot expand narrow lyrics")
        try await settle()
        try lyricsVisible(true, "Explicit narrow expansion failed")
        try await resize(900, 700)
        try lyricsVisible(false, "Manual narrow expansion overrode never mode in the wide window")
        try await resize(420, 720)
        try lyricsVisible(true, "Wide window lost the remembered narrow expansion")
        defaults.set(false, forKey: "coverLyricsExpandedByDragging")
        defaults.set(NarrowPlayerLayout.ipadPaged.rawValue, forKey: NarrowPlayerLayout.storageKey)
        try await settle()
        print("PASS: same-song compact collapse and wide automatic lyrics, repeat at 600pt, never mode and narrow-only forced expansion")
        // Confirm saved per-layout values survive a fresh view instance.
        window.contentView = nil
        let reopened = NSHostingView(rootView: PlayerView(model: model).appTypography())
        window.contentView = reopened; try await settle()
        value = try snapshot()
        try require(!value.cover && value.transport && value.progress, "Fresh view did not restore album preferences")
        print("PASS: fully offscreen PlayerView, live per-layout controls/progress, legacy fallback, switching and restoration, album-only header; no window ordering, receiver, screen capture or focus changes")
    }
}
