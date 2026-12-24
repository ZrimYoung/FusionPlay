import AppKit
import SwiftUI

/// Draw only inside the lyric role's own bounds, preserving scrolling and input.
struct PlayerLyricsBackdrop: NSViewRepresentable {
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    func makeNSView(context: Context) -> BackdropView {
        let view = BackdropView()
        view.update(reduceTransparency: reduceTransparency)
        return view
    }
    func updateNSView(_ view: BackdropView, context: Context) {
        view.update(reduceTransparency: reduceTransparency)
    }

    final class BackdropView: NSView {
        private let material = NSVisualEffectView()
        private let fallback = SolidBackdropView()

        override init(frame frameRect: NSRect) {
            super.init(frame: frameRect)
            appearance = NSAppearance(named: .vibrantDark)
            material.material = .hudWindow
            material.blendingMode = .withinWindow
            material.state = .active
            let surfaces: [NSView] = [material, fallback]
            for view in surfaces {
                view.frame = bounds
                view.autoresizingMask = [.width, .height]
                view.setAccessibilityElement(false)
                addSubview(view)
            }
            setAccessibilityElement(false)
        }
        required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }
        override var acceptsFirstResponder: Bool { false }
        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        func update(reduceTransparency: Bool) {
            material.isHidden = reduceTransparency
            fallback.isHidden = !reduceTransparency
        }
#if FUSIONPLAY_UI_CHECKS
        var materialForCheck: NSVisualEffectView { material }
        var solidFallbackVisibleForCheck: Bool { !fallback.isHidden }
#endif
    }

    private final class SolidBackdropView: NSView {
        override var isOpaque: Bool { true }
        override func draw(_ dirtyRect: NSRect) {
            NSColor.windowBackgroundColor.setFill()
            dirtyRect.fill()
        }
        override func viewDidChangeEffectiveAppearance() {
            super.viewDidChangeEffectiveAppearance()
            needsDisplay = true
        }
    }
}
