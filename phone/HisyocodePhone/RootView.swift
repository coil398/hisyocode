import SwiftUI
import HisyocodeKit

struct RootView: View {
    @EnvironmentObject private var store: PairStore
    @EnvironmentObject private var notifications: PhoneNotifications
    @Environment(\.scenePhase) private var scenePhase
    @State private var pairing = false
    @State private var connections = false
    @State private var palette = false

    // キーボードのショートカット。見えない操作として常に有効にする。
    private var shortcuts: some View {
        ZStack {
            Button("スレッドを検索") { palette = true }
                .keyboardShortcut("k", modifiers: .command)
            ForEach(Array(store.recentThreads.prefix(9).enumerated()), id: \.offset) { index, thread in
                Button(thread.title) { store.path = [thread.target] }
                    .keyboardShortcut(KeyEquivalent(Character(String(index + 1))), modifiers: .command)
            }
        }
        .opacity(0)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }

    var body: some View {
        NavigationStack(path: $store.path) {
            Group {
                if let computer = store.selected {
                    ProjectsView(computer: computer) { store.path.append($0) }
                        .id(computer.id)
                } else {
                    Button { pairing = true } label: {
                        Label("PC を追加", systemImage: "plus.circle")
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
            .navigationTitle("スレッド")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Menu {
                        ForEach(store.computers) { computer in
                            Button {
                                store.select(computer.id)
                            } label: {
                                Label(computer.name, systemImage: store.selectedID == computer.id ? "checkmark" : "desktopcomputer")
                            }
                        }
                        Button("PC を追加", systemImage: "plus") { pairing = true }
                        Button("接続", systemImage: "gearshape") { connections = true }
                    } label: {
                        Label(store.selected?.name ?? "接続", systemImage: "desktopcomputer")
                    }
                }
            }
            .navigationDestination(for: ThreadTarget.self) { target in
                if let computer = store.selected {
                    ThreadView(computer: computer, target: target).id(computer.id + target.key + (target.threadId ?? ""))
                }
            }
        }
        .background { shortcuts }
        .sheet(isPresented: $palette) {
            ThreadPalette(threads: store.recentThreads) { thread in
                palette = false
                store.path = [thread.target]
            }
        }
        .sheet(isPresented: $pairing) { PairView() }
        .sheet(isPresented: $connections) { ConnectionsView() }
        .onChange(of: notifications.destination, initial: true) { _, destination in
            if let destination {
                pairing = false
                connections = false
                store.open(device: destination.device, thread: destination.thread)
                notifications.destination = nil
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .background { PhoneNotifications.schedule() }
            if phase == .active { notifications.activate() }
        }
        .task(id: store.computers) { notifications.activate() }
    }
}

struct ProjectsView: View {
    let computer: Computer
    let open: (ThreadTarget) -> Void
    @EnvironmentObject private var store: PairStore
    @Environment(\.scenePhase) private var scenePhase
    @State private var projects: [Project] = []
    @State private var collapsed: Set<String> = []
    @State private var error: String?
    @State private var loaded = false
    @State private var newThread: Project?

    var body: some View {
        List {
            if let error {
                Text(error).foregroundStyle(.secondary)
            }
            ForEach(projects) { project in
                Section {
                    if !collapsed.contains(project.id) {
                        ForEach(project.threads) { thread in
                            Button { open(thread.target) } label: { ThreadRow(thread: thread) }
                                .buttonStyle(.plain)
                        }
                    }
                } header: {
                    HStack {
                        Button {
                            if !collapsed.insert(project.id).inserted { collapsed.remove(project.id) }
                        } label: {
                            HStack(spacing: 6) {
                                Image(systemName: collapsed.contains(project.id) ? "chevron.right" : "chevron.down")
                                Text(project.name).lineLimit(1)
                                if project.unreadCount > 0 {
                                    Text(project.unreadCount, format: .number)
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(Color.accentColor)
                                }
                            }
                        }
                        .buttonStyle(.plain)
                        Spacer()
                        if project.cwd != nil {
                            Button { newThread = project } label: {
                                Image(systemName: "plus").padding(5)
                            }
                            .buttonStyle(.borderless)
                            .accessibilityLabel("新しいスレッド")
                        }
                    }
                    .textCase(nil)
                }
            }
        }
        .listStyle(.insetGrouped)
        .overlay {
            if !loaded && error == nil { ProgressView() }
            if loaded && projects.isEmpty && error == nil {
                ContentUnavailableView("スレッドがありません", systemImage: "bubble.left.and.bubble.right")
            }
        }
        .refreshable { await refresh() }
        .task(id: scenePhase) {
            if scenePhase == .active { await live() }
        }
        .sheet(item: $newThread) { project in
            NewThreadView(computer: computer, project: project) { target in
                newThread = nil
                open(target)
            }
        }
    }

    private func apply(_ snapshot: [Project]) {
        if snapshot != projects { projects = snapshot }
        let threads = snapshot.flatMap(\.threads)
        if threads != store.recentThreads { store.recentThreads = threads }
        loaded = true
        error = nil
        PhoneNotifications.observe(snapshot, computer: computer.id)
    }

    private func refresh() async {
        do { apply(try await computer.remote().call(RPCRequest("phone.list"))) }
        catch is CancellationError { }
        catch { self.error = error.localizedDescription }
    }

    private func live() async {
        while !Task.isCancelled {
            do {
                let remote = try computer.remote()
                let socket = try remote.openSocket()
                do {
                    while !Task.isCancelled {
                        apply(try await socket.call(RPCRequest("phone.list")))
                        try await Task.sleep(for: .seconds(2))
                    }
                    await socket.close()
                } catch {
                    await socket.close()
                    throw error
                }
            } catch is CancellationError { return }
            catch {
                // An HTTP status distinguishes a revoked key from a failed socket upgrade.
                await refresh()
                if self.error == nil { self.error = "ライブ接続を再試行中" }
                try? await Task.sleep(for: .seconds(3))
            }
        }
    }
}

struct ThreadPalette: View {
    let threads: [ThreadSummary]
    let open: (ThreadSummary) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @FocusState private var focused: Bool

    private var matches: [ThreadSummary] {
        let text = query.trimmingCharacters(in: .whitespaces)
        return text.isEmpty ? threads : threads.filter { $0.title.localizedCaseInsensitiveContains(text) }
    }

    var body: some View {
        NavigationStack {
            List(matches) { thread in
                Button { open(thread) } label: { ThreadRow(thread: thread) }
                    .buttonStyle(.plain)
            }
            .safeAreaInset(edge: .top) {
                TextField("スレッドを検索", text: $query)
                    .textFieldStyle(.roundedBorder)
                    .focused($focused)
                    .onSubmit { if let first = matches.first { open(first) } }
                    .padding(.horizontal)
                    .padding(.vertical, 8)
                    .background(.bar)
            }
            .navigationTitle("スレッド")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("閉じる") { dismiss() } }
            .onAppear { focused = true }
        }
    }
}

struct ThreadRow: View {
    let thread: ThreadSummary

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: providerIcon(thread.provider))
                .frame(width: 22)
                .foregroundStyle(.secondary)
                .accessibilityLabel(providerName(thread.provider))
            Text(thread.title).fontWeight(thread.unread ? .semibold : .regular).lineLimit(2)
            Spacer(minLength: 4)
            if thread.unread {
                Circle().fill(Color.accentColor).frame(width: 7, height: 7)
                    .accessibilityLabel("未読")
            }
            StatusIcon(status: thread.status, approvals: thread.approvalCount)
        }
        .contentShape(Rectangle())
        .padding(.vertical, 3)
    }
}

