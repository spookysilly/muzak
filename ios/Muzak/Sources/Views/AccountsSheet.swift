import AuthenticationServices
import SwiftUI
import UIKit
import WebKit

struct AccountsSheet: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss

    @State private var showYtmWebSignIn = false
    @State private var showPasteCookie = false
    @State private var pastedCookie = ""
    @State private var isSavingCookie = false
    @State private var isStartingSpotify = false
    @State private var statusError: String?
    @State private var authSession: ASWebAuthenticationSession?
    @State private var presentationAnchor = WebAuthPresentationContext()

    var body: some View {
        NavigationStack {
            ScrollView(.vertical, showsIndicators: false) {
                VStack(spacing: 16) {
                    if let statusError {
                        Text(statusError)
                            .font(.footnote.weight(.medium))
                            .foregroundStyle(MuzakTheme.ember)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(12)
                            .background(
                                RoundedRectangle(cornerRadius: 12, style: .continuous)
                                    .fill(MuzakTheme.emberSurface)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                                            .strokeBorder(MuzakTheme.emberBorder, lineWidth: 1)
                                    )
                            )
                    }

                    ytmCard
                    spotifyCard
                    if appState.authStatus.ytm.authenticated && appState.authStatus.spotify.authenticated {
                        activeProviderCard
                    }
                    audioQualityCard
                    voiceInterruptionsCard
                }
                .padding(.horizontal, MuzakTheme.horizontalPadding)
                .padding(.top, 12)
                .padding(.bottom, 32)
            }
            .background(MuzakTheme.canvas.ignoresSafeArea())
            .navigationTitle("Accounts")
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
            .sheet(isPresented: $showYtmWebSignIn) {
                YtmWebSignInSheet { cookieHeader in
                    showYtmWebSignIn = false
                    Task {
                        await saveYtmCookie(cookieHeader)
                    }
                }
            }
            .onDisappear {
                authSession?.cancel()
                authSession = nil
                isStartingSpotify = false
            }
        }
    }

    private var ytmCard: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("YouTube Music")
                        .font(.headline)
                        .foregroundStyle(MuzakTheme.inkPrimary)

                    HStack(spacing: 6) {
                        Circle()
                            .fill(appState.authStatus.ytm.authenticated ? MuzakTheme.connectedGreen : MuzakTheme.inkSubtle)
                            .frame(width: 7, height: 7)
                        Text(
                            appState.authStatus.ytm.authenticated
                                ? (appState.authStatus.ytm.accountLabel ?? "Connected")
                                : "Not connected"
                        )
                        .font(.footnote)
                        .foregroundStyle(MuzakTheme.inkMuted)
                    }
                }

                Spacer()

                if appState.authStatus.ytm.authenticated {
                    Button("Sign Out") {
                        Task { await appState.signOutYtm() }
                    }
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .padding(.horizontal, 14)
                    .frame(minHeight: 34)
                    .background(
                        Capsule()
                            .fill(MuzakTheme.surfaceElevated)
                            .overlay(Capsule().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
                    .buttonStyle(MuzakPressableStyle())
                } else {
                    Button("Sign In") {
                        statusError = nil
                        showYtmWebSignIn = true
                    }
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(MuzakTheme.canvas)
                    .padding(.horizontal, 16)
                    .frame(minHeight: 34)
                    .background(Capsule().fill(MuzakTheme.inkPrimary))
                    .buttonStyle(MuzakPressableStyle())
                }
            }

            Divider().overlay(MuzakTheme.divider)

            DisclosureGroup("Paste Cookie", isExpanded: $showPasteCookie) {
                VStack(spacing: 10) {
                    TextEditor(text: $pastedCookie)
                        .font(.caption.monospaced())
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .scrollContentBackground(.hidden)
                        .frame(height: 84)
                        .padding(8)
                        .background(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(MuzakTheme.canvas)
                                .overlay(
                                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                                )
                        )

                    Button {
                        Task { await saveYtmCookie(pastedCookie) }
                    } label: {
                        HStack {
                            if isSavingCookie {
                                ProgressView().tint(MuzakTheme.canvas).scaleEffect(0.8)
                            }
                            Text("Save Cookie")
                                .font(.subheadline.weight(.semibold))
                        }
                        .foregroundStyle(MuzakTheme.canvas)
                        .frame(maxWidth: .infinity)
                        .frame(minHeight: 38)
                        .background(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(MuzakTheme.inkPrimary)
                        )
                    }
                    .buttonStyle(MuzakPressableStyle())
                    .disabled(pastedCookie.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isSavingCookie)
                }
                .padding(.top, 8)
            }
            .font(.footnote.weight(.medium))
            .foregroundStyle(MuzakTheme.inkMuted)
            .tint(MuzakTheme.inkMuted)
        }
        .padding(16)
        .background(cardBackground)
    }

    private var spotifyCard: some View {
        HStack {
            VStack(alignment: .leading, spacing: 3) {
                Text("Spotify")
                    .font(.headline)
                    .foregroundStyle(MuzakTheme.inkPrimary)

                HStack(spacing: 6) {
                    Circle()
                        .fill(appState.authStatus.spotify.authenticated ? MuzakTheme.connectedGreen : MuzakTheme.inkSubtle)
                        .frame(width: 7, height: 7)
                    Text(
                        appState.authStatus.spotify.authenticated
                            ? (appState.authStatus.spotify.accountLabel ?? "Connected")
                            : "Not connected"
                    )
                    .font(.footnote)
                    .foregroundStyle(MuzakTheme.inkMuted)
                }
            }

            Spacer()

            if appState.authStatus.spotify.authenticated {
                Button("Sign Out") {
                    Task { await appState.signOutSpotify() }
                }
                .font(.footnote.weight(.semibold))
                .foregroundStyle(MuzakTheme.inkMuted)
                .padding(.horizontal, 14)
                .frame(minHeight: 34)
                .background(
                    Capsule()
                        .fill(MuzakTheme.surfaceElevated)
                        .overlay(Capsule().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                )
                .buttonStyle(MuzakPressableStyle())
            } else {
                Button {
                    Task { await startSpotifyOAuth() }
                } label: {
                    HStack(spacing: 6) {
                        if isStartingSpotify {
                            ProgressView().tint(MuzakTheme.canvas).scaleEffect(0.75)
                        }
                        Text("Connect Spotify")
                            .font(.footnote.weight(.semibold))
                    }
                    .foregroundStyle(MuzakTheme.canvas)
                    .padding(.horizontal, 16)
                    .frame(minHeight: 34)
                    .background(Capsule().fill(MuzakTheme.inkPrimary))
                }
                .buttonStyle(MuzakPressableStyle())
                .disabled(isStartingSpotify)
            }
        }
        .padding(16)
        .background(cardBackground)
    }

    private var activeProviderCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Active Provider")
                .font(.headline)
                .foregroundStyle(MuzakTheme.inkPrimary)

            Picker("Active Provider", selection: Binding(
                get: { appState.activeProvider },
                set: { next in
                    Task { await appState.switchProvider(next) }
                }
            )) {
                ForEach(MusicProvider.allCases) { provider in
                    Text(provider.label).tag(provider)
                }
            }
            .pickerStyle(.segmented)
        }
        .padding(16)
        .background(cardBackground)
    }

    private var audioQualityCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Audio Quality")
                    .font(.headline)
                    .foregroundStyle(MuzakTheme.inkPrimary)
                Spacer()
                Text(appState.audioQuality.detailLabel)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkMuted)
            }

            Picker("Audio Quality", selection: Binding(
                get: { appState.audioQuality },
                set: { appState.updateAudioQuality($0) }
            )) {
                ForEach(AudioQuality.allCases) { quality in
                    Text(quality.label).tag(quality)
                }
            }
            .pickerStyle(.segmented)
        }
        .padding(16)
        .background(cardBackground)
    }

    private var voiceInterruptionsCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Voice & Interruptions")
                .font(.headline)
                .foregroundStyle(MuzakTheme.inkPrimary)

            HStack {
                Text("After Voice")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                Spacer(minLength: 12)
                Picker("After Voice", selection: Binding(
                    get: { appState.voiceInterruptionSettings.resumeMode },
                    set: { newValue in
                        var updated = appState.voiceInterruptionSettings
                        updated.resumeMode = newValue
                        appState.setVoiceInterruptionSettings(updated)
                    }
                )) {
                    ForEach(InterruptionResumeMode.allCases) { mode in
                        Text(mode.label).tag(mode)
                    }
                }
                .pickerStyle(.menu)
                .labelsHidden()
                .tint(MuzakTheme.accent)
            }

            Divider().overlay(MuzakTheme.divider)

            HStack {
                Text("When Ducked")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                Spacer(minLength: 12)
                Picker("When Ducked", selection: Binding(
                    get: { appState.voiceInterruptionSettings.duckBehavior },
                    set: { newValue in
                        var updated = appState.voiceInterruptionSettings
                        updated.duckBehavior = newValue
                        appState.setVoiceInterruptionSettings(updated)
                    }
                )) {
                    ForEach(SecondaryAudioDuckBehavior.allCases) { behavior in
                        Text(behavior.label).tag(behavior)
                    }
                }
                .pickerStyle(.menu)
                .labelsHidden()
                .tint(MuzakTheme.accent)
            }

            Divider().overlay(MuzakTheme.divider)

            Toggle(isOn: Binding(
                get: { appState.voiceInterruptionSettings.isSmoothFadeInEnabled },
                set: { newValue in
                    var updated = appState.voiceInterruptionSettings
                    updated.isSmoothFadeInEnabled = newValue
                    appState.setVoiceInterruptionSettings(updated)
                }
            )) {
                Text("Smooth Fade-In")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkPrimary)
            }
            .tint(MuzakTheme.accent)

            Divider().overlay(MuzakTheme.divider)

            Toggle(isOn: Binding(
                get: { appState.voiceInterruptionSettings.shouldIgnoreSystemAlerts },
                set: { newValue in
                    var updated = appState.voiceInterruptionSettings
                    updated.shouldIgnoreSystemAlerts = newValue
                    appState.setVoiceInterruptionSettings(updated)
                }
            )) {
                Text("Ignore System Alerts")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkPrimary)
            }
            .tint(MuzakTheme.accent)

            Divider().overlay(MuzakTheme.divider)

            VStack(alignment: .leading, spacing: 4) {
                Toggle(isOn: Binding(
                    get: { appState.voiceInterruptionSettings.shouldMixWithOthers },
                    set: { newValue in
                        var updated = appState.voiceInterruptionSettings
                        updated.shouldMixWithOthers = newValue
                        appState.setVoiceInterruptionSettings(updated)
                    }
                )) {
                    Text("Mix With Other Apps")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                }
                .tint(MuzakTheme.accent)

                Text("Disables Lock Screen and AirPods media controls.")
                    .font(.caption)
                    .foregroundStyle(MuzakTheme.inkMuted)
            }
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

    private func saveYtmCookie(_ rawCookie: String) async {
        let trimmed = rawCookie.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        isSavingCookie = true
        statusError = nil
        do {
            try await appState.setYtmCookies(cookie: trimmed, accountLabel: nil, authUser: nil)
            pastedCookie = ""
            showPasteCookie = false
        } catch {
            statusError = error.localizedDescription
        }
        isSavingCookie = false
    }

    private func startSpotifyOAuth() async {
        statusError = nil
        if appState.isDemoMode {
            await appState.completeSpotifyOAuth(callbackUrl: URL(string: "muzak://spotify-callback?code=demo")!)
            return
        }
        isStartingSpotify = true
        do {
            let start = try await MuzakCoreBridge.shared.spotifyStartOAuth(redirectUri: nil)
            guard let authUrl = URL(string: start.authUrl) else {
                statusError = "Invalid Spotify authorization URL"
                isStartingSpotify = false
                return
            }

            let session = ASWebAuthenticationSession(
                url: authUrl,
                callbackURLScheme: start.callbackScheme
            ) { callbackUrl, error in
                Task { @MainActor in
                    isStartingSpotify = false
                    authSession = nil
                    if let callbackUrl {
                        await appState.completeSpotifyOAuth(callbackUrl: callbackUrl)
                    } else if let error, (error as NSError).code != ASWebAuthenticationSessionError.canceledLogin.rawValue {
                        statusError = error.localizedDescription
                    }
                }
            }
            session.presentationContextProvider = presentationAnchor
            session.prefersEphemeralWebBrowserSession = false
            authSession = session
            if !session.start() {
                isStartingSpotify = false
                authSession = nil
                statusError = "Unable to start Spotify sign-in session"
            }
        } catch {
            statusError = error.localizedDescription
            isStartingSpotify = false
        }
    }
}

