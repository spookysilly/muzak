import AppKit
import CoreGraphics
import CoreText
import Foundation

var isDev = false
var outPath: String?

for arg in CommandLine.arguments.dropFirst() {
    if arg == "--dev" {
        isDev = true
    } else if arg.hasPrefix("-") {
        FileHandle.standardError.write(Data("Unknown option: \(arg)\nUsage: swift scripts/gen_icon.swift [--dev] <output.png>\n".utf8))
        exit(1)
    } else if outPath == nil {
        outPath = arg
    } else {
        FileHandle.standardError.write(Data("Unexpected argument: \(arg)\nUsage: swift scripts/gen_icon.swift [--dev] <output.png>\n".utf8))
        exit(1)
    }
}

guard let outPath else {
    FileHandle.standardError.write(Data("Usage: swift scripts/gen_icon.swift [--dev] <output.png>\n".utf8))
    exit(1)
}

let size: CGFloat = 1024.0

let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil,
    pixelsWide: Int(size),
    pixelsHigh: Int(size),
    bitsPerSample: 8,
    samplesPerPixel: 4,
    hasAlpha: true,
    isPlanar: false,
    colorSpaceName: .deviceRGB,
    bytesPerRow: 0,
    bitsPerPixel: 0
)!

NSGraphicsContext.saveGraphicsState()
let ctx = NSGraphicsContext(bitmapImageRep: rep)!
NSGraphicsContext.current = ctx
let cg = ctx.cgContext

cg.setAllowsAntialiasing(true)
cg.setShouldAntialias(true)

// Apple macOS HIG icon canvas: ~824x824 rounded square centered in 1024x1024
let inset: CGFloat = 100.0
let rect = CGRect(x: inset, y: inset, width: size - inset * 2.0, height: size - inset * 2.0)
let cornerRadius: CGFloat = rect.width * 0.225
let squircle = CGPath(roundedRect: rect, cornerWidth: cornerRadius, cornerHeight: cornerRadius, transform: nil)

// Subtle drop shadow
cg.saveGState()
cg.setShadow(offset: CGSize(width: 0, height: -18), blur: 36, color: CGColor(red: 0, green: 0, blue: 0, alpha: 0.40))
cg.addPath(squircle)
if isDev {
    cg.setFillColor(CGColor(red: 0.145, green: 0.173, blue: 0.220, alpha: 1.0))
} else {
    cg.setFillColor(CGColor(red: 0.90, green: 0.27, blue: 0.16, alpha: 1.0))
}
cg.fillPath()
cg.restoreGState()

// Clip to squircle and draw background gradient
cg.saveGState()
cg.addPath(squircle)
cg.clip()

let colorSpace = CGColorSpaceCreateDeviceRGB()
let colors: CFArray
if isDev {
    // Rich dark-slate / charcoal vertical gradient (#3B4454 -> #252C38 -> #161B24)
    colors = [
        CGColor(red: 0.231, green: 0.267, blue: 0.329, alpha: 1.0),
        CGColor(red: 0.145, green: 0.173, blue: 0.220, alpha: 1.0),
        CGColor(red: 0.086, green: 0.106, blue: 0.141, alpha: 1.0),
    ] as CFArray
} else {
    colors = [
        CGColor(red: 0.98, green: 0.39, blue: 0.25, alpha: 1.0),
        CGColor(red: 0.91, green: 0.26, blue: 0.16, alpha: 1.0),
        CGColor(red: 0.72, green: 0.15, blue: 0.11, alpha: 1.0),
    ] as CFArray
}
let gradient = CGGradient(colorsSpace: colorSpace, colors: colors, locations: [0.0, 0.55, 1.0])!
cg.drawLinearGradient(
    gradient,
    start: CGPoint(x: size / 2, y: rect.maxY),
    end: CGPoint(x: size / 2, y: rect.minY),
    options: []
)

// Smooth radial top glow (startRadius: 0!)
let glowColors: CFArray
if isDev {
    glowColors = [
        CGColor(red: 0.80, green: 0.87, blue: 0.98, alpha: 0.18),
        CGColor(red: 0.65, green: 0.74, blue: 0.88, alpha: 0.0),
    ] as CFArray
} else {
    glowColors = [
        CGColor(red: 1.0, green: 0.88, blue: 0.78, alpha: 0.22),
        CGColor(red: 1.0, green: 0.65, blue: 0.48, alpha: 0.0),
    ] as CFArray
}
let glow = CGGradient(colorsSpace: colorSpace, colors: glowColors, locations: [0.0, 1.0])!
cg.drawRadialGradient(
    glow,
    startCenter: CGPoint(x: rect.midX, y: rect.maxY - rect.height * 0.12),
    startRadius: 0,
    endCenter: CGPoint(x: rect.midX, y: rect.maxY - rect.height * 0.12),
    endRadius: rect.width * 0.75,
    options: []
)

// Subtle inner rim highlight
cg.addPath(squircle)
cg.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: isDev ? 0.18 : 0.22))
cg.setLineWidth(5.0)
cg.strokePath()
cg.restoreGState()

// Unified white double-beamed musical note inside a single transparency layer
// so the drop shadow applies cleanly to the whole glyph with zero internal seams!
cg.saveGState()
let noteShadowColor = isDev
    ? CGColor(red: 0.03, green: 0.05, blue: 0.09, alpha: 0.50)
    : CGColor(red: 0.32, green: 0.04, blue: 0.02, alpha: 0.38)
