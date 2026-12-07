import SwiftUI

@main
struct MuzakApp: App {
    @StateObject private var appState = AppState()
    @Environment(\.scenePhase) private var scenePhase

    init() {
        URLCache.shared = URLCache(
            memoryCapacity: 64 * 1024 * 1024,
            diskCapacity: 256 * 1024 * 1024,
            diskPath: "MuzakURLCache"
        )
    }

    var body: some Scene {
        WindowGroup {
            MuzakRootView(player: appState.player)
                .environmentObject(appState)
                .preferredColorScheme(.dark)
                .tint(MuzakTheme.accent)
                .task {
                    await appState.bootstrap()
                }
                .onOpenURL { url in
                    guard url.scheme?.lowercased() == "muzak",
                          url.host?.lowercased() == "spotify-callback" else { return }
                    Task {
                        await appState.completeSpotifyOAuth(callbackUrl: url)
                    }
                }
                .onChange(of: scenePhase) { _, newPhase in
                    if newPhase == .active {
                        appState.handleForegroundReturn()
                    }
                }
        }
    }
}
