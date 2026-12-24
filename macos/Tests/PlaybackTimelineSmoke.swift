import Foundation

@main struct TimelineSmoke {
    private static var checks = 0

    private static func expect(_ condition: @autoclosure () -> Bool, _ message: String,
                               file: StaticString = #file, line: UInt = #line) {
        checks += 1
        precondition(condition(), message, file: file, line: line)
    }
    private static func near(_ value: UInt64?, _ expected: UInt64, _ message: String,
                             file: StaticString = #file, line: UInt = #line) {
        expect(value.map { $0 >= expected ? $0 - expected <= 1 : expected - $0 <= 1 } == true,
               message, file: file, line: line)
    }
    private static func observation(position: UInt64? = 20_000, duration: UInt64? = 200_000,
                                    trackID: String = "track", title: String = "Song",
                                    connected: Bool = true, playing: Bool = true) -> PlaybackObservation {
        PlaybackObservation(trackID: trackID, title: title, duration: duration,
                            position: position, connected: connected, playing: playing)
    }

    static func main() {
        seekFeedback()
        sparseReports()
        pauseAndResume()
        reportingJitterAndRealJumps()
        projectedSeekBaseline()
        trackAndTimeAvailability()
        limitsAndInvalidClock()
        resetLifecycle()
        print("PASS: \(checks) clock and seek checks; sparse/partial reports, pause/resume, late-sample protection, projected seek baselines, timeout, stale tokens, raw-state preservation, lifecycle and overflow bounds")
    }

    private static func seekFeedback() {
        var timeline = PlaybackTimeline()
        var source = observation()
        timeline.observe(source, now: 0)
        let first = timeline.begin(target: 80_000, now: 0)!
        let second = timeline.begin(target: 150_000, now: 0)!
        expect(timeline.displayPosition(now: 0) == 150_000, "Seek feedback was not immediate")
        expect(timeline.source == source, "Seek feedback changed authoritative source")
        expect(!timeline.complete(first, dispatched: false), "Stale completion erased a later seek")
        expect(!timeline.expire(first, now: 10), "Stale expiry erased a later seek")
        expect(timeline.displayPosition(now: 0) == 150_000, "Stale token changed feedback")
        source.position = 21_000
        timeline.observe(source, now: 0)
        expect(timeline.isPending, "Ordinary progress confirmed a distant seek")
        expect(timeline.complete(second, dispatched: false), "Current failure was not accepted")
        expect(!timeline.isPending && timeline.displayPosition(now: 0) == 21_000,
               "Failed seek did not restore the current underlying clock")
        expect(timeline.source == source, "Seek failure changed authoritative source")

        timeline = PlaybackTimeline(); source = observation()
        timeline.observe(source, now: 0)
        let expiring = timeline.begin(target: 120_000, now: 0)!
        timeline.observe(source, now: 2)
        expect(timeline.isPending && timeline.displayPosition(now: 4.999) == 120_000,
               "A duplicate report erased bounded seek feedback")
        expect(!timeline.isAdvancing(now: 4.999), "Pending feedback kept the display clock timer running")
        expect(!timeline.expire(expiring, now: 4.999), "Seek feedback expired early")
        expect(timeline.displayPosition(now: 5) == 25_000 && timeline.isAdvancing(now: 5),
               "Timeout did not restore the advancing underlying timeline")
        expect(timeline.expire(expiring, now: 5) && !timeline.isPending, "Seek feedback did not expire at five seconds")
        expect(timeline.source?.position == 20_000, "Timeout wrote an estimate into source state")

        timeline = PlaybackTimeline(); source = observation()
        timeline.observe(source, now: 0)
        let confirmed = timeline.begin(target: 21_000, now: 0)!
        timeline.observe(source, now: 0)
        expect(timeline.isPending, "Duplicate near-target report was treated as acknowledgement")
        source.position = 20_250; timeline.observe(source, now: 0.25)
        source.position = 20_500; timeline.observe(source, now: 0.5)
        expect(timeline.isPending, "Natural forward ticks were mistaken for seek confirmation")
        source.position = 21_250; timeline.observe(source, now: 0.6)
        expect(!timeline.isPending && timeline.displayPosition(now: 0.6) == 21_250,
               "Confirmed target did not replace seek feedback")
        expect(!timeline.expire(confirmed, now: 20), "Confirmed seek retained an expiry token")

        _ = timeline.begin(target: 5_000, now: 1)
        source.position = 5_020; timeline.observe(source, now: 1.1)
        expect(!timeline.isPending && timeline.displayPosition(now: 1.1) == 5_020,
               "Backward seek confirmation was suppressed")
    }

