// The macOS check of the QuickTime AAC copies (CI only, `.github/workflows/ci.yml`, job `macos`).
// For each copy, AVFoundation must see one audio track with the expected channels at 48 kHz and
// decode the same PCM as from its source: the same samples, at the same times, to the same end,
// and at the same distance from the first video sample. m4a_full is the control (an ISO source).
// The raw files (a QuickTime entry kept under an ISO brand) are reported only.
//
// Usage: check DIR, where DIR holds the sources and the copies (`<stem>.av1.mp4`).

import AVFoundation
import CoreMedia
import Foundation

struct Fail: Error, CustomStringConvertible {
    let description: String
    init(_ s: String) { description = s }
}

/// One audio track decoded to 32-bit float interleaved PCM at 48 kHz, each buffer placed by its
/// output time. Times are in 48 kHz ticks.
struct Audio {
    var channels: Int
    var rate: Double
    var start: Int64
    var video: Int64?
    var pcm: [Float]
}

func ticks(_ t: CMTime) throws -> Int64 {
    guard t.isNumeric else { throw Fail("time \(t)") }
    return Int64((t.seconds * 48000).rounded())
}

/// The first presentation time of the video track, read without decoding.
func firstVideo(_ asset: AVURLAsset) async throws -> Int64? {
    guard let v = try await asset.loadTracks(withMediaType: .video).first else { return nil }
    let r = try AVAssetReader(asset: asset)
    let o = AVAssetReaderTrackOutput(track: v, outputSettings: nil)
    r.add(o)
    guard r.startReading() else { throw Fail("video reader: \(String(describing: r.error))") }
    var first: Int64?
    while let sb = o.copyNextSampleBuffer() {
        guard CMSampleBufferGetNumSamples(sb) > 0 else { continue }
        let t = try ticks(CMSampleBufferGetOutputPresentationTimeStamp(sb))
        first = min(first ?? t, t)
    }
    guard r.status == .completed else { throw Fail("video reader: \(String(describing: r.error))") }
    return first
}

func read(_ url: URL) async throws -> Audio {
    let asset = AVURLAsset(url: url)
    let tracks = try await asset.loadTracks(withMediaType: .audio)
    guard tracks.count == 1 else { throw Fail("\(tracks.count) audio tracks") }
    let formats = try await tracks[0].load(.formatDescriptions)
    guard formats.count == 1,
        let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(formats[0])?.pointee
    else { throw Fail("\(formats.count) audio formats") }
    let channels = Int(asbd.mChannelsPerFrame)
    var layout = AudioChannelLayout()
    layout.mChannelLayoutTag =
        channels == 6 ? kAudioChannelLayoutTag_MPEG_5_1_D : kAudioChannelLayoutTag_Stereo
    let settings: [String: Any] = [
        AVFormatIDKey: kAudioFormatLinearPCM,
        AVLinearPCMIsFloatKey: true,
        AVLinearPCMBitDepthKey: 32,
        AVLinearPCMIsNonInterleaved: false,
        AVLinearPCMIsBigEndianKey: false,
        AVSampleRateKey: 48000,
        AVNumberOfChannelsKey: channels,
        AVChannelLayoutKey: Data(bytes: &layout, count: MemoryLayout<AudioChannelLayout>.size),
    ]
    let reader = try AVAssetReader(asset: asset)
    let out = AVAssetReaderTrackOutput(track: tracks[0], outputSettings: settings)
    reader.add(out)
    guard reader.startReading() else { throw Fail("reader: \(String(describing: reader.error))") }
    var pcm = [Float]()
    var start: Int64?
    while let sb = out.copyNextSampleBuffer() {
        let n = CMSampleBufferGetNumSamples(sb)
        guard n > 0, let block = CMSampleBufferGetDataBuffer(sb) else { continue }
        let at = try ticks(CMSampleBufferGetOutputPresentationTimeStamp(sb))
        let s = start ?? at
        start = s
        guard at >= s else { throw Fail("a buffer before the first") }
        var buf = [Float](repeating: 0, count: n * channels)
        let status = buf.withUnsafeMutableBytes {
            CMBlockBufferCopyDataBytes(
                block, atOffset: 0, dataLength: $0.count, destination: $0.baseAddress!)
        }
        guard status == noErr else { throw Fail("block buffer \(status)") }
        let i = Int(at - s) * channels
        if pcm.count < i + buf.count {
            pcm += [Float](repeating: 0, count: i + buf.count - pcm.count)
        }
        pcm.replaceSubrange(i..<i + buf.count, with: buf)
    }
    guard reader.status == .completed, let s = start else {
        throw Fail("reader: \(String(describing: reader.error))")
    }
    return Audio(
        channels: channels, rate: asbd.mSampleRate, start: s, video: try await firstVideo(asset),
        pcm: pcm)
}

