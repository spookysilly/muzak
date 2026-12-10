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
                    .font(.body.weight(.semibold))
                    .foregroundStyle(MuzakTheme.accent)
                }
            }
        }
    }

    private var enableRow: some View {
        HStack {
            Text("Enabled")
                .font(.headline)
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
        .padding(.vertical, 10)
        .frame(minHeight: 50)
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
                            .font(.footnote.weight(isSelected ? .semibold : .medium))
                            .foregroundStyle(isSelected ? MuzakTheme.canvas : MuzakTheme.inkMuted)
                            .padding(.horizontal, 13)
                            .padding(.vertical, 7)
                            .frame(minHeight: 32)
                            .background(
                                Capsule(style: .continuous)
                                    .fill(isSelected ? MuzakTheme.inkPrimary : MuzakTheme.surface)
                                    .overlay(
                                        Capsule(style: .continuous)
                                            .strokeBorder(isSelected ? Color.clear : MuzakTheme.hairline, lineWidth: 1)
                                    )
                            )
                    }
                    .buttonStyle(MuzakPressableStyle())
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
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                Spacer()
                Text(String(format: "%+.1f dB", appState.eqSettings.preampDb))
                    .font(.footnote.monospaced())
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
                .font(.caption2.monospaced())
                .foregroundStyle(isEnabled ? MuzakTheme.inkMuted : MuzakTheme.inkSubtle)
                .lineLimit(1)
                .minimumScaleFactor(0.75)

            GeometryReader { geo in
                let height = max(geo.size.height, 1)
                let normalized = CGFloat((value - EqSettings.minDb) / (EqSettings.maxDb - EqSettings.minDb))
                let clamped = min(max(normalized, 0), 1)
                let centerY = height / 2
                let thumbY = height * (1 - clamped)

                ZStack(alignment: .top) {
                    Capsule(style: .continuous)
                        .fill(MuzakTheme.inkSubtle.opacity(0.24))
                        .frame(width: 4, height: height)

                    Rectangle()
                        .fill(MuzakTheme.inkSubtle.opacity(0.5))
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
                .font(.caption2.weight(.semibold).monospaced())
                .foregroundStyle(MuzakTheme.inkMuted)
                .lineLimit(1)
                .minimumScaleFactor(0.75)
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
