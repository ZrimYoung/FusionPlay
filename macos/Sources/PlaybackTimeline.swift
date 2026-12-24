import Foundation

// UI-only feedback. The receiver and system media always retain source-reported time.
struct PlaybackObservation: Equatable {
    var trackID: String
    var title: String
    var duration: UInt64?
    var position: UInt64?
    var connected: Bool
    var playing: Bool
    var canSeek: Bool { connected && (duration ?? 0) > 0 && position != nil }

    /// A duration update can invalidate a seek without changing the playing item.
    func sameIdentity(as other: Self) -> Bool {
        let identityMatches = !trackID.isEmpty || !other.trackID.isEmpty
            ? !trackID.isEmpty && trackID == other.trackID
            : title == other.title
        return connected && other.connected && identityMatches
    }
    func sameTrack(as other: Self) -> Bool {
        sameIdentity(as: other) && duration == other.duration
    }
}

struct PlaybackTimeline {
    static let timeout: TimeInterval = 5
    private static let backwardJitter: UInt64 = 500
    private struct Pending {
        let token: UInt64
        let source: PlaybackObservation
        let target: UInt64
        let baseline: UInt64
        let started: TimeInterval
    }
    private(set) var source: PlaybackObservation?
    private var pending: Pending?
    private var sequence: UInt64 = 0
    private var lastReportedPosition: UInt64?
    private var positionAnchor: UInt64?
    private var positionFloor: UInt64 = 0
    private var anchoredAt: TimeInterval = 0

    var pendingToken: UInt64? { pending?.token }
    var isPending: Bool { pending != nil }

    func displayPosition(now: TimeInterval) -> UInt64? {
        seekFeedback(now: now) ?? positionAt(now: now)
    }

    /// The owner can stop its lightweight display timer at pause, seek feedback,
    /// disconnect and the end of the item. This never changes the transport clock.
    func isAdvancing(now: TimeInterval) -> Bool {
        guard now.isFinite, let source, source.connected, source.playing,
              seekFeedback(now: now) == nil, let position = positionAt(now: now) else { return false }
        return position < positionLimit
    }

    mutating func observe(_ observation: PlaybackObservation, now: TimeInterval) {
        guard now.isFinite else {
            source = observation; pending = nil; resetPosition(); return
        }
        let sameItem = source?.sameIdentity(as: observation) == true
        let projected = sameItem ? positionAt(now: now) : nil
        let wasPlaying = source?.playing == true
        let previousReport = sameItem ? lastReportedPosition : nil
        // Repeated snapshots and omitted position fields must not restart the
        // anchor. Only a changed source sample is new timing evidence.
        let freshPosition = observation.position != previousReport ? observation.position : nil
        var confirmedSeek = false
        if let value = pending {
            let valid = value.source.sameTrack(as: observation) && observation.canSeek
                && now >= value.started && now - value.started < Self.timeout
            if valid, sameItem, let position = freshPosition {
                confirmedSeek = confirmsJump(value, position: position, now: now)
            }
            if !valid || confirmedSeek { pending = nil }
        }
        source = observation
        if !sameItem { resetPosition() }
        guard observation.connected else { return }

        if let sample = freshPosition {
            lastReportedPosition = sample
            // A slightly late forward report can catch up without reversing the
            // lyric highlight. A lower sample or a confirmed seek is a real jump.
            let lateReport = !confirmedSeek && wasPlaying && observation.playing
                && previousReport.map { sample > $0 } == true
                && projected.map { $0 > sample && $0 - sample <= Self.backwardJitter } == true
            anchor(sample, now: now, floor: lateReport ? (projected ?? 0) : 0)
        } else if wasPlaying != observation.playing, let position = projected {
            // A pause/resume event can reuse or omit the last position report.
            anchor(position, now: now)
        }
    }

    mutating func begin(target: UInt64, now: TimeInterval) -> UInt64? {
        guard now.isFinite, let source, source.canSeek,
              let duration = source.duration, target <= duration else { return nil }
        sequence &+= 1
        pending = Pending(token: sequence, source: source, target: target,
                          baseline: positionAt(now: now) ?? source.position!, started: now)
        return sequence
    }
    @discardableResult mutating func complete(_ token: UInt64, dispatched: Bool) -> Bool {
        guard pending?.token == token else { return false }
        if !dispatched { pending = nil }
        return true
    }
    @discardableResult mutating func expire(_ token: UInt64, now: TimeInterval) -> Bool {
        guard now.isFinite, let pending, pending.token == token,
              now >= pending.started, now - pending.started >= Self.timeout else { return false }
        self.pending = nil
        return true
    }
    mutating func cancel() { pending = nil }

    /// Used when the owning receiver stops or sleeps. Cancelling one seek alone
    /// deliberately leaves the underlying display clock running.
    mutating func resetPosition() {
        lastReportedPosition = nil; positionAnchor = nil; positionFloor = 0; anchoredAt = 0
    }

    private var positionLimit: UInt64 {
        guard let duration = source?.duration, duration > 0 else { return UInt64.max }
        return duration
    }
    private func seekFeedback(now: TimeInterval) -> UInt64? {
        guard now.isFinite, let pending, let source, pending.source.sameTrack(as: source),
              now >= pending.started, now - pending.started < Self.timeout else { return nil }
        return pending.target
    }
    private func positionAt(now: TimeInterval) -> UInt64? {
        guard let source, source.connected, let anchor = positionAnchor else { return nil }
        let limit = positionLimit
        let position = min(anchor, limit)
        let elapsed = source.playing ? Self.elapsedMilliseconds(from: anchoredAt, to: now) : 0
        let projected = position + min(limit - position, elapsed)
        return max(projected, min(positionFloor, limit))
    }
    private mutating func anchor(_ position: UInt64, now: TimeInterval, floor: UInt64 = 0) {
        positionAnchor = position; anchoredAt = now; positionFloor = floor
    }
    private func confirmsJump(_ value: Pending, position: UInt64, now: TimeInterval) -> Bool {
        guard distance(position, value.target) <= 2_000 else { return false }
        if value.target == value.baseline { return true }
        if position == value.baseline { return false }
        if value.target < value.baseline {
            return position <= value.target || value.baseline - min(value.baseline, position) > 250
        }
        let elapsed = value.source.playing
            ? Self.elapsedMilliseconds(from: value.started, to: min(now, value.started + Self.timeout)) : 0
        let allowance = elapsed + 250
        let naturalCeiling = value.baseline > UInt64.max - allowance ? UInt64.max : value.baseline + allowance
        return position >= value.target || position > naturalCeiling
    }
    private static func elapsedMilliseconds(from start: TimeInterval, to end: TimeInterval) -> UInt64 {
        guard start.isFinite, end.isFinite, end > start else { return 0 }
        let milliseconds = (end - start) * 1_000
        guard milliseconds.isFinite, milliseconds < Double(UInt64.max) else { return UInt64.max }
        return UInt64(milliseconds)
    }
    private func distance(_ left: UInt64, _ right: UInt64) -> UInt64 {
        left >= right ? left - right : right - left
    }
}
