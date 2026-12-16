import XCTest

/// The Heart Rate Measurement parser the Bluetooth tab's native side uploads
/// from (BluetoothBridge.swift). Packets are the shapes real straps send.
final class BluetoothParseTests: XCTestCase {
    func testEightBitBpmNoRR() {
        XCTAssertEqual(BluetoothParse.heartRate(Data([0x00, 72])), .init(bpm: 72, rrMs: [], contact: nil))
    }

    func testSixteenBitBpm() {
        XCTAssertEqual(BluetoothParse.heartRate(Data([0x01, 0x2C, 0x01]))?.bpm, 300)
    }

    func testContactAndRRIntervals() {
        // flags 0x16: contact supported and detected, RR present. 1024 = 1000 ms, 512 = 500 ms.
        let hr = BluetoothParse.heartRate(Data([0x16, 60, 0x00, 0x04, 0x00, 0x02]))
        XCTAssertEqual(hr, .init(bpm: 60, rrMs: [1000, 500], contact: true))
    }

    func testEnergyExpendedIsSkipped() {
        // flags 0x18: energy expended (2 bytes) then one RR interval.
        let hr = BluetoothParse.heartRate(Data([0x18, 90, 0xFF, 0xFF, 0x00, 0x04]))
        XCTAssertEqual(hr?.rrMs, [1000])
    }

    func testContactLost() {
        XCTAssertEqual(BluetoothParse.heartRate(Data([0x04, 0]))?.contact, false)
    }

    func testTruncatedPacket() {
        XCTAssertNil(BluetoothParse.heartRate(Data([0x01, 0x2C])))
        XCTAssertNil(BluetoothParse.heartRate(Data([0x00])))
    }

    func testUploadBackoff() {
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 0), 1)
        XCTAssertEqual(BluetoothBridge.flushInterval(failures: 100), 30)
    }
}
