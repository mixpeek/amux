import SwiftUI

/// Settings > Apple Health (AMUX-8650): the switch, how much was read and
/// waits to upload, and when it last synced.
struct HealthSettingsSection: View {
    @ObservedObject private var health = HealthSync.shared

    var body: some View {
        Section {
            Toggle("Apple Health", isOn: Binding(get: { health.enabled }, set: { health.setEnabled($0) }))
                .accessibilityIdentifier("healthSyncToggle")
                .disabled(!health.available)
            LabeledContent("Samples read", value: "\(health.readCount)")
                .accessibilityIdentifier("healthRead")
            LabeledContent("Waiting to upload", value: "\(health.pending)")
                .accessibilityIdentifier("healthPending")
            LabeledContent("Last upload", value: relative(health.lastUpload))
            if let err = health.lastError {
                Text(err).font(.footnote).foregroundStyle(.red)
            }
            if health.enabled {
                Button(health.syncing ? "Syncing…" : "Sync now") { Task { await health.sync(why: "button") } }
                    .disabled(health.syncing)
            }
        } header: {
            Text("Apple Health")
        } footer: {
            Text("Reads everything Health lets an app read (activity, heart, sleep, workouts, body, nutrition, hearing, vitals, symptoms, cycle and mood) and saves it only on your own amux server, as files in its health folder. Only the workers you allow in Connectors > Apple Health can read them (gainz by default). amux never writes to Health. Choose which kinds it may read in iOS Settings > Health > Data Access & Devices > amux.")
        }
    }

    private func relative(_ t: Double) -> String {
        guard t > 0 else { return "Never" }
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .short
        return f.localizedString(for: Date(timeIntervalSince1970: t), relativeTo: Date())
    }
}