struct StatusIcon: View {
    let status: ThreadStatus
    let approvals: Int

    var body: some View {
        switch status {
        case .running: ProgressView().controlSize(.small).accessibilityLabel("実行中")
        case .waitingApproval:
            Label(approvals > 1 ? "\(approvals)" : "要対応", systemImage: "exclamationmark.circle")
                .foregroundStyle(.orange).font(.caption)
        case .failed:
            Image(systemName: "xmark.circle").foregroundStyle(.red).accessibilityLabel("失敗")
        case .completed:
            Image(systemName: "checkmark.circle").foregroundStyle(.secondary).accessibilityLabel("完了")
        case .interrupted:
            Image(systemName: "stop.circle").foregroundStyle(.secondary).accessibilityLabel("停止")
        default: EmptyView()
        }
    }
}

func providerName(_ provider: String) -> String {
    switch provider.lowercased() {
    case "codex": "Codex"
    case "claude": "Claude"
    case "opencode": "OpenCode"
    case "grok": "Grok"
    case "cursor": "Cursor"
    case "devin": "Devin"
    case "agy", "antigravity": "Antigravity"
    default: provider
    }
}

private func providerIcon(_ provider: String) -> String {
    switch provider.lowercased() {
    case "codex": "terminal"
    case "claude": "sun.max"
    case "opencode": "chevron.left.forwardslash.chevron.right"
    case "grok": "bolt.circle"
    case "cursor": "cursorarrow"
    case "devin": "brain"
    case "agy", "antigravity": "sparkles"
    default: "cpu"
    }
}

