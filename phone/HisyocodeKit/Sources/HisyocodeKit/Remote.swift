import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

public enum RemoteError: LocalizedError, Equatable, Sendable {
    case invalidLink, pairingRejected, throttled, revoked, unreachable, invalidResponse
    case rpc(String)

    public var errorDescription: String? {
        switch self {
        case .invalidLink: "共有 URL を確認"
        case .pairingRejected: "接続できませんでした。PC で新しい QR を出してください"
        case .throttled: "接続できませんでした。少し待ってから再試行してください"
        case .revoked: "接続が解除されました"
        case .unreachable: "PC に接続できません"
        case .invalidResponse: "PC の応答を読めません"
        case .rpc(let message):
            switch message {
            case "unauthorized": "接続が解除されました"
            case "invalid request": "操作を確認"
            case "unknown method": "PC の hisyocode を更新"
            default: message
            }
        }
    }
}

public struct PairingLink: Sendable {
    public let endpoint: URL
    public let code: String

    public init(_ text: String) throws {
        guard var url = URLComponents(string: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              let scheme = url.scheme?.lowercased(), ["http", "https"].contains(scheme),
              let host = url.host, !host.isEmpty,
              url.user == nil, url.password == nil, url.query == nil,
              url.path.isEmpty || url.path == "/",
              let fragment = url.fragment, fragment.hasPrefix("k=")
        else { throw RemoteError.invalidLink }
        let code = String(fragment.dropFirst(2))
        guard (16...256).contains(code.utf8.count),
              code.utf8.allSatisfy({ (48...57).contains($0) || (65...90).contains($0)
                  || (97...122).contains($0) || $0 == 45 || $0 == 95 })
        else { throw RemoteError.invalidLink }
        url.scheme = scheme
        url.fragment = nil
        url.path = ""
        guard let endpoint = url.url else { throw RemoteError.invalidLink }
        self.endpoint = endpoint
        self.code = code
    }
}

public struct PairedDevice: Decodable, Sendable {
    public let deviceId: String
    public let computerName: String
    public let token: String
}

private final class RejectRedirects: NSObject, URLSessionTaskDelegate, Sendable {
    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

private func endpoint(_ root: URL, path: String, webSocket: Bool = false) throws -> URL {
    guard var url = URLComponents(url: root, resolvingAgainstBaseURL: false) else {
        throw RemoteError.invalidLink
    }
    url.path = path
    if webSocket { url.scheme = url.scheme == "https" ? "wss" : "ws" }
    guard let endpoint = url.url else { throw RemoteError.invalidLink }
    return endpoint
}

public struct Remote: Sendable {
    private let root: URL
    private let token: String
    private static let session: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = 12
        configuration.timeoutIntervalForResource = 20
        return URLSession(configuration: configuration, delegate: RejectRedirects(), delegateQueue: nil)
    }()

    private static let slowSession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = 120
        configuration.timeoutIntervalForResource = 120
        return URLSession(configuration: configuration, delegate: RejectRedirects(), delegateQueue: nil)
    }()
    private static let slowMethods: Set<String> = ["phone.commit", "phone.git", "phone.prs"]

    public init(endpoint: URL, token: String) {
        root = endpoint
        self.token = token
    }

    public static func pair(_ link: PairingLink, deviceName: String) async throws -> PairedDevice {
        var request = URLRequest(url: try endpoint(link.endpoint, path: "/pair"))
        request.setValue("phone", forHTTPHeaderField: "X-Hisyocode-Token-Scope")
        request.setValue(link.code, forHTTPHeaderField: "X-Hisyocode-Pairing-Code")
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~")
        let name = String(deviceName.prefix(64))
        request.setValue(name.addingPercentEncoding(withAllowedCharacters: allowed), forHTTPHeaderField: "X-Hisyocode-Device-Name")
        let (data, status) = try await requestData(request)
        switch status {
        case 200: return try decode(PairedDevice.self, from: data)
        case 401: throw RemoteError.pairingRejected
        case 429: throw RemoteError.throttled
        default: throw RemoteError.invalidResponse
        }
    }

    public func call<Body: Decodable & Sendable>(_ rpc: RPCRequest, as type: Body.Type = Body.self) async throws -> Body {
        var request = URLRequest(url: try endpoint(root, path: "/phone"))
        request.httpMethod = "POST"
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(rpc)
        let (data, status) = try await Self.requestData(request, session: Self.slowMethods.contains(rpc.method) ? Self.slowSession : Self.session)
        if status == 401 { throw RemoteError.revoked }
        guard status == 200 else { throw RemoteError.invalidResponse }
        return try Self.decode(RPCReply<Body>.self, from: data).result(for: rpc)
    }

    public func openSocket() throws -> RemoteSocket {
        var request = URLRequest(url: try endpoint(root, path: "/phone", webSocket: true))
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        let socket = Self.session.webSocketTask(with: request)
        socket.maximumMessageSize = 32 * 1024 * 1024
        socket.resume()
        return RemoteSocket(socket)
    }

    private static func requestData(_ request: URLRequest, session: URLSession = session) async throws -> (Data, Int) {
        let result: (Data, URLResponse)
        do { result = try await session.data(for: request) }
        catch {
            try Task.checkCancellation()
            throw RemoteError.unreachable
        }
        guard let response = result.1 as? HTTPURLResponse else { throw RemoteError.invalidResponse }
        return (result.0, response.statusCode)
    }

    fileprivate static func decode<Value: Decodable>(_ type: Value.Type, from data: Data) throws -> Value {
        do { return try JSONDecoder().decode(type, from: data) }
        catch { throw RemoteError.invalidResponse }
    }
}

public actor RemoteSocket {
    private let socket: URLSessionWebSocketTask
    private var inFlight = false

    fileprivate init(_ socket: URLSessionWebSocketTask) {
        self.socket = socket
    }

    public func close() {
        socket.cancel(with: .goingAway, reason: nil)
    }

    public func call<Body: Decodable & Sendable>(_ rpc: RPCRequest, as type: Body.Type = Body.self) async throws -> Body {
        guard !inFlight else { throw RemoteError.invalidResponse }
        inFlight = true
        defer { inFlight = false }
        let data = try JSONEncoder().encode(rpc)
        let reply: URLSessionWebSocketTask.Message
        do {
            let socket = socket
            reply = try await withTaskCancellationHandler {
                try await socket.send(.string(String(decoding: data, as: UTF8.self)))
                return try await socket.receive()
            } onCancel: {
                socket.cancel(with: .goingAway, reason: nil)
            }
        } catch {
            try Task.checkCancellation()
            throw RemoteError.unreachable
        }
        guard case let .string(json) = reply else { throw RemoteError.invalidResponse }
        let response = try Remote.decode(RPCReply<Body>.self, from: Data(json.utf8))
        if response.error == "unauthorized" { throw RemoteError.revoked }
        return try response.result(for: rpc)
    }
}
