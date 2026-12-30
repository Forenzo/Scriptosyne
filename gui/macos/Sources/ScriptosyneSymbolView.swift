import AppKit
import SwiftUI

/// Renders the official high-resolution Scriptosyne emblem ("As It Was Written")
/// directly from the bundled PNG/ICNS artwork without redesigning or flattening it.
struct ScriptosyneSymbolView: View {
    private static let cachedEmblem: NSImage? = {
        if let url = Bundle.main.url(forResource: "ScriptosyneEmblem", withExtension: "png"),
           let img = NSImage(contentsOf: url) {
            return img
        }
        if let url = Bundle.main.url(forResource: "Scriptosyne", withExtension: "icns"),
           let img = NSImage(contentsOf: url) {
            return img
        }
        let devFallback = FileManager.default.currentDirectoryPath + "/assets/brand/scriptosyne-emblem-512.png"
        if let img = NSImage(contentsOfFile: devFallback) {
            return img
        }
        return NSApp?.applicationIconImage
    }()

    var body: some View {
        Group {
            if let img = Self.cachedEmblem {
                Image(nsImage: img)
                    .resizable()
                    .interpolation(.high)
                    .scaledToFit()
            } else {
                Image(systemName: "opticaldisc")
                    .resizable()
                    .scaledToFit()
                    .foregroundColor(.secondary)
            }
        }
        .accessibilityLabel("Scriptosyne — As It Was Written")
    }
}
