// The macOS check of the QuickTime AAC copies (CI only, `.github/workflows/ci.yml`, job `macos`).
// For each copy, AVFoundation must see one audio track with the expected channels at 48 kHz and
// decode the same PCM as from its source, both read to the same explicit layout (stereo or
// `MPEG_5_1_D`), from the first frame of sound: the same samples, at the same time, to the same
// end, and at the same distance from the first video sample. So every tone (one per channel in the
// fixtures) plays on the same speaker as from the source; a difference names the tones. m4a_full
// is the control (an ISO source). The raw files (a QuickTime entry kept under an ISO brand) are
// reported only.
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

func channel(_ a: Audio, _ c: Int) -> [Float] {
    stride(from: c, to: a.pcm.count, by: a.channels).map { a.pcm[$0] }
}

/// The tones of the fixtures (`make.sh`): one per channel.
let tones: [Double] = [60, 440, 660, 880, 1100, 1320]

/// The tone with the most power in channel `c` (Goertzel at each tone).
func tone(_ a: Audio, _ c: Int) -> Int {
    let x = channel(a, c)
    var best = (power: -1.0, f: 0.0)
    for f in tones {
        let k = 2 * cos(2 * Double.pi * f / 48000)
        var (s1, s2) = (0.0, 0.0)
        for v in x {
            (s1, s2) = (Double(v) + k * s1 - s2, s1)
        }
        let p = s1 * s1 + s2 * s2 - k * s1 * s2
        if p > best.power { best = (p, f) }
    }
    return Int(best.f)
}

/// `a` from its first frame that is not all zero: a reader can fill an empty edit with silence.
func sound(_ a: Audio) -> Audio {
    let first = stride(from: 0, to: a.pcm.count, by: a.channels).first { i in
        a.pcm[i..<i + a.channels].contains { $0.bitPattern != 0 }
    } ?? a.pcm.count
    var b = a
    b.start += Int64(first / a.channels)
    b.pcm.removeFirst(first)
    return b
}

func describe(_ a: Audio) -> String {
    let s = sound(a)
    let tonesOf = (0..<a.channels).map { tone(a, $0) }
    return "start \(a.start), \(a.pcm.count / a.channels) frames, sound from \(s.start), tones \(tonesOf)"
}

/// The copy `c` against its source `s`, from the first frame of sound, both read to the same
/// explicit layout (stereo or `MPEG_5_1_D`): the PCM must be equal, so every tone is on the same
/// speaker as in the source.
func same(_ s0: Audio, _ c0: Audio) throws {
    let (s, c) = (sound(s0), sound(c0))
    guard s.channels == c.channels else { throw Fail("channels \(s.channels) \(c.channels)") }
    guard s.start == c.start else { throw Fail("sound starts \(s.start) \(c.start)") }
    if let sv = s.video, let cv = c.video, s.start - sv != c.start - cv {
        throw Fail("audio minus video \(s.start - sv) \(c.start - cv)")
    }
    guard s.pcm.count == c.pcm.count else {
        throw Fail("end \(s.pcm.count / s.channels) \(c.pcm.count / c.channels) frames")
    }
    if s.pcm.elementsEqual(c.pcm, by: { $0.bitPattern == $1.bitPattern }) { return }
    // Both readers map to the same layout, so a channel order difference is a speaker difference.
    let (st, ct) = ((0..<s.channels).map { tone(s, $0) }, (0..<c.channels).map { tone(c, $0) })
    throw Fail(st == ct ? "pcm differs" : "speakers differ: source tones \(st), copy tones \(ct)")
}


/// The empty-edit proof (`check DIR proof`): for each case, the source and the copy with the
/// lead as an empty edit (`<case>_edit.mp4`) must give the same sound at the same time and the
/// same distance to the first video frame. Today's copy (`<case>_today.mp4`) is reported only.
func proof(_ dir: URL) async -> Bool {
    var ok = true
    for (name, today) in [("A", true), ("B", true), ("C", false)] {
        do {
            let s = try await read(dir.appendingPathComponent("\(name)_src.mov"))
            print("  \(name)_src.mov: \(describe(s)), first video \(s.video.map { "\($0)" } ?? "none")")
            if today {
                let t = try await read(dir.appendingPathComponent("\(name)_today.mp4"))
                print("  \(name)_today.mp4: \(describe(t)), first video \(t.video.map { "\($0)" } ?? "none")")
                do {
                    try same(s, t)
                    print("report \(name) today: in sync")
                } catch {
                    print("report \(name) today: \(error)")
                }
            }
            let c = try await read(dir.appendingPathComponent("\(name)_edit.mp4"))
            print("  \(name)_edit.mp4: \(describe(c)), first video \(c.video.map { "\($0)" } ?? "none")")
            try same(s, c)
            print("ok proof \(name)")
        } catch {
            print("FAIL proof \(name): \(error)")
            ok = false
        }
    }
    return ok
}

@main
struct Check {
    static func main() async {
        let dir = URL(fileURLWithPath: CommandLine.arguments[1])
        if CommandLine.arguments.count > 2, CommandLine.arguments[2] == "proof" {
            let ok = await proof(dir)
            exit(ok ? 0 : 1)
        }
        // Name, source, copy, channels.
        let pairs: [(String, String, String, Int)] = [
            ("m4a_full (control)", "m4a_full.mp4", "m4a_full.av1.mp4", 2),
            ("aac_v1", "aac_v1.mov", "aac_v1.av1.mp4", 2),
            ("aac_late", "aac_late.mov", "aac_late.av1.mp4", 2),
            ("aac6_v1", "aac6_v1.mov", "aac6_v1.av1.mp4", 6),
            ("aac6_v2", "aac6_v2.mov", "aac6_v2.av1.mp4", 6),
        ]
        var failed = false
        for (name, source, copy, channels) in pairs {
            do {
                let s = try await read(dir.appendingPathComponent(source))
                let c = try await read(dir.appendingPathComponent(copy))
                print("  \(source): \(describe(s))")
                print("  \(copy): \(describe(c))")
                guard c.channels == channels, c.rate == 48000 else {
                    throw Fail("copy: \(c.channels) channels at \(c.rate) Hz")
                }
                try same(s, c)
                print("ok \(name)")
            } catch {
                print("FAIL \(name): \(error)")
                failed = true
            }
        }
        for raw in ["raw_v1.mp4", "raw6_v1.mp4", "raw6_v2.mp4"] {
            do {
                let a = try await read(dir.appendingPathComponent(raw))
                print("report \(raw): \(a.channels) channels at \(a.rate) Hz, \(describe(a))")
            } catch {
                print("report \(raw): \(error)")
            }
        }
        exit(failed ? 1 : 0)
    }
}
