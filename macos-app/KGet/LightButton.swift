//
//  LightButton.swift
//  KGet - Modern Download Manager
//
//  The Turbo and Hyper buttons, and the Update button that shares their look
//

import SwiftUI

/// How the next download is split over connections. At most one of the two
/// buttons is on.
enum DownloadEngine: String {
    case single, turbo, hyper

    init(advanced: Bool, hyper: Bool) {
        self = !advanced ? .single : (hyper ? .hyper : .turbo)
    }

    var isAdvanced: Bool { self != .single }

    /// A click on the button of `clicked`: turns it on, and the other off;
    /// a click on the one that is on turns it off.
    func toggled(_ clicked: DownloadEngine) -> DownloadEngine {
        self == clicked ? .single : clicked
    }
}

extension Color {
    static let turboYellow = Color(red: 1.0, green: 0.8, blue: 0.0)
    static let hyperViolet = Color(red: 0.66, green: 0.33, blue: 0.97)
}

struct EngineButtons: View {
    @Binding var engine: DownloadEngine
    var height: CGFloat = 34

    var body: some View {
        HStack(spacing: 8) {
            LightButton(title: "Turbo", color: .turboYellow, litText: .black,
                        isOn: engine == .turbo, delay: 0, height: height) {
                engine = engine.toggled(.turbo)
            }
            .help("Several connections at once")
            LightButton(title: "Hyper", color: .hyperViolet, litText: .white,
                        isOn: engine == .hyper, delay: 0.35, height: height) {
                engine = engine.toggled(.hyper)
            }
            .help("At least 16 connections, kept busy until the end of the file")
        }
    }
}

/// A button that a light of its color crosses now and then. Off, it has no
/// color of its own; on, it is filled and glows.
struct LightButton: View {
    let title: String
    let color: Color
    let litText: Color
    let isOn: Bool
    /// Seconds the light waits, so that two buttons do not flash together.
    var delay: Double = 0
    var height: CGFloat = 34
    var width: CGFloat = 72
    let action: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// 0: the light is left of the button, 1: right of it.
    @State private var position: CGFloat = 0

    private var shape: RoundedRectangle {
        RoundedRectangle(cornerRadius: height * 0.27, style: .continuous)
    }

    var body: some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: min(13, height * 0.55), weight: .semibold))
                .foregroundStyle(isOn ? litText : Color.primary)
                .frame(width: width, height: height)
                .background { light }
                .background(isOn ? color : Color.secondary.opacity(0.15))
                .clipShape(shape)
                .contentShape(shape)
        }
        .buttonStyle(.plain)
        .shadow(color: isOn ? color.opacity(0.65) : .clear, radius: 6)
        .accessibilityAddTraits(isOn ? .isSelected : [])
        .task(id: reduceMotion) {
            guard !reduceMotion else { return }
            try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
            while !Task.isCancelled {
                position = 0
                // The jump back must be drawn before the next pass starts.
                try? await Task.sleep(nanoseconds: 50_000_000)
                withAnimation(.linear(duration: 1.1)) { position = 1 }
                try? await Task.sleep(nanoseconds: 3_150_000_000)
            }
        }
    }

    private var light: some View {
        let band = isOn ? Color.white.opacity(0.65) : color.opacity(0.55)
        return LinearGradient(colors: [.clear, band, .clear], startPoint: .leading, endPoint: .trailing)
            .frame(width: 34, height: height * 1.6)
            .rotationEffect(.degrees(20))
            .offset(x: (position - 0.5) * (width + 80))
            .allowsHitTesting(false)
    }
}
