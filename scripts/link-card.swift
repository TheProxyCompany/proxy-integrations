// Renders the link card Messages would draw for one URL into a PNG.
//
// Messages' AppleScript `send` accepts only a file or text, so it cannot carry
// an LPLinkMetadata payload and a bare URL reaches the recipient as plain text.
// This renders the same card the Messages UI shows, so it can travel as an
// attachment instead.
//
// Usage: swift link-card.swift <url> <output.png>
// Prints: title=<title> and rendered <w>x<h> -> <path>
import AppKit
import LinkPresentation

let arguments = CommandLine.arguments
guard arguments.count >= 3 else {
    FileHandle.standardError.write(Data("usage: link-card.swift <url> <output.png>\n".utf8))
    exit(2)
}
guard let url = URL(string: arguments[1]), let scheme = url.scheme?.lowercased(),
      scheme == "https" || scheme == "http" else {
    FileHandle.standardError.write(Data("not an http(s) url\n".utf8))
    exit(2)
}
let outputPath = arguments[2]

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)

let provider = LPMetadataProvider()
provider.timeout = 15
var finished = false

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

provider.startFetchingMetadata(for: url) { metadata, error in
    if let error = error {
        fail("metadata fetch failed: \(error.localizedDescription)")
    }
    guard let metadata = metadata else {
        fail("metadata fetch returned nothing")
    }
    print("title=\(metadata.title ?? "<nil>")")
    DispatchQueue.main.async {
        let width: CGFloat = 420
        let view = LPLinkView(metadata: metadata)
        view.frame = NSRect(x: 0, y: 0, width: width, height: 10)
        view.layoutSubtreeIfNeeded()
        let firstFit = view.fittingSize
        view.frame = NSRect(x: 0, y: 0, width: width, height: max(firstFit.height, 60))
        view.layoutSubtreeIfNeeded()
        // The image loads asynchronously after the metadata arrives, so give the
        // view one settled pass before the bitmap is cached.
        DispatchQueue.main.asyncAfter(deadline: .now() + 2.0) {
            let settled = view.fittingSize
            view.frame = NSRect(x: 0, y: 0, width: width, height: max(settled.height, 60))
            view.layoutSubtreeIfNeeded()
            guard let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else {
                fail("could not allocate a bitmap for the card")
            }
            view.cacheDisplay(in: view.bounds, to: rep)
            guard let png = rep.representation(using: .png, properties: [:]) else {
                fail("could not encode the card as PNG")
            }
            do {
                try png.write(to: URL(fileURLWithPath: outputPath))
            } catch {
                fail("could not write \(outputPath): \(error.localizedDescription)")
            }
            print("rendered \(Int(view.bounds.width))x\(Int(view.bounds.height)) -> \(outputPath)")
            finished = true
        }
    }
}

let deadline = Date(timeIntervalSinceNow: 18)
while !finished && Date() < deadline {
    RunLoop.main.run(mode: .default, before: Date(timeIntervalSinceNow: 0.1))
}
if !finished {
    fail("timed out waiting for the card to render")
}
