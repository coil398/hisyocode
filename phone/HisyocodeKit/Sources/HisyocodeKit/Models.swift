import Foundation

public enum JSONValue: Codable, Sendable {
    case string(String)
    case bool(Bool)
    case integer(UInt64)
    case array([JSONValue])
    case object([String: JSONValue])
    case null

    public init(from decoder: any Decoder) throws {
        let value = try decoder.singleValueContainer()
        if value.decodeNil() { self = .null }
        else if let bool = try? value.decode(Bool.self) { self = .bool(bool) }
        else if let integer = try? value.decode(UInt64.self) { self = .integer(integer) }
        else if let string = try? value.decode(String.self) { self = .string(string) }
        else if let array = try? value.decode([JSONValue].self) { self = .array(array) }
        else { self = .object(try value.decode([String: JSONValue].self)) }
    }

    public func encode(to encoder: any Encoder) throws {
        var value = encoder.singleValueContainer()
        switch self {
        case .string(let string): try value.encode(string)
        case .bool(let bool): try value.encode(bool)
        case .integer(let integer): try value.encode(integer)
        case .array(let array): try value.encode(array)
        case .object(let object): try value.encode(object)
        case .null: try value.encodeNil()
        }
    }
}

public struct RPCRequest: Encodable, Sendable {
    public let id: String
    public let method: String
    public let body: [String: JSONValue]

    public init(_ method: String, _ body: [String: JSONValue] = [:], id: String = UUID().uuidString) {
        self.id = id
        self.method = method
        self.body = body
    }
}

public struct RPCReply<Body: Decodable & Sendable>: Decodable, Sendable {
    public let id: String
    public let body: Body?
    public let error: String?

    private enum CodingKeys: String, CodingKey { case id, body, error }

    public init(from decoder: any Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        id = try fields.decode(String.self, forKey: .id)
        error = try fields.decodeIfPresent(String.self, forKey: .error)
        body = error == nil ? .some(try fields.decode(Body.self, forKey: .body)) : nil
    }

    public func result(for request: RPCRequest) throws -> Body {
        guard id == request.id else { throw RemoteError.invalidResponse }
        if let error { throw RemoteError.rpc(error) }
        guard let body else { throw RemoteError.invalidResponse }
        return body
    }
}

public struct Location: Codable, Hashable, Sendable {
    public let type: String
    public let distro: String?

    public var json: JSONValue {
        var fields: [String: JSONValue] = ["type": .string(type)]
        if let distro { fields["distro"] = .string(distro) }
        return .object(fields)
    }
}

public enum ThreadStatus: String, Decodable, Sendable {
    case none, running, waitingApproval, completed, interrupted, failed, unknown

    public init(from decoder: any Decoder) throws {
        self = Self(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
    }

    public var isBusy: Bool { self == .running || self == .waitingApproval }
    public var isNotifiable: Bool { self == .waitingApproval || self == .completed || self == .failed }
}

public struct ThreadTarget: Hashable, Codable, Sendable {
    public let key: String
    public let threadId: String?

    public init(key: String, threadId: String? = nil) {
        self.key = key
        self.threadId = threadId
    }

    public var fields: [String: JSONValue] {
        var fields: [String: JSONValue] = ["key": .string(key)]
        if let threadId { fields["threadId"] = .string(threadId) }
        return fields
    }
}

public struct ThreadSummary: Decodable, Equatable, Identifiable, Sendable {
    public let key: String
    public let title: String
    public let provider: String
    public let cwd: String?
    public let location: Location
    public let parent: String?
    public let status: ThreadStatus
    public let unread: Bool
    public let approvalCount: Int
    public let notice: String?
    public let updatedAt: UInt64?
    public let threadId: String?

    public var id: String { key }
    public var target: ThreadTarget { ThreadTarget(key: key, threadId: threadId) }
}

public struct Project: Decodable, Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let cwd: String?
    public let location: Location
    public let unreadCount: Int
    public let threads: [ThreadSummary]
}

public struct ThreadDetail: Decodable, Equatable, Sendable {
    public let thread: ThreadSummary
    public let observed: [UInt64]?
    public let turns: [Turn]
    public let approvals: [Approval]
    public let totalTurns: Int
    public let queue: [QueueItem]
    public let supportsImages: Bool
    public let canSteer: Bool
    public let canSendNow: Bool
    public let canInterrupt: Bool
    public let canSend: Bool
    public let model: String?
}

public struct Turn: Decodable, Equatable, Identifiable, Sendable {
    public let index: UInt64
    public let items: [TranscriptItem]
    public var id: UInt64 { index }
}

public struct TranscriptItem: Decodable, Equatable, Sendable {
    public let kind: String
    public let text: String
    public let detail: String?

    public var isWork: Bool { ["work", "command", "file"].contains(kind) }
}

public struct Approval: Decodable, Equatable, Identifiable, Sendable {
    public let id: String
    public let kind: String
    public let detail: String
    public let buttons: Bool
    public let questions: [InputQuestion]
}

public struct InputQuestion: Decodable, Equatable, Identifiable, Sendable {
    public let id: String
    public let header: String
    public let question: String
    public let options: [InputOption]
    public let isSecret: Bool
    public let isOther: Bool

    private enum CodingKeys: String, CodingKey {
        case id, header, question, options
        case isSecret = "is_secret"
        case isOther = "is_other"
    }
}

public struct InputOption: Decodable, Equatable, Sendable {
    public let label: String
    public let description: String
}

public struct QueueItem: Decodable, Equatable, Identifiable, Sendable {
    public let id: String
    public let text: String
    public let images: Int
    public let error: String?
}

public struct DiffFile: Decodable, Identifiable, Sendable {
    public let path: String
    public let untracked: Bool
    public let added: Int
    public let removed: Int
    public let patch: String
    public var id: String { path }
}

public struct Provider: Decodable, Identifiable, Sendable {
    public struct Availability: Decodable, Sendable {
        public let type: String
    }

    public let id: String
    public let availability: Availability
}

public struct ModelCatalog: Decodable, Sendable {
    public let revision: UInt64
    public let refreshing: Bool
    public let entries: [ModelList]

    public func models(provider: String, location: Location) -> [AgentModel] {
        entries.first {
            $0.provider.caseInsensitiveCompare(provider) == .orderedSame && $0.location == location
        }?.models ?? []
    }
}

public struct ModelList: Decodable, Sendable {
    public let provider: String
    public let location: Location
    public let state: String
    public let models: [AgentModel]
}

public struct AgentModel: Decodable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let efforts: [String]
    public let defaultEffort: String?
    public let effortLabels: [String: String]?

    private enum CodingKeys: String, CodingKey { case id, name, efforts, defaultEffort, effortLabels }

    public init(from decoder: any Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        id = try fields.decode(String.self, forKey: .id)
        name = try fields.decode(String.self, forKey: .name)
        efforts = try fields.decodeIfPresent([String].self, forKey: .efforts) ?? []
        defaultEffort = try fields.decodeIfPresent(String.self, forKey: .defaultEffort)
        effortLabels = try fields.decodeIfPresent([String: String].self, forKey: .effortLabels)
    }
}

public struct OK: Decodable, Sendable {
    public let ok: Bool
}

public struct ServerStatus: Decodable, Sendable {
    public let ok: Bool
    public let push: Bool
}

public struct StartedThread: Decodable, Sendable {
    public let threadId: String
}

public struct SendResult: Decodable, Sendable {
    public let queued: Bool
    public let id: String?
}
