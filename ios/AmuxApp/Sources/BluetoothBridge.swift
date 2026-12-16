// The Bluetooth tab's native side (owner, 2026-12-15: "push my chest strap
// data to amux ... it needs to support real time stream").
//
// WKWebView has no Web Bluetooth, so the app holds the connection itself with
// Core Bluetooth: it scans, connects, parses the standard Heart Rate
// Measurement (0x2A37) and Battery Level (0x2A19), and posts the readings to
// /api/bluetooth/samples about once a second. The server rebroadcasts them on
// /api/bluetooth/live, so any other device sees the heart rate in real time.
// Uploading natively (not from the page) is what keeps a workout streaming
// with the phone locked: `bluetooth-central` background mode wakes the app for
// every notification, while the page's JavaScript is suspended.
//
// The page drives it through the `amuxBluetooth` message handler
// ({op: status|scan|stop_scan|connect|disconnect|record}) and gets the whole
// state back through window._btNativeState(state).
//
// The simulator has no Bluetooth radio (Core Bluetooth reports .unsupported),
// so a Debug simulator build offers one simulated heart-rate strap instead;
// everything after the radio (parsing, buffering, upload, the live stream and
// the page) is the shipping path.

import CoreBluetooth
import UIKit
import WebKit
import os

private let btLog = Logger(subsystem: "io.amux.app", category: "bluetooth")

/// Pure parsing, kept free of Core Bluetooth so it can be unit tested.
enum BluetoothParse {
    struct HeartRate: Equatable {
        let bpm: Int
        let rrMs: [Int]
        let contact: Bool?
    }

    /// Heart Rate Measurement: flags, bpm (8 or 16 bit), optional energy
    /// expended (16 bit), optional RR intervals (16 bit, 1/1024 s each).
    static func heartRate(_ data: Data) -> HeartRate? {
        let b = [UInt8](data)
        guard b.count >= 2 else { return nil }
        let flags = b[0]
        var o = 1
        let bpm: Int
        if flags & 0x01 != 0 {
            guard b.count >= 3 else { return nil }
            bpm = Int(b[1]) | Int(b[2]) << 8
            o = 3
        } else {
            bpm = Int(b[1])
            o = 2
        }
        let contactBits = flags & 0x06
        let contact: Bool? = contactBits == 0x06 ? true : (contactBits == 0x04 ? false : nil)
        if flags & 0x08 != 0 { o += 2 }
        var rr: [Int] = []
        if flags & 0x10 != 0 {
            while o + 1 < b.count {
                let raw = Int(b[o]) | Int(b[o + 1]) << 8
                rr.append(Int((Double(raw) * 1000.0 / 1024.0).rounded()))
                o += 2
            }
        }
        return HeartRate(bpm: bpm, rrMs: rr, contact: contact)
    }

    static func serviceName(_ uuid: String) -> String {
        switch uuid.uppercased() {
        case "180D": return "Heart rate"
        case "180F": return "Battery"
        case "180A": return "Device information"
        case "1816": return "Cycling speed and cadence"
        case "1818": return "Cycling power"
        case "1814": return "Running speed and cadence"
        default: return uuid
        }
    }
}

final class BluetoothBridge: NSObject, CBCentralManagerDelegate, CBPeripheralDelegate {
    static let shared = BluetoothBridge()

    static let hrService = CBUUID(string: "180D")
    static let hrMeasurement = CBUUID(string: "2A37")
    static let batteryService = CBUUID(string: "180F")
    static let batteryLevel = CBUUID(string: "2A19")

    private static let wantedKey = "bluetoothWanted"
    private static let recordKey = "bluetoothRecord"

    weak var webView: WKWebView?
    private var central: CBCentralManager?
    private var peripherals: [UUID: CBPeripheral] = [:]

