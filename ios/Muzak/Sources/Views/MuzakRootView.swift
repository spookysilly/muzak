import SwiftUI

struct MuzakRootView: View {
    @EnvironmentObject private var appState: AppState
    let player: AudioPlayerController

    private var tabSelection: Binding<AppTab> {
        Binding(
            get: { appState.selectedTab },
            set: { newValue in
                if newValue == appState.selectedTab {
                    appState.popTabToRoot(newValue)
                } else {
                    appState.selectedTab = newValue
                }
            }
        )
    }

    var body: some View {
        tabContent
            .background(MuzakTheme.canvas.ignoresSafeArea())
            .overlay(alignment: .top) {
                if let toast = appState.toastMessage {
                    Text(toast)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 10)
                        .background(
                            Capsule(style: .continuous)
                                .fill(MuzakTheme.surfaceElevated)
                                .overlay(
                                    Capsule(style: .continuous)
                                        .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                                )
                        )
                        .shadow(color: Color.black.opacity(0.18), radius: 12, y: 4)
                        .padding(.top, 12)
                        .transition(.move(edge: .top).combined(with: .opacity))
                        .allowsHitTesting(false)
                }
            }
            .sheet(isPresented: $appState.showNowPlaying) {
                NowPlayingSheet(player: player)
                    .environmentObject(appState)
                    .presentationDragIndicator(.visible)
                    .presentationCornerRadius(32)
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

    @ViewBuilder
    private var tabContent: some View {
        if #available(iOS 26.0, *) {
            modernTabView
        } else {
            legacyTabView
        }
    }

    @available(iOS 26.0, *)
    @ViewBuilder
    private var modernTabView: some View {
        let baseTabView = TabView(selection: tabSelection) {
            Tab(AppTab.home.label, systemImage: AppTab.home.iconName, value: AppTab.home) {
                homeNavigationStack
            }
            Tab(AppTab.search.label, systemImage: AppTab.search.iconName, value: AppTab.search) {
                searchNavigationStack
            }
            Tab(AppTab.library.label, systemImage: AppTab.library.iconName, value: AppTab.library) {
                libraryNavigationStack
            }
        }
        .tabBarMinimizeBehavior(.onScrollDown)

        if #available(iOS 26.1, *) {
            baseTabView
                .tabViewBottomAccessory(isEnabled: appState.currentTrack != nil) {
                    if let track = appState.currentTrack {
                        MiniPlayerBar(player: player, track: track, isAccessory: true)
                    }
                }
        } else if let track = appState.currentTrack {
            baseTabView
                .tabViewBottomAccessory {
                    MiniPlayerBar(player: player, track: track, isAccessory: true)
                }
        } else {
            baseTabView
        }
    }

    private var legacyTabView: some View {
        TabView(selection: tabSelection) {
            homeNavigationStack
                .modifier(LegacyMiniPlayerInset(player: player))
                .tabItem {
                    Label(AppTab.home.label, systemImage: AppTab.home.iconName)
                }
                .tag(AppTab.home)

            searchNavigationStack
                .modifier(LegacyMiniPlayerInset(player: player))
                .tabItem {
                    Label(AppTab.search.label, systemImage: AppTab.search.iconName)
                }
                .tag(AppTab.search)

            libraryNavigationStack
                .modifier(LegacyMiniPlayerInset(player: player))
                .tabItem {
                    Label(AppTab.library.label, systemImage: AppTab.library.iconName)
                }
                .tag(AppTab.library)
        }
    }

    private var homeNavigationStack: some View {
        NavigationStack(path: $appState.homePath) {
            HomeView()
                .navigationDestination(for: CollectionRoute.self) { route in
                    CollectionView(route: route, backLabel: "Home", tab: .home)
                }
        }
    }

    private var searchNavigationStack: some View {
        NavigationStack(path: $appState.searchPath) {
            SearchView()
                .navigationDestination(for: CollectionRoute.self) { route in
                    CollectionView(route: route, backLabel: "Search", tab: .search)
                }
        }
    }

    private var libraryNavigationStack: some View {
        NavigationStack(path: $appState.libraryPath) {
            LibraryView()
                .navigationDestination(for: CollectionRoute.self) { route in
                    CollectionView(route: route, backLabel: "Library", tab: .library)
                }
        }
    }
}

private struct LegacyMiniPlayerInset: ViewModifier {
    @EnvironmentObject private var appState: AppState
    let player: AudioPlayerController

    func body(content: Content) -> some View {
        content
            .safeAreaInset(edge: .bottom) {
                if let track = appState.currentTrack {
                    MiniPlayerBar(player: player, track: track)
                        .padding(.horizontal, 12)
                        .padding(.bottom, 6)
                }
            }
    }
}