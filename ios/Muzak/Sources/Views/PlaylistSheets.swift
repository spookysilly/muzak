import SwiftUI

struct CreatePlaylistSheet: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss

    var seedTrack: Track?
    var onCreated: ((BrowseSummary) -> Void)?

    @State private var title = ""
    @State private var descriptionText = ""
    @State private var privacy: PlaylistPrivacy = .private
    @State private var isCreating = false
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            ScrollView(.vertical, showsIndicators: false) {
                VStack(alignment: .leading, spacing: 16) {
                    if let seedTrack {
                        HStack(spacing: 12) {
                            ArtworkView(
                                urlString: seedTrack.thumbnailUrl,
                                titleSeed: seedTrack.title,
                                size: 42,
                                cornerRadius: 8
                            )
                            VStack(alignment: .leading, spacing: 2) {
                                Text(seedTrack.title)
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)
                                Text(seedTrack.artist)
                                    .font(.caption)
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }
                            Spacer()
                        }
                        .padding(12)
                        .background(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .fill(MuzakTheme.surface)
                                .overlay(
                                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                                        .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                                )
                        )
                    }

                    VStack(alignment: .leading, spacing: 8) {
                        Text("Title")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(MuzakTheme.inkMuted)
                        TextField("Playlist name", text: $title)
                            .font(.body)
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .padding(.horizontal, 14)
                            .frame(minHeight: 44)
                            .background(fieldBackground)
                    }

                    VStack(alignment: .leading, spacing: 8) {
                        Text("Description")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(MuzakTheme.inkMuted)
                        TextField("Optional", text: $descriptionText)
                            .font(.body)
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .padding(.horizontal, 14)
                            .frame(minHeight: 44)
                            .background(fieldBackground)
                    }

                    VStack(alignment: .leading, spacing: 8) {
                        Text("Privacy")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(MuzakTheme.inkMuted)
                        Picker("Privacy", selection: $privacy) {
                            ForEach(PlaylistPrivacy.allCases) { option in
                                Text(option.label).tag(option)
                            }
                        }
                        .pickerStyle(.segmented)
                    }

                    if let errorMessage {
                        Text(errorMessage)
                            .font(.footnote)
                            .foregroundStyle(MuzakTheme.ember)
                    }
                }
                .padding(.horizontal, MuzakTheme.horizontalPadding)
                .padding(.top, 14)
            }
            .background(MuzakTheme.canvas.ignoresSafeArea())
            .navigationTitle("New Playlist")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Cancel") {
                        dismiss()
                    }
                    .foregroundStyle(MuzakTheme.inkMuted)
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        Task { await submit() }
                    } label: {
                        if isCreating {
                            ProgressView().tint(MuzakTheme.accent)
                        } else {
                            Text("Create")
                                .font(.body.weight(.semibold))
                        }
                    }
                    .foregroundStyle(MuzakTheme.accent)
                    .disabled(title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isCreating)
                }
            }
        }
    }

    private var fieldBackground: some View {
        RoundedRectangle(cornerRadius: 12, style: .continuous)
            .fill(MuzakTheme.surface)
            .overlay(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
            )
    }

    private func submit() async {
        isCreating = true
        errorMessage = nil
        do {
            let created = try await appState.createPlaylist(
                title: title,
                description: descriptionText.trimmingCharacters(in: .whitespacesAndNewlines),
                privacy: privacy,
                seedTrack: seedTrack
            )
            onCreated?(created)
            dismiss()
        } catch {
            errorMessage = error.localizedDescription
        }
        isCreating = false
    }
}

struct AddToPlaylistSheet: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss
    @ScaledMetric(relativeTo: .body) private var rowArtworkSize: CGFloat = 46

    let track: Track

    @State private var filterText = ""
    @State private var showCreateNew = false

    private var filteredPlaylists: [BrowseSummary] {
        let providerPlaylists = appState.playlists.filter { $0.provider == track.provider }
        let q = filterText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !q.isEmpty else { return providerPlaylists }
        return providerPlaylists.filter { $0.title.lowercased().contains(q) }
    }

    var body: some View {
        let artSize = min(rowArtworkSize, 60)
        return NavigationStack {
            VStack(spacing: 12) {
                HStack(spacing: 10) {
                    Image(systemName: "magnifyingglass")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(MuzakTheme.inkMuted)
                    TextField(
                        "",
                        text: $filterText,
                        prompt: Text("Filter playlists").foregroundStyle(MuzakTheme.inkMuted)
                    )
                    .font(.body)
                    .foregroundStyle(MuzakTheme.inkPrimary)
                }
                .padding(.horizontal, 12)
                .frame(minHeight: 40)
                .background(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .fill(MuzakTheme.surface)
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                        )
                )
                .padding(.horizontal, MuzakTheme.horizontalPadding)
                .padding(.top, 8)

                ScrollView(.vertical, showsIndicators: false) {
                    LazyVStack(spacing: 6) {
                        Button {
                            showCreateNew = true
                        } label: {
                            HStack(spacing: 12) {
                                Image(systemName: "plus")
                                    .font(.headline)
                                    .foregroundStyle(MuzakTheme.accent)
                                    .frame(width: artSize, height: artSize)
                                    .background(
                                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                                            .fill(MuzakTheme.surfaceElevated)
                                            .overlay(
                                                RoundedRectangle(cornerRadius: 10, style: .continuous)
                                                    .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                                            )
                                    )

                                Text("New Playlist…")
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)

                                Spacer()
                            }
                            .padding(.horizontal, MuzakTheme.horizontalPadding)
                            .padding(.vertical, 6)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(MuzakPressableStyle())

                        ForEach(filteredPlaylists) { playlist in
                            Button {
                                Task {
                                    await appState.addTrack(track, to: playlist)
                                    dismiss()
                                }
                            } label: {
                                HStack(spacing: 12) {
                                    ArtworkView(
                                        urlString: playlist.thumbnailUrl,
                                        titleSeed: playlist.title,
                                        size: artSize,
                                        cornerRadius: 10
                                    )
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(playlist.title)
                                            .font(.subheadline.weight(.semibold))
                                            .foregroundStyle(MuzakTheme.inkPrimary)
                                            .lineLimit(1)
                                        Text(playlist.subtitle)
                                            .font(.caption)
                                            .foregroundStyle(MuzakTheme.inkMuted)
                                            .lineLimit(1)
                                    }
                                    Spacer()
                                }
                                .padding(.horizontal, MuzakTheme.horizontalPadding)
                                .padding(.vertical, 6)
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(MuzakPressableStyle())
                        }
                    }
                    .padding(.bottom, 24)
                }
            }
            .background(MuzakTheme.canvas.ignoresSafeArea())
            .navigationTitle("Add to Playlist")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") {
                        dismiss()
                    }
                    .font(.body.weight(.semibold))
                    .foregroundStyle(MuzakTheme.accent)
                }
            }
            .sheet(isPresented: $showCreateNew) {
                CreatePlaylistSheet(seedTrack: track) { _ in
                    dismiss()
                }
                .environmentObject(appState)
            }
        }
    }
}
