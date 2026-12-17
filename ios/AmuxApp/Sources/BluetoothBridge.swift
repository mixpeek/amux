// The Bluetooth tab's native side (owner, 2026-12-16: "It should just be a
// way to connect bluetooth devices and stream their shit locally ... no
// recorded session, just a place to send the feed in real time.").
//
// WKWebView has no Web Bluetooth, so the app holds the connection itself with
// Core Bluetooth. It works with ANY Bluetooth LE device: it scans, connects,
// discovers every service and characteristic, and subscribes to (or reads)
// whichever characteristics the person switches on in the tab. Each value is
// posted as RAW BYTES (hex) with its service and characteristic UUIDs to
// /api/bluetooth/readings; the server relays it to /api/bluetooth/live and
// keeps nothing. Decoding (heart rate, battery, ...) happens on the server, so
// this file knows no device type. Posting natively, not from the page, keeps a
// stream going with the phone locked: `bluetooth-central` background mode
// wakes the app for every notification while the page's JavaScript sleeps.
//
// The page drives it through the `amuxBluetooth` message handler
// ({op: status|system|scan|stop_scan|connect|disconnect|subscribe|read}) and gets the
// whole state back through window._btNativeState(state).
//
// The simulator has no Bluetooth radio (Core Bluetooth reports .unsupported),
// so a Debug simulator build lists one simulated device with a Heart Rate and
// a Battery service; everything after the radio (hex encoding, posting, the
// server relay and the page) is the shipping path.

import AVFoundation
import CoreBluetooth
import UIKit
import WebKit
import os

private let btLog = Logger(subsystem: "io.amux.app", category: "bluetooth")

/// Pure helpers, kept free of a live radio so they can be unit tested.
enum BluetoothParse {
    /// Lowercase hex, two digits per byte: the wire form of a value.
    static func hex(_ data: Data) -> String {
        data.map { String(format: "%02x", $0) }.joined()
    }

    /// What a characteristic allows, in the words the tab shows.
    static func props(_ p: CBCharacteristicProperties) -> [String] {
        var out: [String] = []
        if p.contains(.read) { out.append("read") }
        if p.contains(.write) || p.contains(.writeWithoutResponse) { out.append("write") }
        if p.contains(.notify) { out.append("notify") }
        if p.contains(.indicate) { out.append("indicate") }
        return out
    }

    /// A device the phone is or was connected to, as the server lists it.
    struct SystemDevice: Codable, Equatable {
        var id: String
        var name: String
        var kind: String
        var connected: Bool
        var le: Bool
        var lastSeen: Double

        var json: [String: Any] {
            ["id": id, "name": name, "kind": kind, "connected": connected, "le": le, "last_seen": lastSeen]
        }
    }

    /// The remembered list after a look at what is connected now: those are
    /// connected, the rest are not. One device seen as both a sensor and an
    /// audio output keeps one row (by name).
    static func merge(known: [SystemDevice], now: [SystemDevice]) -> [SystemDevice] {
        var out = known.map { d -> SystemDevice in var d = d; d.connected = false; return d }
        for n in now {
            if let i = out.firstIndex(where: { $0.id == n.id || $0.name == n.name }) {
                var d = n
                if out[i].connected {
                    // Both at once: the sensor's id is the one that can stream.
                    if out[i].le { d.id = out[i].id; d.le = true }
                    if d.kind.isEmpty { d.kind = out[i].kind }
                }
                out[i] = d
            } else {
                out.append(n)
            }
        }
        return Array(out.sorted { $0.lastSeen > $1.lastSeen }.prefix(60))
    }

    /// The key a subscription is remembered under.
    static func streamKey(service: String, characteristic: String) -> String {
        service.uppercased() + "|" + characteristic.uppercased()
    }
}

final class BluetoothBridge: NSObject, CBCentralManagerDelegate, CBPeripheralDelegate {
    static let shared = BluetoothBridge()

    private static let wantedKey = "bluetoothWanted"
    private static let streamsKey = "bluetoothStreams"

