import SwiftUI

struct QueueSheet: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                if let current = appState.currentTrack {
                    Section {
                        queueRow(track: current, isCurrent: true)
                    } header: {
                        Text("Now Playing")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(MuzakTheme.inkMuted)
                    }
                    .listRowBackground(MuzakTheme.activeRowFill)
                }

                let upcomingOffset = (appState.currentIndex ?? -1) + 1
                let upcoming = upcomingOffset < appState.queue.count
                    ? Array(appState.queue[upcomingOffset...])
                    : []

                if !upcoming.isEmpty {
                    Section {
                        ForEach(Array(upcoming.enumerated()), id: \.element.id) { localIdx, item in
                            Button {
                                appState.jumpToQueueIndex(upcomingOffset + localIdx)
                            } label: {
                                queueRow(track: item.track, isCurrent: false)
                            }
                            .buttonStyle(.plain)
                        }
                        .onDelete { offsets in
                            let globalOffsets = IndexSet(offsets.map { $0 + upcomingOffset })
                            appState.removeFromQueue(at: globalOffsets)
                        }
                        .onMove { source, destination in
                            let globalSource = IndexSet(source.map { $0 + upcomingOffset })
                            appState.moveQueueItems(from: globalSource, to: destination + upcomingOffset)
                        }
                    } header: {
                        Text("Up Next")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(MuzakTheme.inkMuted)
                    }
                    .listRowBackground(MuzakTheme.surface)
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(MuzakTheme.canvas.ignoresSafeArea())
            .navigationTitle("Queue")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    if appState.queue.count > 1 {
                        Button("Clear") {
                            appState.clearUpNext()
                        }
                        .foregroundStyle(MuzakTheme.inkMuted)
                    }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    HStack(spacing: 12) {
                        EditButton()
                            .foregroundStyle(MuzakTheme.inkMuted)
                        Button("Done") {
                            dismiss()
                        }
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(MuzakTheme.accent)
                    }
                }
            }
        }
    }

    private func queueRow(track: Track, isCurrent: Bool) -> some View {
        HStack(spacing: 12) {
            ArtworkView(
                urlString: track.thumbnailUrl,
                titleSeed: track.title,
                size: 40,
                cornerRadius: 8
            )
            VStack(alignment: .leading, spacing: 2) {
                Text(track.title)
                    .font(.system(size: 14.5, weight: .semibold))
                    .foregroundStyle(isCurrent ? MuzakTheme.accent : MuzakTheme.inkPrimary)
                    .lineLimit(1)
                Text(track.artist)
                    .font(.system(size: 12.5))
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .lineLimit(1)
            }
            Spacer()
            if !track.displayDuration.isEmpty {
                Text(track.displayDuration)
                    .font(.system(size: 12, design: .monospaced))
                    .foregroundStyle(MuzakTheme.inkSubtle)
            }
        }
        .padding(.vertical, 2)
    }
}
