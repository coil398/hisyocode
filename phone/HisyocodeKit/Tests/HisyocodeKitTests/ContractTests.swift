import Foundation
import XCTest
@testable import HisyocodeKit

final class ContractTests: XCTestCase {
    private struct Fixture: Decodable {
        let pair: PairedDevice
        let list: RPCReply<[Project]>
        let detail: RPCReply<ThreadDetail>
        let diff: RPCReply<[DiffFile]>
        let models: RPCReply<ModelCatalog?>
        let noModelUpdate: RPCReply<ModelCatalog?>
        let status: RPCReply<ServerStatus>
        let error: RPCReply<ThreadDetail>
    }

    func testServerContract() throws {
        let url = try XCTUnwrap(Bundle.module.url(forResource: "contract", withExtension: "json", subdirectory: "Fixtures"))
        let value = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: url))
        XCTAssertEqual(value.pair.deviceId, "fixture-device")
        XCTAssertEqual(value.pair.computerName, "開発 PC")
        let projects = try value.list.result(for: RPCRequest("phone.list", id: "phone.list"))
        let project = try XCTUnwrap(projects.first)
        XCTAssertEqual(project.unreadCount, 1)
        let thread = try XCTUnwrap(project.threads.first)
        XCTAssertEqual(thread.status, .waitingApproval)
        XCTAssertEqual(thread.approvalCount, 1)
        XCTAssertTrue(thread.unread)
        let detail = try value.detail.result(for: RPCRequest("phone.detail", id: "phone.detail"))
        XCTAssertEqual(detail.thread.key, thread.key)
        XCTAssertEqual(detail.observed, [704, 9])
        XCTAssertEqual(detail.turns.first?.items.map(\.kind), ["user", "assistant", "command"])
        XCTAssertEqual(detail.approvals.first?.id, "approval-1")
        XCTAssertTrue(detail.queue.isEmpty)
        XCTAssertFalse(detail.canSendNow)
        let files = try value.diff.result(for: RPCRequest("phone.diff", id: "phone.diff"))
        XCTAssertEqual(files.first?.patch, "--- a/main.rs\n+++ b/main.rs\n@@ -1 +1 @@\n-old\n+new\n")
        let models = try value.models.result(for: RPCRequest("agent.models", id: "agent.models"))
        XCTAssertEqual(models?.models(provider: "codex", location: thread.location).map(\.efforts), [["high"], []])
        XCTAssertNil(try value.noModelUpdate.result(for: RPCRequest("agent.models", id: "agent.models")))
        XCTAssertFalse(try value.status.result(for: RPCRequest("phone.status", id: "phone.status")).push)
        XCTAssertThrowsError(try value.error.result(for: RPCRequest("phone.detail", id: "phone.detail"))) { error in
            XCTAssertEqual(error as? RemoteError, .rpc("スレッドが見つかりません"))
        }
        XCTAssertThrowsError(try value.detail.result(for: RPCRequest("phone.detail", id: "wrong")))
    }

    func testPairURLRemovesFragmentBeforeConnecting() throws {
        let code = "0123456789abcdef0123456789abcdef"
        let link = try PairingLink(" http://100.81.2.3:17475/#k=\(code)\n")
        XCTAssertEqual(link.endpoint.absoluteString, "http://100.81.2.3:17475")
        XCTAssertEqual(link.code, code)
        XCTAssertEqual(try PairingLink("https://pc.example/#k=\(code)").endpoint.scheme, "https")
    }

    func testPairURLRejectsUnexpectedParameters() {
        let code = "0123456789abcdef0123456789abcdef"
        for url in [
            "ws://pc.example/#k=\(code)",
            "http://user:password@pc.example/#k=\(code)",
            "http://pc.example/file#k=\(code)",
            "http://pc.example/?code=\(code)",
            "http://pc.example/?key=x#k=\(code)",
            "http://pc.example/#link=\(code)",
            "http://pc.example/#k=\(code)%0d%0a",
        ] {
            XCTAssertThrowsError(try PairingLink(url))
        }
    }

    func testRequestEncodingMatchesWireShape() throws {
        var fields = ThreadTarget(key: "codex/s", threadId: "s").fields
        fields["parts"] = .array([.object(["type": .string("text"), "text": .string("確認")])])
        fields["now"] = .bool(false)
        let request = RPCRequest("phone.send", fields, id: "m")
        let data = try JSONEncoder().encode(request)
        let object = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let body = try XCTUnwrap(object["body"] as? [String: Any])
        XCTAssertEqual(object["id"] as? String, "m")
        XCTAssertEqual(object["method"] as? String, "phone.send")
        XCTAssertEqual(body["key"] as? String, "codex/s")
        XCTAssertEqual(body["threadId"] as? String, "s")
        XCTAssertEqual(body["now"] as? Bool, false)
        XCTAssertEqual((body["parts"] as? [[String: String]])?.first, ["type": "text", "text": "確認"])
    }
}
