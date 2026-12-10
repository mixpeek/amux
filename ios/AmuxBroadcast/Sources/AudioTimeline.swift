import Foundation

/// Mixes the two audio streams ReplayKit hands a broadcast (the device's app
/// audio, which is the other side of a call, and the microphone) into ONE
/// mono track.
///
/// One track rather than two because a browser's <video> plays only the first
/// audio track, so a two-track file would play back with one side of the call
/// missing in the dashboard.
///
/// The two streams arrive as separate buffers with their own timestamps, at
/// their own rates, and either can stop (the mic button in the system sheet,
/// silence on the app side). So this places each buffer on a shared timeline
/// by timestamp and sums, rather than pairing buffers up. Frames nobody wrote
/// are silence. Pure arithmetic over [Float]; the AVFoundation conversion to
/// this rate lives in ScreenWriter.
struct AudioTimeline {
    let rate: Double
    /// Seconds (presentation time) of frame 0. The video's first frame.
    let origin: Double
    /// Frames already handed out. `pending` covers [emitted, emitted + count).
    private(set) var emitted: Int64 = 0
    private(set) var pending: [Float] = []
    /// Frames dropped because they arrived after their place was emitted.
    private(set) var lateFrames: Int64 = 0
    /// A buffer timestamped further ahead than this is treated as a clock
    /// jump and placed at the end instead, so one bad timestamp cannot
    /// allocate minutes of silence inside a 50 MB extension.
    var maxGapSeconds: Double = 10

    init(rate: Double, origin: Double) {
        self.rate = rate
        self.origin = origin
    }

    /// Sum `samples` (already at `rate`, mono) into the timeline at `seconds`.
    mutating func add(_ samples: [Float], at seconds: Double, gain: Float = 1) {
        guard !samples.isEmpty else { return }
        var start = Int64(((seconds - origin) * rate).rounded())
        let end = emitted + Int64(pending.count)
        if start > end + Int64(maxGapSeconds * rate) { start = end }
        var from = 0
        if start < emitted {
            let skip = Int(min(Int64(samples.count), emitted - start))
            lateFrames += Int64(skip)
            from = skip
            start = emitted
        }
        guard from < samples.count else { return }
        let offset = Int(start - emitted)
        let need = offset + (samples.count - from)
        if need > pending.count { pending.append(contentsOf: repeatElement(0, count: need - pending.count)) }
        for i in from..<samples.count {
            pending[offset + i - from] += samples[i] * gain
        }
    }

    /// Hand out every frame before `seconds`, clipped to [-1, 1]. Returns the
    /// first frame's index and the samples, or nil when there is nothing yet.
    /// Frames before `seconds` that no source wrote come out as silence.
    mutating func drain(upTo seconds: Double) -> (startFrame: Int64, samples: [Float])? {
        // The epsilon keeps 0.6 s at 10 Hz from flooring to frame 5.
        let target = Int64(((seconds - origin) * rate + 1e-6).rounded(.down))
        guard target > emitted else { return nil }
        let count = Int(target - emitted)
        if count > pending.count { pending.append(contentsOf: repeatElement(0, count: count - pending.count)) }
        let out = pending[0..<count].map { max(-1, min(1, $0)) }
        pending.removeFirst(count)
        let start = emitted
        emitted = target
        return (start, out)
    }

    /// Everything written so far, for the end of the recording.
    mutating func drainAll() -> (startFrame: Int64, samples: [Float])? {
        guard !pending.isEmpty else { return nil }
        let end = origin + Double(emitted + Int64(pending.count)) / rate
        return drain(upTo: end + 0.5 / rate)
    }
}
