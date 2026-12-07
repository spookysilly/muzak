import AVKit
import SwiftUI

struct AirPlayRoutePickerButton: View {
    let routeName: String
    let isActive: Bool

    var body: some View {
        ZStack {
            HStack(spacing: 7) {
                Image(systemName: "airplayaudio")
                    .font(.system(size: 13, weight: .semibold))
                Text(routeName)
                    .font(.system(size: 13, weight: .semibold))
                    .lineLimit(1)
            }
            .foregroundStyle(isActive ? MuzakTheme.ember : MuzakTheme.inkPrimary)
            .padding(.horizontal, 16)
            .frame(height: 40)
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

            NativeAirPlayOverlay()
                .frame(height: 40)
                .clipShape(Capsule(style: .continuous))
        }
        .fixedSize(horizontal: true, vertical: true)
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