    // My devices (owner, 2026-12-17: "my iphone or mac bluetooth connections
    // should be what my amux app showcases"). iOS gives an app no list of the
    // phone's paired devices; it answers only which LE devices with a named
    // service are connected now, and where audio goes. Each one seen is kept, so
    // the list fills in, and the server shows it beside the Mac's.
    private static let systemKey = "bluetoothSystemDevices"
    private static let systemOnKey = "bluetoothSystemOn"
    private static let lookFor: [(String, String)] = [
        ("180D", "Heart rate"), ("1816", "Cycling sensor"), ("1818", "Power meter"), ("1814", "Running sensor"),
        ("1826", "Fitness machine"), ("1808", "Glucose"), ("1810", "Blood pressure"), ("1809", "Thermometer"),
        ("181D", "Scale"), ("98ED0001-A541-11E4-B6A0-0002A5D5C51B", "Ring"), ("180F", ""), ("180A", ""), ("1800", ""),
    ]
    private var systemSent: [BluetoothParse.SystemDevice]?
    private var systemTimer: Timer?
    private var routeObserver: NSObjectProtocol?
    private var systemKnown: [BluetoothParse.SystemDevice] {
        get {
            guard let d = UserDefaults.standard.data(forKey: Self.systemKey) else { return [] }
            return (try? JSONDecoder().decode([BluetoothParse.SystemDevice].self, from: d)) ?? []
        }
        set {
            do { UserDefaults.standard.set(try JSONEncoder().encode(newValue), forKey: Self.systemKey) }
            catch { btLog.error("bluetooth_system_unsaved error=\(error.localizedDescription, privacy: .public)") }
        }
    }

    weak var webView: WKWebView?
    private var central: CBCentralManager?
    private var peripherals: [UUID: CBPeripheral] = [:]

    private struct Char {
        var uuid: String
        var props: [String]
    }
    private struct Service {
        var uuid: String
        var chars: [Char] = []
    }
    private struct Device {
        var name: String
        var rssi: Int?
        var state: String
        var services: [Service] = []
    }
    private var devices: [UUID: Device] = [:]

    /// Devices the person connected: reconnected on launch and after a drop.
    private var wanted: Set<UUID> {
        get { Set((UserDefaults.standard.stringArray(forKey: Self.wantedKey) ?? []).compactMap(UUID.init(uuidString:))) }
        set { UserDefaults.standard.set(newValue.map(\.uuidString), forKey: Self.wantedKey) }
    }
    /// Characteristics switched on, per device: resubscribed after a reconnect.
    private var streams: [String: [String]] {
        get { UserDefaults.standard.dictionary(forKey: Self.streamsKey) as? [String: [String]] ?? [:] }
        set { UserDefaults.standard.set(newValue, forKey: Self.streamsKey) }
    }
    private func isStreaming(_ id: UUID, _ service: String, _ ch: String) -> Bool {
        streams[id.uuidString]?.contains(BluetoothParse.streamKey(service: service, characteristic: ch)) ?? false
    }
    private func setStreaming(_ id: UUID, _ service: String, _ ch: String, _ on: Bool) {
        var all = streams
        var list = Set(all[id.uuidString] ?? [])
        let key = BluetoothParse.streamKey(service: service, characteristic: ch)
        if on { list.insert(key) } else { list.remove(key) }
        all[id.uuidString] = list.isEmpty ? nil : Array(list)
        streams = all
    }

    private var message: String?
    private var scanning = false
    private var scanStop: DispatchWorkItem?

