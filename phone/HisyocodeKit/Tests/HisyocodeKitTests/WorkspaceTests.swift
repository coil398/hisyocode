import Foundation
import XCTest
@testable import HisyocodeKit

final class WorkspaceTests: XCTestCase {
    func testDecodesServerReplies() throws {
        let files = try JSONDecoder().decode(WorkspaceFiles.self, from: Data(#"{"path":"src","entries":[{"name":"main.rs","path":"src/main.rs","directory":false}]}"#.utf8))
        XCTAssertEqual(files.entries.first?.path, "src/main.rs")
        let terminal = try JSONDecoder().decode(TerminalState.self, from: Data(#"{"version":3,"running":true}"#.utf8))
        XCTAssertNil(terminal.text)
        let git = try JSONDecoder().decode(GitState.self, from: Data(#"{"repository":true,"branch":"main","files":[{"path":"a.txt","added":1,"removed":0,"untracked":true,"deleted":false}],"pr":null}"#.utf8))
        XCTAssertEqual(git.files.count, 1)
        XCTAssertNil(git.pr)
    }

    func testRelativePath() {
        XCTAssertEqual(WorkspaceLink.relativePath("/work/app/src/main.rs:12:3", root: "/work/app"), "src/main.rs")
        XCTAssertEqual(WorkspaceLink.relativePath("./README.md#L4", root: nil), "README.md")
    }
}
