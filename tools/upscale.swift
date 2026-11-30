// upscale <in.png> <out.png>
// Enlarges a still 4× with VideoToolbox's on-device super-resolution model (macOS 26+). The model
// downloads once on first use. Exits non-zero when the scaler is unsupported or unavailable;
// the caller then scales the ordinary way.
import AppKit
import CoreImage
import VideoToolbox

func fail(_ m: String) -> Never {
    FileHandle.standardError.write((m + "\n").data(using: .utf8)!)
    exit(1)
}

let a = CommandLine.arguments
guard a.count == 3 else { fail("usage: upscale <in.png> <out.png>") }
guard #available(macOS 26.0, *) else { fail("needs macOS 26") }
guard VTSuperResolutionScalerConfiguration.isSupported else { fail("super resolution unsupported here") }
guard let input = CIImage(contentsOf: URL(fileURLWithPath: a[1])) else { fail("cannot read \(a[1])") }
let (w, h) = (Int(input.extent.width), Int(input.extent.height))
guard let cfg = VTSuperResolutionScalerConfiguration(frameWidth: w, frameHeight: h, scaleFactor: 4, inputType: .image, usePrecomputedFlow: false, qualityPrioritization: .normal, revision: VTSuperResolutionScalerConfiguration.defaultRevision) else { fail("no scaler for \(w)x\(h)") }

if cfg.configurationModelStatus != .ready {
    let done = DispatchSemaphore(value: 0)
    var err: Error?
    cfg.downloadConfigurationModel { e in err = e; done.signal() }
    if done.wait(timeout: .now() + 300) == .timedOut { fail("model download timed out") }
    if let err { fail("model download: \(err)") }
}

func buffer(_ attrs: [String: Any], _ w: Int, _ h: Int) -> CVPixelBuffer {
    let fmt = (attrs[kCVPixelBufferPixelFormatTypeKey as String] as? [NSNumber])?.first?.uint32Value ?? (attrs[kCVPixelBufferPixelFormatTypeKey as String] as? NSNumber)?.uint32Value ?? kCVPixelFormatType_32BGRA
    var pb: CVPixelBuffer?
    CVPixelBufferCreate(nil, w, h, fmt, attrs as CFDictionary, &pb)
    guard let pb else { fail("pixel buffer \(w)x\(h) \(fmt)") }
    return pb
}

let ctx = CIContext()
let src = buffer(cfg.sourcePixelBufferAttributes, w, h)
let dst = buffer(cfg.destinationPixelBufferAttributes, w * 4, h * 4)
ctx.render(input, to: src)

let proc = VTFrameProcessor()
do { try proc.startSession(configuration: cfg) } catch { fail("session: \(error)") }
guard let sf = VTFrameProcessorFrame(buffer: src, presentationTimeStamp: .zero),
      let df = VTFrameProcessorFrame(buffer: dst, presentationTimeStamp: .zero),
      let params = VTSuperResolutionScalerParameters(sourceFrame: sf, previousFrame: nil, previousOutputFrame: nil, opticalFlow: nil, submissionMode: .random, destinationFrame: df)
else { fail("frames") }
let done = DispatchSemaphore(value: 0)
var perr: Error?
proc.process(parameters: params) { _, e in perr = e; done.signal() }
done.wait()
if let perr { fail("process: \(perr)") }
proc.endSession()

let out = CIImage(cvPixelBuffer: dst)
do { try ctx.writePNGRepresentation(of: out, to: URL(fileURLWithPath: a[2]), format: .RGBA8, colorSpace: CGColorSpace(name: CGColorSpace.sRGB)!) } catch { fail("write: \(error)") }
