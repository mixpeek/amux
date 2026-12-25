import XCTest

/// What a person types in the server form (ServerAddress.swift).
final class ServerAddressTests: XCTestCase {
    func testAnAddressWithoutASchemeIsHttps() {
        XCTAssertEqual(ServerAddress.normalize("my-mac.local:8824"), "https://my-mac.local:8824")
        XCTAssertEqual(ServerAddress.normalize("amux.tail-1234.ts.net:8824"), "https://amux.tail-1234.ts.net:8824")
        XCTAssertEqual(ServerAddress.normalize("192.168.1.20:8824"), "https://192.168.1.20:8824")
        XCTAssertEqual(ServerAddress.normalize("localhost:8824"), "https://localhost:8824")
    }

    func testPastedAddressesAreCleaned() {
        XCTAssertEqual(ServerAddress.normalize("  https://You.amux.io/ \n"), "https://you.amux.io")
        XCTAssertEqual(ServerAddress.normalize("HTTPS://my-mac.local:8824//"), "https://my-mac.local:8824")
        XCTAssertEqual(ServerAddress.normalize("http://10.0.0.5:8824"), "http://10.0.0.5:8824")
    }

    func testWhatCannotBeOpenedIsRefused() {
        for s in ["", "   ", "my mac:8824", "ftp://my-mac.local", "httpfoo://x", "https://", "javascript://x"] {
            XCTAssertNil(ServerAddress.normalize(s), s)
        }
    }
}
