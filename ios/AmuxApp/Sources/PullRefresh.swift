import UIKit

/// The pull-to-refresh and the outer bounce of the web view's scroll view
/// (WebView.Coordinator.applyPull says when each is wanted). Its own file,
/// with no app types, so the AmuxAppTests bundle compiles it directly: that
/// bundle has no host app to `@testable import`.
enum PullRefresh {
    /// Puts the pull and the bounce in the wanted state. True when anything
    /// changed, so the caller logs only real changes.
    @discardableResult
    static func set(_ sv: UIScrollView, refresh: UIRefreshControl?, wanted: Bool) -> Bool {
        guard (sv.refreshControl != nil) != wanted || sv.bounces != wanted else { return false }
        sv.refreshControl = wanted ? refresh : nil
        sv.bounces = wanted
        return true
    }
}
