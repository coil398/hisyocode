import BackgroundTasks
import Combine
import HisyocodeKit
import UIKit
import UserNotifications

@MainActor
final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        UNUserNotificationCenter.current().delegate = self
        return true
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        PhoneNotifications.shared.received(token: deviceToken.map { String(format: "%02x", $0) }.joined())
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: any Error) {
        PhoneNotifications.shared.error = "プッシュ通知を登録できません"
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse
    ) async {
        let data = response.notification.request.content.userInfo
        if let device = data["deviceId"] as? String, let thread = data["threadKey"] as? String {
            await MainActor.run {
                PhoneNotifications.shared.destination = NotificationDestination(device: device, thread: thread)
            }
        }
    }
}

struct NotificationDestination: Equatable, Sendable {
    let device: String
    let thread: String
}

enum PhoneNoticeKind: String, CaseIterable {
    case completed, failed, waitingApproval

    var label: String {
        switch self {
        case .completed: "完了の通知"
        case .failed: "失敗の通知"
        case .waitingApproval: "承認待ちの通知"
        }
    }
}

struct PhoneNotificationStatus: Decodable, Sendable {
    let filters: [String: Bool]
    let registered: Bool
}

@MainActor
final class PhoneNotifications: ObservableObject {
    static let shared = PhoneNotifications()

    private static let localKey = "phone.localNotifications"
    private static let pushKey = "phone.pushNotifications"
    private static let registrationKey = "phone.pushRegistered"
    private static let snapshotsKey = "phone.notificationSnapshots"

    nonisolated static var refreshID: String { (Bundle.main.bundleIdentifier ?? "app.hisyocode.phone") + ".refresh" }
    static var pushAvailable: Bool {
        let value = Bundle.main.object(forInfoDictionaryKey: "HisyocodePushEntitlements") as? String
        return !(value ?? "").isEmpty
    }

    @Published private(set) var localEnabled = UserDefaults.standard.bool(forKey: PhoneNotifications.localKey)
    @Published private(set) var pushEnabled = UserDefaults.standard.bool(forKey: PhoneNotifications.pushKey)
    @Published var destination: NotificationDestination?
    @Published var error: String?
    private var token: String?
    private var syncing = false
    private var syncAgain = false

    private struct Snapshot: Codable {
        let observedAt: UInt64
        let notices: [String: String]
    }

    private static var snapshots: [String: Snapshot] {
        get {
            guard let data = UserDefaults.standard.data(forKey: snapshotsKey),
                  let value = try? JSONDecoder().decode([String: Snapshot].self, from: data)
            else { return [:] }
            return value
        }
        set { UserDefaults.standard.set(try? JSONEncoder().encode(newValue), forKey: snapshotsKey) }
    }

    private static var registered: Set<String> {
        get { Set(UserDefaults.standard.stringArray(forKey: registrationKey) ?? []) }
        set { UserDefaults.standard.set(Array(newValue), forKey: registrationKey) }
    }

