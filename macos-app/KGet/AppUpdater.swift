//
//  AppUpdater.swift
//  KGet - Modern Download Manager
//
//  Looks for a newer release of this fork and installs it on a click
//

import AppKit
import Foundation

/// Runs the bundled kget: `--check-update` to look, `update --reopen` to
/// install. That one downloads and checks the new app while this one is
/// open, says when to quit, then replaces the app and opens it again.
final class AppUpdater: ObservableObject {
    static let shared = AppUpdater()

    /// The newer version, when there is one.
    @Published private(set) var available: String?
    @Published private(set) var isUpdating = false
    /// What the update is doing, or why it failed.
    @Published private(set) var message: String?

    /// Must match `QUIT_NOW` in src/self_update.rs.
    static let quitNow = "Quit KGet to finish the update"

    /// Tests point these at a fake kget and do not quit.
    var kgetPath: () -> String? = {
        Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent("kget-bin").path
    }
    var quit: () -> Void = { NSApp.terminate(nil) }

    private var timer: Timer?

    static var currentVersion: String {
        Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
    }

    /// Now, and once a day while the app is open.
    func startChecking() {
        guard timer == nil else { return }
        check()
        timer = Timer.scheduledTimer(withTimeInterval: 24 * 60 * 60, repeats: true) { [weak self] _ in
            self?.check()
        }
    }

    func check() {
        guard !isUpdating else { return }
        run(["--check-update", "--jsonl"], onEvent: { [weak self] event in
            guard event["event"] as? String == "update" else { return }
            self?.available = event["newer"] as? Bool == true ? event["latest"] as? String : nil
        }, onEnd: { _ in })
    }

    func install() {
        guard !isUpdating else { return }
        isUpdating = true
        message = "Updating KGet…"
        var failure: String?
        run(["update", "--reopen"], onEvent: { [weak self] event in
            guard let text = event["message"] as? String else { return }
            if event["event"] as? String == "error" { failure = text }
            self?.message = text
            if text == Self.quitNow { self?.quit() }
        }, onEnd: { [weak self] ok in
            self?.isUpdating = false
            self?.message = ok ? nil : (failure ?? "KGet was not updated")
        })
    }

    /// Both closures run on the main queue; `onEnd` gets whether kget worked.
    private func run(_ arguments: [String],
                     onEvent: @escaping ([String: Any]) -> Void,
                     onEnd: @escaping (Bool) -> Void) {
        guard let path = kgetPath(), FileManager.default.isExecutableFile(atPath: path) else {
            onEnd(false)
            return
        }
        DispatchQueue.global(qos: .utility).async {
            let process = Process()
            process.executableURL = URL(fileURLWithPath: path)
            process.arguments = arguments
            process.standardInput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            let pipe = Pipe()
            process.standardOutput = pipe
            var ok = false
            do {
                try process.run()
                var buffer = Data()
                while true {
                    let data = pipe.fileHandleForReading.availableData
                    if data.isEmpty { break }
                    buffer.append(data)
                    while let end = buffer.firstIndex(of: 0x0A) {
                        let line = Data(buffer[buffer.startIndex..<end])
                        buffer = Data(buffer[buffer.index(after: end)...])
                        if let object = try? JSONSerialization.jsonObject(with: line),
                           let event = object as? [String: Any] {
                            DispatchQueue.main.async { onEvent(event) }
                        }
                    }
                }
                process.waitUntilExit()
                ok = process.terminationStatus == 0
            } catch {
                ok = false
            }
            let worked = ok
            DispatchQueue.main.async { onEnd(worked) }
        }
    }
}
