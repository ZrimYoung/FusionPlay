import Foundation

/// Player backgrounds have their own preferences; menu-panel material is separate.
enum PlayerBackdropPreferences {
    static let blurStrengthKey = "playerArtworkBlurPercent"
    static let defaultBlurStrength = 100
    static let blurStrengthRange = 0...100
    static let lyricsBackgroundKey = "playerLyricsBackgroundMode"

    static func clampBlurStrength(_ value: Int) -> Int {
        min(blurStrengthRange.upperBound, max(blurStrengthRange.lowerBound, value))
    }
}

enum PlayerLyricsBackgroundMode: String, CaseIterable {
    case artwork, frosted
    var title: String {
        switch self {
        case .artwork: return "封面模糊"
        case .frosted: return "磨砂玻璃"
        }
    }
    static func resolve(_ value: String) -> Self { Self(rawValue: value) ?? .artwork }
}