private final class WebAuthPresentationContext: NSObject, ASWebAuthenticationPresentationContextProviding {
    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let activeScenes = scenes.filter { $0.activationState == .foregroundActive }
        if let keyWindow = activeScenes.flatMap(\.windows).first(where: \.isKeyWindow) {
            return keyWindow
        }
        if let firstActiveWindow = activeScenes.flatMap(\.windows).first {
            return firstActiveWindow
        }
        if let keyWindow = scenes.flatMap(\.windows).first(where: \.isKeyWindow) {
            return keyWindow
        }
        if let firstWindow = scenes.flatMap(\.windows).first {
            return firstWindow
        }
        return ASPresentationAnchor()
    }
}

private struct YtmWebSignInSheet: View {
    @Environment(\.dismiss) private var dismiss
    let onCookiesCaptured: (String) -> Void

    var body: some View {
        NavigationStack {
            YtmSignInWebView(onCookiesCaptured: onCookiesCaptured)
                .ignoresSafeArea(edges: .bottom)
                .navigationTitle("YouTube Music")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .topBarLeading) {
                        Button("Cancel") {
                            dismiss()
                        }
                        .foregroundStyle(MuzakTheme.inkPrimary)
                    }
                }
        }
    }
}

private struct YtmSignInWebView: UIViewRepresentable {
    let onCookiesCaptured: (String) -> Void

