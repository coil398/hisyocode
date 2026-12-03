import SwiftUI
import UIKit
import HisyocodeKit

private enum WorkspaceMode: String, CaseIterable, Identifiable {
    case files = "ファイル", terminal = "ターミナル", git = "変更"
    var id: String { rawValue }
}

struct WorkspaceView: View {
    let computer: Computer
    let thread: ThreadSummary
    var file: String?
    @EnvironmentObject private var store: PairStore
    @Environment(\.dismiss) private var dismiss
    @State private var mode: WorkspaceMode = .files

    private var place: [String: JSONValue] {
        var fields: [String: JSONValue] = ["location": thread.location.json]
        if let cwd = thread.cwd { fields["cwd"] = .string(cwd) }
        return fields
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Picker("表示", selection: $mode) {
                    ForEach(WorkspaceMode.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.segmented)
                .padding(.horizontal)
                .padding(.bottom, 8)
                switch mode {
                case .files: FolderView(computer: computer, place: place, path: "", openFile: file)
                case .terminal: TerminalView(computer: computer, place: place)
                case .git: GitView(computer: computer, place: place, thread: thread) { target in
                    dismiss()
                    store.path.append(target)
                }
                }
            }
            .navigationTitle(mode.rawValue)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("閉じる") { dismiss() } }
        }
    }
}

private struct FolderView: View {
    let computer: Computer
    let place: [String: JSONValue]
    let path: String
    var openFile: String?
    @State private var listing: WorkspaceFiles?
    @State private var error: String?
    @State private var linked: WorkspaceEntry?
    @State private var linkOpened = false

    var body: some View {
        List {
            if let error { Text(error).foregroundStyle(.red) }
            ForEach(listing?.entries ?? []) { entry in
                NavigationLink(value: entry) {
                    Label(entry.name, systemImage: entry.directory ? "folder" : "doc")
                }
            }
        }
        .overlay {
            if listing == nil && error == nil { ProgressView() }
        }
        .navigationDestination(for: WorkspaceEntry.self) { entry in
            if entry.directory { FolderView(computer: computer, place: place, path: entry.path) }
            else { FileContentView(computer: computer, place: place, path: entry.path) }
        }
        .navigationDestination(item: $linked) { entry in
            FileContentView(computer: computer, place: place, path: entry.path)
        }
        .navigationTitle(path.isEmpty ? "ファイル" : (path.split(separator: "/").last.map(String.init) ?? path))
        .navigationBarTitleDisplayMode(.inline)
        .task {
            do {
                var fields = place
                fields["path"] = .string(path)
                listing = try await computer.remote().call(RPCRequest("phone.files", fields))
                error = nil
                if let openFile, !linkOpened {
                    linkOpened = true
                    linked = WorkspaceEntry(name: openFile, path: openFile, directory: false)
                }
            } catch is CancellationError { }
            catch { self.error = error.localizedDescription }
        }
        .refreshable {
            var fields = place
            fields["path"] = .string(path)
            do { listing = try await computer.remote().call(RPCRequest("phone.files", fields)) }
            catch is CancellationError { }
            catch { self.error = error.localizedDescription }
        }
    }
}

private struct FileContentView: View {
    let computer: Computer
    let place: [String: JSONValue]
    let path: String
    @State private var file: WorkspaceFile?
    @State private var error: String?

    var body: some View {
        ScrollView([.horizontal, .vertical]) {
            if let file {
                if file.kind == "image", let data = file.imageData, let image = UIImage(data: data) {
                    Image(uiImage: image).resizable().scaledToFit().padding()
                } else {
                    Text(verbatim: file.text ?? "")
                        .font(.footnote.monospaced())
                        .textSelection(.enabled)
                        .padding(10)
                }
            }
        }
        .overlay {
            if let error { Text(error).foregroundStyle(.red).padding() }
            else if file == nil { ProgressView() }
        }
        .navigationTitle(path.split(separator: "/").last.map(String.init) ?? path)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if let text = file?.text {
                Button("コピー", systemImage: "doc.on.doc") { UIPasteboard.general.string = text }
                    .labelStyle(.iconOnly)
            }
        }
        .task {
            var fields = place
            fields["path"] = .string(path)
            do { file = try await computer.remote().call(RPCRequest("phone.file", fields)) }
            catch is CancellationError { }
            catch { self.error = error.localizedDescription }
        }
    }
}

