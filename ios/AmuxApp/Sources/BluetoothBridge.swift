// The Bluetooth tab's native side (owner, 2026-12-16: "It should just be a
// way to connect bluetooth devices and stream their shit locally ... no
// recorded session, just a place to send the feed in real time."). One file for
// the iPhone app and the Mac app (desktop/build-desktop.sh compiles it too).
//
// WKWebView has no Web Bluetooth, so the app holds the connection itself with
// Core Bluetooth. It works with ANY Bluetooth LE device: it scans, connects,
// discovers every service and characteristic, and subscribes to (or reads)
// whichever characteristics the person switches on in the tab. Each value is
// posted as RAW BYTES (hex) with its service and characteristic UUIDs to
// /api/bluetooth/readings; the server appends it to one bounded file
// (~/.amux/bluetooth/live.jsonl) and relays it to /api/bluetooth/live.
// Decoding (heart rate, battery, ...) happens on the server, so this file knows no
// device type. Posting natively, not from the page, keeps a stream going with
// the phone locked: `bluetooth-central` background mode wakes the app for every
// notification while the page's JavaScript sleeps.
//
// A device that is already connected (to the phone or the Mac, by the system or
// another app) streams without pairing it again: Core Bluetooth hands it over
// (retrieveConnectedPeripherals) and connect() joins the connection it has.
//
// The Mac app differs only where the system does: it posts through the app's
// own server connection, pushes to every page that asked, and lists its
// connected devices to the page (the server reads the paired ones from macOS).
//
// The page drives it through the `amuxBluetooth` message handler
// ({op: status|system|scan|stop_scan|connect|disconnect|subscribe|read}) and gets the
// whole state back through window._btNativeState(state). `connect` with
// all:true also switches on everything the device sends by itself.
//
// The simulator has no Bluetooth radio (Core Bluetooth reports .unsupported),
// so a Debug simulator build (and a Mac test copy under AMUX_DESKTOP_BT_SIM=1)
// lists one simulated device with a Heart Rate and a Battery service;
// everything after the radio (hex encoding, posting, the server and the page)
// is the shipping path.

import CoreBluetooth
import WebKit
#if os(iOS)
import AVFoundation
import UIKit
#else
import Cocoa
#endif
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

    /// Apple's own services on an iPhone, iPad or Mac (Continuity, Nearby,
    /// notifications, media). "Stream its data" leaves them alone: asking for
    /// one makes the other device show a pairing request. The person can still
    /// switch one on by hand.
    static let appleServices: Set<String> = ["D0611E78-BBB4-4591-A5F8-487910AE4366", "9FA480E0-4967-4542-9390-D343DC5D04AE",
        "7905F431-B5CE-4E99-A40F-4B1E122D00D0", "89D3502B-0F36-433A-8EF4-C502AD55F8DC"]

    /// What "Stream its data" switches on: everything the device sends by itself.
    static func autoStream(service: String, props: [String]) -> Bool {
        !appleServices.contains(service.uppercased()) && (props.contains("notify") || props.contains("indicate"))
    }

    /// The key a subscription is remembered under.
    static func streamKey(service: String, characteristic: String) -> String {
        service.uppercased() + "|" + characteristic.uppercased()
    }
}

final class BluetoothBridge: NSObject, CBCentralManagerDelegate, CBPeripheralDelegate {
    static let shared = BluetoothBridge()