struct ConnectionsView: View {
    @EnvironmentObject private var store: PairStore
    @EnvironmentObject private var notifications: PhoneNotifications
    @Environment(\.dismiss) private var dismiss
    @State private var error: String?
    @State private var remove: Computer?

    var body: some View {
        NavigationStack {
            List {
                if let error { Text(error).foregroundStyle(.red) }
                Section("PC") {
                    ForEach(store.computers) { computer in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(computer.name)
                            Text(computer.endpoint.absoluteString).font(.caption).foregroundStyle(.secondary)
                        }
                        .swipeActions {
                            Button("外す", role: .destructive) { remove = computer }
                        }
                    }
                }
                Section("通知") {
                    Toggle("バックグラウンド更新", isOn: Binding(
                        get: { notifications.localEnabled },
                        set: { enabled in Task { await notifications.setLocal(enabled) } }
                    ))
                    if PhoneNotifications.pushAvailable {
                        Toggle("プッシュ通知", isOn: Binding(
                            get: { notifications.pushEnabled },
                            set: { enabled in Task { await notifications.setPush(enabled) } }
                        ))
                    }
                    if let error = notifications.error { Text(error).foregroundStyle(.red) }
                }
                ForEach(store.computers) { computer in
                    Section("\(computer.name) の通知") {
                        ComputerNotificationFilters(computer: computer)
                    }
                }
            }
            .navigationTitle("接続")
            .toolbar { Button("閉じる") { dismiss() } }
            .confirmationDialog(remove?.name ?? "PC", isPresented: Binding(
                get: { remove != nil }, set: { if !$0 { remove = nil } }
            ), titleVisibility: .visible) {
                if let computer = remove {
                    Button("外す", role: .destructive) {
                        Task {
                            do { try await store.remove(computer); error = nil }
                            catch { self.error = error.localizedDescription }
                        }
                    }
                }
            }
        }
    }
}


private struct ComputerNotificationFilters: View {
    let computer: Computer
    @State private var status: PhoneNotificationStatus?
    @State private var saving = false
    @State private var error: String?

    var body: some View {
        if let status {
            Text(status.registered ? "プッシュ通知の登録あり" : "プッシュ通知の登録なし")
                .font(.caption).foregroundStyle(.secondary)
            ForEach(PhoneNoticeKind.allCases, id: \.rawValue) { kind in
                Toggle(kind.label, isOn: Binding(
                    get: { status.filters[kind.rawValue] ?? true },
                    set: { enabled in Task { await update(kind, enabled: enabled) } }
                ))
                .disabled(saving)
            }
            if let error { Text(error).foregroundStyle(.red) }
        } else {
            Button(error ?? "通知設定を読み込み中") { Task { await load() } }
                .disabled(error == nil)
                .task(id: computer.id) { await load() }
        }
    }

    private func load() async {
        do {
            status = try await computer.remote().call(RPCRequest("phone.notifications"))
            error = nil
        } catch { self.error = error.localizedDescription }
    }

    private func update(_ kind: PhoneNoticeKind, enabled: Bool) async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            status = try await computer.remote().call(RPCRequest("phone.setNotification", [
                "kind": .string(kind.rawValue), "enabled": .bool(enabled),
            ]))
            error = nil
        } catch { self.error = error.localizedDescription }
    }
}