    private struct Device {
        var name: String
        var rssi: Int?
        var state: String
        var services: [String] = []
        var bpm: Int?
        var battery: Int?
        var lastTs: Double?
    }
    private var devices: [UUID: Device] = [:]
    private var wanted: Set<UUID> {
        get { Set((UserDefaults.standard.stringArray(forKey: Self.wantedKey) ?? []).compactMap(UUID.init(uuidString:))) }
        set { UserDefaults.standard.set(newValue.map(\.uuidString), forKey: Self.wantedKey) }
    }
    private var recording: Bool {
        get { UserDefaults.standard.bool(forKey: Self.recordKey) }
        set { UserDefaults.standard.set(newValue, forKey: Self.recordKey) }
    }
    private var message: String?
    private var scanning = false
    private var scanStop: DispatchWorkItem?

    private var buffer: [[String: Any]] = []
    private var uploading = false
    private var lastFlush: Double = 0
    private var failures = 0
    private var sent = 0
    private var lastPush: Double = 0
    private var pushPending = false

    #if DEBUG && targetEnvironment(simulator)
    private var simTimer: Timer?
    private static let simID = UUID(uuidString: "5A5A5A5A-0000-4000-8000-00000000BEEF")!
    #endif

    private var source: String {
        "iphone-" + (UIDevice.current.identifierForVendor?.uuidString.prefix(8).lowercased() ?? "unknown")
    }

    func setUp(webView: WKWebView) {
        self.webView = webView
        // A strap the owner connected before reconnects on launch, without
        // waiting for the tab to be opened again.
        if !wanted.isEmpty { ensureCentral() }
    }

    /// Created on first use so the Bluetooth permission prompt appears when
    /// the owner taps Scan, not when the app launches.
    private func ensureCentral() {
        guard central == nil else { return }
        central = CBCentralManager(delegate: self, queue: .main,
                                   options: [CBCentralManagerOptionRestoreIdentifierKey: "io.amux.bluetooth"])
    }

    func handle(_ body: [String: Any]) {
        let op = body["op"] as? String ?? "status"
        btLog.info("bluetooth_bridge op=\(op, privacy: .public)")
        switch op {
        case "scan": scan(hrOnly: body["hr_only"] as? Bool ?? false)
        case "stop_scan": stopScan()
        case "connect":
            if let s = body["id"] as? String, let id = UUID(uuidString: s) { connect(id) }
        case "disconnect":
            if let s = body["id"] as? String, let id = UUID(uuidString: s) { disconnect(id) }
        case "record":
            recording = body["on"] as? Bool ?? false
            message = recording ? "Recording: readings are saved on your amux server." : "Live only: readings stream but are not saved."
        default:
            if !wanted.isEmpty { ensureCentral() }
        }
        push(force: true)
    }

    // MARK: - Scan and connect

    private func scan(hrOnly: Bool) {
        #if DEBUG && targetEnvironment(simulator)
        if devices[Self.simID] == nil {
            devices[Self.simID] = Device(name: "Simulated HR strap", rssi: -48, state: "found", services: ["Heart rate", "Battery"])
        }
        message = "Simulator: no Bluetooth radio, so one simulated heart-rate strap is listed."
        return
        #else
        ensureCentral()
        guard let central, central.state == .poweredOn else {
            message = stateMessage()
            return
        }
        central.scanForPeripherals(withServices: hrOnly ? [Self.hrService] : nil,
                                   options: [CBCentralManagerScanOptionAllowDuplicatesKey: false])
        scanning = true
        message = "Scanning for nearby devices..."
        scanStop?.cancel()
        let stop = DispatchWorkItem { [weak self] in self?.stopScan() }
        scanStop = stop
        DispatchQueue.main.asyncAfter(deadline: .now() + 20, execute: stop)
        #endif
    }

    private func stopScan() {
        central?.stopScan()
        if scanning { message = "Scan finished: \(devices.count) device\(devices.count == 1 ? "" : "s") found." }
        scanning = false
        push(force: true)
    }