    private var buffer: [[String: Any]] = []
    private var uploading = false
    private var lastFlush: Double = 0
    private var failures = 0
    private var sent = 0
    private var dropped = 0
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
        // A device the owner connected before reconnects on launch, without
        // waiting for the tab to be opened again.
        if !wanted.isEmpty { ensureCentral() }
        if UserDefaults.standard.bool(forKey: Self.systemOnKey) { watchSystem() }
    }

    /// Start keeping the list: from the first time the tab is opened (which is
    /// when iOS asks for Bluetooth), and on every launch after.
    private func watchSystem() {
        UserDefaults.standard.set(true, forKey: Self.systemOnKey)
        ensureCentral()
        if routeObserver == nil {
            routeObserver = NotificationCenter.default.addObserver(forName: AVAudioSession.routeChangeNotification,
                                                                   object: nil, queue: .main) { [weak self] _ in self?.reportSystem() }
        }
        if systemTimer == nil {
            systemTimer = Timer.scheduledTimer(withTimeInterval: 10, repeats: true) { [weak self] _ in self?.reportSystem() }
        }
        reportSystem()
    }

    private func connectedNow() -> [BluetoothParse.SystemDevice] {
        let ts = Date().timeIntervalSince1970
        var out: [BluetoothParse.SystemDevice] = []
        if let central, central.state == .poweredOn {
            for (uuid, kind) in Self.lookFor {
                for p in central.retrieveConnectedPeripherals(withServices: [CBUUID(string: uuid)]) {
                    guard let name = p.name, !out.contains(where: { $0.id == p.identifier.uuidString }) else { continue }
                    peripherals[p.identifier] = p
                    out.append(.init(id: p.identifier.uuidString, name: name, kind: kind, connected: true, le: true, lastSeen: ts))
                }
            }
        }
        let session = AVAudioSession.sharedInstance()
        let ports = session.currentRoute.outputs + session.currentRoute.inputs + (session.availableInputs ?? [])
        for port in ports where [.bluetoothA2DP, .bluetoothHFP, .bluetoothLE, .carAudio].contains(port.portType) {
            guard !out.contains(where: { $0.name == port.portName && !$0.le }) else { continue }
            out.append(.init(id: "audio:" + port.portName, name: port.portName,
                             kind: port.portType == .carAudio ? "Car" : "Audio", connected: true, le: false, lastSeen: ts))
        }
        return out
    }

    private func reportSystem() {
        let list = BluetoothParse.merge(known: systemKnown, now: connectedNow())
        // Sent when a device appears, goes or changes, not for a newer timestamp.
        let same: ([BluetoothParse.SystemDevice]) -> [BluetoothParse.SystemDevice] = {
            $0.map { var d = $0; d.lastSeen = 0; return d }.sorted { $0.id < $1.id }
        }
        systemKnown = list
        if let sentList = systemSent, same(sentList) == same(list) { return }
        guard let server = AmuxStore.serverURL else { return }
        systemSent = list
        let body: [String: Any] = ["name": UIDevice.current.name, "devices": list.map(\.json)]
        Task { @MainActor in
            do {
                let reply = try await AmuxClient.postJSON(path: "api/bluetooth/system", body: body, server: server)
                guard reply["ok"] as? Bool == true else { throw AmuxClient.ClientError.malformed(reply["error"] as? String ?? "not saved") }
                btLog.info("bluetooth_system_reported devices=\(list.count, privacy: .public)")
            } catch {
                systemSent = nil   // again at the next look
                btLog.error("bluetooth_system_report_failed error=\(error.localizedDescription, privacy: .public)")
            }
        }
    }

    /// Created on first use so the Bluetooth permission prompt appears when
    /// the owner opens the Bluetooth tab, not when the app launches.
    private func ensureCentral() {
        guard central == nil else { return }
        central = CBCentralManager(delegate: self, queue: .main,
                                   options: [CBCentralManagerOptionRestoreIdentifierKey: "io.amux.bluetooth"])
    }

    func handle(_ body: [String: Any]) {
        let op = body["op"] as? String ?? "status"
        btLog.info("bluetooth_bridge op=\(op, privacy: .public)")
        let id = (body["id"] as? String).flatMap(UUID.init(uuidString:))
        let service = body["service"] as? String ?? ""
        let ch = body["characteristic"] as? String ?? ""
        switch op {
        case "system": watchSystem()
        case "scan": scan()
        case "stop_scan": stopScan()
        case "connect": if let id { connect(id) }
        case "disconnect": if let id { disconnect(id) }
        case "subscribe": if let id { subscribe(id, service: service, characteristic: ch, on: body["on"] as? Bool ?? false) }
        case "read": if let id { read(id, service: service, characteristic: ch) }
        default:
            if !wanted.isEmpty { ensureCentral() }
        }
        push(force: true)
    }

    // MARK: - Scan and connect

    private func scan() {
        #if DEBUG && targetEnvironment(simulator)
        if devices[Self.simID] == nil {
            devices[Self.simID] = Device(name: "Simulated sensor", rssi: -48, state: "found")
        }
        message = "Simulator: no Bluetooth radio, so one simulated device is listed."
        return
        #else
        ensureCentral()
        guard let central, central.state == .poweredOn else {
            message = stateMessage()
            return
        }
        central.scanForPeripherals(withServices: nil, options: [CBCentralManagerScanOptionAllowDuplicatesKey: false])
        scanning = true
        message = "Scanning for nearby devices. Tap Connect on the one you want."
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
        // in range, which is how a device reconnects in the background.
        central.connect(p, options: nil)
    }

    private func disconnect(_ id: UUID) {
        var w = wanted
        w.remove(id)
        wanted = w
        var all = streams
        all[id.uuidString] = nil
        streams = all
        #if DEBUG && targetEnvironment(simulator)
        if id == Self.simID { simTimer?.invalidate(); simTimer = nil; devices[id]?.state = "disconnected"; flush(); return }
        #endif
        if let p = peripherals[id] { central?.cancelPeripheralConnection(p) }
        devices[id]?.state = "disconnected"
        flush()
    }

    private func characteristic(_ id: UUID, service: String, characteristic ch: String) -> CBCharacteristic? {
        let s = CBUUID(string: service), c = CBUUID(string: ch)
        return peripherals[id]?.services?.first { $0.uuid == s }?.characteristics?.first { $0.uuid == c }
    }

    private func subscribe(_ id: UUID, service: String, characteristic ch: String, on: Bool) {
        setStreaming(id, service, ch, on)
        #if DEBUG && targetEnvironment(simulator)
        if id == Self.simID { simRestart(); return }
        #endif
        guard let p = peripherals[id], let c = characteristic(id, service: service, characteristic: ch) else {
            message = "That characteristic is not available until the device is connected."
            return
        }
        p.setNotifyValue(on, for: c)
    }

    private func read(_ id: UUID, service: String, characteristic ch: String) {
        #if DEBUG && targetEnvironment(simulator)
        if id == Self.simID { reading(id, service: service, characteristic: ch, data: Data([87]), via: "read"); return }
        #endif
        guard let p = peripherals[id], let c = characteristic(id, service: service, characteristic: ch) else { return }
        p.readValue(for: c)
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
            // Reconnect every device the owner still wants.
            for p in central.retrievePeripherals(withIdentifiers: Array(wanted)) {
                peripherals[p.identifier] = p
                p.delegate = self
                if devices[p.identifier] == nil { devices[p.identifier] = Device(name: p.name ?? "Unnamed device", state: "connecting") }
                if p.state != .connected { central.connect(p, options: nil) }
            }
            if systemTimer != nil { reportSystem() }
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
        peripherals[p.identifier] = p
        var d = devices[p.identifier] ?? Device(name: name, state: "found")
        d.name = name
        d.rssi = RSSI.intValue == 127 ? d.rssi : RSSI.intValue
        devices[p.identifier] = d
        push()
    }

    func centralManager(_ central: CBCentralManager, didConnect p: CBPeripheral) {
        btLog.info("bluetooth_connected name=\(p.name ?? "-", privacy: .public)")
        devices[p.identifier, default: Device(name: p.name ?? "Unnamed device", state: "connected")].state = "connected"
        message = "Connected to \(devices[p.identifier]?.name ?? "device"). Switch on a characteristic to stream it."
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
        if wanted.contains(p.identifier) {
            // A device drops out when it moves out of range: wait for it.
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
        devices[p.identifier]?.services = services.map { Service(uuid: $0.uuid.uuidString) }
        for s in services { p.discoverCharacteristics(nil, for: s) }
        push(force: true)
    }

    func peripheral(_ p: CBPeripheral, didDiscoverCharacteristicsFor s: CBService, error: Error?) {
        let chars = s.characteristics ?? []
        if let i = devices[p.identifier]?.services.firstIndex(where: { $0.uuid == s.uuid.uuidString }) {
            devices[p.identifier]?.services[i].chars = chars.map { Char(uuid: $0.uuid.uuidString, props: BluetoothParse.props($0.properties)) }
        }
        // Resume what the person had switched on before a drop or a relaunch.
        for c in chars where isStreaming(p.identifier, s.uuid.uuidString, c.uuid.uuidString) {
            p.setNotifyValue(true, for: c)
        }
        push(force: true)
    }

    func peripheral(_ p: CBPeripheral, didUpdateNotificationStateFor c: CBCharacteristic, error: Error?) {
        if let error {
            btLog.error("bluetooth_subscribe_failed char=\(c.uuid.uuidString, privacy: .public) error=\(error.localizedDescription, privacy: .public)")
            message = "Could not stream \(c.uuid.uuidString): \(error.localizedDescription)"
            if let s = c.service { setStreaming(p.identifier, s.uuid.uuidString, c.uuid.uuidString, false) }
            push(force: true)
        }
    }

    func peripheral(_ p: CBPeripheral, didUpdateValueFor c: CBCharacteristic, error: Error?) {
        guard let data = c.value, let s = c.service else { return }
        let via = c.isNotifying ? (c.properties.contains(.notify) ? "notify" : "indicate") : "read"
        reading(p.identifier, service: s.uuid.uuidString, characteristic: c.uuid.uuidString, data: data, via: via)
    }

    // MARK: - Readings and upload

    private func reading(_ id: UUID, service: String, characteristic: String, data: Data, via: String) {
        let ts = Date().timeIntervalSince1970
        buffer.append(["device": id.uuidString, "device_name": devices[id]?.name ?? "", "service": service,
                       "characteristic": characteristic, "hex": BluetoothParse.hex(data), "ts": ts, "via": via])
        if buffer.count > 2000 {
            dropped += buffer.count - 2000
            buffer.removeFirst(buffer.count - 2000)
        }
        // Post on the reading that arrives after the interval is up (no timer,
        // which would not fire in the background).
        if ts - lastFlush >= Self.flushInterval(failures: failures) { flush() }
    }

    /// 0.2 s while posts succeed; backs off to 30 s while the server is unreachable.
    static func flushInterval(failures: Int) -> Double { failures == 0 ? 0.2 : min(30, Double(failures)) }

    /// Live means now: a batch the server did not take is dropped and counted,
    /// never replayed later as if it were current.
    private func flush() {
        guard !uploading, !buffer.isEmpty, let server = AmuxStore.serverURL else { return }
        uploading = true
        lastFlush = Date().timeIntervalSince1970
        let batch = buffer
        buffer.removeAll()
        let body: [String: Any] = ["source": source, "readings": batch]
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
                let reply = try await AmuxClient.postJSON(path: "api/bluetooth/readings", body: body, server: server)
                guard reply["ok"] as? Bool == true else {
                    throw AmuxClient.ClientError.malformed(reply["error"] as? String ?? "not relayed")
                }
                sent += batch.count
                if failures > 0 { btLog.info("bluetooth_upload_recovered after_failures=\(self.failures, privacy: .public)") }
                failures = 0
            } catch {
                failures += 1
                dropped += batch.count
                btLog.error("bluetooth_upload_failed failures=\(self.failures, privacy: .public) dropped=\(self.dropped, privacy: .public) error=\(error.localizedDescription, privacy: .public)")
                if failures == 1 || failures % 30 == 0 { message = "Sending to the server failed (\(dropped) readings dropped): \(error.localizedDescription)" }
            }
            push()
        }
    }

    // MARK: - Status to the page

    var status: [String: Any] {
        var list: [[String: Any]] = []
        for (id, d) in devices {
            let services: [[String: Any]] = d.services.map { s in
                ["uuid": s.uuid, "characteristics": s.chars.map { c in
                    ["uuid": c.uuid, "props": c.props, "streaming": isStreaming(id, s.uuid, c.uuid)] as [String: Any]
                }] as [String: Any]
            }
            var e: [String: Any] = ["id": id.uuidString, "name": d.name, "state": d.state, "services": services]
            if let v = d.rssi { e["rssi"] = v }
            list.append(e)
        }
        var s: [String: Any] = ["devices": list, "scanning": scanning, "sent": sent, "dropped": dropped,
                                "upload_failures": failures]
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
        devices[Self.simID]?.services = [
            Service(uuid: "180D", chars: [Char(uuid: "2A37", props: ["notify"])]),
            Service(uuid: "180F", chars: [Char(uuid: "2A19", props: ["read", "notify"])]),
        ]
        message = "Connected to Simulated sensor. Switch on a characteristic to stream it."
        simRestart()
        push(force: true)
    }

    /// One timer feeds every switched-on simulated characteristic, encoded as a
    /// real device would send it.
    private func simRestart() {
        simTimer?.invalidate()
        simTimer = nil
        guard devices[Self.simID]?.state == "connected", !(streams[Self.simID.uuidString] ?? []).isEmpty else { push(force: true); return }
        var t = 0.0
        simTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            guard let self else { return }
            t += 1
            if self.isStreaming(Self.simID, "180D", "2A37") {
                let bpm = 110 + 30 * sin(t / 20)
                let raw = UInt16((60.0 / bpm) * 1024)
                self.reading(Self.simID, service: "180D", characteristic: "2A37",
                             data: Data([0x16, UInt8(bpm.rounded()), UInt8(raw & 0xff), UInt8(raw >> 8)]), via: "notify")
            }
            if self.isStreaming(Self.simID, "180F", "2A19") {
                self.reading(Self.simID, service: "180F", characteristic: "2A19", data: Data([87]), via: "notify")
            }
        }
        push(force: true)
    }
    #endif
}
