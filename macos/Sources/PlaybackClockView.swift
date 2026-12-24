import Foundation
import SwiftUI

/// A source update redraws the usual view tree. Playback ticks redraw only the
/// time-dependent child and never publish another ReceiverModel observation.
struct PlaybackClockView<Content: View>: View {
    @ObservedObject var model: ReceiverModel
    var active = true
    @ViewBuilder var content: (UInt64?) -> Content
    @State private var reachedEnd = false

    private var shouldTick: Bool {
        active && !reachedEnd && !model.busy && !model.playbackClockSuspended
            && model.playbackTimeline.isAdvancing(now: ProcessInfo.processInfo.systemUptime)
    }
    var body: some View {
        let ticking = shouldTick
        TimelineView(.animation(minimumInterval: 0.1, paused: !ticking)) { _ in
            let now = ProcessInfo.processInfo.systemUptime
            content(model.playbackTimeline.displayPosition(now: now))
                .onChange(of: model.playbackTimeline.isAdvancing(now: now), initial: true) { _, advancing in
                    // Stop/reconnect may re-anchor the same source value in one
                    // SwiftUI update. Resume even when source/token did not change.
                    if advancing {
                        if reachedEnd { reachedEnd = false }
                    } else if ticking { reachedEnd = true }
                }
        }
        .onChange(of: model.playbackTimeline.source) { _, _ in reachedEnd = false }
        .onChange(of: model.playbackTimeline.pendingToken) { _, _ in reachedEnd = false }
        .onChange(of: active) { _, enabled in if enabled { reachedEnd = false } }
    }
}
