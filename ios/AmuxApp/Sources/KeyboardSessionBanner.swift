import SwiftUI

/// Shown while a keyboard dictation session is on (KeyboardDictationHost):
/// the person opened amux from the amux keyboard and should go back to the
/// app they were typing in. Ending it here releases the microphone.
struct KeyboardSessionBanner: View {
    @ObservedObject var host = KeyboardDictationHost.shared

    var body: some View {
        if host.phase != .off {
            HStack(spacing: 10) {
                Image(systemName: host.phase == .recording ? "waveform" : "keyboard")
                VStack(alignment: .leading, spacing: 2) {
                    Text(host.phase == .recording ? "Listening for the amux keyboard" : "Keyboard dictation is on")
                        .font(.subheadline.weight(.semibold))
                    Text("Tap ◀ at the top left to go back to your app, then tap the mic. It turns off after a few idle minutes.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 4)
                Button("End") { host.end("owner") }
                    .buttonStyle(.bordered)
                    .frame(minWidth: 44, minHeight: 44)
            }
            .padding(12)
            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14))
            .padding(.horizontal, 12)
            .accessibilityIdentifier("keyboard-session-banner")
        } else if !host.lastError.isEmpty {
            Text("Keyboard dictation: \(host.lastError)")
                .font(.caption)
                .padding(10)
                .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
                .padding(.horizontal, 12)
        }
    }
}