private struct TerminalView: View {
    let computer: Computer
    let place: [String: JSONValue]
    @State private var output = ""
    @State private var version: UInt64?
    @State private var line = ""
    @State private var error: String?
    @State private var columns = 48
    @State private var restart = false

    private static let keys: [(String, String)] = [
        ("Tab", "\t"), ("Esc", "\u{1b}"), ("Ctrl+C", "\u{03}"), ("Ctrl+D", "\u{04}"),
        ("↑", "\u{1b}[A"), ("↓", "\u{1b}[B"), ("←", "\u{1b}[D"), ("→", "\u{1b}[C"),
    ]

    var body: some View {
        VStack(spacing: 8) {
            GeometryReader { geometry in
                ScrollViewReader { reader in
                    ScrollView([.horizontal, .vertical]) {
                        Text(verbatim: output.isEmpty ? " " : output)
                            .font(.system(size: 12, design: .monospaced))
                            .textSelection(.enabled)
                            .padding(8)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .id("end")
                    }
                    .onChange(of: output) { _, _ in reader.scrollTo("end", anchor: .bottom) }
                }
                .background(Color.secondary.opacity(0.09), in: RoundedRectangle(cornerRadius: 8))
                .onAppear { columns = Self.columns(width: geometry.size.width) }
                .onChange(of: geometry.size.width) { _, width in columns = Self.columns(width: width) }
            }
            if let error { Text(error).foregroundStyle(.red).font(.callout) }
            HStack {
                TextField("コマンド", text: $line)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.system(size: 14, design: .monospaced))
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { submit() }
                Button("送信") { submit() }.buttonStyle(.borderedProminent)
            }
            ScrollView(.horizontal) {
                HStack {
                    ForEach(Self.keys, id: \.0) { key in
                        Button(key.0) { Task { await poll(input: key.1) } }.buttonStyle(.bordered)
                    }
                    Button("貼り付け") {
                        if let text = UIPasteboard.general.string, !text.isEmpty { Task { await poll(input: text) } }
                    }.buttonStyle(.bordered)
                    Button("コピー") { UIPasteboard.general.string = output }.buttonStyle(.bordered)
                    Button("開き直す") { restart = true; Task { await poll() } }.buttonStyle(.bordered)
                }
            }
        }
        .padding(.horizontal)
        .padding(.bottom, 8)
        .task {
            while !Task.isCancelled {
                await poll()
                try? await Task.sleep(for: .milliseconds(800))
            }
        }
    }

    private static func columns(width: CGFloat) -> Int {
        let cell = ("M" as NSString).size(withAttributes: [.font: UIFont.monospacedSystemFont(ofSize: 12, weight: .regular)]).width
        return max(20, Int((width - 16) / max(cell, 1)))
    }

    private func submit() {
        let text = line
        line = ""
        Task { await poll(input: text + "\r") }
    }

    private func poll(input: String? = nil) async {
        var fields = place
        fields["cols"] = .integer(UInt64(columns))
        fields["rows"] = .integer(24)
        if let version { fields["since"] = .integer(version) }
        if let input { fields["input"] = .string(input) }
        if restart { fields["restart"] = .bool(true); restart = false }
        do {
            let state: TerminalState = try await computer.remote().call(RPCRequest("phone.terminal", fields))
            version = state.version
            if let text = state.text { output = text }
            error = nil
        } catch is CancellationError { }
        catch { self.error = error.localizedDescription }
    }
}

