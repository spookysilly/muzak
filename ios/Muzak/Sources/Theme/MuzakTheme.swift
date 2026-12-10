import SwiftUI
import UIKit

enum MuzakTheme {
    private static func adaptive(
        dark: UInt32,
        darkAlpha: CGFloat = 1.0,
        light: UInt32,
        lightAlpha: CGFloat = 1.0
    ) -> Color {
        Color(uiColor: UIColor { traits in
            if traits.userInterfaceStyle == .dark {
                return UIColor(hex: dark, alpha: darkAlpha)
            }
            return UIColor(hex: light, alpha: lightAlpha)
        })
    }

    // OpenCode oc-2 adaptive semantic surfaces
    static let canvas: Color = adaptive(dark: 0x121212, light: 0xFFFFFF)
    static let surface: Color = adaptive(dark: 0x1C1C1C, light: 0xFAFAFA)
    static let surfaceElevated: Color = adaptive(dark: 0x242424, light: 0xF2F2F2)
    static let activeRowFill: Color = Color(uiColor: UIColor { traits in
        if traits.userInterfaceStyle == .dark {
            return UIColor.white.withAlphaComponent(0.06)
        }
        return UIColor.black.withAlphaComponent(0.05)
    })
    static let activeRowBorder: Color = .clear
    static let nowPlayingBg: Color = adaptive(dark: 0x121212, light: 0xFFFFFF)

    // Ink hierarchy
    static let inkPrimary: Color = adaptive(dark: 0xFAFAFA, light: 0x161616)
    static let inkMuted: Color = adaptive(dark: 0xA3A3A3, light: 0x5C5C5C)
    static let inkSubtle: Color = adaptive(dark: 0x737373, light: 0x808080)

    // Ember brand accent (WCAG-compliant in both Dark and Light modes)
    static let ember: Color = adaptive(dark: 0xFC533A, light: 0xE0442D)
    static let accent: Color = ember
    static let emberSurface: Color = adaptive(dark: 0xFC533A, darkAlpha: 0.14, light: 0xE0442D, lightAlpha: 0.10)
    static let emberBorder: Color = adaptive(dark: 0xFC533A, darkAlpha: 0.28, light: 0xE0442D, lightAlpha: 0.22)
    static let connectedGreen: Color = adaptive(dark: 0x34C759, light: 0x248A3D)

    // Separators & overlays
    static let divider: Color = Color(uiColor: UIColor { traits in
        if traits.userInterfaceStyle == .dark {
            return UIColor.white.withAlphaComponent(0.08)
        }
        return UIColor.black.withAlphaComponent(0.08)
    })
    static let hairline: Color = Color(uiColor: UIColor { traits in
        if traits.userInterfaceStyle == .dark {
            return UIColor.white.withAlphaComponent(0.08)
        }
        return UIColor.black.withAlphaComponent(0.08)
    })
    static let scrim: Color = Color(uiColor: UIColor { traits in
        if traits.userInterfaceStyle == .dark {
            return UIColor.black.withAlphaComponent(0.45)
        }
        return UIColor.black.withAlphaComponent(0.32)
    })

    // Layout spacing
    static let horizontalPadding: CGFloat = 18
    static let scrollBottomPadding: CGFloat = 24
}

extension Color {
    init(hex: UInt32, alpha: Double = 1.0) {
        let r = Double((hex >> 16) & 0xFF) / 255.0
        let g = Double((hex >> 8) & 0xFF) / 255.0
        let b = Double(hex & 0xFF) / 255.0
        self.init(.sRGB, red: r, green: g, blue: b, opacity: alpha)
    }
}

private extension UIColor {
    convenience init(hex: UInt32, alpha: CGFloat = 1.0) {
        let r = CGFloat((hex >> 16) & 0xFF) / 255.0
        let g = CGFloat((hex >> 8) & 0xFF) / 255.0
        let b = CGFloat(hex & 0xFF) / 255.0
        self.init(red: r, green: g, blue: b, alpha: alpha)
    }
}

struct MuzakPressableStyle: ButtonStyle {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .scaleEffect(configuration.isPressed ? 0.97 : 1.0)
            .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: configuration.isPressed)
    }
}

struct NowPlayingBarsView: View {
    let isPlaying: Bool
    var color: Color = MuzakTheme.ember
    var size: CGFloat = 14

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private static let restingHeights: [CGFloat] = [0.42, 0.72, 0.54]

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 30.0, paused: !isPlaying || reduceMotion)) { context in
            let heights = barHeights(at: context.date)
            let barWidth = max(2, size * 0.2)
            let spacing = max(1.5, size * 0.14)

            HStack(alignment: .bottom, spacing: spacing) {
                ForEach(0..<3, id: \.self) { index in
                    Capsule(style: .continuous)
                        .fill(color)
                        .frame(width: barWidth, height: max(barWidth, size * heights[index]))
                }
            }
            .frame(width: size, height: size, alignment: .bottom)
        }
        .accessibilityHidden(true)
    }

    private func barHeights(at date: Date) -> [CGFloat] {
        guard isPlaying && !reduceMotion else {
            return Self.restingHeights
        }
        let t = date.timeIntervalSinceReferenceDate
        let h0 = 0.28 + 0.66 * (0.5 + 0.5 * sin(t * 5.2))
        let h1 = 0.34 + 0.66 * (0.5 + 0.5 * sin(t * 6.7 + 1.8))
        let h2 = 0.26 + 0.64 * (0.5 + 0.5 * sin(t * 4.5 + 3.4))
        return [CGFloat(h0), CGFloat(h1), CGFloat(h2)]
    }
}