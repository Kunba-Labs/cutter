// faces <video> <start> <end> <step>
// Samples the video every <step> seconds and prints one JSON line per sample:
// {"t":12.5,"faces":[{"x":0.31,"y":0.42,"h":0.18,"mouth":0.07}]}
// x/y = face centre (0..1, y down), h = face height / frame height,
// mouth = lip opening / face height (from Vision's landmarks; how the speaker is told apart).
import AVFoundation
import Vision

let a = CommandLine.arguments
guard a.count == 5, let start = Double(a[2]), let end = Double(a[3]), let step = Double(a[4]), step > 0 else {
    FileHandle.standardError.write("usage: faces <video> <start> <end> <step>\n".data(using: .utf8)!)
    exit(2)
}
let gen = AVAssetImageGenerator(asset: AVURLAsset(url: URL(fileURLWithPath: a[1])))
gen.appliesPreferredTrackTransform = true
gen.maximumSize = CGSize(width: 960, height: 960)
let tol = CMTime(seconds: min(step / 4, 0.1), preferredTimescale: 600)
gen.requestedTimeToleranceBefore = tol
gen.requestedTimeToleranceAfter = tol

var t = start
while t < end {
    var faces: [[String: Double]] = []
    if let img = try? gen.copyCGImage(at: CMTime(seconds: t, preferredTimescale: 600), actualTime: nil) {
        let req = VNDetectFaceLandmarksRequest()
        try? VNImageRequestHandler(cgImage: img).perform([req])
        for f in req.results ?? [] {
            let b = f.boundingBox // normalised, origin bottom-left
            var mouth = 0.0
            if let lips = f.landmarks?.innerLips?.normalizedPoints, !lips.isEmpty {
                let ys = lips.map { Double($0.y) } // relative to the face box
                mouth = (ys.max()! - ys.min()!)
            }
            faces.append(["x": Double(b.midX), "y": 1 - Double(b.midY), "h": Double(b.height), "mouth": mouth])
        }
    }
    let line = try! JSONSerialization.data(withJSONObject: ["t": (t * 100).rounded() / 100, "faces": faces])
    print(String(data: line, encoding: .utf8)!)
    t += step
}
