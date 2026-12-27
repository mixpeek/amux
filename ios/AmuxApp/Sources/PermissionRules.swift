import Foundation

/// The permissions the app uses, and the rules for their switches
/// (AppPermissions.swift does the asking). Foundation only, so the hostless
/// tests run the shipping code (PermissionRulesTests).
enum PermissionKind: String, CaseIterable, Identifiable {
    case location, motion, microphone, camera, photos, bluetooth, notifications, health
    var id: String { rawValue }

    var name: String {
        switch self {
        case .location: return "Location"
        case .motion: return "Motion & Fitness"
        case .microphone: return "Microphone"
        case .camera: return "Camera"
        case .photos: return "Add to Photos"
        case .bluetooth: return "Bluetooth"
        case .notifications: return "Notifications"
        case .health: return "Apple Health"
        }
    }

    var why: String {
        switch self {
        case .location: return "Where you are on the Map, on messages you attach it to, and in Location history."
        case .motion: return "Labels Location history as walking, cycling, driving or train."
        case .microphone: return "Recordings, dictation and voice conversations."
        case .camera: return "Your picture in teleprompter recordings."
        case .photos: return "Saves your teleprompter recordings."
        case .bluetooth: return "Live data from the devices you pick in the Bluetooth tab."
        case .notifications: return "Messages for you, and reminders. Turning this off clears reminders set on this device."
        case .health: return "Reads your Health data, only after you turn on its sync in Settings."
        }
    }

    /// Set while the owner has the switch off. iOS lets no app give a permission
    /// back, so Off is the app's own: every use of the permission checks it.
    var offKey: String { "permissionOff." + rawValue }

    func allowed(in d: UserDefaults = .standard) -> Bool { !d.bool(forKey: offKey) }
}

/// What iOS says about a permission.
enum PermissionState: String { case unknown, notAsked, granted, denied, unavailable }

enum PermissionRules {
    static let askedKey = "permissionsAsked"

    static func isOn(_ s: PermissionState, allowed: Bool) -> Bool { allowed && s == .granted }

    /// What the first launch still has to ask for: never answered, and never
    /// asked by us before. A permission added in a later version is asked for then.
    static func toAsk(_ states: [PermissionKind: PermissionState], asked: Set<String>) -> [PermissionKind] {
        PermissionKind.allCases.filter { states[$0] == .notAsked && !asked.contains($0.rawValue) }
    }

    enum TurnOn { case nothing, ask, openSettings }
    /// iOS shows its question once; after a No, only iOS Settings can turn it on.
    static func turnOn(_ s: PermissionState) -> TurnOn {
        switch s {
        case .notAsked: return .ask
        case .denied: return .openSettings
        default: return .nothing
        }
    }
}
