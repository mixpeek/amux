import AVFoundation
import CoreMedia
import ReplayKit

/// Writes a broadcast's samples to one .mp4: H.264 video plus ONE AAC track
/// holding app audio and the microphone mixed (AudioTimeline says why one).
///
/// Memory: the extension is killed around 50 MB, so nothing here holds more
/// than a fraction of a second of audio, video frames go straight to the
/// hardware encoder, and a frame the encoder is not ready for is dropped
/// rather than queued.
///
/// The movie is written in fragments (`movieFragmentInterval`), so if iOS
/// kills the extension mid-recording what already reached disk is still a
/// playable file, and the app uploads it (ScreenRecordingQueue.recoverStale).
final class ScreenWriter {
    static let audioRate: Double = 48_000
    /// Audio is held this long behind the newest timestamp before mixing, so
    /// a buffer from the slower source still lands in its place.
    static let audioLatency: Double = 0.5

    let url: URL
    private let writer: AVAssetWriter
    private var video: AVAssetWriterInput?
    private let audio: AVAssetWriterInput
    private var timeline: AudioTimeline?
    private var startTime: CMTime?
    private var newestAudio: Double = 0
    private var converters: [RPSampleBufferType: (format: AVAudioFormat, converter: AVAudioConverter)] = [:]
    private let outFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: ScreenWriter.audioRate,
                                          channels: 1, interleaved: false)!
    private let queue = DispatchQueue(label: "io.amux.broadcast.writer")
    private(set) var failure: String?
    private(set) var videoFrames = 0

    init(url: URL) throws {
        self.url = url
        try? FileManager.default.removeItem(at: url)
        writer = try AVAssetWriter(outputURL: url, fileType: .mp4)
        writer.shouldOptimizeForNetworkUse = false
        writer.movieFragmentInterval = CMTime(seconds: 4, preferredTimescale: 600)
        audio = AVAssetWriterInput(mediaType: .audio, outputSettings: [
            AVFormatIDKey: kAudioFormatMPEG4AAC,
            AVSampleRateKey: ScreenWriter.audioRate,
            AVNumberOfChannelsKey: 1,
            AVEncoderBitRateKey: 96_000,
        ])
        audio.expectsMediaDataInRealTime = true
    }

    /// Called on ReplayKit's thread; work is serialized on our own queue.
    func append(_ buffer: CMSampleBuffer, type: RPSampleBufferType) {
        queue.sync {
            guard failure == nil else { return }
            switch type {
            case .video: appendVideo(buffer)
            case .audioApp, .audioMic: appendAudio(buffer, type: type)
            @unknown default: break
            }
        }
    }

    private func fail(_ why: String) {
        if failure == nil { failure = why }
    }

    private func appendVideo(_ buffer: CMSampleBuffer) {
        guard CMSampleBufferDataIsReady(buffer), let px = CMSampleBufferGetImageBuffer(buffer) else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(buffer)
        if video == nil {
            // The first frame sets the size, the orientation and time zero.
            let w = CVPixelBufferGetWidth(px) & ~1
            let h = CVPixelBufferGetHeight(px) & ~1
            let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
                AVVideoCodecKey: AVVideoCodecType.h264,
                AVVideoWidthKey: w,
                AVVideoHeightKey: h,
                AVVideoCompressionPropertiesKey: [
                    AVVideoAverageBitRateKey: min(8_000_000, max(2_000_000, w * h * 2)),
                    AVVideoProfileLevelKey: AVVideoProfileLevelH264HighAutoLevel,
                    AVVideoExpectedSourceFrameRateKey: 30,
                    AVVideoMaxKeyFrameIntervalKey: 60,
                ],
            ])
            input.expectsMediaDataInRealTime = true
            input.transform = Self.transform(for: buffer)
            guard writer.canAdd(input), writer.canAdd(audio) else {
                fail("the movie writer refused its tracks")
                return
            }
            writer.add(input)
            writer.add(audio)
            guard writer.startWriting() else {
                fail("the movie writer could not start: \(writer.error?.localizedDescription ?? "unknown")")
                return
            }
            writer.startSession(atSourceTime: pts)
            video = input
            startTime = pts
            timeline = AudioTimeline(rate: Self.audioRate, origin: pts.seconds)
        }
        guard let input = video, writer.status == .writing else {
            if writer.status == .failed { fail("the movie writer failed: \(writer.error?.localizedDescription ?? "unknown")") }
            return
        }
        // A busy encoder drops this frame; queueing it would grow memory.
        if input.isReadyForMoreMediaData, input.append(buffer) { videoFrames += 1 }
    }

    /// The orientation ReplayKit tags each frame with, as a track transform,
    /// so a landscape recording plays back landscape.
    private static func transform(for buffer: CMSampleBuffer) -> CGAffineTransform {
        guard let n = CMGetAttachment(buffer, key: RPVideoSampleOrientationKey as CFString, attachmentModeOut: nil) as? NSNumber,
              let o = CGImagePropertyOrientation(rawValue: n.uint32Value) else { return .identity }
        switch o {
        case .left, .leftMirrored: return CGAffineTransform(rotationAngle: -.pi / 2)
        case .right, .rightMirrored: return CGAffineTransform(rotationAngle: .pi / 2)
        case .down, .downMirrored: return CGAffineTransform(rotationAngle: .pi)
        default: return .identity
        }
    }

    private func appendAudio(_ buffer: CMSampleBuffer, type: RPSampleBufferType) {
        // Audio before the first video frame has no place on the timeline yet.
        guard timeline != nil, let samples = convert(buffer, type: type) else { return }
        let at = CMSampleBufferGetPresentationTimeStamp(buffer).seconds
        timeline?.add(samples, at: at)
        newestAudio = max(newestAudio, at + Double(samples.count) / Self.audioRate)
        flushAudio(upTo: newestAudio - Self.audioLatency)
    }

    /// One source buffer to mono Float32 at 48 kHz. App audio often arrives
    /// as big-endian Int16 at 44.1 kHz and the mic as 48 kHz; the converter
    /// handles both, and is kept per source so its resampler state carries
    /// across buffers.
    private func convert(_ buffer: CMSampleBuffer, type: RPSampleBufferType) -> [Float]? {
        guard let desc = CMSampleBufferGetFormatDescription(buffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(desc) else { return nil }
        var asbd = asbdPtr.pointee
        guard let inFormat = AVAudioFormat(streamDescription: &asbd) else { return nil }
        let frames = AVAudioFrameCount(CMSampleBufferGetNumSamples(buffer))
        guard frames > 0, let inBuf = AVAudioPCMBuffer(pcmFormat: inFormat, frameCapacity: frames) else { return nil }
        inBuf.frameLength = frames
        guard CMSampleBufferCopyPCMDataIntoAudioBufferList(buffer, at: 0, frameCount: Int32(frames),
                                                           into: inBuf.mutableAudioBufferList) == noErr else { return nil }
        var entry = converters[type]
        if entry == nil || entry!.format != inFormat {
            guard let c = AVAudioConverter(from: inFormat, to: outFormat) else { return nil }
            c.downmix = true
            entry = (inFormat, c)
            converters[type] = entry
        }
        let cap = AVAudioFrameCount(Double(frames) * Self.audioRate / inFormat.sampleRate) + 64
        guard let outBuf = AVAudioPCMBuffer(pcmFormat: outFormat, frameCapacity: cap) else { return nil }
        var given = false
        var err: NSError?
        let status = entry!.converter.convert(to: outBuf, error: &err) { _, st in
            if given { st.pointee = .noDataNow; return nil }
            given = true
            st.pointee = .haveData
            return inBuf
        }
        guard status != .error, let ch = outBuf.floatChannelData else { return nil }
        return Array(UnsafeBufferPointer(start: ch[0], count: Int(outBuf.frameLength)))
    }

    private func flushAudio(upTo seconds: Double) {
        guard let chunk = timeline?.drain(upTo: seconds) else { return }
        writeAudio(chunk)
    }

    private func writeAudio(_ chunk: (startFrame: Int64, samples: [Float])) {
        guard writer.status == .writing, audio.isReadyForMoreMediaData, !chunk.samples.isEmpty,
              let start = startTime else { return }
        var asbd = AudioStreamBasicDescription(
            mSampleRate: Self.audioRate, mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 4, mFramesPerPacket: 1, mBytesPerFrame: 4,
            mChannelsPerFrame: 1, mBitsPerChannel: 32, mReserved: 0)
        var fmt: CMAudioFormatDescription?
        guard CMAudioFormatDescriptionCreate(allocator: kCFAllocatorDefault, asbd: &asbd, layoutSize: 0, layout: nil,
                                             magicCookieSize: 0, magicCookie: nil, extensions: nil,
                                             formatDescriptionOut: &fmt) == noErr, let fmt else { return }
        let bytes = chunk.samples.count * 4
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: bytes,
                                                 blockAllocator: kCFAllocatorDefault, customBlockSource: nil,
                                                 offsetToData: 0, dataLength: bytes, flags: 0,
                                                 blockBufferOut: &block) == noErr, let block else { return }
        let copied = chunk.samples.withUnsafeBytes { raw in
            CMBlockBufferReplaceDataBytes(with: raw.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: bytes)
        }
        guard copied == noErr else { return }
        let pts = CMTimeAdd(start, CMTime(value: chunk.startFrame, timescale: CMTimeScale(Self.audioRate)))
        var sample: CMSampleBuffer?
        guard CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: fmt,
            sampleCount: chunk.samples.count, presentationTimeStamp: pts,
            packetDescriptions: nil, sampleBufferOut: &sample) == noErr, let sample else { return }
        _ = audio.append(sample)
    }

    /// Finish the movie. Blocks until the file is closed or `timeout` passes;
    /// `broadcastFinished` must not return before the file is complete.
    /// Returns nil on success, or why it failed.
    func finish(timeout: TimeInterval = 15) -> String? {
        let done = DispatchSemaphore(value: 0)
        var result: String?
        queue.sync {
            if let tail = timeline?.drainAll() { writeAudio(tail) }
            guard video != nil, writer.status == .writing else {
                result = failure ?? (video == nil ? "no screen frames arrived" : "the movie writer was not writing")
                if writer.status == .writing { writer.cancelWriting() }
                done.signal()
                return
            }
            video?.markAsFinished()
            audio.markAsFinished()
            writer.finishWriting { [writer] in
                if writer.status != .completed {
                    result = "the movie writer could not finish: \(writer.error?.localizedDescription ?? "unknown")"
                }
                done.signal()
            }
        }
        if done.wait(timeout: .now() + timeout) == .timedOut {
            return "the movie writer did not finish within \(Int(timeout))s"
        }
        return failure ?? result
    }
}
