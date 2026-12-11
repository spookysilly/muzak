import SwiftUI

struct MuzakRootView: View {
    @EnvironmentObject private var appState: AppState
    let player: AudioPlayerController
    @StateObject private var tabBarGeometry = TabBarGeometry()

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
            .background(TabBarProbe(geometry: tabBarGeometry).frame(width: 0, height: 0).accessibilityHidden(true))
            .overlay(alignment: .top) {
                if let toast = appState.toastMessage {
                    Text(toast)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 10)
                        .background(
                            Capsule(style: .continuous)
                                .fill(MuzakTheme.raised)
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
    private var modernTabView: some View {
        TabView(selection: tabSelection) {
            Tab(AppTab.home.label, systemImage: AppTab.home.iconName, value: AppTab.home) {
                homeNavigationStack
                    .modifier(MiniPlayerInset(tabBarGeometry: tabBarGeometry, player: player, fallbackInset: MuzakTheme.floatingChromeHorizontalInset))
            }
            Tab(AppTab.search.label, systemImage: AppTab.search.iconName, value: AppTab.search) {
                searchNavigationStack
                    .modifier(MiniPlayerInset(tabBarGeometry: tabBarGeometry, player: player, fallbackInset: MuzakTheme.floatingChromeHorizontalInset))
            }
            Tab(AppTab.library.label, systemImage: AppTab.library.iconName, value: AppTab.library) {
                libraryNavigationStack
                    .modifier(MiniPlayerInset(tabBarGeometry: tabBarGeometry, player: player, fallbackInset: MuzakTheme.floatingChromeHorizontalInset))
            }
        }
        // The tab bar always stays expanded so the mini player card keeps its place above it.
        .tabBarMinimizeBehavior(.never)
    }

    private var legacyTabView: some View {
        TabView(selection: tabSelection) {
            homeNavigationStack
                .modifier(MiniPlayerInset(tabBarGeometry: tabBarGeometry, player: player, fallbackInset: 8))
                .tabItem {
                    Label(AppTab.home.label, systemImage: AppTab.home.iconName)
                }
                .tag(AppTab.home)

            searchNavigationStack
                .modifier(MiniPlayerInset(tabBarGeometry: tabBarGeometry, player: player, fallbackInset: 8))
                .tabItem {
                    Label(AppTab.search.label, systemImage: AppTab.search.iconName)
                }
                .tag(AppTab.search)

            libraryNavigationStack
                .modifier(MiniPlayerInset(tabBarGeometry: tabBarGeometry, player: player, fallbackInset: 8))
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
                .navigationDestination(for: LikedSongsRoute.self) { _ in
                    LikedSongsView()
                }
        }
    }
}