    private static func authorized() async -> Bool {
        do {
            return try await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge])
        } catch { return false }
    }

    func setLocal(_ enabled: Bool) async {
        if enabled {
            guard await Self.authorized() else { error = "通知を許可してください"; return }
        }
        localEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: Self.localKey)
        error = nil
        if enabled { Self.schedule() }
        else { BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: Self.refreshID) }
    }

    func setPush(_ enabled: Bool) async {
        if enabled {
            guard await Self.authorized() else { error = "通知を許可してください"; return }
        }
        pushEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: Self.pushKey)
        error = nil
        if enabled { UIApplication.shared.registerForRemoteNotifications() }
        else {
            UIApplication.shared.unregisterForRemoteNotifications()
            token = nil
            await sync()
        }
    }

    func activate() {
        if pushEnabled && Self.pushAvailable {
            if token == nil { UIApplication.shared.registerForRemoteNotifications() }
            else { Task { await sync() } }
        } else if !Self.registered.isEmpty {
            Task { await sync() }
        }
    }

    func received(token: String) {
        guard pushEnabled else { return }
        self.token = token
        Task { await sync() }
    }

    private func sync() async {
        if syncing { syncAgain = true; return }
        syncing = true
        repeat {
            syncAgain = false
            let enabling = pushEnabled && Self.pushAvailable
            if enabling && token == nil { break }
            let value = enabling ? token.map(JSONValue.string) ?? .null : .null
            let computers = Computer.load()
            var registration = Self.registered.intersection(computers.map(\.id))
            var failure: String?
            for computer in computers where enabling || registration.contains(computer.id) {
                do {
                    _ = try await computer.remote().call(RPCRequest("phone.push", ["token": value]), as: OK.self)
                    if enabling { registration.insert(computer.id) }
                    else { registration.remove(computer.id) }
                } catch RemoteError.revoked {
                    registration.remove(computer.id)
                } catch {
                    failure = error.localizedDescription
                }
            }
            Self.registered = registration
            error = failure
        } while syncAgain
        syncing = false
    }

    static func schedule() {
        guard UserDefaults.standard.bool(forKey: localKey) else { return }
        let request = BGAppRefreshTaskRequest(identifier: refreshID)
        request.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
        do { try BGTaskScheduler.shared.submit(request) }
        catch {
            if (error as? BGTaskScheduler.Error)?.code != .tooManyPendingTaskRequests {
                shared.error = "バックグラウンド更新を予約できません"
            }
        }
    }

    static func observe(_ projects: [Project], computer: String) {
        _ = record(projects, computer: computer)
    }

    private static func record(_ projects: [Project], computer: String) -> [ThreadSummary] {
        let now = UInt64(Date().timeIntervalSince1970 * 1000)
        var stored = snapshots
        let previous = stored[computer]
        let threads = projects.flatMap(\.threads)
        var notices: [String: String] = [:]
        for thread in threads { notices[thread.key] = thread.notice ?? "" }
        stored[computer] = Snapshot(observedAt: now, notices: notices)
        snapshots = stored
        guard let previous else { return [] }
        return threads.filter { thread in
            guard let notice = thread.notice, thread.status.isNotifiable else { return false }
            if let old = previous.notices[thread.key] { return old != notice }
            return thread.updatedAt.map { $0 >= previous.observedAt } ?? false
        }
    }

    static func refresh() async {
        schedule()
        guard UserDefaults.standard.bool(forKey: localKey) else { return }
        let center = UNUserNotificationCenter.current()
        for computer in Computer.load() {
            guard !Task.isCancelled else { return }
            do {
                let remote = try computer.remote()
                if UserDefaults.standard.bool(forKey: pushKey), registered.contains(computer.id) {
                    let status: ServerStatus = try await remote.call(RPCRequest("phone.status"))
                    if status.push { continue }
                }
                let filters: [String: Bool]
                do {
                    let status: PhoneNotificationStatus = try await remote.call(RPCRequest("phone.notifications"))
                    filters = status.filters
                } catch RemoteError.rpc("unknown method") {
                    filters = [:]
                }
                let projects: [Project] = try await remote.call(RPCRequest("phone.list"))
                for thread in record(projects, computer: computer.id) where filters[thread.status.rawValue] ?? true {
                    let content = UNMutableNotificationContent()
                    switch thread.status {
                    case .waitingApproval: content.title = "承認を待っています"
                    case .failed: content.title = "失敗しました"
                    default: content.title = "完了しました"
                    }
                    content.body = thread.title
                    content.sound = .default
                    content.userInfo = ["deviceId": computer.id, "threadKey": thread.key]
                    let id = "\(computer.id):\(thread.key):\(thread.notice ?? "")"
                    try await center.add(UNNotificationRequest(identifier: id, content: content, trigger: nil))
                }
            } catch RemoteError.revoked {
                registered.remove(computer.id)
            } catch is CancellationError {
                return
            } catch {
                // The next system refresh can try this PC again.
            }
        }
    }
}
