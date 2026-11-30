import SwiftUI

@main
@MainActor
struct HisyocodePhoneApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @StateObject private var store = PairStore()
    @StateObject private var notifications = PhoneNotifications.shared

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(store)
                .environmentObject(notifications)
        }
        .backgroundTask(.appRefresh(PhoneNotifications.refreshID)) {
            await PhoneNotifications.refresh()
        }
    }
}
