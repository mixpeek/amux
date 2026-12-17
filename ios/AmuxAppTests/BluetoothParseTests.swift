import CoreBluetooth
import XCTest

/// The pure helpers behind the Bluetooth tab's native side
/// (BluetoothBridge.swift). The bridge posts raw bytes; decoding is the
/// server's (api/bluetooth.rs), so nothing here knows a device type.
final class BluetoothParseTests: XCTestCase {
    func testHexIsLowercaseTwoDigitsPerByte() {
        XCTAssertEqual(BluetoothParse.hex(Data([0x16, 0x48, 0x00, 0x04])), "16480004")
        XCTAssertEqual(BluetoothParse.hex(Data([0xDE, 0xAD, 0xBE, 0xEF])), "deadbeef")
        XCTAssertEqual(BluetoothParse.hex(Data()), "")
    }

    func testProperties() {
        XCTAssertEqual(BluetoothParse.props([.read, .notify]), ["read", "notify"])
        XCTAssertEqual(BluetoothParse.props([.writeWithoutResponse, .indicate]), ["write", "indicate"])
        XCTAssertEqual(BluetoothParse.props([]), [])
    }

    func testStreamKeyIgnoresCase() {
        XCTAssertEqual(BluetoothParse.streamKey(service: "180d", characteristic: "2a37"),
                       BluetoothParse.streamKey(service: "180D", characteristic: "2A37"))
    }

    func testSystemListKeepsWhatItHasSeen() {
        func d(_ id: String, _ name: String, _ on: Bool, le: Bool = false, at: Double = 1) -> BluetoothParse.SystemDevice {
            .init(id: id, name: name, kind: "", connected: on, le: le, lastSeen: at)
        }
        let first = BluetoothParse.merge(known: [], now: [d("A", "Strap", true, le: true, at: 1)])
        let second = BluetoothParse.merge(known: first, now: [d("audio:Pods", "Pods", true, at: 2)])
        XCTAssertEqual(second.map(\.name), ["Pods", "Strap"])
        XCTAssertEqual(second.map(\.connected), [true, false])
        // One device reported as a sensor and as audio is one row that can stream.
        let both = BluetoothParse.merge(known: second, now: [d("P", "Pods", true, le: true, at: 3), d("audio:Pods", "Pods", true, at: 3)])
        XCTAssertEqual(both.filter { $0.name == "Pods" }.map(\.id), ["P"])
        XCTAssertEqual(both.first { $0.name == "Pods" }?.le, true)
    }

    func testStreamAllTakesWhatADeviceSendsAndLeavesApplesOwnServicesAlone() {
        XCTAssertTrue(BluetoothParse.autoStream(service: "180D", props: ["notify"]))
        XCTAssertTrue(BluetoothParse.autoStream(service: "1809", props: ["indicate"]))
        XCTAssertFalse(BluetoothParse.autoStream(service: "180A", props: ["read"]))
        XCTAssertFalse(BluetoothParse.autoStream(service: "d0611e78-bbb4-4591-a5f8-487910ae4366", props: ["write", "notify"]))
    }

    func testUploadBackoff() {
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 0), 0)
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 3), 3)
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 100), 30)
    }
}
