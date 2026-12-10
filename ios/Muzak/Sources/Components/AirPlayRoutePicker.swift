import AVKit
import SwiftUI

struct AirPlayRoutePickerButton: View {
    let routeName: String
    let isActive: Bool
    var isBare: Bool = false

    var body: some View {
        if isBare {
            bareBody
        } else {
            pillBody
        }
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
        .foregroundStyle(isActive ? MuzakTheme.ember : MuzakTheme.inkPrimary)
        .padding(.horizontal, 16)
        .frame(minHeight: 40)
        .background(
            Capsule(style: .continuous)
                .fill(isActive ? MuzakTheme.emberSurface : MuzakTheme.surface)
                .overlay(
                    Capsule(style: .continuous)
                        .strokeBorder(
                            isActive ? MuzakTheme.emberBorder : MuzakTheme.hairline,
                            lineWidth: 1
                        )
                )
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