    private static let signInURL = URL(
        string: "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fmusic.youtube.com%2F"
    )
    private static let desktopSafariUserAgent =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15"

    func makeCoordinator() -> Coordinator {
        Coordinator(onCookiesCaptured: onCookiesCaptured)
    }

    func makeUIView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.defaultWebpagePreferences.preferredContentMode = .desktop
        let webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = context.coordinator
        webView.uiDelegate = context.coordinator
        webView.customUserAgent = Self.desktopSafariUserAgent
        webView.backgroundColor = UIColor(MuzakTheme.canvas)
        if let url = Self.signInURL {
            webView.load(URLRequest(url: url))
        }
        context.coordinator.startPolling(webView: webView)
        return webView
    }

    func updateUIView(_ uiView: WKWebView, context: Context) {}

    static func dismantleUIView(_ uiView: WKWebView, coordinator: Coordinator) {
        coordinator.stopPolling()
        uiView.navigationDelegate = nil
        uiView.uiDelegate = nil
    }

    final class Coordinator: NSObject, WKNavigationDelegate, WKUIDelegate {
        private static let allowedWebSchemes: Set<String> = ["http", "https", "about", "blob", "data"]
        private static let authCookieNames: Set<String> = ["SAPISID", "__Secure-3PAPISID", "__Secure-1PAPISID"]

        private let onCookiesCaptured: (String) -> Void
        private var didCapture = false
        private var timer: Timer?

        init(onCookiesCaptured: @escaping (String) -> Void) {
            self.onCookiesCaptured = onCookiesCaptured
        }

        deinit {
            stopPolling()
        }

        func startPolling(webView: WKWebView) {
            timer?.invalidate()
            timer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self, weak webView] _ in
                guard let self, let webView, !self.didCapture else { return }
                self.inspectCookies(in: webView)
            }
        }

        func stopPolling() {
            timer?.invalidate()
            timer = nil
        }

        func webView(
            _ webView: WKWebView,
            createWebViewWith configuration: WKWebViewConfiguration,
            for navigationAction: WKNavigationAction,
            windowFeatures: WKWindowFeatures
        ) -> WKWebView? {
            if navigationAction.targetFrame == nil,
               let scheme = navigationAction.request.url?.scheme?.lowercased(),
               scheme == "http" || scheme == "https" {
                webView.load(navigationAction.request)
            }
            return nil
        }

        func webView(
            _ webView: WKWebView,
            decidePolicyFor navigationAction: WKNavigationAction,
            decisionHandler: @escaping (WKNavigationActionPolicy) -> Void
        ) {
            guard let scheme = navigationAction.request.url?.scheme?.lowercased(),
                  Self.allowedWebSchemes.contains(scheme) else {
                decisionHandler(.cancel)
                return
            }

            decisionHandler(.allow)
        }

        func webView(_ webView: WKWebView, didReceiveServerRedirectForProvisionalNavigation navigation: WKNavigation!) {
            inspectCookies(in: webView)
        }

        func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
            inspectCookies(in: webView)
        }

        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            inspectCookies(in: webView)
        }

        private static func normalizedDomain(_ rawDomain: String) -> String {
            rawDomain.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "."))
        }

        private static func isYouTubeCaptureHost(_ rawHost: String) -> Bool {
            let host = normalizedDomain(rawHost)
            guard host == "youtube.com" || host.hasSuffix(".youtube.com") else {
                return false
            }
            return host != "accounts.youtube.com"
        }

        private static func isYouTubeMusicCookieDomain(_ rawDomain: String) -> Bool {
            let domain = normalizedDomain(rawDomain)
            return domain == "youtube.com" || domain == "music.youtube.com"
        }

        private static func domainPriority(_ rawDomain: String) -> Int {
            let domain = normalizedDomain(rawDomain)
            if domain == "music.youtube.com" {
                return 2
            }
            if domain == "youtube.com" {
                return 1
            }
            return 0
        }

        private func inspectCookies(in webView: WKWebView) {
            guard !didCapture,
                  let host = webView.url?.host,
                  Self.isYouTubeCaptureHost(host) else { return }

            webView.configuration.websiteDataStore.httpCookieStore.getAllCookies { [weak self] cookies in
                guard let self, !self.didCapture else { return }
                let now = Date()
                let ytCookies = cookies.filter { cookie in
                    let isUnexpired = cookie.expiresDate.map { $0 > now } ?? true
                    return isUnexpired && Self.isYouTubeMusicCookieDomain(cookie.domain)
                }

                let hasAuthCookie = ytCookies.contains {
                    Self.authCookieNames.contains($0.name) && !$0.value.isEmpty
                }
                guard hasAuthCookie else { return }

                var byName: [String: HTTPCookie] = [:]
                for cookie in ytCookies {
                    if let existing = byName[cookie.name] {
                        if Self.domainPriority(cookie.domain) > Self.domainPriority(existing.domain) {
                            byName[cookie.name] = cookie
                        }
                    } else {
                        byName[cookie.name] = cookie
                    }
                }

                let header = byName
                    .sorted { $0.key < $1.key }
                    .map { "\($0.key)=\($0.value.value)" }
                    .joined(separator: "; ")

                guard !header.isEmpty else { return }
                self.didCapture = true
                self.stopPolling()
                DispatchQueue.main.async {
                    self.onCookiesCaptured(header)
                }
            }
        }
    }
}