    private static func sparseReports() {
        var timeline = PlaybackTimeline()
        var source = observation()
        timeline.observe(source, now: 0)
        expect(timeline.displayPosition(now: 2.5) == 22_500 && timeline.isAdvancing(now: 2.5),
               "Playback did not advance between sender reports")
        source.title = "Changing lyric caption"
        timeline.observe(source, now: 2.5)
        expect(timeline.displayPosition(now: 2.5) == 22_500, "Stable-ID metadata reset the clock")
        source.position = nil
        timeline.observe(source, now: 3)
        expect(timeline.displayPosition(now: 8) == 28_000 && timeline.isAdvancing(now: 8),
               "A partial position update froze the display clock")
        expect(timeline.source == source && timeline.source?.position == nil,
               "Display estimate overwrote an omitted source position")
        source.position = 20_000
        timeline.observe(source, now: 8)
        expect(timeline.displayPosition(now: 8) == 28_000,
               "A repeated sample after an omitted position re-anchored the clock")
        source.duration = nil
        timeline.observe(source, now: 9)
        expect(timeline.displayPosition(now: 10) == 30_000,
               "A partial duration update changed the playing identity")
        expect(timeline.source?.duration == nil, "A retained clock duration leaked into raw state")
    }

    private static func pauseAndResume() {
        var timeline = PlaybackTimeline()
        var source = observation()
        timeline.observe(source, now: 0)
        source.playing = false
        timeline.observe(source, now: 3)
        expect(timeline.displayPosition(now: 12) == 23_000 && !timeline.isAdvancing(now: 12),
               "Pause without a fresh position failed to freeze elapsed playback")
        source.playing = true
        timeline.observe(source, now: 12)
        expect(timeline.displayPosition(now: 13) == 24_000 && timeline.isAdvancing(now: 13),
               "Resume counted time spent paused or lost the frozen position")
        source.position = 23_750; source.playing = false
        timeline.observe(source, now: 13)
        expect(timeline.displayPosition(now: 50) == 23_750,
               "An authoritative pause position did not supersede the estimate")
        source.position = nil; source.playing = true
        timeline.observe(source, now: 50)
        expect(timeline.displayPosition(now: 51) == 24_750,
               "Resume with omitted position lost the paused anchor")
    }

    private static func reportingJitterAndRealJumps() {
        for lag: UInt64 in [0, 1, 300, 500, 501] {
            var timeline = PlaybackTimeline()
            var source = observation()
            timeline.observe(source, now: 0)
            source.position = 25_000 - lag
            timeline.observe(source, now: 5)
            let expected = lag <= 500 ? 25_000 : 25_000 - lag
            expect(timeline.displayPosition(now: 5) == expected,
                   "The 500ms late-forward-report boundary was not respected")
            expect(timeline.source == source, "Jitter protection changed the raw observation")
        }
        var timeline = PlaybackTimeline()
        var source = observation()
        timeline.observe(source, now: 0)
        source.position = 24_700; timeline.observe(source, now: 5)
        expect(timeline.displayPosition(now: 5.2) == 25_000, "Late report briefly reversed the lyric position")
        expect(timeline.displayPosition(now: 5.5) == 25_200, "Late report did not catch up after its brief hold")
        source.position = 24_000; timeline.observe(source, now: 5.5)
        expect(timeline.displayPosition(now: 5.5) == 24_000, "An actual backward seek was smoothed away")
        source.position = 0; timeline.observe(source, now: 5.5)
        expect(timeline.displayPosition(now: 5.5) == 0, "An explicit seek to zero was ignored")
        source.position = 80_000; timeline.observe(source, now: 5.5)
        expect(timeline.displayPosition(now: 5.5) == 80_000, "An authoritative forward jump was delayed")
    }

    private static func projectedSeekBaseline() {
        var timeline = PlaybackTimeline()
        var source = observation()
        timeline.observe(source, now: 0)
        expect(timeline.displayPosition(now: 30) == 50_000, "Sparse baseline did not advance")
        _ = timeline.begin(target: 40_000, now: 30)
        source.position = 40_100; timeline.observe(source, now: 30.1)
        expect(!timeline.isPending && timeline.displayPosition(now: 30.1) == 40_100,
               "Backward seek used stale source position instead of displayed baseline")

        timeline = PlaybackTimeline(); source = observation()
        timeline.observe(source, now: 0)
        _ = timeline.begin(target: 51_000, now: 30)
        source.position = 50_250; timeline.observe(source, now: 30.25)
        expect(timeline.isPending && timeline.displayPosition(now: 30.25) == 51_000,
               "A natural tick after sparse reports falsely confirmed a nearby forward seek")
        source.position = 51_100; timeline.observe(source, now: 30.6)
        expect(!timeline.isPending && timeline.displayPosition(now: 30.6) == 51_100,
               "Crossing the requested target did not confirm the forward seek")
    }

