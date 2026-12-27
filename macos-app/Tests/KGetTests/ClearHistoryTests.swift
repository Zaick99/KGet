import XCTest
@testable import KGet

/// "Clear History" runs `kget --history-clear all` and empties the list only
/// when that worked.
final class ClearHistoryTests: XCTestCase {
    private var dir: URL!
    private var manager: DownloadManager!

    override func setUpWithError() throws {
        dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("kget-clear-history-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        // A kget started here can never reach the real history.db.
        setenv("KGET_CONFIG_DIR", dir.appendingPathComponent("config").path, 1)
        manager = DownloadManager()
        let json = #"[{"id":"1","url":"https://example.com/a.iso","filename":"a.iso","output_dir":"/tmp","status":"completed","created_at":1}]"#
        manager.historyEntries = try JSONDecoder().decode([HistoryEntry].self, from: Data(json.utf8))
        XCTAssertEqual(manager.historyEntries.count, 1)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: dir)
    }

    private func useFake(_ body: String) throws {
        let fake = dir.appendingPathComponent("fake-kget")
        try "#!/bin/sh\n\(body)\n".write(to: fake, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fake.path)
        manager.kgetBinaryPath = { fake.path }
    }

    private func waitUntil(_ condition: () -> Bool) -> Bool {
        let end = Date().addingTimeInterval(6)
        while Date() < end {
            if condition() { return true }
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        }
        return condition()
    }

    func testClearRunsKgetAndEmptiesTheList() throws {
        let args = dir.appendingPathComponent("args")
        try useFake("echo \"$*\" > '\(args.path)'")
        manager.clearHistory()
        XCTAssertTrue(waitUntil { self.manager.historyEntries.isEmpty })
        XCTAssertNil(manager.historyError)
        XCTAssertEqual(try String(contentsOf: args, encoding: .utf8), "--history-clear all\n")
    }

    func testAFailureKeepsTheListAndSaysWhy() throws {
        try useFake("echo 'database is locked' >&2; exit 1")
        manager.clearHistory()
        XCTAssertTrue(waitUntil { self.manager.historyError != nil })
        XCTAssertEqual(manager.historyError, "database is locked")
        XCTAssertEqual(manager.historyEntries.count, 1)
    }
}