    private func connect(_ id: UUID) {
        var w = wanted
        w.insert(id)
        wanted = w
        #if DEBUG && targetEnvironment(simulator)
        if id == Self.simID { simConnect(); return }
        #endif
        ensureCentral()
        guard let central else { return }
        let p = peripherals[id] ?? central.retrievePeripherals(withIdentifiers: [id]).first
        guard let p else { message = "That device is no longer nearby. Scan again."; return }
        peripherals[id] = p
        p.delegate = self
        devices[id, default: Device(name: p.name ?? "Unnamed device", state: "found")].state = "connecting"
        // No timeout: Core Bluetooth keeps the request open until the device is
        // in range, which is how a strap reconnects in the background.
        central.connect(p, options: nil)
    }

    private func disconnect(_ id: UUID) {
        var w = wanted
        w.remove(id)
        wanted = w
        #if DEBUG && targetEnvironment(simulator)
        if id == Self.simID { simTimer?.invalidate(); simTimer = nil; devices[id]?.state = "disconnected"; devices[id]?.bpm = nil; flush(); return }
        #endif
        if let p = peripherals[id] { central?.cancelPeripheralConnection(p) }
        devices[id]?.state = "disconnected"
        devices[id]?.bpm = nil
        flush()
    }

    private func stateMessage() -> String {
        switch central?.state {
        case .poweredOff: return "Bluetooth is off. Turn it on in Control Center."
        case .unauthorized: return "amux is not allowed to use Bluetooth. Allow it in Settings > amux."
        case .unsupported: return "This device has no Bluetooth."
        case .resetting, .unknown, .none: return "Bluetooth is starting..."
        default: return ""
        }
    }

    // MARK: - CBCentralManagerDelegate

    func centralManagerDidUpdateState(_ central: CBCentralManager) {
        btLog.info("bluetooth_state state=\(central.state.rawValue, privacy: .public)")
        if central.state == .poweredOn {
            message = nil
            // Reconnect every strap the owner still wants.
            for p in central.retrievePeripherals(withIdentifiers: Array(wanted)) {
                peripherals[p.identifier] = p
                p.delegate = self
                if devices[p.identifier] == nil { devices[p.identifier] = Device(name: p.name ?? "Unnamed device", state: "connecting") }
                if p.state != .connected { central.connect(p, options: nil) }
            }
        } else {
            message = stateMessage()
        }
        push(force: true)
    }

    func centralManager(_ central: CBCentralManager, willRestoreState dict: [String: Any]) {
        let restored = dict[CBCentralManagerRestoredStatePeripheralsKey] as? [CBPeripheral] ?? []
        btLog.info("bluetooth_restored peripherals=\(restored.count, privacy: .public)")
        for p in restored {
            peripherals[p.identifier] = p
            p.delegate = self
            devices[p.identifier] = Device(name: p.name ?? "Unnamed device", state: p.state == .connected ? "connected" : "connecting")
        }
    }

    func centralManager(_ central: CBCentralManager, didDiscover p: CBPeripheral,
                        advertisementData: [String: Any], rssi RSSI: NSNumber) {
        let name = p.name ?? (advertisementData[CBAdvertisementDataLocalNameKey] as? String) ?? "Unnamed device"
        let adv = (advertisementData[CBAdvertisementDataServiceUUIDsKey] as? [CBUUID] ?? []).map { BluetoothParse.serviceName($0.uuidString) }
        peripherals[p.identifier] = p
        var d = devices[p.identifier] ?? Device(name: name, state: "found")
        d.name = name
        d.rssi = RSSI.intValue == 127 ? d.rssi : RSSI.intValue
        if d.services.isEmpty { d.services = adv }
        devices[p.identifier] = d
        push()
    }

    func centralManager(_ central: CBCentralManager, didConnect p: CBPeripheral) {
        btLog.info("bluetooth_connected name=\(p.name ?? "-", privacy: .public)")
        devices[p.identifier, default: Device(name: p.name ?? "Unnamed device", state: "connected")].state = "connected"
        message = "Connected to \(devices[p.identifier]?.name ?? "device")."
        p.discoverServices(nil)
        push(force: true)
    }

