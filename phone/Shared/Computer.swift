import Foundation
import Security
import HisyocodeKit

/// アプリと共有拡張が同じ接続先と端末キーを読むための保存先。
enum AppGroup {
    static var identifier: String { Bundle.main.object(forInfoDictionaryKey: "HisyocodeAppGroup") as? String ?? "" }
    static var keychain: String { Bundle.main.object(forInfoDictionaryKey: "HisyocodeKeychainGroup") as? String ?? "" }
    static var defaults: UserDefaults { UserDefaults(suiteName: identifier) ?? .standard }
}

struct Computer: Codable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let endpoint: URL

    /// 共有前の保存先（アプリ専用の UserDefaults と Keychain）に残る接続先を共有側へ移す。
    private static func migrate() {
        let old = UserDefaults.standard
        guard AppGroup.defaults.data(forKey: "phone.computers") == nil,
              let data = old.data(forKey: "phone.computers"),
              let computers = try? JSONDecoder().decode([Self].self, from: data)
        else { return }
        for computer in computers {
            guard let token = Credentials.readUnshared(computer.id) else { continue }
            if (try? Credentials.read(computer.id)) != nil { continue }
            do { try Credentials.save(token, id: computer.id) }
            catch { return }
        }
        AppGroup.defaults.set(data, forKey: "phone.computers")
        if let selected = old.string(forKey: "phone.selectedComputer") {
            AppGroup.defaults.set(selected, forKey: "phone.selectedComputer")
        }
        old.removeObject(forKey: "phone.computers")
        old.removeObject(forKey: "phone.selectedComputer")
    }

    static func load() -> [Self] {
        migrate()
        guard let data = AppGroup.defaults.data(forKey: "phone.computers"),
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
         kSecAttrAccessGroup as String: AppGroup.keychain,
         kSecAttrAccount as String: id]
    }

    static func readUnshared(_ id: String) -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "app.hisyocode.phone.remote",
            kSecAttrAccount as String: id,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess, let bytes = result as? Data
        else { return nil }
        return String(data: bytes, encoding: .utf8)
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
