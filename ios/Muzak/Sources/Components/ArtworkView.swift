import SwiftUI
import UIKit

enum ArtworkStyle {
    case ram
    case currents
    case ardour
    case inRainbows
    case discovery
    case homework
    case fallback(UInt64)

    static func resolve(for urlString: String?, seed: String = "") -> ArtworkStyle {
        if let urlString {
            switch urlString {
            case "demo://ram": return .ram
            case "demo://currents": return .currents
            case "demo://ardour": return .ardour
            case "demo://in-rainbows": return .inRainbows
            case "demo://discovery": return .discovery
            case "demo://homework": return .homework
            default: break
            }
        }
        var hash: UInt64 = 5381
        for b in (urlString ?? seed).utf8 {
            hash = ((hash << 5) &+ hash) &+ UInt64(b)
        }
        return .fallback(hash)
    }

    var ambientColor: Color {
        switch self {
        case .ram: return Color(hex: 0xC85C28)
        case .currents: return Color(hex: 0x1D7D69)
        case .ardour: return Color(hex: 0x2B57B5)
        case .inRainbows: return Color(hex: 0x99732F)
        case .discovery: return Color(hex: 0x1E7B6D)
        case .homework: return Color(hex: 0x9E3030)
        case .fallback(let h):
            let palette: [UInt32] = [0x3B5998, 0x236B63, 0x8A4F2C, 0x563D7C, 0x2F4F7F]
            return Color(hex: palette[Int(h % UInt64(palette.count))])
        }
    }
}

struct ArtworkView: View {
    let urlString: String?
    var titleSeed: String = ""
    var size: CGFloat? = 44
    var cornerRadius: CGFloat = 8
    var isCircular: Bool = false

    @State private var loadedImage: UIImage?
    @State private var loadedURL: URL?

    init(
        urlString: String?,
        titleSeed: String = "",
        size: CGFloat? = 44,
        cornerRadius: CGFloat = 8,
        isCircular: Bool = false
    ) {
        self.urlString = urlString
        self.titleSeed = titleSeed
        self.size = size
        self.cornerRadius = cornerRadius
        self.isCircular = isCircular
    }

    private var remoteURL: URL? {
        guard let urlString,
              urlString.hasPrefix("http://") || urlString.hasPrefix("https://") else {
            return nil
        }
        return URL(string: urlString)
    }

    var body: some View {
        let memoryImage = remoteURL.flatMap {
            ArtworkImageCache.shared.cachedImage(for: $0, targetPointSize: size)
        }
        let displayImage = memoryImage ?? (remoteURL != nil && loadedURL == remoteURL ? loadedImage : nil)

        let artworkContent = Group {
            if let displayImage {
                Image(uiImage: displayImage)
                    .resizable()
                    .aspectRatio(contentMode: .fill)
            } else {
                ProceduralArtwork(style: ArtworkStyle.resolve(for: urlString, seed: titleSeed))
            }
        }

        Group {
            if let size {
                artworkContent
                    .frame(width: size, height: size)
            } else {
                Color.clear
                    .frame(maxWidth: .infinity)
                    .aspectRatio(1, contentMode: .fit)
                    .overlay {
                        artworkContent
                    }
            }
        }
        .clipped()
        .clipShape(shape)
        .overlay {
            if isCircular {
                Circle()
                    .strokeBorder(MuzakTheme.hairline, lineWidth: 0.5)
            } else {
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(MuzakTheme.hairline, lineWidth: 0.5)
            }
        }
        .task(id: remoteURL) {
            guard let url = remoteURL else {
                loadedURL = nil
                loadedImage = nil
                return
            }
            if let cached = ArtworkImageCache.shared.cachedImage(for: url, targetPointSize: size) {
                loadedURL = url
                loadedImage = cached
                return
            }
            let image = await ArtworkImageCache.shared.loadImage(for: url, targetPointSize: size)
            guard !Task.isCancelled else { return }
            loadedURL = url
            loadedImage = image
        }
    }

    private var shape: AnyShape {
        if isCircular {
            AnyShape(Circle())
        } else {
            AnyShape(RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
        }
    }
}

private struct ProceduralArtwork: View {
    let style: ArtworkStyle

    var body: some View {
        GeometryReader { geo in
            let size = max(min(geo.size.width, geo.size.height), 1)
            ZStack {
                LinearGradient(
                    colors: gradientColors,
                    startPoint: .topLeading,
                    endPoint: .bottomTrailing
                )

                switch style {
                case .ram:
                    Circle()
                        .stroke(Color.white.opacity(0.45), lineWidth: max(1.0, size * 0.012))
                        .frame(width: size * 0.48, height: size * 0.48)
                case .currents:
                    Capsule()
                        .stroke(Color.white.opacity(0.42), lineWidth: max(1.0, size * 0.014))
                        .frame(width: size * 0.48, height: size * 0.16)
                case .ardour:
                    Circle()
                        .fill(Color.white.opacity(0.28))
                        .frame(width: size * 0.42, height: size * 0.42)
                case .inRainbows:
                    Circle()
                        .fill(Color.black.opacity(0.42))
                        .frame(width: size * 0.34, height: size * 0.34)
                case .discovery:
                    RadialGradient(
                        colors: [Color.white.opacity(0.14), Color.clear],
                        center: .topLeading,
                        startRadius: 2,
                        endRadius: size * 0.85
                    )
                case .homework:
                    Circle()
                        .stroke(Color.white.opacity(0.3), lineWidth: max(1.0, size * 0.015))
                        .frame(width: size * 0.54, height: size * 0.54)
                case .fallback:
                    Image(systemName: "music.note")
                        .font(.system(size: size * 0.32, weight: .semibold))
                        .foregroundStyle(Color.white.opacity(0.4))
                }
            }
            .frame(width: geo.size.width, height: geo.size.height)
        }
    }

    private var gradientColors: [Color] {
        switch style {
        case .ram:
            return [Color(hex: 0xDF7833), Color(hex: 0xA8411D), Color(hex: 0x4E1B0F)]
        case .currents:
            return [Color(hex: 0x20846E), Color(hex: 0x165A51), Color(hex: 0x0E282B)]
        case .ardour:
            return [Color(hex: 0x3564C8), Color(hex: 0x24428E), Color(hex: 0x172552)]
        case .inRainbows:
            return [Color(hex: 0x997434), Color(hex: 0x624A23), Color(hex: 0x2F2314)]
        case .discovery:
            return [Color(hex: 0x20846E), Color(hex: 0x195B55), Color(hex: 0x123234)]
        case .homework:
            return [Color(hex: 0x9C3532), Color(hex: 0x631F23), Color(hex: 0x2A1117)]
        case .fallback(let h):
            let pairs: [(UInt32, UInt32)] = [
                (0x3A548A, 0x1B2540),
                (0x256B65, 0x122D2D),
                (0x7A4B31, 0x2C1B15),
                (0x52407A, 0x1E1933),
            ]
            let pair = pairs[Int(h % UInt64(pairs.count))]
            return [Color(hex: pair.0), Color(hex: pair.1)]
        }
    }
}