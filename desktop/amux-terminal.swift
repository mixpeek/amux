import Cocoa

// New Worker menu: create workers in the amux dashboard or in an iTerm
// terminal, and attach to running workers via iTerm.
//
// Two worker kinds:
//   - Scratch: ephemeral session for quick tasks, auto-named.
//   - Worker:  persistent, registered worker that shows in the workers list.
//
// Two destinations:
//   - amux (the dashboard UI, existing flow via #new=work|worker)
//   - iTerm (opens a terminal window with amux exec + attach)
//
// iTerm terminals ask the server's helper model for a name
// (POST /api/suggest-name), falling back to a deterministic name when the
// model is unavailable. Remote terminals use `amux-remote` through a saved
// SSH remote.

struct RemoteInfo {
    let name: String
    let host: String
    let isDefault: Bool
}

enum TerminalKind: String {
    case scratch
    case worker
}

enum TerminalTarget {
    case local
    case remote(String)
}

final class WorkerMenu: NSObject {
    weak var app: AppDelegate?
    private var cachedRemotes: [RemoteInfo] = []
    private var cachedWorkers: [String] = []
    private var lastFetched = Date.distantPast
    private var remoteMenuDelegates: [RemoteAttachMenuDelegate] = []

    init(app: AppDelegate) {
        self.app = app
    }

    // MARK: - build the unified "New Worker" submenu

