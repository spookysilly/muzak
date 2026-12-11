import AVKit
import SwiftUI

struct AirPlayRoutePickerButton: View {
    enum Style {
        case pill
        case bare
        /// A 40pt icon button for the Now Playing utility row.
        case compact
    }

    let routeName: String
    let isActive: Bool
    var style: Style = .pill

    var body: some View {
        switch style {
        case .pill:
            pillBody
        case .bare:
            bareBody
        case .compact:
            compactBody
        }
    }

    private var compactBody: some View {
        Image(systemName: "airplayaudio")
            .font(.body.weight(.medium))
            .foregroundStyle(isActive ? MuzakTheme.inkPrimary : MuzakTheme.inkMuted)
            .frame(width: 40, height: 40)
            .contentShape(Rectangle())
            .overlay {
                NativeAirPlayOverlay()
            }
            .accessibilityElement()
            .accessibilityLabel("AirPlay")
            .accessibilityValue(routeName)
            .accessibilityAddTraits(.isButton)
    }

    private var bareBody: some View {
        VStack(spacing: 4) {
            Image(systemName: "airplayaudio")
                .font(.title3.weight(.medium))
                .foregroundStyle(isActive ? MuzakTheme.inkPrimary : MuzakTheme.inkMuted)
                .frame(minHeight: 22)

            HStack(spacing: 4) {
                Circle()
                    .fill(isActive ? MuzakTheme.inkPrimary : Color.clear)
                    .frame(width: 4, height: 4)

                if isActive && !routeName.isEmpty && routeName != "AirPlay" {
                    Text(routeName)
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .lineLimit(1)
                }
            }
            .frame(minHeight: 12)
        }
        .frame(minWidth: 44, minHeight: 44)
        .contentShape(Rectangle())
        .overlay {
            NativeAirPlayOverlay()
        }
        .accessibilityLabel("AirPlay speakers: \(routeName)")
    }

    private var pillBody: some View {
        HStack(spacing: 7) {
            Image(systemName: "airplayaudio")
                .font(.footnote.weight(.semibold))
            Text(routeName)
                .font(.footnote.weight(.semibold))
                .lineLimit(1)
        }
        .foregroundStyle(MuzakTheme.inkPrimary)
        .padding(.horizontal, 16)
        .frame(minHeight: 40)
        .background(
            Capsule(style: .continuous)
                .fill(MuzakTheme.raised)
        )
        .overlay {
            NativeAirPlayOverlay()
                .clipShape(Capsule(style: .continuous))
        }
        .accessibilityLabel("AirPlay speakers: \(routeName)")
    }
}

private struct NativeAirPlayOverlay: UIViewRepresentable {
    func makeUIView(context: Context) -> AVRoutePickerView {
        let picker = AVRoutePickerView()
        picker.prioritizesVideoDevices = false
        picker.tintColor = .clear
        picker.activeTintColor = .clear
        picker.backgroundColor = .clear
        picker.alpha = 0.02
        return picker
    }

    func updateUIView(_ uiView: AVRoutePickerView, context: Context) {}
}
