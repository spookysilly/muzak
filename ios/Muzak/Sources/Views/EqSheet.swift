import SwiftUI

struct EqSheet: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView(.vertical, showsIndicators: false) {
                VStack(spacing: 18) {
                    enableRow
                    presetBar
                    bandsCard
                    preampCard
                }
                .padding(.horizontal, MuzakTheme.horizontalPadding)
                .padding(.top, 12)
                .padding(.bottom, 28)
            }
            .background(MuzakTheme.canvas.ignoresSafeArea())
            .navigationTitle("Equalizer")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Reset") {
                        var next = appState.eqSettings
                        next.preset = .flat
                        next.bands = EqPreset.flat.bands
                        next.preampDb = 0
                        appState.updateEq(next)
                    }
                    .foregroundStyle(MuzakTheme.inkMuted)
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") {
                        dismiss()
                    }
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(MuzakTheme.accent)
                }
            }
        }
    }

    private var enableRow: some View {
        HStack {
            Text("Enabled")
                .font(.system(size: 15.5, weight: .semibold))
                .foregroundStyle(MuzakTheme.inkPrimary)
            Spacer()
            Toggle("Equalizer", isOn: Binding(
                get: { appState.eqSettings.enabled },
                set: { newValue in
                    var next = appState.eqSettings
                    next.enabled = newValue
                    appState.updateEq(next)
                }
            ))
            .labelsHidden()
            .tint(MuzakTheme.accent)
        }
        .padding(.horizontal, 16)
        .frame(height: 50)
        .background(cardBackground)
    }

    private var presetBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(EqPreset.selectablePresets) { preset in
                    let isSelected = appState.eqSettings.preset == preset
                    Button {
                        var next = appState.eqSettings
                        next.preset = preset
                        next.bands = preset.bands
                        next.enabled = true
                        appState.updateEq(next)
                    } label: {
                        Text(preset.shortLabel)
                            .font(.system(size: 13, weight: isSelected ? .semibold : .medium))
                            .foregroundStyle(isSelected ? MuzakTheme.canvas : MuzakTheme.inkMuted)
                            .padding(.horizontal, 13)
                            .frame(height: 32)
                            .background(
                                Capsule(style: .continuous)
                                    .fill(isSelected ? MuzakTheme.inkPrimary : MuzakTheme.surface)
                                    .overlay(
                                        Capsule(style: .continuous)
                                            .strokeBorder(isSelected ? Color.clear : MuzakTheme.hairline, lineWidth: 1)
                                    )
                            )
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    private var bandsCard: some View {
        HStack(alignment: .center, spacing: 4) {
            ForEach(0..<EqSettings.bandCount, id: \.self) { index in
                VerticalEqBandSlider(
                    label: EqSettings.bandLabels[index],
                    value: Binding(
                        get: { appState.eqSettings.bands[index] },
                        set: { newGain in
                            var next = appState.eqSettings
                            next.bands[index] = newGain
                            next.preset = .custom
                            next.enabled = true
                            appState.updateEq(next)
                        }
                    ),
                    isEnabled: appState.eqSettings.enabled
                )
                .frame(maxWidth: .infinity)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 16)
        .background(cardBackground)
    }

    private var preampCard: some View {
        VStack(spacing: 10) {
            HStack {
                Text("Preamp")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                Spacer()
                Text(String(format: "%+.1f dB", appState.eqSettings.preampDb))
                    .font(.system(size: 13, weight: .medium, design: .monospaced))
                    .foregroundStyle(MuzakTheme.inkMuted)
            }

            Slider(
                value: Binding(
                    get: { Double(appState.eqSettings.preampDb) },
                    set: { newVal in
                        var next = appState.eqSettings
                        next.preampDb = Float(newVal)
                        appState.updateEq(next)
                    }
                ),
                in: Double(EqSettings.minDb)...Double(EqSettings.maxDb),
                step: 0.5
            )
            .tint(MuzakTheme.accent)
        }
        .padding(16)
        .background(cardBackground)
    }

    private var cardBackground: some View {
        RoundedRectangle(cornerRadius: 16, style: .continuous)
            .fill(MuzakTheme.surface)
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
            )
    }
}

private struct VerticalEqBandSlider: View {
    let label: String
    @Binding var value: Float
    let isEnabled: Bool

    var body: some View {
        VStack(spacing: 8) {
            Text(String(format: "%+.0f", value))
                .font(.system(size: 10, weight: .medium, design: .monospaced))
                .foregroundStyle(isEnabled ? MuzakTheme.inkMuted : MuzakTheme.inkSubtle)

            GeometryReader { geo in
                let height = max(geo.size.height, 1)
                let normalized = CGFloat((value - EqSettings.minDb) / (EqSettings.maxDb - EqSettings.minDb))
                let clamped = min(max(normalized, 0), 1)
                let centerY = height / 2
                let thumbY = height * (1 - clamped)

                ZStack(alignment: .top) {
                    Capsule(style: .continuous)
                        .fill(Color.white.opacity(0.1))
                        .frame(width: 4, height: height)

                    Rectangle()
                        .fill(Color.white.opacity(0.2))
                        .frame(width: 12, height: 1)
                        .offset(y: centerY)

                    Capsule(style: .continuous)
                        .fill(isEnabled ? MuzakTheme.accent : MuzakTheme.inkSubtle)
                        .frame(width: 4, height: abs(thumbY - centerY))
                        .offset(y: min(thumbY, centerY))

                    Circle()
                        .fill(isEnabled ? MuzakTheme.inkPrimary : MuzakTheme.inkMuted)
                        .frame(width: 12, height: 12)
                        .offset(y: max(0, min(thumbY - 6, height - 12)))
                }
                .frame(maxWidth: .infinity)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { drag in
                            let ratio = 1 - max(0, min(drag.location.y / height, 1))
                            let raw = EqSettings.minDb + Float(ratio) * (EqSettings.maxDb - EqSettings.minDb)
                            value = (raw * 2).rounded() / 2
                        }
                )
            }
            .frame(height: 156)

            Text(label)
                .font(.system(size: 10, weight: .semibold, design: .monospaced))
                .foregroundStyle(MuzakTheme.inkMuted)
        }
        .accessibilityElement()
        .accessibilityLabel("\(label) Hz")
        .accessibilityValue(String(format: "%+.1f dB", value))
        .accessibilityAdjustableAction { direction in
            switch direction {
            case .increment:
                value = min(EqSettings.maxDb, value + 1.0)
            case .decrement:
                value = max(EqSettings.minDb, value - 1.0)
            @unknown default:
                break
            }
        }
    }
}