    #if DEBUG && targetEnvironment(simulator)
    static let simulated = true
    #elseif os(macOS)
    static let simulated = desktopTestMode && ProcessInfo.processInfo.environment["AMUX_DESKTOP_BT_SIM"] == "1"
    #else
    static let simulated = false
    #endif
    #if os(macOS)
    // A test copy remembers no devices of the owner's and leaves none behind.
    private static let defaults: UserDefaults = desktopTestMode ? UserDefaults(suiteName: "com.amux.test.bluetooth.\(getpid())")! : .standard
    #else
    private static let defaults = UserDefaults.standard
    #endif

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
            guard let d = Self.defaults.data(forKey: Self.systemKey) else { return [] }
            return (try? JSONDecoder().decode([BluetoothParse.SystemDevice].self, from: d)) ?? []
        }
        set {
            do { Self.defaults.set(try JSONEncoder().encode(newValue), forKey: Self.systemKey) }
            catch { btLog.error("bluetooth_system_unsaved error=\(error.localizedDescription, privacy: .public)") }
        }
    }

    weak var webView: WKWebView?
    #if os(macOS)
    /// The app, for its server's address and token.
    weak var host: AppDelegate?
    /// Every page that has asked for Bluetooth (each tab is one).
    private let pages = NSHashTable<WKWebView>.weakObjects()
    private let http = URLSession(configuration: .ephemeral, delegate: InsecureDelegate(), delegateQueue: nil)
    private var awake: NSObjectProtocol?
    #endif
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
        /// False for a device that only broadcasts and takes no connection.
        var connectable = true
    }
    /// Devices whose every stream is to be switched on once they are discovered.
    private var streamAll: Set<UUID> = []
    private var devices: [UUID: Device] = [:]

    /// Devices the person connected: reconnected on launch and after a drop.
    private var wanted: Set<UUID> {
        get { Set((Self.defaults.stringArray(forKey: Self.wantedKey) ?? []).compactMap(UUID.init(uuidString:))) }
        set { Self.defaults.set(newValue.map(\.uuidString), forKey: Self.wantedKey) }
    }
    /// Characteristics switched on, per device: resubscribed after a reconnect.
    private var streams: [String: [String]] {
        get { Self.defaults.dictionary(forKey: Self.streamsKey) as? [String: [String]] ?? [:] }
        set { Self.defaults.set(newValue, forKey: Self.streamsKey) }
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
    /// Add device was pressed before the radio was ready (it is starting, or the
    /// permission prompt is up): the scan starts when it is.
    private var scanWhenReady = false
    private var scanStop: DispatchWorkItem?

    private var buffer: [[String: Any]] = []
    private var uploading = false
    private var lastFlush: Double = 0
    private var failures = 0
    private var sent = 0
    private var dropped = 0
    private var lastPush: Double = 0
    private var pushPending = false

    private var simTimer: Timer?
    private static let simID = UUID(uuidString: "5A5A5A5A-0000-4000-8000-00000000BEEF")!

    #if os(iOS)
    private var source: String {
        "iphone-" + (UIDevice.current.identifierForVendor?.uuidString.prefix(8).lowercased() ?? "unknown")
    }
    private var serverReady: Bool { AmuxStore.serverURL != nil }
    @MainActor private func post(_ path: String, _ body: [String: Any]) async throws -> [String: Any] {
        guard let server = AmuxStore.serverURL else { throw BridgeError("no server is set") }
        return try await AmuxClient.postJSON(path: path, body: body, server: server)
    }
    #else
    private let source = "mac"
    private var serverReady: Bool { host?.serverURL != nil }
    /// On one kept connection: a new one per batch would add a TLS handshake to every reading.
    @MainActor private func post(_ path: String, _ body: [String: Any]) async throws -> [String: Any] {
        guard let host, let server = host.serverURL, let url = URL(string: normalized(server.absoluteString) + "/" + path) else {
            throw BridgeError("no server is set")
        }
        let token = await withCheckedContinuation { go in host.withAPIToken { go.resume(returning: $0) } }
        var req = URLRequest(url: url, timeoutInterval: 8)
        req.httpMethod = "POST"
        req.httpBody = try JSONSerialization.data(withJSONObject: body)
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if let token { req.setValue("Bearer " + token, forHTTPHeaderField: "Authorization") }
        let (data, resp) = try await reply(req)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        // A refused token is stale: the next post reads the dashboard's current one.
        if status == 401 || status == 403 { host.apiToken = nil }
        let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
        guard (200..<300).contains(status) else { throw BridgeError(obj["error"] as? String ?? "HTTP \(status)") }
        return obj
    }
    private func reply(_ req: URLRequest) async throws -> (Data, URLResponse) {
        try await withCheckedThrowingContinuation { go in
            http.dataTask(with: req) { data, resp, err in
                if let data, let resp { go.resume(returning: (data, resp)) } else { go.resume(throwing: err ?? BridgeError("no answer")) }
            }.resume()
        }
    }

    /// At launch. Core Bluetooth starts here only when a device was connected
    /// before, so the permission prompt waits for the tab.
    func setUp(host: AppDelegate) {
        self.host = host
        if !wanted.isEmpty { ensureCentral() }
    }

    func handle(_ body: [String: Any], from page: WKWebView) {
        pages.add(page)
        handle(body)
    }

    /// Streams keep flowing with every window hidden: without this, App Nap
    /// slows a hidden app down. The Mac itself still sleeps as usual.
    private func stayAwake() {
        let want = !streams.isEmpty
        if want, awake == nil {
            awake = ProcessInfo.processInfo.beginActivity(options: .userInitiatedAllowingIdleSystemSleep, reason: "Streaming Bluetooth data")
        } else if !want, let a = awake {
            ProcessInfo.processInfo.endActivity(a)
            awake = nil
        }
    }
    #endif

    struct BridgeError: LocalizedError {
        let errorDescription: String?
        init(_ why: String) { errorDescription = why }
    }

    #if os(iOS)
    func setUp(webView: WKWebView) {
        self.webView = webView
        // A device the owner connected before reconnects on launch, without
        // waiting for the tab to be opened again.
        if !wanted.isEmpty { ensureCentral() }
        if Self.defaults.bool(forKey: Self.systemOnKey) { watchSystem() }
    }
    #endif

    #if os(iOS)
    private static let switchedOff = "Bluetooth is off for Amux. Turn it on in the app's Settings > Permissions."

    /// Settings > Permissions > Bluetooth. Off lets go of every device and the
    /// radio; the devices are remembered, so On reconnects them.
    func switched(on: Bool) {
        if on {
            message = nil
            if !wanted.isEmpty { ensureCentral() }
            if Self.defaults.bool(forKey: Self.systemOnKey) { watchSystem() }
        } else {
            scanStop?.cancel()
            scanning = false
            scanWhenReady = false
            central?.stopScan()
            for (id, p) in peripherals { central?.cancelPeripheralConnection(p); devices[id]?.state = "disconnected" }
            central?.delegate = nil
            central = nil
            peripherals = [:]
            systemTimer?.invalidate()
            systemTimer = nil
            message = Self.switchedOff
            flush()
        }
        push(force: true)
    }
    #endif

    /// Start keeping the list: from the first time the tab is opened (which is
    /// when iOS asks for Bluetooth), and on every launch after.
    private func watchSystem() {
        Self.defaults.set(true, forKey: Self.systemOnKey)
        ensureCentral()
        #if os(iOS)
        if routeObserver == nil {
            routeObserver = NotificationCenter.default.addObserver(forName: AVAudioSession.routeChangeNotification,
                                                                   object: nil, queue: .main) { [weak self] _ in self?.reportSystem() }
        }
        #endif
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
        #if os(iOS)
        let session = AVAudioSession.sharedInstance()
        let ports = session.currentRoute.outputs + session.currentRoute.inputs + (session.availableInputs ?? [])
        for port in ports where [.bluetoothA2DP, .bluetoothHFP, .bluetoothLE, .carAudio].contains(port.portType) {
            guard !out.contains(where: { $0.name == port.portName && !$0.le }) else { continue }
            out.append(.init(id: "audio:" + port.portName, name: port.portName,
                             kind: port.portType == .carAudio ? "Car" : "Audio", connected: true, le: false, lastSeen: ts))
        }
        #endif
        return out
    }

    #if os(macOS)
    /// The page shows these on the Mac's own list; the server has the paired ones.
    private func reportSystem() {
        let now = connectedNow()
        let ids = now.map(\.id)
        if ids != systemSent?.map(\.id) {
            btLog.info("bluetooth_system_connected devices=\(now.count, privacy: .public)")
            systemSent = now
            push()
        }
    }
    #else
    private func reportSystem() {
        let list = BluetoothParse.merge(known: systemKnown, now: connectedNow())
        // Sent when a device appears, goes or changes, not for a newer timestamp.
        let same: ([BluetoothParse.SystemDevice]) -> [BluetoothParse.SystemDevice] = {
            $0.map { var d = $0; d.lastSeen = 0; return d }.sorted { $0.id < $1.id }
        }
        systemKnown = list
        if let sentList = systemSent, same(sentList) == same(list) { return }
        guard serverReady else { return }
        systemSent = list
        let body: [String: Any] = ["name": UIDevice.current.name, "devices": list.map(\.json)]
        Task { @MainActor in
            do {
                let reply = try await post("api/bluetooth/system", body)
                guard reply["ok"] as? Bool == true else { throw BridgeError(reply["error"] as? String ?? "not saved") }
                btLog.info("bluetooth_system_reported devices=\(list.count, privacy: .public)")
            } catch {
                systemSent = nil   // again at the next look
                btLog.error("bluetooth_system_report_failed error=\(error.localizedDescription, privacy: .public)")
            }
        }
    }
    #endif

    /// Created on first use so the Bluetooth permission prompt appears when
    /// the owner opens the Bluetooth tab, not when the app launches.
    private func ensureCentral() {
        guard central == nil, !Self.simulated else { return }
        #if os(iOS)
        guard PermissionKind.bluetooth.allowed() else { message = Self.switchedOff; return }
        let options = [CBCentralManagerOptionRestoreIdentifierKey: "io.amux.bluetooth"]
        #else
        let options: [String: Any]? = nil
        #endif
        central = CBCentralManager(delegate: self, queue: .main, options: options)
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
        case "connect": if let id { connect(id, all: body["all"] as? Bool ?? false) }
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
        if Self.simulated {
            if devices[Self.simID] == nil {
                devices[Self.simID] = Device(name: "Simulated sensor", rssi: -48, state: "found")
            }
            message = "Simulator: no Bluetooth radio, so one simulated device is listed."
            return
        }
        ensureCentral()
        guard let central, central.state == .poweredOn else {
            scanWhenReady = true
            btLog.info("bluetooth_scan_waiting state=\(self.central?.state.rawValue ?? -1, privacy: .public)")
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
    }

    private func stopScan() {
        scanWhenReady = false
        central?.stopScan()
        if scanning { message = "Scan finished: \(devices.count) device\(devices.count == 1 ? "" : "s") found." }
        scanning = false
        push(force: true)
    }

    private func connect(_ id: UUID, all: Bool) {
        if all { streamAll.insert(id) }
        var w = wanted
        w.insert(id)
        wanted = w
        if Self.simulated { simConnect(); return }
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
        streamAll.remove(id)
        var all = streams
        all[id.uuidString] = nil
        streams = all
        if Self.simulated { simTimer?.invalidate(); simTimer = nil; devices[id]?.state = "disconnected"; flush(); return }
        // Only this app lets go: a connection the system or another app holds stays up.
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
        if Self.simulated { simRestart(); return }
        guard let p = peripherals[id], let c = characteristic(id, service: service, characteristic: ch) else {
            message = "That characteristic is not available until the device is connected."
            return
        }
        p.setNotifyValue(on, for: c)
    }

    private func read(_ id: UUID, service: String, characteristic ch: String) {
        if Self.simulated { reading(id, service: service, characteristic: ch, data: Data([87]), via: "read"); return }
        guard let p = peripherals[id], let c = characteristic(id, service: service, characteristic: ch) else { return }
        p.readValue(for: c)
    }

    private func stateMessage() -> String {
        #if os(iOS)
        if !PermissionKind.bluetooth.allowed() { return Self.switchedOff }
        #endif
        switch central?.state {
        case .poweredOff: return "Bluetooth is off. Turn it on in Control Center."
        #if os(macOS)
        case .unauthorized: return "Amux is not allowed to use Bluetooth. Turn on Amux in System Settings > Privacy & Security > Bluetooth."
        #else
        case .unauthorized: return "Amux is not allowed to use Bluetooth. Allow it in iOS Settings > Apps > Amux."
        #endif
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
            if scanWhenReady { scanWhenReady = false; scan() }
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
        if let c = advertisementData[CBAdvertisementDataIsConnectable] as? NSNumber { d.connectable = c.boolValue }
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
        if streamAll.contains(p.identifier) {
            let sid = s.uuid.uuidString
            for c in chars where BluetoothParse.autoStream(service: sid, props: BluetoothParse.props(c.properties)) {
                setStreaming(p.identifier, sid, c.uuid.uuidString, true)
                // Its value now; a battery or a setting may not change for hours.
                if c.properties.contains(.read) { p.readValue(for: c) }
            }
            if p.services?.allSatisfy({ $0.characteristics != nil }) ?? true {
                streamAll.remove(p.identifier)
                let n = streams[p.identifier.uuidString]?.count ?? 0
                btLog.info("bluetooth_stream_all streams=\(n, privacy: .public)")
                message = n > 0 ? "Streaming \(n) value\(n == 1 ? "" : "s") from \(devices[p.identifier]?.name ?? "the device")."
                    : "\(devices[p.identifier]?.name ?? "The device") is connected but sends nothing by itself. Open it to read a value."
            }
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
        if let error {
            // Without this a refused read posted the last value again, or nothing at all.
            btLog.error("bluetooth_read_failed char=\(c.uuid.uuidString, privacy: .public) error=\(error.localizedDescription, privacy: .public)")
            message = "Could not read \(c.uuid): \(error.localizedDescription)"
            push(force: true)
            return
        }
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
        // Posted at once; what arrives while a post is out goes in the next one,
        // sent when that returns. No timer, which would not fire in the background.
        if ts - lastFlush >= Self.flushInterval(failures: failures) { flush() }
    }

    /// No wait while posts succeed; backs off to 30 s while the server is unreachable.
    static func flushInterval(failures: Int) -> Double { min(30, Double(failures)) }

    /// Live means now: a batch the server did not take is dropped and counted,
    /// never replayed later as if it were current.
    private func flush() {
        guard !uploading, !buffer.isEmpty, serverReady else { return }
        uploading = true
        lastFlush = Date().timeIntervalSince1970
        let batch = buffer
        buffer.removeAll()
        let body: [String: Any] = ["source": source, "readings": batch]
        #if os(iOS)
        var task: UIBackgroundTaskIdentifier = .invalid
        task = UIApplication.shared.beginBackgroundTask(withName: "bluetooth-upload") {
            UIApplication.shared.endBackgroundTask(task)
        }
        #endif
        Task { @MainActor in
            defer {
                uploading = false
                if failures == 0 { flush() }   // what arrived meanwhile
                #if os(iOS)
                UIApplication.shared.endBackgroundTask(task)
                #endif
            }
            do {
                let reply = try await post("api/bluetooth/readings", body)
                guard reply["ok"] as? Bool == true else {
                    throw BridgeError(reply["error"] as? String ?? "not relayed")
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
            var e: [String: Any] = ["id": id.uuidString, "name": d.name, "state": d.state, "services": services, "connectable": d.connectable]
            if let v = d.rssi { e["rssi"] = v }
            list.append(e)
        }
        var s: [String: Any] = ["devices": list, "scanning": scanning, "sent": sent, "dropped": dropped,
                                "upload_failures": failures]
        if let m = message { s["message"] = m }
        #if os(macOS)
        s["connected"] = (systemSent ?? []).map(\.json)
        #endif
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
        #if os(iOS)
        guard UIApplication.shared.applicationState != .background, let webView else { return }
        let to = [webView]
        #else
        stayAwake()
        let to = pages.allObjects
        #endif
        guard let data = try? JSONSerialization.data(withJSONObject: status),
              let json = String(data: data, encoding: .utf8) else { return }
        for wv in to { wv.evaluateJavaScript("window._btNativeState && window._btNativeState(\(json)); 0", completionHandler: nil) }
    }

    // MARK: - Simulator

    private func simConnect() {
        devices[Self.simID]?.state = "connected"
        devices[Self.simID]?.services = [
            Service(uuid: "180D", chars: [Char(uuid: "2A37", props: ["notify"])]),
            Service(uuid: "180F", chars: [Char(uuid: "2A19", props: ["read", "notify"])]),
        ]
        message = "Connected to Simulated sensor. Switch on a characteristic to stream it."
        if streamAll.remove(Self.simID) != nil {
            for s in devices[Self.simID]?.services ?? [] {
                for c in s.chars where BluetoothParse.autoStream(service: s.uuid, props: c.props) { setStreaming(Self.simID, s.uuid, c.uuid, true) }
            }
            message = "Streaming \(streams[Self.simID.uuidString]?.count ?? 0) values from Simulated sensor."
        }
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
}
