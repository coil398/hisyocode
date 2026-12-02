import Foundation
import SwiftUI
import HisyocodeKit

@MainActor
final class PairStore: ObservableObject {
    @Published private(set) var computers = Computer.load()
    @Published private(set) var selectedID: String?
    @Published var path: [ThreadTarget] = []
    @Published var recentThreads: [ThreadSummary] = []

    var selected: Computer? { computers.first { $0.id == selectedID } }

    init() {
        let saved = AppGroup.defaults.string(forKey: "phone.selectedComputer")
        selectedID = computers.contains { $0.id == saved } ? saved : computers.first?.id
    }

    func select(_ id: String) {
        if id != selectedID {
            path = []
            recentThreads = []
        }
        selectedID = id
        AppGroup.defaults.set(id, forKey: "phone.selectedComputer")
    }

    func pair(_ text: String, name: String) async throws {
        let link = try PairingLink(text)
        let result = try await Remote.pair(link, deviceName: name)
        let computer = Computer(
            id: result.deviceId, name: result.computerName.isEmpty ? (link.endpoint.host ?? "PC") : result.computerName,
            endpoint: link.endpoint
        )
        do { try Credentials.save(result.token, id: computer.id) }
        catch {
            let remote = Remote(endpoint: link.endpoint, token: result.token)
            _ = try? await remote.call(RPCRequest("phone.revoke"), as: OK.self)
            throw error
        }
        computers.append(computer)
        persist()
        select(computer.id)
    }

    func remove(_ computer: Computer) async throws {
        do {
            _ = try await computer.remote().call(RPCRequest("phone.revoke"), as: OK.self)
        } catch RemoteError.revoked {
            // The server already removed the credential.
        }
        try Credentials.remove(computer.id)
        computers.removeAll { $0.id == computer.id }
        if selectedID == computer.id {
            path = []
            selectedID = computers.first?.id
            AppGroup.defaults.set(selectedID, forKey: "phone.selectedComputer")
        }
        persist()
    }

    func open(device: String, thread: String) {
        guard computers.contains(where: { $0.id == device }) else { return }
        select(device)
        path = [ThreadTarget(key: thread)]
    }

    private func persist() {
        AppGroup.defaults.set(try? JSONEncoder().encode(computers), forKey: "phone.computers")
    }
}
