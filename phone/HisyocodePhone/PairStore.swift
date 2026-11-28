import Foundation
import SwiftUI

final class PairStore: ObservableObject, CustomStringConvertible, CustomDebugStringConvertible {
    @Published var origin: String
    @Published var token: String

    var paired: Bool { !origin.isEmpty && !token.isEmpty }

    var description: String { "PairStore(paired: \(paired))" }
    var debugDescription: String { description }

    init() {
        origin = UserDefaults.standard.string(forKey: "origin") ?? ""
        token = UserDefaults.standard.string(forKey: "token") ?? ""
    }

    func apply(url: String) {
        let raw = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let u = URL(string: raw) else { return }
        var origin = "\(u.scheme ?? "http")://\(u.host ?? "")"
        if let port = u.port { origin += ":\(port)" }
        // origin は scheme://host[:port] だけ。トークンは fragment の k、無ければ query の k。
        if origin.contains("#") || origin.contains("?") || origin.contains("k=") { return }
        let k = Self.shareToken(in: raw) ?? token
        self.origin = origin
        self.token = k
        UserDefaults.standard.set(origin, forKey: "origin")
        UserDefaults.standard.set(k, forKey: "token")
    }

    func clear() {
        origin = ""
        token = ""
        UserDefaults.standard.removeObject(forKey: "origin")
        UserDefaults.standard.removeObject(forKey: "token")
    }

    /// `#` の k を先に、無ければ `?` の k。どちらも無ければ nil。値はそのまま返す。
    private static func shareToken(in raw: String) -> String? {
        let hash = raw.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false)
        let beforeHash = hash.first ?? Substring()
        let fragment = hash.count > 1 ? hash[1] : Substring()
        let queryParts = beforeHash.split(separator: "?", maxSplits: 1, omittingEmptySubsequences: false)
        let query = queryParts.count > 1 ? queryParts[1] : Substring()
        let fromFragment = value(named: "k", in: fragment)
        if !fromFragment.isEmpty { return fromFragment }
        let fromQuery = value(named: "k", in: query)
        if !fromQuery.isEmpty { return fromQuery }
        return nil
    }

    private static func value(named name: String, in params: Substring) -> String {
        for part in params.split(separator: "&") {
            let pair = part.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            if pair.count == 2, pair[0] == Substring(name) {
                return String(pair[1])
            }
        }
        return ""
    }
}
