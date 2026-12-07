import SwiftUI

struct MuzakRootView: View {
    @EnvironmentObject private var appState: AppState
    let player: AudioPlayerController

    var body: some View {
        ZStack(alignment: .bottom) {
            MuzakTheme.canvas.ignoresSafeArea()

            ZStack {
                NavigationStack(path: $appState.homePath) {
                    HomeView()
                        .navigationDestination(for: CollectionRoute.self) { route in
                            CollectionView(route: route, backLabel: "Home", tab: .home)
                        }
                }
                .opacity(appState.selectedTab == .home ? 1 : 0)
                .allowsHitTesting(appState.selectedTab == .home)
                .accessibilityHidden(appState.selectedTab != .home)
                .zIndex(appState.selectedTab == .home ? 1 : 0)

                NavigationStack(path: $appState.searchPath) {
                    SearchView()
                        .navigationDestination(for: CollectionRoute.self) { route in
                            CollectionView(route: route, backLabel: "Search", tab: .search)
                        }
                }
                .opacity(appState.selectedTab == .search ? 1 : 0)
                .allowsHitTesting(appState.selectedTab == .search)
                .accessibilityHidden(appState.selectedTab != .search)
                .zIndex(appState.selectedTab == .search ? 1 : 0)

                NavigationStack(path: $appState.libraryPath) {
                    LibraryView()
                        .navigationDestination(for: CollectionRoute.self) { route in
                            CollectionView(route: route, backLabel: "Library", tab: .library)
                        }
                }
                .opacity(appState.selectedTab == .library ? 1 : 0)
                .allowsHitTesting(appState.selectedTab == .library)
                .accessibilityHidden(appState.selectedTab != .library)
                .zIndex(appState.selectedTab == .library ? 1 : 0)
            }

            bottomChrome

            if let toast = appState.toastMessage {
                VStack {
                    Text(toast)
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 10)
                        .background(
                            Capsule(style: .continuous)
                                .fill(MuzakTheme.surfaceElevated)
                                .overlay(Capsule().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                        )
                        .shadow(color: Color.black.opacity(0.4), radius: 14, y: 6)
                        .padding(.top, 12)
                    Spacer()
                }
                .transition(.move(edge: .top).combined(with: .opacity))
                .allowsHitTesting(false)
            }
        }
        .fullScreenCover(isPresented: $appState.showNowPlaying) {
            NowPlayingSheet(player: player)
                .environmentObject(appState)
        }
        .sheet(isPresented: $appState.showAccounts) {
            AccountsSheet()
                .environmentObject(appState)
                .presentationDetents([.large])
                .presentationDragIndicator(.visible)
        }
        .sheet(item: $appState.addToPlaylistTrack) { track in
            AddToPlaylistSheet(track: track)
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
        .sheet(isPresented: $appState.showCreatePlaylist) {
            CreatePlaylistSheet(seedTrack: appState.createPlaylistSeedTrack)
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
        .sheet(isPresented: $appState.showEq) {
            EqSheet()
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
        .sheet(isPresented: $appState.showQueue) {
            QueueSheet()
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
    }

    private var bottomChrome: some View {
        VStack(spacing: 10) {
            if let track = appState.currentTrack {
                MiniPlayerBar(player: player, track: track)
                    .padding(.horizontal, 14)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }

            FloatingTabBar(selectedTab: $appState.selectedTab) { reselected in
                appState.popTabToRoot(reselected)
            }
            .padding(.horizontal, 14)
            .padding(.bottom, 6)
        }
        .background(alignment: .bottom) {
            LinearGradient(
                colors: [
                    MuzakTheme.canvas.opacity(0),
                    MuzakTheme.canvas.opacity(0.88),
                    MuzakTheme.canvas,
                ],
                startPoint: .top,
                endPoint: .bottom
            )
            .frame(height: 170)
            .ignoresSafeArea(edges: .bottom)
            .allowsHitTesting(false)
        }
    }
}
