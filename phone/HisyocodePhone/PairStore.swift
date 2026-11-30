import Foundation
import Security
import SwiftUI
import HisyocodeKit

struct Computer: Codable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let endpoint: URL

    static func load() -> [Self] {
        guard let data = UserDefaults.standard.data(forKey: "phone.computers"),
              let computers = try? JSONDecoder().decode([Self].self, from: data)
        else { return [] }
        return computers
    }

    func remote() throws -> Remote {
        Remote(endpoint: endpoint, token: try Credentials.read(id))
    }
}

enum Credentials {
    private static func key(_ id: String) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: "app.hisyocode.phone.remote",
         kSecAttrAccount as String: id]
    }

    static func save(_ token: String, id: String) throws {
        var entry = key(id)
        entry[kSecValueData as String] = Data(token.utf8)
        entry[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        guard SecItemAdd(entry as CFDictionary, nil) == errSecSuccess else {
            throw CredentialError.storage
        }
    }

    static func read(_ id: String) throws -> String {
        var query = key(id)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        switch SecItemCopyMatching(query as CFDictionary, &result) {
        case errSecSuccess:
            guard let bytes = result as? Data, let token = String(data: bytes, encoding: .utf8) else {
                throw CredentialError.storage
            }
            return token
        case errSecItemNotFound: throw RemoteError.revoked
        default: throw CredentialError.storage
        }
    }

    static func remove(_ id: String) throws {
        let status = SecItemDelete(key(id) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw CredentialError.storage
        }
    }

    private enum CredentialError: LocalizedError {
        case storage
        var errorDescription: String? { "端末キーを読み書きできません" }
    }
}

@MainActor
final class PairStore: ObservableObject {
    @Published private(set) var computers = Computer.load()
    @Published private(set) var selectedID: String?
    @Published var path: [ThreadTarget] = []

    var selected: Computer? { computers.first { $0.id == selectedID } }

    init() {
        let saved = UserDefaults.standard.string(forKey: "phone.selectedComputer")
        selectedID = computers.contains { $0.id == saved } ? saved : computers.first?.id
    }

    func select(_ id: String) {
        if id != selectedID { path = [] }
        selectedID = id
        UserDefaults.standard.set(id, forKey: "phone.selectedComputer")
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
            UserDefaults.standard.set(selectedID, forKey: "phone.selectedComputer")
        }
        persist()
    }

    func open(device: String, thread: String) {
        guard computers.contains(where: { $0.id == device }) else { return }
        select(device)
        path = [ThreadTarget(key: thread)]
    }

    private func persist() {
        UserDefaults.standard.set(try? JSONEncoder().encode(computers), forKey: "phone.computers")
    }
}
