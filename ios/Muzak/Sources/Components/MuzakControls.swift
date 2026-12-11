import SwiftUI

/// Filter chip (Paper "C · Search"): 32pt capsule, ink fill when selected, raised fill otherwise.
struct MuzakChip: View {
    let title: String
    let isSelected: Bool

    @ScaledMetric(relativeTo: .footnote) private var height: CGFloat = 32

    var body: some View {
        Text(title)
            .font(.footnote.weight(isSelected ? .semibold : .medium))
            .foregroundStyle(isSelected ? MuzakTheme.inkInverse : MuzakTheme.inkMuted)
            .padding(.horizontal, 14)
            .frame(minHeight: height)
            .background(
                Capsule(style: .continuous)
                    .fill(isSelected ? MuzakTheme.inkPrimary : MuzakTheme.raised)
            )
            .contentShape(Capsule(style: .continuous))
    }
}

/// Play / Shuffle pair (Paper "C · Liked Songs"): 48pt capsules, Play filled with ink.
struct PlayShuffleButtons: View {
    let isDisabled: Bool
    let onPlay: () -> Void
    let onShuffle: () -> Void

    @ScaledMetric(relativeTo: .callout) private var height: CGFloat = 48

    var body: some View {
        HStack(spacing: 12) {
            Button(action: onPlay) {
                Label("Play", systemImage: "play.fill")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkInverse)
                    .frame(maxWidth: .infinity, minHeight: height)
                    .background(Capsule(style: .continuous).fill(MuzakTheme.inkPrimary))
                    .contentShape(Capsule(style: .continuous))
            }
            .buttonStyle(MuzakPressableStyle())

            Button(action: onShuffle) {
                Label("Shuffle", systemImage: "shuffle")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(maxWidth: .infinity, minHeight: height)
                    .background(Capsule(style: .continuous).fill(MuzakTheme.raised))
                    .contentShape(Capsule(style: .continuous))
            }
            .buttonStyle(MuzakPressableStyle())
        }
        .disabled(isDisabled)
    }
}

/// Section title used across lists: type and spacing only, no rules.
struct MuzakSectionHeader<Trailing: View>: View {
    let title: String
    var font: Font = .headline
    @ViewBuilder var trailing: () -> Trailing

    var body: some View {
        HStack(alignment: .firstTextBaseline) {
            Text(title)
                .font(font)
                .foregroundStyle(MuzakTheme.inkPrimary)
                .accessibilityAddTraits(.isHeader)
            Spacer(minLength: 8)
            trailing()
        }
        .padding(.horizontal, MuzakTheme.horizontalPadding)
    }
}

extension MuzakSectionHeader where Trailing == EmptyView {
    init(title: String, font: Font = .headline) {
        self.title = title
        self.font = font
        self.trailing = { EmptyView() }
    }
}