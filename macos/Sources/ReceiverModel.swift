import AppKit
import SwiftUI

final class ReceiverEvents: StateListener, @unchecked Sendable {
    weak var model: ReceiverModel?
    init(_ model: ReceiverModel) { self.model = model }
    func onState(state: Snapshot) {
        DispatchQueue.main.async { [weak self] in self?.model?.accept(state) }
    }
}

@MainActor
final class ReceiverModel: ObservableObject {
    static let shared = ReceiverModel()
    @Published var miniPlayerRequest = 0
    private let displayMetadataCache = DisplayMetadataCache()
    var correctedDisplayMetadata: DisplayMetadata {
        guard let state = snapshot else { return DisplayMetadata(title: "", artist: "", album: "") }
        return displayMetadataCache.resolve(state)
    }
    @Published var snapshot: Snapshot?
    @Published private(set) var playbackTimeline = PlaybackTimeline()
    @Published private(set) var scrubbing = false
    @Published private(set) var volumeIsEditing = false
    private var scrubbers = Set<UUID>()
    private var seekExpiryTask: Task<Void, Never>?
    private var activeSeek: UInt64?
    var playerInteractionActive: Bool { scrubbing || volumeIsEditing }
    var displayedPositionMs: UInt64? { playbackTimeline.displayPosition(now: ProcessInfo.processInfo.systemUptime) }
    var seekPending: Bool { playbackTimeline.isPending }
    func setScrubbing(_ id: UUID, _ active: Bool) {
        if active { scrubbers.insert(id) } else { scrubbers.remove(id) }
        scrubbing = !scrubbers.isEmpty
    }
    @Published var name = "FusionPlay-Mac"
    @Published var interfaceName = ""
    @Published var outputDevice = ""
    @Published private var volumeInteraction = VolumeInteraction()
    var volume: Double {
        get { volumeInteraction.value }
        set { volumeInteraction.edit(newValue) }
    }
    private var volumeAckTask: Task<Void, Never>?
    @Published var networks: [NetworkInterface] = []
    @Published var outputs: [AudioDevice] = []
    @Published var error = ""
    @Published var busy = false
    @Published var syncAdjustment = 0.0
    @Published var syncAdjustmentBusy = false
    @Published var syncAdjustmentError = ""
    @Published var initialized = false
    @Published var wantsReceiving = false
    @Published var autoStartReceiving = true {
        didSet {
            guard autoStartReceiving != oldValue, initialized, let startupPreferences else { return }
            ReceiverStartupPreference.save(autoStartReceiving, in: startupPreferences)
        }
    }
    @Published private(set) var syncAdjustmentOutputID = ""
    @Published private(set) var syncAdjustmentOutputName = ""
    private var syncCalibrationRevision: UInt64 = 0
    private var activeCalibrationSave: UInt64?
    private var startupPreferences: UserDefaults?
    var playbackClockSuspended: Bool { sleeping || terminating }
    var syncAdjustmentAvailable: Bool {
        initialized && !busy && !syncAdjustmentBusy && !sleeping && !terminating
            && !syncAdjustmentOutputID.isEmpty
            && outputDevice == appliedSettings?.outputDevice
            && outputs.first { outputDevice.isEmpty ? $0.isDefault : $0.id == outputDevice }?.id == syncAdjustmentOutputID
    }
    @Published var controlBusy = false
    @Published var seekMessage = ""
    @Published private(set) var controlMessage = ""
    private var controlMessageExpiry: Task<Void, Never>?
    private func showControlMessage(_ message: String) {
        controlMessageExpiry?.cancel()
        controlMessage = message
        guard !message.isEmpty else { return }
        controlMessageExpiry = Task { [weak self] in
            do { try await Task.sleep(nanoseconds: 3_000_000_000) } catch { return }
            self?.controlMessage = ""
        }
    }
    @Published private(set) var lyrics = LyricsDocument("")
    @Published private(set) var lyricsLoading = false
    @Published private(set) var lyricsAvailable = false
    private var lyricsTask: Task<Void, Never>?
    private var lyricsKey = ""
    private var lyricsSource = ""
    @Published var artwork: NSImage?
    @Published var artworkStatus = "尚未连接"
    @Published var artworkLoading = false
    let root: URL
    private let backend = DispatchQueue(label: "FusionPlay.host", qos: .userInitiated)
    private var receiver: Receiver?
    private var listener: ReceiverEvents?
    private var subscription: UInt64?
    private var timer: Timer?
    private var sleeping = false
    private var signature = ""
    private var retryCount = 0
    private var appliedSettings: Settings?
    private lazy var systemMedia = SystemMediaController(
        seek: { [weak self] request in self?.handleSystemSeek(request) },
        send: { [weak self] command in self?.control(command) }
    )
    private var artworkTask: Task<Void, Never>?
    private var artworkKey = ""
    private var terminating = false

#if FUSIONPLAY_UI_CHECKS
    // Render production views in an isolated test process without starting a receiver,
    // observing workspace events, or registering a system media session.
    static func preview(_ state: Snapshot, artwork: NSImage?, root: URL, preferences: UserDefaults? = nil) -> ReceiverModel {
        ReceiverModel(preview: state, artwork: artwork, root: root, preferences: preferences)
    }
    var previewControlCommand: ((PlaybackCommand) -> Void)?
    func previewCalibration(outputID: String, selected: String, applied: String, devices: [AudioDevice]) {
        outputs = devices; outputDevice = selected
        appliedSettings = Settings(name: name, interfaceName: interfaceName, outputDevice: applied, volume: 50)
        applySyncCalibration(.success(OutputSyncCalibration(outputDeviceId: outputID, adjustmentMs: -35)), force: true)
    }
    func previewResetPlaybackClock() {
        guard let source = playbackTimeline.source else { return }
        playbackTimeline.cancel(); playbackTimeline.resetPosition()
        playbackTimeline.observe(source, now: ProcessInfo.processInfo.systemUptime)
    }
    func previewLyricsUpdate(_ state: Snapshot) {
        snapshot = state
        updateLyrics(state)
    }
    private init(preview state: Snapshot, artwork: NSImage?, root: URL, preferences: UserDefaults?) {
        self.root = root; self.snapshot = state; self.artwork = artwork
        self.startupPreferences = preferences
        self.autoStartReceiving = preferences.map { ReceiverStartupPreference.isEnabled(in: $0) } ?? true
        self.initialized = true; self.wantsReceiving = true
        self.lyrics = LyricsDocument(state.lyricsText)
        self.lyricsAvailable = !self.lyrics.lines.isEmpty
        self.networks = []; self.outputs = []
        self.playbackTimeline.observe(PlaybackObservation(trackID: state.trackId, title: state.title,
            duration: state.durationMs, position: state.positionMs, connected: state.controlsAvailable,
            playing: state.phase == .playing), now: ProcessInfo.processInfo.systemUptime)
    }
#endif
    private init() {
        root = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/FusionPlay", isDirectory: true)
        startupPreferences = .standard
        autoStartReceiving = ReceiverStartupPreference.isEnabled()
        let data = root.appendingPathComponent("data").path
        backend.async { [weak self] in
            do {
                let receiver = try Receiver(dataDirectory: data)
                let settings = receiver.settings()
                let calibration = Result { try receiver.outputSyncCalibration() }
                let networks = try networkInterfaces()
                let outputs = try audioDevices()
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating else { return }
                    self.receiver = receiver
                    self.appliedSettings = settings
                    self.name = settings.name; self.interfaceName = settings.interfaceName
                    self.outputDevice = settings.outputDevice
                    self.volumeInteraction.observe(Double(settings.volume))
                    self.networks = networks; self.outputs = outputs
                    self.applySyncCalibration(calibration, force: true)
                    self.snapshot = receiver.snapshot()
                    let listener = ReceiverEvents(self); self.listener = listener
                    self.subscription = receiver.subscribe(listener: listener)
                    self.initialized = true
                    self.timer = Timer.scheduledTimer(withTimeInterval: 3, repeats: true) { [weak self] _ in
                        Task { @MainActor [weak self] in self?.refreshDevices() }
                    }
                    // Start once after restoring persisted settings and subscribing.
                    // Reopening a window must not override a user's explicit stop.
                    if self.autoStartReceiving { self.start() }
                }
            } catch { DispatchQueue.main.async { [weak self] in self?.error = String(describing: error) } }
        }
        let center = NSWorkspace.shared.notificationCenter
        center.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in self?.suspendForSleep() }
        }
        center.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.sleeping = false
                self?.retryCount = 0
                if self?.wantsReceiving == true { self?.restartApplied() }
            }
        }
    }

    var phaseLabel: String {
        guard let phase = snapshot?.phase else { return initialized ? "未启动" : "准备中" }
        switch phase {
        case .stopped: return "未启动"
        case .starting: return "正在启动"
        case .ready: return "等待连接"
        case .connected: return "已连接"
        case .playing: return "正在播放"
        case .paused: return "已暂停"
        case .failed: return "需要处理"
        }
    }
    func accept(_ state: Snapshot) {
        guard !terminating else { return }
        if snapshot?.trackId != state.trackId || snapshot?.title != state.title || !state.controlsAvailable { seekMessage = "" }
        snapshot = state
        playbackTimeline.observe(PlaybackObservation(trackID: state.trackId, title: state.title,
            duration: state.durationMs, position: state.positionMs,
            connected: state.controlsAvailable, playing: state.phase == .playing), now: ProcessInfo.processInfo.systemUptime)
        if !playbackTimeline.isPending { seekExpiryTask?.cancel() }
        volumeInteraction.observe(Double(state.volume))
        if !state.controlsAvailable && !controlMessage.isEmpty { showControlMessage("") }
        updateLyrics(state)
        updateArtwork(state)
        if busy || sleeping { systemMedia.clear() }
        else { systemMedia.update(state, busy: controlBusy, artwork: artworkLoading ? nil : artwork, canSeek: canSeek) }
        if state.phase == .failed { error = state.message }
    }
    var canControl: Bool { snapshot?.controlsAvailable == true && !busy && !controlBusy && !sleeping && !terminating }
    func togglePlayback() { control(snapshot?.phase == .playing ? .pause : .play) }
    func control(_ command: PlaybackCommand) {
#if FUSIONPLAY_UI_CHECKS
        // A fixture records the real button-to-command route without a receiver.
        if receiver == nil, canControl, let previewControlCommand {
            previewControlCommand(command)
            return
        }
#endif
        guard let receiver, canControl, !terminating else { return }
        controlBusy = true; showControlMessage("")
        if let snapshot { systemMedia.update(snapshot, busy: true, artwork: artworkLoading ? nil : artwork, canSeek: false) }
        backend.async { [weak self] in
            do {
                let outcome = try receiver.control(command: command)
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating else { return }
                    self.controlBusy = false
                    self.accept(receiver.snapshot())
                    if self.snapshot?.controlsAvailable == true && !outcome.confirmed {
                        self.showControlMessage(outcome.dispatched ? "播放源尚未确认操作" : "播放控制失败")
                    }
                }
            } catch {
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating else { return }
                    self.controlBusy = false; self.showControlMessage("播放控制失败")
                    self.accept(receiver.snapshot())
                }
            }
        }
    }
    var canSeek: Bool { canControl && (snapshot?.durationMs ?? 0) > 0 && snapshot?.positionMs != nil }
    private func handleSystemSeek(_ request: MediaSeekRequest) {
        guard let state = snapshot else { return }
        guard request.isCurrent(in: state, canSeek: canSeek) else {
            // A queued callback can outlive its original track or availability.
            // Restore the current command gate without resetting the media clock.
            if receiver != nil, !busy, !sleeping, !terminating {
                systemMedia.update(state, busy: controlBusy, artwork: artworkLoading ? nil : artwork, canSeek: canSeek)
            }
            return
        }
        seek(to: request.positionMs)
    }
    func seek(to position: UInt64) {
        guard let receiver, let state = snapshot, canSeek, let duration = state.durationMs,
              let token = playbackTimeline.begin(target: min(position, duration), now: ProcessInfo.processInfo.systemUptime) else { return }
        activeSeek = token
        controlBusy = true; seekMessage = ""
        seekExpiryTask?.cancel()
        seekExpiryTask = Task { [weak self] in
            do { try await Task.sleep(nanoseconds: 5_000_000_000) } catch { return }
            guard let self, !self.terminating,
                  self.playbackTimeline.expire(token, now: ProcessInfo.processInfo.systemUptime) else { return }
            self.seekMessage = "手机尚未确认跳转"
        }
        systemMedia.update(state, busy: true, artwork: artworkLoading ? nil : artwork, canSeek: false)
        backend.async { [weak self] in
            do {
                let result = try receiver.seek(positionMs: min(position, duration), expectedTrackId: state.trackId, expectedTitle: state.title)
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating, self.activeSeek == token else { return }
                    self.controlBusy = false; self.activeSeek = nil
                    self.accept(receiver.snapshot())
                    self.playbackTimeline.complete(token, dispatched: result.dispatched || result.confirmed)
                    if !result.dispatched && !result.confirmed,
                       self.snapshot?.trackId == state.trackId, self.snapshot?.title == state.title {
                        self.seekMessage = "跳转失败，请重试"
                    }
                }
            } catch {
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating, self.activeSeek == token else { return }
                    self.controlBusy = false; self.activeSeek = nil
                    self.accept(receiver.snapshot())
                    self.playbackTimeline.complete(token, dispatched: false)
                    if self.snapshot?.controlsAvailable == true,
                       self.snapshot?.trackId == state.trackId, self.snapshot?.title == state.title {
                        self.seekMessage = "跳转失败，请重试"
                    }
                }
            }
        }
    }
    func refreshDisplayPresentation() {
        // Preview models have no receiver and must never register a real media
        // session. A live paused session still needs immediate preference edits.
        guard receiver != nil, let state = snapshot, !busy, !sleeping else { return }
        systemMedia.update(state, busy: controlBusy, artwork: artworkLoading ? nil : artwork, force: true, canSeek: canSeek)
    }
    private func updateLyricsAvailability() {
        let available = LyricsAutoVisibility.resolve(hasLyrics: !lyrics.lines.isEmpty, loading: lyricsLoading,
                                                     previouslyVisible: lyricsAvailable)
        if lyricsAvailable != available { lyricsAvailable = available }
    }
    private func updateLyrics(_ state: Snapshot) {
        // Publish availability after the whole state update so a new lyric
        // payload does not briefly collapse the player while it is parsed.
        defer { updateLyricsAvailability() }
        // Lyrics are transient media state. Parse only changed text, away from
        // the main/audio threads, and discard work belonging to an old track.
        let key = state.controlsAvailable ? (state.trackId.isEmpty ? state.title : state.trackId) : ""
        let source = state.controlsAvailable ? state.lyricsText : ""
        let changedTrack = key != lyricsKey
        let waitingForMetadata = changedTrack && state.controlsAvailable && source.isEmpty && lyricsAvailable
        if changedTrack || !state.controlsAvailable {
            displayMetadataCache.reset()
            lyricsTask?.cancel(); lyricsTask = nil; lyricsKey = key; lyricsSource = ""
            lyrics = LyricsDocument(""); lyricsLoading = false
        }
        if waitingForMetadata {
            // A track's identity can arrive before its lyric metadata. Clear the
            // old words immediately, but retain the visible pane for at most two
            // seconds. Repeated empty updates must not restart that deadline.
            lyricsLoading = true
            lyricsTask = Task { [weak self] in
                do { try await Task.sleep(nanoseconds: 2_000_000_000) }
                catch { return }
                guard !Task.isCancelled, let self, !self.terminating,
                      self.lyricsKey == key, self.lyricsSource.isEmpty else { return }
                self.lyricsTask = nil; self.lyricsLoading = false
                self.updateLyricsAvailability()
            }
            return
        }
        // This guard follows the new-track waiting branch: both empty strings
        // compare equal even when a fresh metadata grace period is needed.
        guard source != lyricsSource else { return }
        lyricsSource = source; lyricsTask?.cancel(); lyricsTask = nil
        guard !source.isEmpty else { lyrics = LyricsDocument(""); lyricsLoading = false; return }
        lyricsLoading = true
        lyricsTask = Task { [weak self] in
            let parsed = await Task.detached(priority: .utility) { LyricsDocument(source) }.value
            guard !Task.isCancelled, let self, !self.terminating,
                  self.lyricsKey == key, self.lyricsSource == source else { return }
            self.lyrics = parsed; self.lyricsLoading = false
            self.updateLyricsAvailability()
        }
    }
    private func clearArtwork() {
        artwork = nil; artworkLoading = false
    }
    private func replaceArtwork(_ image: NSImage) {
        // One shared SwiftUI transaction starts every artwork surface together.
        // Native transitions retain their outgoing layers and reverse/rebase on
        // rapid replacements; there is no delayed cleanup that can erase a new cover.
        let reduce = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        withAnimation(reduce ? nil : .easeInOut(duration: 0.35)) {
            artwork = image; artworkLoading = false
        }
    }
    private func updateArtwork(_ state: Snapshot) {
        let key = state.controlsAvailable ? "\(state.trackId)|\(state.artworkUrl)" : ""
        guard key != artworkKey else { return }
        artworkKey = key; artworkTask?.cancel(); artworkLoading = false
        guard state.controlsAvailable else { clearArtwork(); artworkStatus = "尚未连接"; return }
        let source = state.artworkUrl
        let kind = ArtworkLoader.kind(of: source)
        guard kind != "missing" else {
            artworkStatus = "等待手机提供封面"
            artworkLoading = artwork != nil
            recordArtwork(kind: kind, result: "source_missing", attempt: 0)
            // Track metadata and artwork arrive separately. Keep the old cover through
            // the brief empty update, but do not retain it forever for coverless tracks.
            artworkTask = Task { [weak self] in
                do { try await Task.sleep(nanoseconds: 2_000_000_000) }
                catch { return }
                guard !Task.isCancelled, let self, self.artworkKey == key, !self.terminating else { return }
                self.clearArtwork()
                self.artworkStatus = "手机未提供封面"
                if let state = self.snapshot, !self.busy, !self.sleeping {
                    self.systemMedia.update(state, busy: self.controlBusy, artwork: nil, force: true, canSeek: self.canSeek)
                }
            }
            return
        }
        artworkLoading = true; artworkStatus = "正在加载封面"
        artworkTask = Task { [weak self] in
            for attempt in 1...3 {
                do {
                    let cgImage = try await ArtworkLoader.load(source)
                    guard !Task.isCancelled, let self, self.artworkKey == key, !self.terminating else { return }
                    self.replaceArtwork(NSImage(cgImage: cgImage, size: NSSize(width: cgImage.width, height: cgImage.height)))
                    self.artworkStatus = "已加载"
                    self.recordArtwork(kind: kind, result: "loaded", attempt: attempt)
                    if let state = self.snapshot, !self.busy, !self.sleeping {
                        self.systemMedia.update(state, busy: self.controlBusy, artwork: self.artwork, force: true, canSeek: self.canSeek)
                    }
                    return
                } catch {
                    guard !Task.isCancelled, let self, self.artworkKey == key, !self.terminating else { return }
                    let known = error as? ArtworkError
                    let code = known?.diagnosticCode ?? "network_\((error as NSError).code)"
                    self.recordArtwork(kind: kind, result: code, attempt: attempt)
                    let retry = attempt < 3 && (known?.retryable ?? (error is URLError))
                    self.artworkStatus = retry ? "加载失败，正在重试" : "封面加载失败（\(code)）"
                    if !retry { self.clearArtwork(); return }
                    do { try await Task.sleep(nanoseconds: UInt64(attempt) * 2_000_000_000) }
                    catch { return }
                }
            }
        }
    }
    func reloadArtwork() {
        guard let snapshot, snapshot.controlsAvailable, !artworkLoading else { return }
        artworkKey = "\0"
        updateArtwork(snapshot)
        systemMedia.update(snapshot, busy: controlBusy || busy, artwork: artworkLoading ? nil : artwork, force: true, canSeek: canSeek)
    }
    private func recordArtwork(kind: String, result: String, attempt: Int) {
        let directory = root.appendingPathComponent("logs")
        backend.async {
            // Only format/result/attempt are logged: no URLs, query tokens,
            // inline image bytes, track names or other phone metadata.
            let path = directory.appendingPathComponent("artwork.jsonl")
            let record: [String: Any] = ["time": Date().timeIntervalSince1970,
                                        "source_kind": kind, "result": result, "attempt": attempt]
            guard var data = try? JSONSerialization.data(withJSONObject: record) else { return }
            data.append(10)
            let fm = FileManager.default
            if let attrs = try? fm.attributesOfItem(atPath: path.path),
               let size = attrs[.size] as? NSNumber, size.intValue > 50_000 {
                let previous = directory.appendingPathComponent("artwork.previous.jsonl")
                try? fm.removeItem(at: previous); try? fm.moveItem(at: path, to: previous)
            }
            if !fm.fileExists(atPath: path.path) {
                fm.createFile(atPath: path.path, contents: nil, attributes: [.posixPermissions: 0o600])
            }
            guard let handle = try? FileHandle(forWritingTo: path) else { return }
            defer { try? handle.close() }
            _ = try? handle.seekToEnd(); try? handle.write(contentsOf: data)
        }
    }
    private func applySyncCalibration(_ result: Result<OutputSyncCalibration, Error>, force: Bool) {
        guard !terminating else { return }
        switch result {
        case .success(let calibration):
            let changedOutput = syncAdjustmentOutputID != calibration.outputDeviceId
            if force || changedOutput {
                syncAdjustmentOutputID = calibration.outputDeviceId
                syncAdjustment = Double(calibration.adjustmentMs)
                syncAdjustmentError = ""
            }
            let label = outputs.first { $0.id == calibration.outputDeviceId }?.name ?? ""
            if syncAdjustmentOutputName != label { syncAdjustmentOutputName = label }
        case .failure(let error):
            if force { syncAdjustmentOutputID = ""; syncAdjustmentOutputName = "" }
            syncAdjustmentError = String(describing: error)
        }
    }
    func saveSyncAdjustment(expectedOutputID: String? = nil) {
        guard let receiver, syncAdjustmentAvailable else { return }
        guard expectedOutputID == nil || expectedOutputID == syncAdjustmentOutputID else { return }
        guard syncAdjustment.isFinite, (-500...500).contains(syncAdjustment) else {
            syncAdjustmentError = "请输入 −500 到 500 之间的整数。"
            return
        }
        let value = Int32(syncAdjustment.rounded())
        let outputID = syncAdjustmentOutputID
        syncCalibrationRevision &+= 1
        let request = syncCalibrationRevision
        activeCalibrationSave = request
        syncAdjustmentBusy = true; syncAdjustmentError = ""
        backend.async { [weak self] in
            let outcome = Result { try receiver.setOutputSyncCalibration(expectedOutputDeviceId: outputID, millis: value) }
            let stored = Result { try receiver.outputSyncCalibration() }
            DispatchQueue.main.async { [weak self] in
                guard let self, !self.terminating, self.activeCalibrationSave == request else { return }
                self.activeCalibrationSave = nil; self.syncAdjustmentBusy = false
                if self.syncCalibrationRevision == request {
                    self.applySyncCalibration(stored, force: true)
                    if case .failure(let error) = outcome { self.syncAdjustmentError = String(describing: error) }
                }
            }
        }
    }
    func start() {
        guard initialized, !terminating else { return }
        let settings = Settings(name: name, interfaceName: interfaceName, outputDevice: outputDevice, volume: UInt32(volume))
        appliedSettings = settings; wantsReceiving = true; retryCount = 0
        start(settings)
    }
    private func start(_ settings: Settings) {
        guard let receiver, !busy, !sleeping, !terminating else { return }
        busy = true; error = ""
        syncCalibrationRevision &+= 1
        let calibrationRequest = syncCalibrationRevision
        seekExpiryTask?.cancel(); playbackTimeline.cancel(); playbackTimeline.resetPosition()
        systemMedia.clear()
        backend.async { [weak self] in
            do {
                try receiver.start(settings: settings)
                let calibration = Result { try receiver.outputSyncCalibration() }
                let state = receiver.snapshot()
                DispatchQueue.main.async { [weak self] in
                    guard let self else { return }
                    self.busy = false; self.accept(state)
                    if self.syncCalibrationRevision == calibrationRequest { self.applySyncCalibration(calibration, force: true) }
                    self.signature = self.deviceSignature(settings: settings)
                }
            } catch {
                let calibration = Result { try receiver.outputSyncCalibration() }
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating else { return }
                    self.busy = false; self.error = String(describing: error); self.accept(receiver.snapshot())
                    if self.syncCalibrationRevision == calibrationRequest { self.applySyncCalibration(calibration, force: true) }
                }
            }
        }
    }
    func stop() {
        wantsReceiving = false
        stopCore()
    }
    private func stopCore() {
        guard let receiver else { return }
        busy = true
        seekExpiryTask?.cancel(); playbackTimeline.cancel(); playbackTimeline.resetPosition()
        systemMedia.clear()
        backend.async { [weak self] in
            receiver.stop()
            let state = receiver.snapshot()
            DispatchQueue.main.async { [weak self] in self?.busy = false; self?.accept(state)
                if let self, self.wantsReceiving, !self.sleeping, !self.terminating { self.restartApplied() }
            }
        }
    }
    func volumeEditingChanged(_ editing: Bool) {
        volumeIsEditing = editing
        if editing { volumeInteraction.beginEditing() }
        else { setVolume() }
    }
    func setVolume() {
        guard let receiver else { return }
        volumeAckTask?.cancel()
        let submission = volumeInteraction.submit()
        backend.async { [weak self] in
            do {
                try receiver.setVolume(volume: submission.value)
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating,
                          self.volumeInteraction.complete(submission.token, succeeded: true) else { return }
                    self.appliedSettings?.volume = submission.value
                    self.volumeAckTask = Task { [weak self] in
                        do { try await Task.sleep(nanoseconds: 2_000_000_000) } catch { return }
                        self?.volumeInteraction.expire(submission.token)
                    }
                }
            } catch {
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.terminating,
                          self.volumeInteraction.complete(submission.token, succeeded: false) else { return }
                    self.error = "设置音量失败：\(error)"
                }
            }
        }
    }
    func refreshDevices() {
        guard initialized, !busy, !sleeping else { return }
        let calibrationRequest = syncCalibrationRevision
        let receiverForCalibration = receiver
        backend.async { [weak self] in
            do {
                let nets = try networkInterfaces(); let audio = try audioDevices()
                let calibration = receiverForCalibration.map { receiver in Result { try receiver.outputSyncCalibration() } }
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.busy, !self.sleeping, !self.terminating else { return }
                    self.networks = nets; self.outputs = audio
                    if self.syncCalibrationRevision == calibrationRequest, !self.syncAdjustmentBusy, let calibration {
                        self.applySyncCalibration(calibration, force: false)
                    }
                    guard self.wantsReceiving, let settings = self.appliedSettings else { return }
                    let current = self.deviceSignature(settings: settings)
                    if current != self.signature {
                        self.signature = current; self.retryCount = 0
                        self.restartApplied()
                    } else if self.snapshot?.phase == .failed && self.retryCount < 3 {
                        self.retryCount += 1; self.restartApplied()
                    }
                }
            } catch { DispatchQueue.main.async { [weak self] in self?.error = "无法读取网络或音频设备：\(error)" } }
        }
    }
    private func deviceSignature(settings: Settings) -> String {
        let net = networks.first { settings.interfaceName.isEmpty || $0.name == settings.interfaceName }
        let audio = outputs.first { settings.outputDevice.isEmpty ? $0.isDefault : $0.id == settings.outputDevice }
        return "\(net?.name ?? "-")/\(net?.address ?? "-")/\(audio?.id ?? "-")"
    }
    private func restartApplied() {
        guard let appliedSettings else { return }
        start(appliedSettings)
    }
    private func suspendForSleep() {
        sleeping = true
        stopCore()
    }
    func openLogs() { NSWorkspace.shared.open(root.appendingPathComponent("logs")) }
    func terminate(completion: @escaping @MainActor @Sendable () -> Void) {
        terminating = true; controlMessageExpiry?.cancel(); artworkTask?.cancel(); volumeAckTask?.cancel(); lyricsTask?.cancel()
        seekExpiryTask?.cancel(); playbackTimeline.cancel(); playbackTimeline.resetPosition(); systemMedia.shutdown()
        timer?.invalidate(); timer = nil; wantsReceiving = false
        // AppKit must receive the termination reply after terminateLater returns,
        // including when startup failed before a receiver was constructed.
        guard let receiver else { DispatchQueue.main.async { completion() }; return }
        let token = subscription
        backend.async {
            if let token { receiver.unsubscribe(token: token) }
            receiver.stop()
            DispatchQueue.main.async { completion() }
        }
    }
}
