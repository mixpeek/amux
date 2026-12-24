import Foundation
import WebKit
import os

/// Downloads from the dashboard land in the app's Documents folder, which the
/// Files app shows as On My iPhone > amux (UIFileSharingEnabled and
/// LSSupportsOpeningDocumentsInPlace in project.yml).
///
/// Why (owner, 2026-12-05: "iOS downloads should work in iPhone I should be
/// able to download and its on the iPhone documents local"): a WKWebView drops
/// every download unless the app takes it. A tap on Download in the file
/// viewer, a log export or a theme export did nothing in the app while working
/// in Safari, because the web view had no WKDownloadDelegate.
///
/// Log signal: `ios_download verdict=saved|failed|refused` in the app log, and
/// the page gets a toast saying where the file went or why it did not save.
enum DownloadPlacement {
    /// A file name that is safe to write: no path parts, no leading dot, not empty.
    static func clean(_ suggested: String) -> String {
        let base = (suggested as NSString).lastPathComponent
            .replacingOccurrences(of: "/", with: "-")
            .replacingOccurrences(of: ":", with: "-")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmed = base.drop(while: { $0 == "." })
        return trimmed.isEmpty ? "download" : String(trimmed)
    }

    /// Where `suggested` goes in `dir`: its own name, or "name 2.ext",
    /// "name 3.ext" ... when a file of that name is already there, so a second
    /// download never overwrites the first.
    static func destination(in dir: URL, suggested: String, exists: (URL) -> Bool = {
        FileManager.default.fileExists(atPath: $0.path)
    }) -> URL {
        let name = clean(suggested)
        let first = dir.appendingPathComponent(name)
        if !exists(first) { return first }
        let ext = (name as NSString).pathExtension
        let stem = (name as NSString).deletingPathExtension
        var n = 2
        while true {
            let candidate = dir.appendingPathComponent(ext.isEmpty ? "\(stem) \(n)" : "\(stem) \(n).\(ext)")
            if !exists(candidate) { return candidate }
            n += 1
        }
    }

    /// Whether a response should be saved rather than shown: the server marks
    /// it an attachment, the web view cannot display its type, or it is a
    /// video or audio file opened as the whole page. The dashboard plays media
    /// in its own <video> and <audio> elements, so a page-level load of one is
    /// someone opening or downloading the file. WebKit handed that load to its
    /// media plug-in, left the dashboard behind, and reported it as a failure
    /// (WebKitErrorDomain 204 "Plug-in handled load"), which the app showed as
    /// "Can't reach server" (owner, 2026-12-24, downloading a video to send it
    /// on WhatsApp).
    static func isAttachment(contentDisposition: String?, canShow: Bool,
                             mimeType: String? = nil, mainFrame: Bool = false) -> Bool {
        if let cd = contentDisposition?.lowercased(), cd.hasPrefix("attachment") { return true }
        if mainFrame, let m = mimeType?.lowercased(), m.hasPrefix("video/") || m.hasPrefix("audio/") { return true }
        return !canShow
    }

    /// WebKit's "Plug-in handled load": a load WebKit gave to a plug-in (its
    /// media player). Not a failure, and never a reason for "Can't reach server".
    static func isPluginHandledLoad(_ error: NSError) -> Bool {
        error.domain == "WebKitErrorDomain" && error.code == 204
    }

    /// The page's toast text: a JS string literal, escaped.
    static func toastJS(_ text: String) -> String {
        let data = (try? JSONSerialization.data(withJSONObject: [text])) ?? Data("[\"\"]".utf8)
        let arr = String(data: data, encoding: .utf8) ?? "[\"\"]"
        return "(function(m){ if (typeof showToast === 'function') showToast(m); })(\(arr)[0]);"
    }
}

/// Takes each WKDownload the dashboard starts and saves it to Documents.
final class DownloadSaver: NSObject, WKDownloadDelegate {
    static let shared = DownloadSaver()
    private let logger = Logger(subsystem: "io.amux.app", category: "download")
    private var destinations: [ObjectIdentifier: URL] = [:]
    weak var webView: WKWebView?

    func take(_ download: WKDownload, from webView: WKWebView?) {
        self.webView = webView ?? self.webView
        download.delegate = self
    }

    private var documents: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse,
                  suggestedFilename: String, completionHandler: @escaping (URL?) -> Void) {
        let dest = DownloadPlacement.destination(in: documents, suggested: suggestedFilename)
        destinations[ObjectIdentifier(download)] = dest
        logger.info("ios_download verdict=started name=\(dest.lastPathComponent, privacy: .public)")
        completionHandler(dest)
    }

    // The same trust rule as the web view: a self-hosted server may be self-signed.
    func download(_ download: WKDownload, didReceive challenge: URLAuthenticationChallenge,
                  completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        if challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
           !challenge.protectionSpace.host.hasSuffix("amux.io"),
           let trust = challenge.protectionSpace.serverTrust {
            completionHandler(.useCredential, URLCredential(trust: trust))
        } else {
            completionHandler(.performDefaultHandling, nil)
        }
    }

    func downloadDidFinish(_ download: WKDownload) {
        let dest = destinations.removeValue(forKey: ObjectIdentifier(download))
        let name = dest?.lastPathComponent ?? "the file"
        logger.info("ios_download verdict=saved name=\(name, privacy: .public)")
        toast("Saved to Files: On My iPhone › amux › \(name)")
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        let dest = destinations.removeValue(forKey: ObjectIdentifier(download))
        if let dest { try? FileManager.default.removeItem(at: dest) }
        logger.error("ios_download verdict=failed error=\(error.localizedDescription, privacy: .public)")
        toast("Download failed: \(error.localizedDescription)")
    }

    private func toast(_ text: String) {
        DispatchQueue.main.async { [weak self] in
            self?.webView?.evaluateJavaScript(DownloadPlacement.toastJS(text), completionHandler: nil)
        }
    }
}
