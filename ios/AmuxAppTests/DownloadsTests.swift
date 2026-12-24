import XCTest

/// Downloads.swift: where a dashboard download is saved, and which responses
/// count as downloads (owner, 2026-12-05: iPhone downloads go to Files).
final class DownloadsTests: XCTestCase {
    private let dir = URL(fileURLWithPath: "/docs")

    func testAFreshNameIsKept() {
        let u = DownloadPlacement.destination(in: dir, suggested: "report.pdf", exists: { _ in false })
        XCTAssertEqual(u.path, "/docs/report.pdf")
    }

    func testASecondDownloadOfTheSameNameIsNumberedNotOverwritten() {
        let taken: Set<String> = ["/docs/report.pdf", "/docs/report 2.pdf"]
        let u = DownloadPlacement.destination(in: dir, suggested: "report.pdf", exists: { taken.contains($0.path) })
        XCTAssertEqual(u.path, "/docs/report 3.pdf")
        let noExt = DownloadPlacement.destination(in: dir, suggested: "LICENSE", exists: { $0.path == "/docs/LICENSE" })
        XCTAssertEqual(noExt.path, "/docs/LICENSE 2")
    }

    func testANameCannotEscapeTheFolderOrHide() {
        XCTAssertEqual(DownloadPlacement.clean("../../etc/passwd"), "passwd")
        XCTAssertEqual(DownloadPlacement.clean(".env"), "env")
        XCTAssertEqual(DownloadPlacement.clean("  "), "download")
        XCTAssertEqual(DownloadPlacement.clean("a:b.txt"), "a-b.txt")
    }

    func testAttachmentsAndUnshowableTypesAreDownloadsAndPagesAreNot() {
        XCTAssertTrue(DownloadPlacement.isAttachment(contentDisposition: "attachment; filename=\"x.csv\"", canShow: true))
        XCTAssertTrue(DownloadPlacement.isAttachment(contentDisposition: nil, canShow: false))
        XCTAssertFalse(DownloadPlacement.isAttachment(contentDisposition: "inline", canShow: true))
        XCTAssertFalse(DownloadPlacement.isAttachment(contentDisposition: nil, canShow: true))
        // A video or audio file opened as the page is saved, not handed to
        // WebKit's media plug-in; the same file in a frame still plays.
        XCTAssertTrue(DownloadPlacement.isAttachment(contentDisposition: nil, canShow: true, mimeType: "video/mp4", mainFrame: true))
        XCTAssertTrue(DownloadPlacement.isAttachment(contentDisposition: "inline", canShow: true, mimeType: "audio/mpeg", mainFrame: true))
        XCTAssertFalse(DownloadPlacement.isAttachment(contentDisposition: nil, canShow: true, mimeType: "video/mp4", mainFrame: false))
        XCTAssertFalse(DownloadPlacement.isAttachment(contentDisposition: nil, canShow: true, mimeType: "text/html", mainFrame: true))
        XCTAssertTrue(DownloadPlacement.isPluginHandledLoad(NSError(domain: "WebKitErrorDomain", code: 204)))
        XCTAssertFalse(DownloadPlacement.isPluginHandledLoad(NSError(domain: NSURLErrorDomain, code: 204)))
    }

    func testTheToastIsAnEscapedLiteral() {
        let js = DownloadPlacement.toastJS("Saved \"x\" › a'b")
        XCTAssertTrue(js.contains("showToast"))
        XCTAssertTrue(js.contains("\\\"x\\\""), js)
    }
}