    func centralManager(_ central: CBCentralManager, didFailToConnect p: CBPeripheral, error: Error?) {
        btLog.error("bluetooth_connect_failed error=\(error?.localizedDescription ?? "-", privacy: .public)")
        devices[p.identifier]?.state = "failed"
        message = "Could not connect: \(error?.localizedDescription ?? "unknown error")"
        if wanted.contains(p.identifier) { central.connect(p, options: nil) }
        push(force: true)
    }

    func centralManager(_ central: CBCentralManager, didDisconnectPeripheral p: CBPeripheral, error: Error?) {
        btLog.info("bluetooth_disconnected wanted=\(self.wanted.contains(p.identifier), privacy: .public) error=\(error?.localizedDescription ?? "-", privacy: .public)")
        devices[p.identifier]?.bpm = nil
        if wanted.contains(p.identifier) {
            // A strap drops out when it slips or the wearer walks away: wait for it.
            devices[p.identifier]?.state = "connecting"
            central.connect(p, options: nil)
        } else {
            devices[p.identifier]?.state = "disconnected"
        }
        flush()
        push(force: true)
    }

    // MARK: - CBPeripheralDelegate

    func peripheral(_ p: CBPeripheral, didDiscoverServices error: Error?) {
        let services = p.services ?? []
        devices[p.identifier]?.services = services.map { BluetoothParse.serviceName($0.uuid.uuidString) }
        for s in services {
            if s.uuid == Self.hrService { p.discoverCharacteristics([Self.hrMeasurement], for: s) }
            if s.uuid == Self.batteryService { p.discoverCharacteristics([Self.batteryLevel], for: s) }
        }
        push(force: true)
    }

    func peripheral(_ p: CBPeripheral, didDiscoverCharacteristicsFor s: CBService, error: Error?) {
        for c in s.characteristics ?? [] {
            if c.uuid == Self.hrMeasurement { p.setNotifyValue(true, for: c) }
            if c.uuid == Self.batteryLevel {
                p.readValue(for: c)
                if c.properties.contains(.notify) { p.setNotifyValue(true, for: c) }
            }
        }
    }

    func peripheral(_ p: CBPeripheral, didUpdateValueFor c: CBCharacteristic, error: Error?) {
        guard let data = c.value else { return }
        let name = devices[p.identifier]?.name ?? p.name ?? ""
        if c.uuid == Self.hrMeasurement, let hr = BluetoothParse.heartRate(data) {
            reading(p.identifier, name: name, kind: "heart_rate", value: Double(hr.bpm), rr: hr.rrMs)
        } else if c.uuid == Self.batteryLevel, let level = data.first {
            reading(p.identifier, name: name, kind: "battery", value: Double(level), rr: [])
        }
    }

    // MARK: - Readings and upload

    private func reading(_ id: UUID, name: String, kind: String, value: Double, rr: [Int]) {
        let ts = Date().timeIntervalSince1970
        if kind == "heart_rate" {
            devices[id]?.bpm = Int(value)
            devices[id]?.lastTs = ts
        } else {
            devices[id]?.battery = Int(value)
        }
        var s: [String: Any] = ["id": UUID().uuidString, "device": id.uuidString, "device_name": name,
                                "kind": kind, "ts": ts, "value": value]
        if !rr.isEmpty { s["rr"] = rr }
        buffer.append(s)
        if buffer.count > 20000 { buffer.removeFirst(buffer.count - 20000) }
        // Real time: post at most once a second, on the reading that arrives
        // after the second is up (no timer, which would not fire in the background).
        if ts - lastFlush >= Self.flushInterval(failures: failures) { flush() }
        push()
    }

    /// 1 s while uploads succeed; backs off to 30 s while they fail.
    static func flushInterval(failures: Int) -> Double { min(30, Double(1 + failures)) }

