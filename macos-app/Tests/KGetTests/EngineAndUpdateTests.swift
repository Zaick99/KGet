import XCTest
@testable import KGet

final class EngineAndUpdateTests: XCTestCase {
    private var dir: URL!

    override func setUpWithError() throws {
        dir = FileManager.default.temporaryDirectory.appendingPathComponent("kget-update-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        setenv("KGET_CONFIG_DIR", dir.appendingPathComponent("config").path, 1)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: dir)
    }

    func testTurboAndHyperExcludeEachOther() {
        XCTAssertEqual(DownloadEngine.turbo.toggled(.hyper), .hyper)
        XCTAssertEqual(DownloadEngine.hyper.toggled(.turbo), .turbo)
        XCTAssertEqual(DownloadEngine.hyper.toggled(.hyper), .single)
        XCTAssertEqual(DownloadEngine.single.toggled(.turbo), .turbo)
    }

    func testHyperIsPassedToKget() {
        let manager = DownloadManager()
        func arguments(_ engine: DownloadEngine) -> [String] {
            var download = Download(id: UUID(), url: "https://example.com/x.bin", outputPath: "/tmp",
                                    fullFilePath: "/tmp/x.bin", status: .pending, progress: 0, speed: "", eta: "")
            download.isAdvanced = engine.isAdvanced
            download.isHyper = engine == .hyper
            return manager.buildArguments(for: download, advanced: engine.isAdvanced)
        }
        XCTAssertTrue(arguments(.turbo).contains("-a"))
        XCTAssertFalse(arguments(.turbo).contains("--hyper"))
        XCTAssertTrue(arguments(.hyper).contains("--hyper"))
        XCTAssertFalse(arguments(.single).contains("-a"))
        XCTAssertFalse(arguments(.single).contains("--hyper"))
    }

    private func updater(_ body: String) throws -> AppUpdater {
        let fake = dir.appendingPathComponent("fake-kget")
        try "#!/bin/sh\n\(body)\n".write(to: fake, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fake.path)
        let updater = AppUpdater()
        updater.kgetPath = { fake.path }
        updater.quit = { XCTFail("must not quit") }
        return updater
    }

    private func waitUntil(_ condition: () -> Bool) -> Bool {
        let end = Date().addingTimeInterval(6)
        while Date() < end {
            if condition() { return true }
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        }
        return condition()
    }

    func testANewerReleaseIsOffered() throws {
        let updater = try updater(#"echo '{"v":1,"event":"update","current":"1.0.0","latest":"2.0.0","newer":true,"url":"x"}'"#)
        updater.check()
        XCTAssertTrue(waitUntil { updater.available == "2.0.0" })
    }

    func testTheAppQuitsOnlyWhenTold() throws {
        let updater = try updater("""
        echo '{"v":1,"event":"status","message":"Downloading"}'
        echo '{"v":1,"event":"status","message":"\(AppUpdater.quitNow)"}'
        """)
        var quits = 0
        updater.quit = { quits += 1 }
        updater.install()
        XCTAssertTrue(waitUntil { !updater.isUpdating })
        XCTAssertEqual(quits, 1)
    }

    func testAFailureIsShownAndTheAppStaysOpen() throws {
        let updater = try updater(#"echo '{"v":1,"event":"error","code":"update_failed","message":"bad checksum","retryable":false}'; exit 1"#)
        updater.install()
        XCTAssertTrue(waitUntil { !updater.isUpdating })
        XCTAssertEqual(updater.message, "bad checksum")
    }
}
