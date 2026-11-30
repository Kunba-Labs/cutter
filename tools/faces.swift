// faces <video> <start> <end> <step> [still]
// Samples the video every <step> seconds and prints one JSON line per sample:
// {"t":12.5,"faces":[{"x":0.31,"y":0.42,"h":0.18,"mouth":0.07}]}
// x/y = face centre (0..1, y down), h = face height / frame height,
// mouth = lip opening / face height (from Vision's landmarks; how the speaker is told apart).
// With `still`, each face also gets q = Vision's capture quality (0..1: sharp, eyes open, facing)
// and motion = how much the face area changes 0.1 s later (0..1): a cover wants high q, low motion.
import AVFoundation
import Vision

let a = CommandLine.arguments
guard a.count >= 5, let start = Double(a[2]), let end = Double(a[3]), let step = Double(a[4]), step > 0 else {
    FileHandle.standardError.write("usage: faces <video> <start> <end> <step> [still]\n".data(using: .utf8)!)
    exit(2)
}
let gen = AVAssetImageGenerator(asset: AVURLAsset(url: URL(fileURLWithPath: a[1])))
gen.appliesPreferredTrackTransform = true
gen.maximumSize = CGSize(width: 960, height: 960)
let tol = CMTime(seconds: min(step / 4, 0.1), preferredTimescale: 600)
gen.requestedTimeToleranceBefore = tol
gen.requestedTimeToleranceAfter = tol

let still = a.count > 5 && a[5] == "still"

/// The area `r` (normalised, origin bottom-left) of an image as 32x32 grey values.
func patch(_ img: CGImage, _ r: CGRect) -> [UInt8] {
    let W = CGFloat(img.width), H = CGFloat(img.height)
    let rect = CGRect(x: r.minX * W, y: (1 - r.maxY) * H, width: r.width * W, height: r.height * H).integral
    var px = [UInt8](repeating: 0, count: 32 * 32)
    guard let c = img.cropping(to: rect) else { return px }
    px.withUnsafeMutableBytes { buf in
        let ctx = CGContext(data: buf.baseAddress, width: 32, height: 32, bitsPerComponent: 8, bytesPerRow: 32, space: CGColorSpaceCreateDeviceGray(), bitmapInfo: 0)!
        ctx.draw(c, in: CGRect(x: 0, y: 0, width: 32, height: 32))
    }
    return px
}

var t = start
while t < end {
    var faces: [[String: Double]] = []
    if let img = try? gen.copyCGImage(at: CMTime(seconds: t, preferredTimescale: 600), actualTime: nil) {
        let req = VNDetectFaceLandmarksRequest()
        let handler = VNImageRequestHandler(cgImage: img)
        try? handler.perform([req])
        let found = req.results ?? []
        var quality: [Float] = []
        var later: CGImage?
        if still, !found.isEmpty {
            let q = VNDetectFaceCaptureQualityRequest()
            q.inputFaceObservations = found
            try? handler.perform([q])
            quality = (q.results ?? []).map { $0.faceCaptureQuality ?? 0 }
            later = try? gen.copyCGImage(at: CMTime(seconds: t + 0.1, preferredTimescale: 600), actualTime: nil)
        }
        for (i, f) in found.enumerated() {
            let b = f.boundingBox // normalised, origin bottom-left
            var mouth = 0.0
            if let lips = f.landmarks?.innerLips?.normalizedPoints, !lips.isEmpty {
                let ys = lips.map { Double($0.y) } // relative to the face box
                mouth = (ys.max()! - ys.min()!)
            }
            var face = ["x": Double(b.midX), "y": 1 - Double(b.midY), "h": Double(b.height), "mouth": mouth]
            if still {
                face["q"] = i < quality.count ? Double(quality[i]) : 0
                if let later {
                    let area = b.insetBy(dx: -b.width * 0.25, dy: -b.height * 0.25).intersection(CGRect(x: 0, y: 0, width: 1, height: 1))
                    let (p0, p1) = (patch(img, area), patch(later, area))
                    face["motion"] = Double(zip(p0, p1).reduce(0) { $0 + abs(Int($1.0) - Int($1.1)) }) / Double(p0.count) / 255
                }
            }
            faces.append(face)
        }
    }
    let line = try! JSONSerialization.data(withJSONObject: ["t": (t * 100).rounded() / 100, "faces": faces])
    print(String(data: line, encoding: .utf8)!)
    t += step
}
