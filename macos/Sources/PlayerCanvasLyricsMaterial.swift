import SwiftUI

/// The material uses the exact animated role bounds. Text keeps its separate
/// horizontal ink allowance, so a blur halo never expands the material panel.
struct PlayerCanvasLyricsMaterial: View {
    let target: PlayerCanvasPose
    @ObservedObject var motion: PlayerResponsiveMotionDriver
    var body: some View {
        let node = (motion.isAnimating ? motion.pose : nil)?[.lyrics] ?? target[.lyrics]
        PlayerLyricsBackdrop()
            .frame(width: max(0, node.frame.width), height: max(0, node.frame.height))
            .clipped()
            .position(x: node.frame.midX, y: node.frame.midY)
            .opacity(node.opacity)
            .allowsHitTesting(false).accessibilityHidden(true)
    }
}