cg.setShadow(offset: CGSize(width: 0, height: -12), blur: 26, color: noteShadowColor)
cg.beginTransparencyLayer(auxiliaryInfo: nil)
cg.setFillColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0))

let leftStemX: CGFloat = 422
let rightStemX: CGFloat = 640
let stemW: CGFloat = 44
let leftHead = CGPoint(x: 374, y: 356)
let rightHead = CGPoint(x: 592, y: 398)

// Slanted beam cleanly spanning both stems
let beam = CGMutablePath()
beam.move(to: CGPoint(x: leftStemX - stemW * 0.5, y: 650))
beam.addLine(to: CGPoint(x: rightStemX + stemW * 0.5, y: 714))
beam.addLine(to: CGPoint(x: rightStemX + stemW * 0.5, y: 632))
beam.addLine(to: CGPoint(x: leftStemX - stemW * 0.5, y: 568))
beam.closeSubpath()
cg.addPath(beam)
cg.fillPath()

// Stems
cg.fill(CGRect(x: leftStemX - stemW * 0.5, y: leftHead.y, width: stemW, height: 630 - leftHead.y))
cg.fill(CGRect(x: rightStemX - stemW * 0.5, y: rightHead.y, width: stemW, height: 688 - rightHead.y))

// Tilted oval noteheads
func drawNotehead(at center: CGPoint) {
    cg.saveGState()
    cg.translateBy(x: center.x, y: center.y)
    cg.rotate(by: 0.28)
    cg.fillEllipse(in: CGRect(x: -74, y: -53, width: 148, height: 106))
    cg.restoreGState()
}
drawNotehead(at: leftHead)
drawNotehead(at: rightHead)

cg.endTransparencyLayer()
cg.restoreGState()

if isDev {
    // Ember-accented DEV pill badge tucked cleanly at bottom-right inside the squircle
    let pillWidth: CGFloat = 276
    let pillHeight: CGFloat = 124
    let pillRect = CGRect(x: 582, y: 158, width: pillWidth, height: pillHeight)
    let pillRadius: CGFloat = pillHeight / 2.0
    let pillPath = CGPath(roundedRect: pillRect, cornerWidth: pillRadius, cornerHeight: pillRadius, transform: nil)

    // Pill shadow + base ember fill (#EA4428)
    cg.saveGState()
    cg.setShadow(offset: CGSize(width: 0, height: -8), blur: 18, color: CGColor(red: 0.0, green: 0.0, blue: 0.0, alpha: 0.45))
    cg.addPath(pillPath)
    cg.setFillColor(CGColor(red: 0.918, green: 0.267, blue: 0.157, alpha: 1.0))
    cg.fillPath()
    cg.restoreGState()

    // Subtle ember gradient inside pill for depth
    cg.saveGState()
    cg.addPath(pillPath)
    cg.clip()
    let pillColors = [
        CGColor(red: 0.961, green: 0.329, blue: 0.212, alpha: 1.0),
        CGColor(red: 0.918, green: 0.267, blue: 0.157, alpha: 1.0),
        CGColor(red: 0.808, green: 0.196, blue: 0.114, alpha: 1.0),
    ] as CFArray
    let pillGradient = CGGradient(colorsSpace: colorSpace, colors: pillColors, locations: [0.0, 0.5, 1.0])!
    cg.drawLinearGradient(
        pillGradient,
        start: CGPoint(x: pillRect.midX, y: pillRect.maxY),
        end: CGPoint(x: pillRect.midX, y: pillRect.minY),
        options: []
    )
    cg.restoreGState()

    // Crisp pill border highlight
    cg.saveGState()
    let borderRect = pillRect.insetBy(dx: 2.0, dy: 2.0)
    let borderRadius = borderRect.height / 2.0
    let borderPath = CGPath(roundedRect: borderRect, cornerWidth: borderRadius, cornerHeight: borderRadius, transform: nil)
    cg.addPath(borderPath)
    cg.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.32))
    cg.setLineWidth(3.5)
    cg.strokePath()
    cg.restoreGState()

    // Bold crisp white "DEV" uppercase label centered optically via CoreText
    let font = NSFont.systemFont(ofSize: 74, weight: .heavy)
    let attributes: [NSAttributedString.Key: Any] = [
        .font: font,
        .foregroundColor: NSColor.white,
        .kern: 3.5,
    ]
    let attrString = NSAttributedString(string: "DEV", attributes: attributes)
    let line = CTLineCreateWithAttributedString(attrString)
    let glyphBounds = CTLineGetBoundsWithOptions(line, .useGlyphPathBounds)

    cg.saveGState()
    cg.textMatrix = .identity
    cg.textPosition = CGPoint(
        x: pillRect.midX - glyphBounds.midX,
        y: pillRect.midY - glyphBounds.midY
    )
    CTLineDraw(line, cg)
    cg.restoreGState()
}

NSGraphicsContext.restoreGraphicsState()

let data = rep.representation(using: .png, properties: [:])!
try data.write(to: URL(fileURLWithPath: outPath))
print("Regenerated clean\(isDev ? " dev" : "") icon at \(outPath)")
