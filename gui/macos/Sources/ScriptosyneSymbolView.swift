import SwiftUI

/// Native vector rendering of the official Scriptosyne symbol (assets/logo.svg).
/// Zero image assets or external dependencies required.
struct ScriptosyneSymbolView: View {
    var color: Color = .secondary

    var body: some View {
        Canvas { ctx, size in
            let sx = size.width / 128.0
            let sy = size.height / 94.0
            let scale = min(sx, sy)
            let dx = (size.width - 128.0 * scale) / 2.0
            let dy = (size.height - 94.0 * scale) / 2.0

            ctx.translateBy(x: dx, y: dy)
            ctx.scaleBy(x: 1.28 * scale, y: 0.94 * scale)

            // Outer optical disc ring: cx=50, cy=50, r=43
            var outer = Path()
            outer.addEllipse(in: CGRect(x: 7, y: 7, width: 86, height: 86))
            ctx.stroke(outer, with: .color(color), lineWidth: 2.5)

            // Center hub: cx=50, cy=50, r=9
            var hub = Path()
            hub.addEllipse(in: CGRect(x: 41, y: 41, width: 18, height: 18))
            ctx.stroke(hub, with: .color(color), lineWidth: 2.5)

            // Stylized S path (upper and lower curves)
            var sPath = Path()
            sPath.move(to: CGPoint(x: 66, y: 20))
            sPath.addLine(to: CGPoint(x: 45, y: 20))
            sPath.addQuadCurve(to: CGPoint(x: 29, y: 34), control: CGPoint(x: 29, y: 20))
            sPath.addQuadCurve(to: CGPoint(x: 43, y: 47), control: CGPoint(x: 29, y: 44))

            sPath.move(to: CGPoint(x: 57, y: 53))
            sPath.addQuadCurve(to: CGPoint(x: 71, y: 66), control: CGPoint(x: 71, y: 56))
            sPath.addQuadCurve(to: CGPoint(x: 55, y: 80), control: CGPoint(x: 71, y: 80))
            sPath.addLine(to: CGPoint(x: 34, y: 80))
            ctx.stroke(
                sPath,
                with: .color(color),
                style: StrokeStyle(lineWidth: 5.0, lineCap: .round, lineJoin: .round)
            )

            // Diagonal optical glints
            var glints = Path()
            glints.move(to: CGPoint(x: 76, y: 25))
            glints.addLine(to: CGPoint(x: 84, y: 33))
            glints.move(to: CGPoint(x: 16, y: 67))
            glints.addLine(to: CGPoint(x: 24, y: 75))
            ctx.stroke(
                glints,
                with: .color(color),
                style: StrokeStyle(lineWidth: 2.0, lineCap: .round)
            )
        }
        .aspectRatio(128.0 / 94.0, contentMode: .fit)
        .accessibilityLabel("Scriptosyne")
    }
}
