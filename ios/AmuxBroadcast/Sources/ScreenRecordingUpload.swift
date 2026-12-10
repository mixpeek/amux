import Foundation

/// The two server calls the screen recorder makes, shared by the broadcast
/// extension and the app. Kept out of AmuxClient so the share extension, which
/// also compiles AmuxClient, does not need the recorder's queue.
enum ScreenRecordingUpload {
    /// `POST /api/recordings/upload?...` with the movie as the body. Throws on
    /// anything but a 2xx, so the queue deletes the file only after one.
    static func upload(_ rec: PendingRecording, file: URL, server: URL) async throws {
        guard let url = ScreenRecordingQueue.uploadURL(server: server, recording: rec) else {
            throw AmuxClient.ClientError.malformed("could not build the recording upload URL")
        }
        _ = try await AmuxClient.uploadFile(file, to: url, contentType: "video/mp4", server: server)
    }

    /// `POST /api/recordings/screen/events`. Best effort: a failure is dropped
    /// and never holds up a recording or an upload.
    static func event(_ event: String, server: URL, reason: String? = nil, extra: [String: Any] = [:]) async {
        var body: [String: Any] = ["event": event, "source": "ios"]
        if let reason { body["reason"] = reason }
        for (k, v) in extra { body[k] = v }
        _ = try? await AmuxClient.postJSON(path: "api/recordings/screen/events", body: body, server: server)
    }
}
