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

    func testUploadBackoff() {
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 0), 0.2)
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 3), 3)
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 100), 30)
    }
}
