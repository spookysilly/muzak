import SwiftUI

enum MuzakTheme {
    static let canvas = Color(hex: 0x14151D)
    static let surface = Color(hex: 0x1C1E2A)
    static let surfaceElevated = Color(hex: 0x222534)
    static let activeRowFill = Color(hex: 0x1E2236)
    static let activeRowBorder = Color(hex: 0x3B4978)
    static let nowPlayingBg = Color(hex: 0x101118)
    static let tabBarBg = Color(hex: 0x1B1E2B)
    static let tabActiveFill = Color(hex: 0x242C47)

    static let inkPrimary = Color(hex: 0xEFF1F8)
    static let inkMuted = Color(hex: 0x8E94AA)
    static let inkSubtle = Color(hex: 0x5F657C)

    static let accent = Color(hex: 0x7C9BFF)
    static let ember = Color(hex: 0xFF824D)
    static let emberSurface = Color(hex: 0x341F1A)
    static let emberBorder = Color(hex: 0x7B4229)

    static let divider = Color.white.opacity(0.06)
    static let hairline = Color.white.opacity(0.08)

    static let horizontalPadding: CGFloat = 18
    static let bottomChromeInset: CGFloat = 152
}

extension Color {
    init(hex: UInt32, alpha: Double = 1.0) {
        let r = Double((hex >> 16) & 0xFF) / 255.0
        let g = Double((hex >> 8) & 0xFF) / 255.0
        let b = Double(hex & 0xFF) / 255.0
        self.init(.sRGB, red: r, green: g, blue: b, opacity: alpha)
    }
}
