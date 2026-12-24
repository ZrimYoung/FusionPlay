import AppKit
import Combine
import SwiftUI

/// Own unshown views only. No live receiver, workspace event observation,
/// global input, system media publication or desktop capture is involved.
@main struct PlaybackParitySmoke {
    @MainActor static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited); app.finishLaunching(); app.setActivationPolicy(.prohibited)
        Task { @MainActor in
            do { try await check(); exit(0) }
            catch { FileHandle.standardError.write(Data("FAIL: \(error)\n".utf8)); exit(1) }
        }
        app.run()
    }
    @MainActor static func check() async throws {
        func require(_ ok: Bool, _ message: String) throws {
            if !ok { throw NSError(domain: "PlaybackParity", code: 1, userInfo: [NSLocalizedDescriptionKey: message]) }
        }
        func descendants(_ root: NSView) -> [NSView] { [root] + root.subviews.flatMap(descendants) }
        let frontmost = NSWorkspace.shared.frontmostApplication?.processIdentifier
        let suite = "tech.zrim.fusionplay.parity." + UUID().uuidString
        let defaults = UserDefaults(suiteName: suite)!
        defer { defaults.removePersistentDomain(forName: suite) }
        try require(ReceiverStartupPreference.isEnabled(in: defaults), "Missing startup preference changed the default")
        try require(defaults.object(forKey: ReceiverStartupPreference.storageKey) == nil, "Reading startup preference wrote a default")
        defaults.set("zh-Hans", forKey: "appLanguage")
        let state = Snapshot(phase: .playing, title: "Clock fixture", artist: "Synthetic", album: "Check",
            trackId: "clock-fixture", artworkUrl: "", lyricsText: "[00:00]First line\n[00:10]Current line\n[00:30]Next line",
            durationMs: 120_000, positionMs: 10_000, controlsAvailable: true, volume: 50, message: "", address: "",
            output: "", queueMs: 0, outputLatencyMs: 0, scheduleErrorMs: 0, underruns: 0, droppedFrames: 0, resyncs: 0)
        let model = ReceiverModel.preview(state, artwork: nil,
            root: URL(fileURLWithPath: CommandLine.arguments[1]), preferences: defaults)
        let host = NSHostingView(rootView: AnyView(SettingsPanel(model: model).defaultAppStorage(defaults).appTypography()))
        let window = NSPanel(contentRect: CGRect(x: 0, y: 0, width: 820, height: 620),
            styleMask: [.nonactivatingPanel, .titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false; window.alphaValue = 0; window.contentView = host
        defer { window.contentView = nil; window.close() }
        func pump(_ delay: TimeInterval = 0.2) async {
            try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
            host.layoutSubtreeIfNeeded()
        }
        await pump()
        var publications = 0
        let observation = model.objectWillChange.sink { publications += 1 }
        defer { observation.cancel() }
        let before = model.displayedPositionMs!
        let start = ProcessInfo.processInfo.systemUptime
        await pump(0.35)
        let elapsed = UInt64((ProcessInfo.processInfo.systemUptime - start) * 1000)
        let advancement = model.displayedPositionMs! - before
        try require(abs(Double(advancement) - Double(elapsed)) < 25, "UI clock did not advance between source reports")
        try require(model.snapshot?.positionMs == 10_000, "UI clock changed authoritative source time")
        try require(publications == 0, "Playback clock republished the entire model")

        func startupSwitch() throws -> NSSwitch {
            let controls = descendants(host).compactMap { $0 as? NSSwitch }
            try require(controls.count == 1, "Receiver page did not expose one startup switch: \(controls.count)")
            return controls[0]
        }
        try startupSwitch().performClick(nil); await pump()
        try require(!model.autoStartReceiving && !ReceiverStartupPreference.isEnabled(in: defaults), "Startup switch did not persist false")
        try require(model.wantsReceiving && model.snapshot?.phase == .playing, "Startup preference stopped the current session")
        let stored = defaults.persistentDomain(forName: suite)!
        let restored = ReceiverModel.preview(state, artwork: nil,
            root: URL(fileURLWithPath: CommandLine.arguments[1]), preferences: defaults)
        try require(!restored.autoStartReceiving, "Saved startup false was not restored")
        try require(NSDictionary(dictionary: stored).isEqual(to: defaults.persistentDomain(forName: suite)!), "Restoring preferences rewrote them")
        try startupSwitch().performClick(nil); await pump()
        try require(model.autoStartReceiving && ReceiverStartupPreference.isEnabled(in: defaults), "Startup switch did not restore true")

        let devices = [AudioDevice(id: "a", name: "Output A", isDefault: true), AudioDevice(id: "b", name: "Output B", isDefault: false)]
        model.previewCalibration(outputID: "a", selected: "a", applied: "a", devices: devices)
        try require(model.syncAdjustmentAvailable, "Applied output calibration was disabled")
        model.previewCalibration(outputID: "a", selected: "b", applied: "a", devices: devices)
        try require(!model.syncAdjustmentAvailable, "Unapplied output draft enabled calibration")
        model.previewCalibration(outputID: "a", selected: "b", applied: "b", devices: devices)
        try require(!model.syncAdjustmentAvailable, "Failed output apply enabled the previous output calibration")
        model.previewCalibration(outputID: "b", selected: "b", applied: "b", devices: devices)
        try require(model.syncAdjustmentAvailable, "New applied output calibration was disabled")
        let changedDefault = [AudioDevice(id: "a", name: "Output A", isDefault: false), AudioDevice(id: "b", name: "Output B", isDefault: true)]
        model.previewCalibration(outputID: "a", selected: "", applied: "", devices: changedDefault)
        try require(!model.syncAdjustmentAvailable, "Stale default output enabled calibration")
        model.previewCalibration(outputID: "b", selected: "", applied: "", devices: changedDefault)
        try require(model.syncAdjustmentAvailable, "Current default output calibration was disabled")
        model.previewCalibration(outputID: "", selected: "", applied: "", devices: [])
        try require(!model.syncAdjustmentAvailable, "Missing output enabled calibration")

        defaults.set(PlayerLyricsBackgroundMode.frosted.rawValue, forKey: PlayerBackdropPreferences.lyricsBackgroundKey)
        defaults.set(NarrowPlayerLayout.ipadPaged.rawValue, forKey: NarrowPlayerLayout.storageKey)
        defaults.set("automatic", forKey: LyricsDisplayMode.storageKey)
        defaults.set(true, forKey: "playerControlsAlwaysVisible")
        let driver = PlayerResponsiveMotionDriver()
        defer { driver.stop() }
        window.setContentSize(CGSize(width: 1000, height: 700))
        host.rootView = AnyView(PlayerView(model: model, responsiveMotion: driver).defaultAppStorage(defaults).appTypography())
        await pump(0.4)
        let materials = descendants(host).compactMap { $0 as? PlayerLyricsBackdrop.BackdropView }
        try require(materials.count == 1, "Frosted lyrics background is missing or duplicated")
        guard let target = driver.targetPoseForCheck else { throw NSError(domain: "Missing canvas target", code: 1) }
        let surface = materials[0]
        var rect = surface.convert(surface.bounds, to: host)
        if !host.isFlipped { rect.origin.y = host.bounds.height - rect.maxY }
        let expected = target[.lyrics].frame
        try require(abs(rect.width - expected.width) < 1 && abs(rect.height - expected.height) < 1,
                    "Lyrics material inherited text bleed or the wrong role size")
        try require(surface.hitTest(CGPoint(x: surface.bounds.midX, y: surface.bounds.midY)) == nil,
                    "Lyrics material captured input")
        let buttons = descendants(host).compactMap { $0 as? PlayerTransportButton.TransportButton }
        try require(buttons.count == 3, "Player lost transport buttons")
        for button in buttons {
            let point = button.convert(CGPoint(x: button.bounds.midX, y: button.bounds.midY), to: host.superview)
            let hit = host.hitTest(point)
            try require(hit === button || hit?.isDescendant(of: button) == true, "Lyrics material covered a playback control")
        }
        // Exercise the production schedule after EOF with an identical source
        // value: source/token onChange alone cannot detect this reset.
        var shortState = state
        shortState.durationMs = 700; shortState.positionMs = 100
        let shortModel = ReceiverModel.preview(shortState, artwork: nil,
            root: URL(fileURLWithPath: CommandLine.arguments[1]))
        var positions: [UInt64] = []
        host.rootView = AnyView(PlaybackClockView(model: shortModel) { position in
            let _ = positions.append(position ?? UInt64.max)
            Text("Private clock fixture")
        })
        await pump(0.9)
        try require(positions.last == 700, "Clock did not settle at the item duration")
        let unchangedSource = shortModel.playbackTimeline.source
        shortModel.previewResetPlaybackClock()
        positions.removeAll()
        await pump(0.35)
        try require(shortModel.playbackTimeline.source == unchangedSource
                    && shortModel.playbackTimeline.pendingToken == nil,
                    "EOF restart fixture changed source or token")
        try require(Set(positions.filter { $0 > 100 && $0 < 700 }).count >= 2,
                    "EOF schedule stayed paused after an identical source was re-anchored")
        try require(!window.isVisible && !window.isKeyWindow && window.alphaValue == 0
                    && NSApp.activationPolicy() == .prohibited && !NSRunningApplication.current.isActive
                    && NSWorkspace.shared.frontmostApplication?.processIdentifier == frontmost,
                    "Silent parity check changed the foreground app or window visibility")
        print("PASS: monotonic UI clock with zero whole-model ticks and identical-source EOF recovery, actual startup toggle persistence and restore, seven calibration selection gates, exact frosted role bounds and transport input; no windows ordered or receiver started")
    }
}
