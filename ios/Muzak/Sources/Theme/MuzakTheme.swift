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

    // OpenCode neutral palette (Paper "Palette · Neutral"): greys step 8 → 12 → 24.
    // Ember is reserved for the now-playing signal and the liked heart.
    static let deep: Color = adaptive(dark: 0x080808, light: 0xF0F0F0)
    static let canvas: Color = adaptive(dark: 0x121212, light: 0xFFFFFF)
    static let surface: Color = adaptive(dark: 0x1C1C1C, light: 0xF5F5F5)
    static let raised: Color = adaptive(dark: 0x242424, light: 0xF0F0F0)
    static let surfaceElevated: Color = raised
    static let nowPlayingBg: Color = canvas

    // Ink hierarchy
    static let inkPrimary: Color = adaptive(dark: 0xFAFAFA, light: 0x161616)
    static let inkMuted: Color = adaptive(dark: 0xA3A3A3, light: 0x5C5C5C)
    static let inkSubtle: Color = adaptive(dark: 0x737373, light: 0x808080)
    /// Inverse ink, for glyphs sitting on an `inkPrimary` fill.
    static let inkInverse: Color = canvas

    // Ember signal accent (WCAG-compliant in both Dark and Light modes)
    static let ember: Color = adaptive(dark: 0xFC533A, light: 0xE0442D)
    static let accent: Color = ember
    static let emberSurface: Color = adaptive(dark: 0xFC533A, darkAlpha: 0.14, light: 0xE0442D, lightAlpha: 0.10)
    static let emberBorder: Color = adaptive(dark: 0xFC533A, darkAlpha: 0.28, light: 0xE0442D, lightAlpha: 0.22)
    static let connectedGreen: Color = adaptive(dark: 0x34C759, light: 0x248A3D)

    // Quiet fills for small circular controls and progress tracks.
    static let quietFill: Color = adaptive(dark: 0xFFFFFF, darkAlpha: 0.10, light: 0x000000, lightAlpha: 0.06)
    static let trackFill: Color = adaptive(dark: 0xFFFFFF, darkAlpha: 0.16, light: 0x000000, lightAlpha: 0.10)

    // Glass edges (OpenCode catchlight + 0.5pt ring). Used only on floating chrome.
    static let catchlight: Color = adaptive(dark: 0xFFFFFF, darkAlpha: 0.30, light: 0xFFFFFF, lightAlpha: 0.95)
    static let glassRing: Color = adaptive(dark: 0xFFFFFF, darkAlpha: 0.10, light: 0x000000, lightAlpha: 0.07)
    static let glassTint: Color = adaptive(dark: 0x242424, darkAlpha: 0.62, light: 0xFFFFFF, lightAlpha: 0.66)
    static let panelTint: Color = adaptive(dark: 0x242424, darkAlpha: 0.82, light: 0xFFFFFF, lightAlpha: 0.86)
    static let panelRing: Color = adaptive(dark: 0xFFFFFF, darkAlpha: 0.16, light: 0x000000, lightAlpha: 0.12)

    // Kept for sheets that still group content; never used as a line under headers.
    static let hairline: Color = glassRing
    static let divider: Color = glassRing
    static let scrim: Color = Color(uiColor: UIColor { traits in
        if traits.userInterfaceStyle == .dark {
            return UIColor.black.withAlphaComponent(0.45)
        }
        return UIColor.black.withAlphaComponent(0.32)
    })

    // Layout spacing
    static let horizontalPadding: CGFloat = 18
    static let scrollBottomPadding: CGFloat = 24
    static let rowArtworkRadius: CGFloat = 6

    // Floating mini player (Paper "C · *" boards)
    static let miniPlayerRadius: CGFloat = 16
    static let miniPlayerInset: CGFloat = 8
    static let miniPlayerArt: CGFloat = 32
    /// Matches the iOS 26 floating tab bar's side margins.
    static let floatingChromeHorizontalInset: CGFloat = 21
    static let miniPlayerGapAboveTabBar: CGFloat = 8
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
// MARK: - Floating chrome material

extension View {
    /// The tab-bar-matching material for floating chrome: Liquid Glass on iOS 26+,
    /// and a blurred raised tint with the OpenCode catchlight and 0.5pt ring before that.
    @ViewBuilder
    func muzakFloatingGlass(cornerRadius: CGFloat) -> some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        if #available(iOS 26.0, *) {
            self.glassEffect(.regular, in: shape)
        } else {
            self
                .background {
                    shape
                        .fill(.ultraThinMaterial)
                        .overlay(shape.fill(MuzakTheme.glassTint))
                        .overlay(MuzakCatchlight(shape: shape, color: MuzakTheme.catchlight))
                        .overlay(shape.strokeBorder(MuzakTheme.glassRing, lineWidth: 0.5))
                        .shadow(color: .black.opacity(0.22), radius: 12, y: 6)
                }
        }
    }

    /// The desktop player's raised panel material: blurred raised tint, top catchlight, 0.5pt ring.
    func muzakRaisedPanel(cornerRadius: CGFloat) -> some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        return background {
            shape
                .fill(.ultraThinMaterial)
                .overlay(shape.fill(MuzakTheme.panelTint))
                .overlay(MuzakCatchlight(shape: shape, color: MuzakTheme.catchlight.opacity(0.4)))
                .overlay(shape.strokeBorder(MuzakTheme.panelRing, lineWidth: 0.5))
                .shadow(color: .black.opacity(0.18), radius: 8, y: 6)
        }
    }
}

/// A faint top-edge highlight that fades out by the shape's vertical midpoint.
private struct MuzakCatchlight<S: InsettableShape>: View {
    let shape: S
    let color: Color

    var body: some View {
        shape
            .strokeBorder(
                LinearGradient(
                    colors: [color, color.opacity(0)],
                    startPoint: .top,
                    endPoint: .center
                ),
                lineWidth: 0.5
            )
            .allowsHitTesting(false)
    }
}

// MARK: - Typography helpers

extension Font {
    /// Times and counts: SF Mono at the caption text style, so it scales with Dynamic Type.
    static let muzakTime: Font = .caption.monospaced()
}