private struct GitView: View {
    let computer: Computer
    let place: [String: JSONValue]
    let thread: ThreadSummary
    let started: (ThreadTarget) -> Void
    @State private var state: GitState?
    @State private var pulls: [PullSummary] = []
    @State private var message = ""
    @State private var error: String?
    @State private var busy = false
    @State private var newThread: PullSummary?

    var body: some View {
        List {
            if let error { Text(error).foregroundStyle(.red) }
            if let state {
                if !state.repository {
                    Text("Git のフォルダではありません").foregroundStyle(.secondary)
                } else {
                    Section(state.branch ?? "ブランチなし") {
                        if let pr = state.pr {
                            if let url = URL(string: pr.url) {
                                Link("#\(pr.number) \(pr.title)", destination: url)
                            } else {
                                Text("#\(pr.number) \(pr.title)")
                            }
                            let summary = Self.summary(pr.checks)
                            if !summary.isEmpty { Text(summary).font(.callout).foregroundStyle(.secondary) }
                            ForEach(pr.checks.filter { $0.state == "failed" }) { check in
                                Text(check.name).foregroundStyle(.red).font(.callout)
                            }
                        }
                    }
                    if !state.files.isEmpty {
                        Section("変更したファイル") {
                            ForEach(state.files) { file in
                                HStack {
                                    Text(file.path).lineLimit(2)
                                    Spacer()
                                    if file.untracked { Text("新規").foregroundStyle(.secondary) }
                                    else {
                                        Text("+\(file.added)").foregroundStyle(.green)
                                        Text("−\(file.removed)").foregroundStyle(.red)
                                    }
                                }
                                .font(.callout)
                            }
                        }
                        Section {
                            TextField("コミットメッセージ", text: $message, axis: .vertical).lineLimit(1...4)
                            Button("コミット") { Task { await commit(push: false) } }
                                .disabled(busy)
                            Button("コミットして push") { Task { await commit(push: true) } }
                                .disabled(busy)
                        }
                    }
                    if !pulls.isEmpty {
                        Section("オープンな PR") {
                            ForEach(pulls) { pull in
                                Button { newThread = pull } label: {
                                    Text("#\(pull.number) \(pull.title)").foregroundStyle(.primary)
                                }
                            }
                        }
                    }
                }
            }
        }
        .overlay {
            if state == nil && error == nil { ProgressView() }
        }
        .task { await load() }
        .refreshable { await load() }
        .sheet(item: $newThread) { pull in
            NewThreadView(
                computer: computer, name: thread.cwd.map { ($0 as NSString).lastPathComponent } ?? "新規スレッド", cwd: thread.cwd, location: thread.location,
                initialText: "PR #\(pull.number)「\(pull.title)」を確認して作業を進めてください。\n\(pull.url)"
            ) { target in
                newThread = nil
                started(target)
            }
        }
    }

    private static func summary(_ checks: [GitCheck]) -> String {
        [("passed", "成功"), ("pending", "実行中"), ("failed", "失敗")].compactMap { name, label in
            let count = checks.filter { $0.state == name }.count
            return count == 0 ? nil : "\(label) \(count)"
        }.joined(separator: " · ")
    }

    private func load() async {
        do {
            let remote = try computer.remote()
            state = try await remote.call(RPCRequest("phone.git", place))
            let list: PullList? = try? await remote.call(RPCRequest("phone.prs", place))
            pulls = list?.prs ?? []
            error = nil
        } catch is CancellationError { }
        catch { self.error = error.localizedDescription }
    }

    private func commit(push: Bool) async {
        let text = message.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { error = "コミットメッセージを入力してください"; return }
        busy = true
        defer { busy = false }
        var fields = place
        fields["message"] = .string(text)
        fields["push"] = .bool(push)
        do {
            let _: CommitResult = try await computer.remote().call(RPCRequest("phone.commit", fields))
            message = ""
            await load()
        } catch is CancellationError { }
        catch {
            await load()
            self.error = error.localizedDescription
        }
    }
}