func channel(_ a: Audio, _ c: Int) -> [UInt32] {
    stride(from: c, to: a.pcm.count, by: a.channels).map { a.pcm[$0].bitPattern }
}

/// The copy `c` against its source `s`.
func same(_ s: Audio, _ c: Audio) throws {
    guard s.channels == c.channels else { throw Fail("channels \(s.channels) \(c.channels)") }
    guard s.start == c.start else { throw Fail("start \(s.start) \(c.start)") }
    if let sv = s.video, let cv = c.video, s.start - sv != c.start - cv {
        throw Fail("audio minus video \(s.start - sv) \(c.start - cv)")
    }
    guard s.pcm.count == c.pcm.count else {
        throw Fail("end \(s.pcm.count / s.channels) \(c.pcm.count / c.channels) frames")
    }
    if s.pcm.elementsEqual(c.pcm, by: { $0.bitPattern == $1.bitPattern }) { return }
    let src = (0..<s.channels).map { channel(s, $0) }
    let order = (0..<c.channels).map { k in src.firstIndex(of: channel(c, k)) }
    if order.allSatisfy({ $0 != nil }) && Set(order).count == c.channels {
        throw Fail("channel order only: copy channel k is source channel \(order.map { $0! })")
    }
    throw Fail("pcm differs")
}

@main
struct Check {
    static func main() async {
        let dir = URL(fileURLWithPath: CommandLine.arguments[1])
        // Name, the references in order (the first that decodes and matches), the copy, channels.
        let pairs: [(String, [String], String, Int)] = [
            ("m4a_full (control)", ["m4a_full.mp4"], "m4a_full.av1.mp4", 2),
            ("aac_v1", ["aac_v1.mov"], "aac_v1.av1.mp4", 2),
            ("aac_late", ["aac_late.mov"], "aac_late.av1.mp4", 2),
            ("aac6_v1", ["aac6_v1.mov", "aac6_v2.mov"], "aac6_v1.av1.mp4", 6),
            ("aac6_v2", ["aac6_v2.mov", "aac6_v1.mov"], "aac6_v2.av1.mp4", 6),
        ]
        var failed = false
        for (name, refs, copy, channels) in pairs {
            do {
                let c = try await read(dir.appendingPathComponent(copy))
                guard c.channels == channels, c.rate == 48000 else {
                    throw Fail("copy: \(c.channels) channels at \(c.rate) Hz")
                }
                var why: [String] = []
                var ok = false
                for r in refs where !ok {
                    do {
                        let s = try await read(dir.appendingPathComponent(r))
                        try same(s, c)
                        ok = true
                        print("ok \(name): \(c.pcm.count / channels) frames from \(c.start), against \(r)")
                    } catch {
                        why.append("\(r): \(error)")
                    }
                }
                if !why.isEmpty { print("  \(name): \(why.joined(separator: "; "))") }
                if !ok { throw Fail("no reference matches") }
            } catch {
                print("FAIL \(name): \(error)")
                failed = true
            }
        }
        for raw in ["raw_v1.mp4", "raw6_v1.mp4", "raw6_v2.mp4"] {
            do {
                let a = try await read(dir.appendingPathComponent(raw))
                print("report \(raw): \(a.channels) channels at \(a.rate) Hz, \(a.pcm.count / a.channels) frames from \(a.start)")
            } catch {
                print("report \(raw): \(error)")
            }
        }
        exit(failed ? 1 : 0)
    }
}
