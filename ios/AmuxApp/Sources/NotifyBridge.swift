// Messages notifications on iOS (app.js _cvMaybeNotify, owner 2026-10-27:
// notifications should work on iOS and Mac). The page asks for one when a
// post addressed to the owner arrives and the owner is not looking at that
// conversation; this posts it as a local notification, and a tap opens the
// conversation or thread it names.
//
// Limit: a local notification needs the app running (in the foreground, or
// kept alive by a recording or location in the background). A notification
// to an app that iOS has suspended needs APNs push from the server, which
// needs the owner's Apple push key.

import os
import UIKit
import UserNotifications
import WebKit

private let remindLog = Logger(subsystem: "io.amux.app", category: "remind")

final class NotifyBridge: NSObject, UNUserNotificationCenterDelegate {
    static let shared = NotifyBridge()
    weak var webView: WKWebView?
    private var asked = false

    func setUp(webView: WKWebView) {
        self.webView = webView
        UNUserNotificationCenter.current().delegate = self
    }

    func handle(_ body: [String: Any]) {
        guard PermissionKind.notifications.allowed() else { return }
        let center = UNUserNotificationCenter.current()
        let post = {
            let c = UNMutableNotificationContent()
            c.title = (body["title"] as? String) ?? "Amux"
            c.body = (body["body"] as? String) ?? ""
            c.sound = .default
            c.threadIdentifier = (body["tag"] as? String) ?? "messages"
            c.userInfo = ["hash": (body["url"] as? String) ?? "#view=messages"]
            center.add(UNNotificationRequest(identifier: UUID().uuidString, content: c, trigger: nil))
        }
        if asked {
            post()
            return
        }
        center.requestAuthorization(options: [.alert, .sound, .badge]) { granted, _ in
            self.asked = true
            if granted { post() }
        }
    }

    // A Messages reminder (app.js _cvIosRemind; Doron, 2026-12-22): scheduled
    // here as a local notification at its time, so it fires with the app
    // suspended, where no web push arrives. `id` is the post's
    // ("remind-post-<id>"): setting it again replaces it, `cancel` removes it.
    // A tap opens the post the same way as any Messages notification.
    func remind(_ body: [String: Any]) {
        let center = UNUserNotificationCenter.current()
        guard let id = body["id"] as? String, id.hasPrefix("remind-post-") else { return }
        if (body["op"] as? String) == "cancel" {
            center.removePendingNotificationRequests(withIdentifiers: [id])
            remindLog.info("ios_reminder verdict=cancelled id=\(id, privacy: .public)")
            return
        }
        guard PermissionKind.notifications.allowed() else {
            remindLog.info("ios_reminder verdict=switched_off id=\(id, privacy: .public)")
            return
        }
        guard let atMs = (body["at"] as? NSNumber)?.doubleValue else { return }
        let wait = atMs / 1000 - Date().timeIntervalSince1970
        guard wait > 0 else {
            remindLog.info("ios_reminder verdict=already_due id=\(id, privacy: .public)")
            return
        }
        let schedule = {
            let c = UNMutableNotificationContent()
            c.title = (body["title"] as? String) ?? "Reminder"
            c.body = (body["body"] as? String) ?? ""
            c.sound = .default
            c.threadIdentifier = "reminders"
            c.userInfo = ["hash": (body["url"] as? String) ?? "#view=messages"]
            let trigger = UNTimeIntervalNotificationTrigger(timeInterval: max(1, wait), repeats: false)
            center.add(UNNotificationRequest(identifier: id, content: c, trigger: trigger)) { err in
                remindLog.info("ios_reminder verdict=\(err == nil ? "scheduled" : "refused", privacy: .public) id=\(id, privacy: .public) in_s=\(Int(wait))")
            }
        }
        if asked {
            schedule()
            return
        }
        center.requestAuthorization(options: [.alert, .sound, .badge]) { granted, _ in
            self.asked = true
            if granted { schedule() } else { remindLog.info("ios_reminder verdict=not_allowed id=\(id, privacy: .public)") }
        }
    }

    // Shown even while the app is open, unless that conversation is on screen
    // (the page already decided that before asking).
    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification,
                                withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void) {
        completionHandler([.banner, .sound])
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler completionHandler: @escaping () -> Void) {
        if let hash = response.notification.request.content.userInfo["hash"] as? String, hash.hasPrefix("#"),
           hash.allSatisfy({ $0.isLetter || $0.isNumber || "#=&:-_.%|@".contains($0) }) {
            DispatchQueue.main.async { self.webView?.evaluateJavaScript("location.hash = '\(hash)'", completionHandler: nil) }
        }
        completionHandler()
    }
}
