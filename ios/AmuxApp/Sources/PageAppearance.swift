import SwiftUI
import UIKit
import os.log

private let logger = Logger(subsystem: "io.amux.app", category: "PageAppearance")

/// The app's color scheme follows the page on screen, so the status bar's
/// clock and battery are drawn in a color that shows against it.
///
/// The app was pinned to `.preferredColorScheme(.dark)`, which draws the
/// status bar in white. The dashboard is full-bleed under the status bar
/// (WebView.swift, `contentInsetAdjustmentBehavior = .never`), so on a light
/// theme the clock was white on white and the 44pt band above the worker
/// header read as empty space (owner screenshot, 2026-12-22).
///
/// The page already says its color: app.js `themeActivate` sets
/// `<meta name="theme-color">` from `--bg`, and WKWebView publishes it as
/// `themeColor`. WebView.swift observes that and calls `follow(_:)`.
final class PageAppearance: ObservableObject {
    static let shared = PageAppearance()

    /// Dark until a page says otherwise: the server picker and the error
    /// screen are drawn dark.
    @Published private(set) var scheme: ColorScheme = .dark

    /// Light text on a dark page, dark text on a light one. nil (no
    /// theme-color, or a page that is not the dashboard) keeps dark.
    static func scheme(for color: UIColor?) -> ColorScheme {
        guard let color else { return .dark }
        var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
        guard color.getRed(&r, green: &g, blue: &b, alpha: &a) else { return .dark }
        // Relative luminance (sRGB, linearized), the same measure WCAG uses.
        func lin(_ c: CGFloat) -> CGFloat {
            c <= 0.03928 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4)
        }
        let luminance = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
        // 0.179 is where black and white text have equal contrast.
        return luminance > 0.179 ? .light : .dark
    }

    func follow(_ color: UIColor?) {
        let next = Self.scheme(for: color)
        guard next != scheme else { return }
        logger.info("verdict=status_bar_follows_page scheme=\(next == .light ? "light" : "dark", privacy: .public) had_color=\(color != nil, privacy: .public)")
        scheme = next
    }
}
