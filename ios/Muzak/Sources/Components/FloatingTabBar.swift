import SwiftUI

struct FloatingTabBar: View {
    @Binding var selectedTab: AppTab
    var onReselect: (AppTab) -> Void

    var body: some View {
        HStack(spacing: 4) {
            ForEach(AppTab.allCases) { tab in
                let isSelected = selectedTab == tab
                Button {
                    if isSelected {
                        onReselect(tab)
                    } else {
                        withAnimation(.snappy(duration: 0.22)) {
                            selectedTab = tab
                        }
                    }
                } label: {
                    VStack(spacing: 3) {
                        Image(systemName: tab.iconName)
                            .font(.system(size: 17, weight: isSelected ? .semibold : .medium))
                        Text(tab.label)
                            .font(.system(size: 10.5, weight: isSelected ? .semibold : .medium))
                    }
                    .foregroundStyle(isSelected ? MuzakTheme.accent : MuzakTheme.inkMuted)
                    .frame(maxWidth: .infinity)
                    .frame(height: 50)
                    .background {
                        if isSelected {
                            Capsule(style: .continuous)
                                .fill(MuzakTheme.tabActiveFill)
                                .padding(.horizontal, 6)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 5)
        .background {
            Capsule(style: .continuous)
                .fill(MuzakTheme.tabBarBg.opacity(0.95))
                .background(.ultraThinMaterial, in: Capsule(style: .continuous))
                .overlay(
                    Capsule(style: .continuous)
                        .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                )
        }
        .shadow(color: Color.black.opacity(0.42), radius: 16, y: 8)
    }
}