    private func flush() {
        guard !uploading, !buffer.isEmpty, let server = AmuxStore.serverURL else { return }
        uploading = true
        lastFlush = Date().timeIntervalSince1970
        let batch = Array(buffer.prefix(500))
        let body: [String: Any] = ["source": source, "store": recording, "samples": batch]
        var task: UIBackgroundTaskIdentifier = .invalid
        task = UIApplication.shared.beginBackgroundTask(withName: "bluetooth-upload") {
            UIApplication.shared.endBackgroundTask(task)
        }
        Task { @MainActor in
            defer {
                uploading = false
                UIApplication.shared.endBackgroundTask(task)
            }
            do {
                let reply = try await AmuxClient.postJSON(path: "api/bluetooth/samples", body: body, server: server)
                guard reply["ok"] as? Bool == true else { throw AmuxClient.ClientError.malformed("upload not acknowledged") }
                let ids = Set(batch.compactMap { $0["id"] as? String })
                buffer.removeAll { ids.contains($0["id"] as? String ?? "") }
                sent += batch.count
                if failures > 0 { btLog.info("bluetooth_upload_recovered after_failures=\(self.failures, privacy: .public)") }
                failures = 0
            } catch {
                failures += 1
                btLog.error("bluetooth_upload_failed failures=\(self.failures, privacy: .public) pending=\(self.buffer.count, privacy: .public) error=\(error.localizedDescription, privacy: .public)")
                if failures == 1 || failures % 30 == 0 { message = "Upload failed, retrying: \(error.localizedDescription)" }
            }
            push()
        }
    }

    // MARK: - Status to the page

    var status: [String: Any] {
        var list: [[String: Any]] = []
        for (id, d) in devices {
            var e: [String: Any] = ["id": id.uuidString, "name": d.name, "state": d.state, "services": d.services]
            if let v = d.rssi { e["rssi"] = v }
            if let v = d.bpm { e["bpm"] = v }
            if let v = d.battery { e["battery"] = v }
            if let v = d.lastTs { e["last_ts"] = v }
            list.append(e)
        }
        var s: [String: Any] = ["devices": list, "recording": recording, "scanning": scanning,
                                "pending": buffer.count, "sent": sent, "upload_failures": failures]
        if let m = message { s["message"] = m }
        return s
    }

    /// At most 4 pushes a second; a forced one goes now.
    private func push(force: Bool = false) {
        let now = Date().timeIntervalSince1970
        if !force && now - lastPush < 0.25 {
            if !pushPending {
                pushPending = true
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) { [weak self] in
                    self?.pushPending = false
                    self?.push(force: true)
                }
            }
            return
        }
        lastPush = now
        guard UIApplication.shared.applicationState != .background, let wv = webView,
              let data = try? JSONSerialization.data(withJSONObject: status),
              let json = String(data: data, encoding: .utf8) else { return }
        wv.evaluateJavaScript("window._btNativeState && window._btNativeState(\(json)); 0", completionHandler: nil)
    }

    // MARK: - Simulator

    #if DEBUG && targetEnvironment(simulator)
    private func simConnect() {
        devices[Self.simID]?.state = "connected"
        message = "Connected to Simulated HR strap."
        reading(Self.simID, name: "Simulated HR strap", kind: "battery", value: 87, rr: [])
        simTimer?.invalidate()
        var t = 0.0
        simTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            t += 1
            let bpm = 110 + 30 * sin(t / 20)
            // Encode as a real strap would, so the parser is on the path too.
            let raw = UInt16((60.0 / bpm) * 1024)
            let packet = Data([0x16, UInt8(bpm.rounded()), UInt8(raw & 0xff), UInt8(raw >> 8)])
            if let hr = BluetoothParse.heartRate(packet) {
                self?.reading(Self.simID, name: "Simulated HR strap", kind: "heart_rate", value: Double(hr.bpm), rr: hr.rrMs)
            }
        }
        push(force: true)
    }
    #endif
}
