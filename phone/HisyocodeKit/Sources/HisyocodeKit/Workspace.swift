import Foundation

public struct WorkspaceEntry: Decodable, Equatable, Identifiable, Hashable, Sendable {
    public let name: String
    public let path: String
    public let directory: Bool
    public var id: String { path }
}

public struct WorkspaceFiles: Decodable, Equatable, Sendable {
    public let path: String
    public let entries: [WorkspaceEntry]
}

public struct WorkspaceFile: Decodable, Equatable, Sendable {
    public let name: String
    public let kind: String
    public let text: String?
    public let mime: String?
    public let data: String?

    public var imageData: Data? { data.flatMap { Data(base64Encoded: $0) } }
}

public struct TerminalState: Decodable, Equatable, Sendable {
    public let version: UInt64
    public let running: Bool
    public let text: String?
}

public struct GitChange: Decodable, Equatable, Identifiable, Sendable {
    public let path: String
    public let added: Int
    public let removed: Int
    public let untracked: Bool
    public let deleted: Bool
    public var id: String { path }
}

public struct GitCheck: Decodable, Equatable, Identifiable, Sendable {
    public let name: String
    public let state: String
    public let url: String?
    public var id: String { name + (url ?? "") }
}

public struct GitPull: Decodable, Equatable, Sendable {
    public let number: UInt64
    public let title: String
    public let url: String
    public let state: String
    public let review: String?
    public let checks: [GitCheck]
}

public struct GitState: Decodable, Equatable, Sendable {
    public let repository: Bool
    public let branch: String?
    public let files: [GitChange]
    public let pr: GitPull?
}

public struct PullSummary: Decodable, Equatable, Identifiable, Sendable {
    public let number: UInt64
    public let title: String
    public let head: String
    public let base: String
    public let url: String
    public var id: UInt64 { number }
}

public struct PullList: Decodable, Equatable, Sendable {
    public let prs: [PullSummary]
}

public struct CommitResult: Decodable, Equatable, Sendable {
    public let committed: Bool
    public let pushed: Bool
}

public enum WorkspaceLink {
    /// 会話のリンク先を作業フォルダからの相対パスにする。行番号とフォルダの外は取り除く。
    public static func relativePath(_ target: String, root: String?) -> String {
        var path = target
        if let range = path.range(of: #"(:\d+(:\d+)?|#L\d+.*)$"#, options: .regularExpression) {
            path.removeSubrange(range)
        }
        path = path.replacingOccurrences(of: "\\", with: "/")
        if let root {
            let base = root.replacingOccurrences(of: "\\", with: "/").trimmingCharacters(in: CharacterSet(charactersIn: "/"))
            if path.hasPrefix("/" + base + "/") { path.removeFirst(base.count + 2) }
        }
        if path.hasPrefix("./") { path.removeFirst(2) }
        return path
    }
}
