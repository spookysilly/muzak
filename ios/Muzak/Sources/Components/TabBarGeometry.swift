import SwiftUI
import UIKit

/// The visible tab bar's horizontal edges, measured at runtime so floating chrome
/// (the mini player card) lines up with them exactly.
@MainActor
final class TabBarGeometry: ObservableObject {
    struct Insets: Equatable {
        var leading: CGFloat
        var trailing: CGFloat
    }

    /// Distance from the window's leading/trailing edges to the visible tab bar. nil until measured,
    /// or when the tab bar spans the full width (iOS 17–18).
    @Published private(set) var insets: Insets?

    fileprivate func update(_ newValue: Insets?) {
        if insets != newValue {
            insets = newValue
        }
    }
}

/// Zero-size view that finds the window's UITabBar and measures its visible platter.
struct TabBarProbe: UIViewRepresentable {
    let geometry: TabBarGeometry

    func makeUIView(context: Context) -> ProbeView {
        let view = ProbeView()
        view.geometry = geometry
        view.isUserInteractionEnabled = false
        view.isAccessibilityElement = false
        return view
    }

    func updateUIView(_ uiView: ProbeView, context: Context) {
        uiView.geometry = geometry
        uiView.scheduleMeasure()
    }

    final class ProbeView: UIView {
        weak var geometry: TabBarGeometry?
        private weak var observedTabBar: UITabBar?
        private var observations: [NSKeyValueObservation] = []
        private var isMeasureScheduled = false

        override func didMoveToWindow() {
            super.didMoveToWindow()
            scheduleMeasure()
        }

        override func layoutSubviews() {
            super.layoutSubviews()
            scheduleMeasure()
        }

        func scheduleMeasure() {
            guard !isMeasureScheduled else { return }
            isMeasureScheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.isMeasureScheduled = false
                self.measure()
            }
        }

        private func measure() {
            guard let window, let tabBar = Self.findTabBar(in: window.rootViewController) else { return }
            observe(tabBar)

            guard !tabBar.isHidden, let platter = Self.visiblePlatterFrame(of: tabBar) else {
                geometry?.update(nil)
                return
            }
            let frame = tabBar.convert(platter, to: window)
            let leading = frame.minX
            let trailing = window.bounds.width - frame.maxX
            guard leading > 0.5 || trailing > 0.5 else {
                // Full-width bar (iOS 17–18): let the caller use its own margin.
                geometry?.update(nil)
                return
            }
            geometry?.update(.init(leading: leading, trailing: trailing))
        }

        /// Re-measure whenever the bar or its platter moves or resizes.
        private func observe(_ tabBar: UITabBar) {
            guard observedTabBar !== tabBar else { return }
            observedTabBar = tabBar
            observations.removeAll()
            var views: [UIView] = [tabBar]
            views.append(contentsOf: tabBar.subviews)
            for view in views {
                observations.append(view.observe(\.bounds, options: [.new]) { [weak self] _, _ in
                    DispatchQueue.main.async { self?.scheduleMeasure() }
                })
                observations.append(view.observe(\.center, options: [.new]) { [weak self] _, _ in
                    DispatchQueue.main.async { self?.scheduleMeasure() }
                })
            }
        }

        private static func findTabBar(in controller: UIViewController?) -> UITabBar? {
            guard let controller else { return nil }
            if let tabs = controller as? UITabBarController {
                return tabs.tabBar
            }
            for child in controller.children {
                if let found = findTabBar(in: child) {
                    return found
                }
            }
            return nil
        }

        /// The floating glass platter on iOS 26+: the widest visible direct subview that is
        /// narrower than the bar and contains the tab buttons. Falls back to the buttons' union
        /// plus the platter's 4pt padding.
        private static func visiblePlatterFrame(of tabBar: UITabBar) -> CGRect? {
            let buttons = controls(in: tabBar)
            guard let first = buttons.first else { return nil }
            let buttonUnion = buttons.dropFirst().reduce(first) { $0.union($1) }

            let candidates = tabBar.subviews
                .filter { !$0.isHidden && $0.alpha > 0.01 }
                .map(\.frame)
                .filter { $0.width < tabBar.bounds.width - 1 && $0.insetBy(dx: -0.5, dy: -0.5).contains(buttonUnion) }
            if let platter = candidates.max(by: { $0.width < $1.width }) {
                return platter
            }
            if buttonUnion.width < tabBar.bounds.width - 16 {
                return buttonUnion.insetBy(dx: -4, dy: -4)
            }
            return tabBar.bounds
        }

        /// Frames (in tab bar coordinates) of the tab item controls.
        private static func controls(in tabBar: UITabBar) -> [CGRect] {
            var result: [CGRect] = []
            func walk(_ view: UIView) {
                for sub in view.subviews where !sub.isHidden {
                    if sub is UIControl {
                        result.append(sub.convert(sub.bounds, to: tabBar))
                    } else {
                        walk(sub)
                    }
                }
            }
            walk(tabBar)
            return result
        }
    }
}