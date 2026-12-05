import CoreGraphics
import CoreMedia
import Foundation
import ScreenCaptureKit

// Read a single scanline through the fixture's magenta stripe in the composited display.
final class Strip: NSObject, SCStreamOutput {
    var widths: [Int] = []
    let queue = DispatchQueue(label: "wm-width-strip")
    let bounds: CGRect

    init(_ bounds: CGRect) { self.bounds = bounds }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard let image = sample.imageBuffer,
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                as? [[SCStreamFrameInfo: Any]],
            attachments.first?[.status] as? Int == SCFrameStatus.complete.rawValue
        else { return }
        CVPixelBufferLockBaseAddress(image, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        guard let pixels = CVPixelBufferGetBaseAddress(image)?.assumingMemoryBound(to: UInt8.self) else { return }
        let y = CVPixelBufferGetHeight(image) / 2
        let offset = y * CVPixelBufferGetBytesPerRow(image)
        var run = 0
        var longest = 0
        for x in 0..<CVPixelBufferGetWidth(image) {
            let i = offset + 4 * x
            if pixels[i] > 145 && pixels[i + 1] < 105 && pixels[i + 2] > 180 {
                run += 1
                longest = max(run, longest)
            } else {
                run = 0
            }
        }
        if widths.isEmpty {
            guard longest > 20 else { return }
            print("\(Int(bounds.minX)) \(Int(bounds.maxX))")
            fflush(stdout)
        }
        widths.append(longest)
    }
}

let x = Double(CommandLine.arguments[1])!
let y = Double(CommandLine.arguments[2])!
Task {
    do {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard
            let display = content.displays.first(where: { CGDisplayBounds($0.displayID).contains(CGPoint(x: x, y: y)) })
        else { throw NSError(domain: "No display at fixture center", code: 1) }
        let bounds = CGDisplayBounds(display.displayID)
        let strip = Strip(bounds)
        let config = SCStreamConfiguration()
        config.sourceRect = CGRect(x: 0, y: y - bounds.minY - 2, width: bounds.width, height: 4)
        config.width = Int(bounds.width)
        config.height = 4
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.showsCursor = false
        config.minimumFrameInterval = CMTime(value: 1, timescale: 120)
        let stream = SCStream(
            filter: SCContentFilter(display: display, excludingWindows: []), configuration: config, delegate: nil)
        try stream.addStreamOutput(strip, type: .screen, sampleHandlerQueue: strip.queue)
        try await stream.startCapture()
        await withCheckedContinuation { continuation in
            DispatchQueue.global().async {
                _ = readLine()
                continuation.resume()
            }
        }
        try await stream.stopCapture()
        let data = try strip.queue.sync { try JSONEncoder().encode(strip.widths) }
        print(String(decoding: data, as: UTF8.self))
        exit(0)
    } catch {
        FileHandle.standardError.write(Data("\(error)\n".utf8))
        exit(1)
    }
}
dispatchMain()