    func buildSubmenu(source: String) -> NSMenu {
        let m = NSMenu(title: "New Worker")
        m.autoenablesItems = false

        // Scratch: two destinations
        let scratchItem = NSMenuItem(title: "Scratch", action: nil, keyEquivalent: "")
        scratchItem.isEnabled = true
        let scratchSub = NSMenu(title: "Scratch")
        scratchSub.autoenablesItems = false

        let scratchUI = NSMenuItem(title: "in amux", action: #selector(scratchInAmux(_:)), keyEquivalent: "")
        scratchUI.target = self
        scratchUI.identifier = NSUserInterfaceItemIdentifier("new_worker." + source)
        scratchUI.toolTip = "Open in the amux dashboard"
        scratchSub.addItem(scratchUI)

        let scratchTerm = NSMenuItem(title: "in iTerm", action: #selector(scratchInITerm(_:)), keyEquivalent: "")
        scratchTerm.target = self
        scratchTerm.toolTip = "Open an iTerm window"
        scratchSub.addItem(scratchTerm)

        scratchItem.submenu = scratchSub
        m.addItem(scratchItem)

        // Worker: two destinations
        let workerItem = NSMenuItem(title: "Permanent Worker", action: nil, keyEquivalent: "")
        workerItem.isEnabled = true
        let workerSub = NSMenu(title: "Permanent Worker")
        workerSub.autoenablesItems = false

        let workerUI = NSMenuItem(title: "in amux", action: #selector(workerInAmux(_:)), keyEquivalent: "")
        workerUI.target = self
        workerUI.identifier = NSUserInterfaceItemIdentifier("new_worker." + source)
        workerUI.toolTip = "Open in the amux dashboard"
        workerSub.addItem(workerUI)

        let workerTerm = NSMenuItem(title: "in iTerm", action: #selector(workerInITerm(_:)), keyEquivalent: "")
        workerTerm.target = self
        workerTerm.toolTip = "Open an iTerm window"
        workerSub.addItem(workerTerm)

        workerItem.submenu = workerSub
        m.addItem(workerItem)

        // Remote options (iTerm only, populated async)
        refreshRemotesIfStale()
        if !cachedRemotes.isEmpty {
            m.addItem(.separator())
            for r in cachedRemotes {
                let label = r.isDefault ? "\(r.name) (\(r.host))" : "\(r.name)"
                let sub = NSMenu(title: label)
                sub.autoenablesItems = false

                let rs = NSMenuItem(title: "Scratch", action: #selector(newRemoteScratch(_:)), keyEquivalent: "")
                rs.target = self
                rs.representedObject = r.name
                rs.toolTip = "Ephemeral session on \(r.host)"
                sub.addItem(rs)

                let rw = NSMenuItem(title: "Permanent Worker", action: #selector(newRemoteWorker(_:)), keyEquivalent: "")
                rw.target = self
                rw.representedObject = r.name
                rw.toolTip = "Persistent worker on \(r.host)"
                sub.addItem(rw)

                let item = NSMenuItem(title: "Remote: \(label)", action: nil, keyEquivalent: "")
                item.submenu = sub
                item.isEnabled = true
                m.addItem(item)
            }
        }

        // Attach to running workers (iTerm)
        m.addItem(.separator())
        let attachItem = NSMenuItem(title: "Attach in iTerm", action: nil, keyEquivalent: "")
        attachItem.isEnabled = true
        attachItem.submenu = buildAttachMenu()
        m.addItem(attachItem)

        return m
    }

    private func buildAttachMenu() -> NSMenu {
        let m = NSMenu(title: "Attach in iTerm")
        m.autoenablesItems = false
        remoteMenuDelegates.removeAll()
        refreshWorkersIfStale()
        if cachedWorkers.isEmpty {
            let empty = NSMenuItem(title: "No running workers", action: nil, keyEquivalent: "")
            empty.isEnabled = false
            m.addItem(empty)
        } else {
            for name in cachedWorkers {
                let it = NSMenuItem(title: name, action: #selector(attachWorker(_:)), keyEquivalent: "")
                it.target = self
                it.representedObject = name
                m.addItem(it)
            }
        }
        if !cachedRemotes.isEmpty {
            m.addItem(.separator())
            for r in cachedRemotes {
                let label = "Remote: \(r.name)"
                let it = NSMenuItem(title: label, action: #selector(attachRemoteMenu(_:)), keyEquivalent: "")
                it.target = self
                it.representedObject = r.name
                it.isEnabled = true
                let sub = NSMenu(title: label)
                sub.autoenablesItems = false
                let placeholder = NSMenuItem(title: "Loading\u{2026}", action: nil, keyEquivalent: "")
                placeholder.isEnabled = false
                sub.addItem(placeholder)
                let delegate = RemoteAttachMenuDelegate(workerMenu: self, remote: r.name)
                remoteMenuDelegates.append(delegate)
                sub.delegate = delegate
                it.submenu = sub
                m.addItem(it)
            }
        }
        return m
    }

    // MARK: - amux UI actions (open in dashboard)

    @objc func scratchInAmux(_ sender: NSMenuItem) {
        let source = sender.identifier?.rawValue.replacingOccurrences(of: "new_worker.", with: "") ?? "menu"
        app?.openNewWorker("work", source: source)
    }

    @objc func workerInAmux(_ sender: NSMenuItem) {
        let source = sender.identifier?.rawValue.replacingOccurrences(of: "new_worker.", with: "") ?? "menu"
        app?.openNewWorker("worker", source: source)
    }

    // MARK: - iTerm actions

    @objc func scratchInITerm(_ sender: Any?) {
        createTerminal(kind: .scratch, target: .local)
    }

    @objc func workerInITerm(_ sender: Any?) {
        createTerminal(kind: .worker, target: .local)
    }

    @objc func newRemoteScratch(_ sender: NSMenuItem) {
        guard let remote = sender.representedObject as? String else { return }
        createTerminal(kind: .scratch, target: .remote(remote))
    }

    @objc func newRemoteWorker(_ sender: NSMenuItem) {
        guard let remote = sender.representedObject as? String else { return }
        createTerminal(kind: .worker, target: .remote(remote))
    }

    @objc func attachWorker(_ sender: NSMenuItem) {
        guard let name = sender.representedObject as? String else { return }
        openITerm(command: attachCommand(name: name, target: .local))
    }

    @objc func attachRemoteMenu(_ sender: NSMenuItem) {
        // submenu handles it
    }

    func attachRemoteWorker(name: String, remote: String) {
        openITerm(command: attachCommand(name: name, target: .remote(remote)))
    }

    // MARK: - iTerm create flow

    private static func fallbackName(kind: TerminalKind) -> String {
        let ts = Int(Date().timeIntervalSince1970) % 100000
        return kind == .scratch ? "scratch-\(ts)" : "worker-\(ts)"
    }

    private func createTerminal(kind: TerminalKind, target: TerminalTarget) {
        dlog("verdict=terminal_create kind=\(kind.rawValue) target=\(targetLabel(target))")

        // A scratch terminal on this Mac is a Home Work terminal, the same one Scratch > in amux
        // starts, so it shows under Home > Work wherever it was opened (owner, 2026-12-26: "they
        // should show up in the scratch amux list even if i created it in dock -> iterm").
        // `amux exec` made an ordinary worker, which Home > Work never lists.
        if kind == .scratch, case .local = target {
            startHomeWork { [weak self] name in
                guard let self = self else { return }
                if let name = name {
                    dlog("verdict=terminal_home_work name=\(name)")
                    self.openITerm(command: self.attachCommand(name: name, target: target))
                } else {
                    dlog("verdict=terminal_home_work_failed fallback=exec")
                    self.createNamedTerminal(kind: kind, target: target)
                }
            }
            return
        }
        createNamedTerminal(kind: kind, target: target)
    }

    /// `POST /api/work` with no task: a blank Home Work terminal, named "Terminal" until its
    /// first message. Answers its id, or nil when the server did not start one.
    private func startHomeWork(completion: @escaping (String?) -> Void) {
        guard let base = app?.serverURL else {
            completion(nil)
            return
        }
        var req = URLRequest(url: base.appendingPathComponent("/api/work"))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try? JSONSerialization.data(withJSONObject: ["text": "", "request_id": UUID().uuidString])
        req.timeoutInterval = 30
        let session = URLSession(configuration: .ephemeral, delegate: TrustLocalDelegate(), delegateQueue: nil)
        session.dataTask(with: req) { data, resp, error in
            DispatchQueue.main.async {
                let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
                guard let data = data, error == nil, (200..<300).contains(code),
                      let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      let name = json["name"] as? String, !name.isEmpty else {
                    dlog("verdict=terminal_home_work_refused status=\(code)")
                    completion(nil)
                    return
                }
                completion(name)
            }
        }.resume()
    }

    private func createNamedTerminal(kind: TerminalKind, target: TerminalTarget) {
        suggestName(kind: kind) { [weak self] suggested in
            guard let self = self else { return }
            let name = suggested ?? Self.fallbackName(kind: kind)
            if suggested == nil {
                dlog("verdict=terminal_name_fallback name=\(name) kind=\(kind.rawValue)")
            } else {
                dlog("verdict=terminal_name_chosen name=\(name) kind=\(kind.rawValue)")
            }

            let execCmd: String
            switch target {
            case .local:
                execCmd = "amux exec \(Self.shellQuote(name))"
            case .remote(let remote):
                execCmd = "amux remote -r \(Self.shellQuote(remote)) exec \(Self.shellQuote(name))"
            }

            let attachCmd = self.attachCommand(name: name, target: target)
            let combined = "\(execCmd) 2>/dev/null; \(attachCmd)"
            self.openITerm(command: combined)
        }
    }

    private func attachCommand(name: String, target: TerminalTarget) -> String {
        switch target {
        case .local:
            return "amux attach \(Self.shellQuote(name)); exec $SHELL -l"
        case .remote(let remote):
            return "amux remote -r \(Self.shellQuote(remote)) attach \(Self.shellQuote(name)); exec $SHELL -l"
        }
    }

    // MARK: - name suggestion

    private func suggestName(kind: TerminalKind, completion: @escaping (String?) -> Void) {
        guard let base = app?.serverURL else {
            completion(nil)
            return
        }
        var req = URLRequest(url: base.appendingPathComponent("/api/suggest-name"))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try? JSONSerialization.data(withJSONObject: ["kind": kind.rawValue])
        req.timeoutInterval = 15
        let session = URLSession(configuration: .ephemeral, delegate: TrustLocalDelegate(), delegateQueue: nil)
        session.dataTask(with: req) { data, _, error in
            DispatchQueue.main.async {
                guard let data = data, error == nil,
                      let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      let name = json["name"] as? String, !name.isEmpty else {
                    completion(nil)
                    return
                }
                completion(name)
            }
        }.resume()
    }

    // MARK: - iTerm

    func openITerm(command: String) {
        let wrapper = "/tmp/amux-iterm-\(ProcessInfo.processInfo.processIdentifier)-\(Int(Date().timeIntervalSince1970)).sh"
        Self.cleanOldWrappers()
        do {
            let body = "#!/bin/bash -l\n" + command + "\nrm -f " + Self.shellQuote(wrapper) + "\n"
            try body.write(toFile: wrapper, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: wrapper)
        } catch {
            dlog("verdict=terminal_iterm_failed reason=wrapper_write error=\(error)")
            return
        }
        let escaped = wrapper.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        let script = """
        tell application "iTerm"
            activate
            set w to (create window with default profile command "\(escaped)")
        end tell
        """
        dlog("verdict=terminal_iterm_open")
        DispatchQueue.global(qos: .userInitiated).async {
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
            proc.arguments = ["-e", script]
            proc.standardOutput = FileHandle.nullDevice
            proc.standardError = FileHandle.nullDevice
            try? proc.run()
            proc.waitUntilExit()
            if proc.terminationStatus != 0 {
                dlog("verdict=terminal_iterm_failed exit=\(proc.terminationStatus)")
            }
        }
    }

    private static func cleanOldWrappers() {
        let fm = FileManager.default
        let prefix = "amux-iterm-"
        let cutoff = Date().addingTimeInterval(-300)
        guard let files = try? fm.contentsOfDirectory(atPath: "/tmp") else { return }
        for f in files where f.hasPrefix(prefix) && f.hasSuffix(".sh") {
            let path = "/tmp/" + f
            if let attrs = try? fm.attributesOfItem(atPath: path),
               let mod = attrs[.modificationDate] as? Date, mod < cutoff {
                try? fm.removeItem(atPath: path)
            }
        }
    }

    // MARK: - remote/worker list refresh

    private func refreshRemotesIfStale() {
        guard -lastFetched.timeIntervalSinceNow > 30, let base = app?.serverURL else { return }
        lastFetched = Date()
        var req = URLRequest(url: base.appendingPathComponent("/api/remotes"))
        req.timeoutInterval = 5
        let session = URLSession(configuration: .ephemeral, delegate: TrustLocalDelegate(), delegateQueue: nil)
        let sem = DispatchSemaphore(value: 0)
        var fetched: [RemoteInfo]?
        session.dataTask(with: req) { data, _, _ in
            defer { sem.signal() }
            guard let data = data,
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let remotes = json["remotes"] as? [[String: Any]] else { return }
            fetched = remotes.compactMap { r -> RemoteInfo? in
                guard let name = r["name"] as? String else { return nil }
                return RemoteInfo(
                    name: name,
                    host: (r["host"] as? String) ?? "",
                    isDefault: (r["default"] as? Bool) ?? false
                )
            }
        }.resume()
        _ = sem.wait(timeout: .now() + 2)
        if let fetched = fetched { cachedRemotes = fetched }
    }

    private func refreshWorkersIfStale() {
        guard let base = app?.serverURL else { return }
        var req = URLRequest(url: base.appendingPathComponent("/api/sessions"))
        req.timeoutInterval = 5
        let session = URLSession(configuration: .ephemeral, delegate: TrustLocalDelegate(), delegateQueue: nil)
        let sem = DispatchSemaphore(value: 0)
        var fetched: [String]?
        session.dataTask(with: req) { data, _, _ in
            defer { sem.signal() }
            guard let data = data,
                  let sessions = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else { return }
            fetched = sessions
                .filter { ($0["status"] as? String) == "running" }
                .compactMap { $0["name"] as? String }
                .sorted()
        }.resume()
        _ = sem.wait(timeout: .now() + 2)
        if let fetched = fetched { cachedWorkers = fetched }
    }

    // MARK: - util

    private func targetLabel(_ target: TerminalTarget) -> String {
        switch target {
        case .local: return "local"
        case .remote(let r): return "remote:\(r)"
        }
    }

    static func shellQuote(_ s: String) -> String {
        if s.allSatisfy({ $0.isLetter || $0.isNumber || "-_.".contains($0) }) { return s }
        return "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }
}

private class TrustLocalDelegate: NSObject, URLSessionDelegate {
    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        answerServerTrust(challenge, surface: "terminal") { d, c in completionHandler(d, c) }
    }
}

private class RemoteAttachMenuDelegate: NSObject, NSMenuDelegate {
    weak var workerMenu: WorkerMenu?
    let remote: String

    init(workerMenu: WorkerMenu, remote: String) {
        self.workerMenu = workerMenu
        self.remote = remote
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/bash")
        proc.arguments = ["-lc", "amux remote -r \(WorkerMenu.shellQuote(remote)) ls --running --names 2>/dev/null"]
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = FileHandle.nullDevice
        do {
            try proc.run()
        } catch {
            let err = NSMenuItem(title: "Could not reach remote", action: nil, keyEquivalent: "")
            err.isEnabled = false
            menu.addItem(err)
            return
        }
        let deadline = DispatchTime.now() + 10
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global(qos: .userInitiated).async {
            proc.waitUntilExit()
            done.signal()
        }
        if done.wait(timeout: deadline) == .timedOut {
            proc.terminate()
            let err = NSMenuItem(title: "Remote timed out", action: nil, keyEquivalent: "")
            err.isEnabled = false
            menu.addItem(err)
            return
        }
        let output = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        let workers = output.components(separatedBy: .newlines).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        if workers.isEmpty {
            let empty = NSMenuItem(title: "No running workers", action: nil, keyEquivalent: "")
            empty.isEnabled = false
            menu.addItem(empty)
        } else {
            for name in workers {
                let it = NSMenuItem(title: name, action: #selector(doAttach(_:)), keyEquivalent: "")
                it.target = self
                it.representedObject = name
                menu.addItem(it)
            }
        }
    }

    @objc func doAttach(_ sender: NSMenuItem) {
        guard let name = sender.representedObject as? String else { return }
        workerMenu?.attachRemoteWorker(name: name, remote: remote)
    }
}