    private static func trackAndTimeAvailability() {
        var timeline = PlaybackTimeline()
        var source = observation()
        timeline.observe(source, now: 0)
        _ = timeline.begin(target: 50_000, now: 0.1)
        source.title = "A new caption"; source.position = 21_000
        timeline.observe(source, now: 1)
        expect(timeline.isPending && timeline.displayPosition(now: 1) == 50_000,
               "A title caption with stable ID cancelled the pending seek")
        source.trackID = "different"; source.position = nil
        timeline.observe(source, now: 2)
        expect(!timeline.isPending && timeline.displayPosition(now: 2) == nil && !timeline.isAdvancing(now: 2),
               "New item inherited the old item clock or seek")
        source.position = 1_000; timeline.observe(source, now: 3)
        expect(timeline.displayPosition(now: 4) == 2_000 && timeline.isAdvancing(now: 4),
               "First position for a new item did not start its clock")
        source.connected = false; timeline.observe(source, now: 5)
        expect(timeline.displayPosition(now: 6) == nil && !timeline.isAdvancing(now: 6),
               "Disconnect retained an advancing cursor")
        expect(timeline.begin(target: 0, now: 6) == nil, "Disconnected source accepted a seek")
        source = observation(trackID: "", title: "Fallback A")
        timeline.observe(source, now: 10)
        _ = timeline.begin(target: 30_000, now: 10.1)
        source.title = "Fallback B"; source.position = nil
        timeline.observe(source, now: 11)
        expect(!timeline.isPending && timeline.displayPosition(now: 11) == nil,
               "A title-only item change retained old display state")

        source = observation(duration: 120_000)
        timeline.observe(source, now: 20)
        _ = timeline.begin(target: 60_000, now: 20.1)
        source.duration = nil; source.position = nil
        timeline.observe(source, now: 20.2)
        expect(!timeline.isPending && timeline.begin(target: 0, now: 20.2) == nil,
               "Unknown duration/position did not disable old seek feedback")
        near(timeline.displayPosition(now: 20.2), 20_200,
             "Partial timing metadata reset a stable-item display clock")
        source.duration = 30_000; source.position = 3_000
        timeline.observe(source, now: 21)
        expect(timeline.displayPosition(now: 21) == 3_000,
               "A fresh shorter timeline did not replace prior clock state")
    }

    private static func limitsAndInvalidClock() {
        var timeline = PlaybackTimeline()
        var source = observation(position: 199_000)
        timeline.observe(source, now: 0)
        expect(timeline.displayPosition(now: 5) == 200_000 && !timeline.isAdvancing(now: 5),
               "Display clock ran beyond duration")
        expect(timeline.begin(target: 200_001, now: 5) == nil, "Out-of-range seek was accepted")
        source = observation(position: UInt64.max, duration: 120_000)
        timeline.observe(source, now: 10)
        expect(timeline.displayPosition(now: 10) == 120_000 && timeline.source == source,
               "Malformed large source was not display-clamped without mutation")

        timeline = PlaybackTimeline(); source = observation(position: UInt64.max - 50, duration: nil)
        timeline.observe(source, now: 0)
        expect(timeline.displayPosition(now: 1) == UInt64.max && !timeline.isAdvancing(now: 1),
               "Unknown-duration extrapolation overflowed UInt64")
        expect(timeline.displayPosition(now: .greatestFiniteMagnitude) == UInt64.max,
               "Huge finite elapsed time overflowed the display clock")
        expect(timeline.begin(target: 0, now: 1) == nil, "Unknown duration allowed seeking")

        timeline = PlaybackTimeline(); source = observation(position: 1_000)
        timeline.observe(source, now: 5)
        expect(timeline.displayPosition(now: 4) == 1_000, "Negative elapsed time moved the cursor")
        expect(timeline.displayPosition(now: .infinity) == 1_000 && !timeline.isAdvancing(now: .infinity),
               "Nonfinite display time was not safely bounded")
        expect(timeline.begin(target: 2_000, now: .nan) == nil,
               "A nonfinite seek timestamp was accepted")
        let token = timeline.begin(target: 2_000, now: 5)!
        expect(!timeline.expire(token, now: .infinity), "Nonfinite time expired a valid token")
        timeline.observe(source, now: .nan)
        expect(timeline.displayPosition(now: 6) == nil && !timeline.isPending,
               "Invalid observation time kept an unsafe clock anchor")
        expect(timeline.source == source, "Invalid observation time changed raw source fields")
    }

    private static func resetLifecycle() {
        var timeline = PlaybackTimeline()
        let source = observation()
        timeline.observe(source, now: 0)
        let token = timeline.begin(target: 30_000, now: 1)!
        timeline.cancel()
        expect(!timeline.isPending && timeline.displayPosition(now: 2) == 22_000,
               "Cancelling seek feedback also stopped the underlying display clock")
        expect(!timeline.complete(token, dispatched: false), "Cancelled token was accepted later")
        timeline.resetPosition()
        expect(timeline.displayPosition(now: 5) == nil && !timeline.isAdvancing(now: 5),
               "Stop/sleep clock reset left a cursor advancing")
        timeline.observe(source, now: 6)
        expect(timeline.displayPosition(now: 7) == 21_000,
               "First report after lifecycle reset did not re-anchor the clock")
    }
}
