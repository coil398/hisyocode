import ImageIO
import PhotosUI
import SwiftUI
import UIKit
import HisyocodeKit

struct ThreadView: View {
    let computer: Computer
    let target: ThreadTarget
    @Environment(\.scenePhase) private var scenePhase
    @State private var detail: ThreadDetail?
    @State private var earlier: [Turn] = []
    @State private var marked: [UInt64]?
    @State private var error: String?
    @State private var draft = ""
    @State private var sendAttempt: (id: UUID, text: String, selection: [PhotosPickerItem])?
    @State private var sending = false
    @State private var loadingEarlier = false
    @State private var following = true
    @State private var showDiff = false
    @State private var showWorkspace = false
    @State private var workspaceFile: String?
    @State private var picked: [PhotosPickerItem] = []
    @State private var photos: [Photo] = []
    @State private var loadedSelection: [PhotosPickerItem] = []
    @State private var model = ""
    @State private var effort = ""
    @State private var catalog: ModelCatalog?

    private var currentTarget: ThreadTarget { detail?.thread.target ?? target }
    private var turns: [Turn] { earlier + (detail?.turns ?? []).filter { turn in !earlier.contains { $0.index == turn.index } } }

    var body: some View {
        ScrollViewReader { reader in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 14) {
                    if let detail, turns.count < detail.totalTurns {
                        Button("前の会話を読む") { Task { await loadEarlier() } }
                            .disabled(loadingEarlier)
                    }
                    ForEach(turns) { turn in TurnView(turn: turn).id(turn.index) }
                    if let detail {
                        ForEach(Array(detail.approvals.enumerated()), id: \.offset) { _, approval in
                            ApprovalView(approval: approval) { fields in
                                var body = currentTarget.fields
                                body["id"] = .string(approval.id)
                                body.merge(fields) { _, value in value }
                                perform("phone.approve", body)
                            }
                        }
                    }
                    Color.clear.frame(height: 1).id("bottom")
                        .onAppear { following = true }
                        .onDisappear { following = false }
                }
                .padding()
                .frame(maxWidth: 760)
                .frame(maxWidth: .infinity)
            }
            .defaultScrollAnchor(.bottom)
            .onChange(of: detail?.turns) { _, _ in
                if following { reader.scrollTo("bottom", anchor: .bottom) }
            }
            .scrollDismissesKeyboard(.interactively)
            .environment(\.openURL, OpenURLAction { url in
                guard url.scheme == nil, let thread = detail?.thread, thread.cwd != nil else { return .systemAction }
                workspaceFile = WorkspaceLink.relativePath(url.absoluteString, root: thread.cwd)
                showWorkspace = true
                return .handled
            })
        }
        .overlay {
            if detail == nil && error == nil { ProgressView() }
        }
        .safeAreaInset(edge: .bottom) { composer }
        .navigationTitle(detail?.thread.title ?? "スレッド")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                HStack {
                    if let detail {
                        StatusIcon(status: detail.thread.status, approvals: detail.thread.approvalCount)
                    }
                    Button("作業フォルダ", systemImage: "folder") { workspaceFile = nil; showWorkspace = true }
                        .labelStyle(.iconOnly)
                        .keyboardShortcut("e", modifiers: .command)
                        .disabled(detail?.thread.cwd == nil)
                    Button("差分", systemImage: "doc.text.magnifyingglass") { showDiff = true }
                        .labelStyle(.iconOnly)
                        .keyboardShortcut("d", modifiers: .command)
                        .disabled(detail == nil)
                }
            }
        }
        .sheet(isPresented: $showDiff) { DiffView(computer: computer, target: currentTarget) }
        .sheet(isPresented: $showWorkspace) {
            if let thread = detail?.thread { WorkspaceView(computer: computer, thread: thread, file: workspaceFile) }
        }
        .refreshable { await refresh() }
        .task(id: scenePhase) {
            if scenePhase == .active { await live() }
        }
        .task(id: detail?.thread.provider) {
            if let detail, detail.canSend {
                do { catalog = try await loadCatalog(computer) }
                catch is CancellationError { }
                catch { self.error = error.localizedDescription }
            }
        }
        .task(id: picked) { await loadPhotos() }
    }

    private var composer: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let error {
                HStack {
                    Text(error).foregroundStyle(.red).font(.callout)
                    Spacer()
                    Button("閉じる", systemImage: "xmark") { self.error = nil }.labelStyle(.iconOnly)
                }
            }
            if let detail {
                ForEach(detail.queue) { item in
                    HStack {
                        Text(item.text.isEmpty ? "写真 \(item.images) 枚" : item.text).lineLimit(2)
                        if let error = item.error { Text(error).foregroundStyle(.red).lineLimit(2) }
                        Spacer()
                        Menu {
                            if !detail.thread.status.isBusy || detail.canSendNow {
                                Button("今すぐ送る", systemImage: "arrow.up") {
                                    perform("phone.queueNow", ["id": .string(item.id)])
                                }
                            }
                            Button("取り消す", systemImage: "trash", role: .destructive) {
                                perform("phone.queueRemove", ["id": .string(item.id)])
                            }
                        } label: {
                            Image(systemName: "ellipsis.circle").accessibilityLabel("キューの操作")
                        }
                    }
                    .font(.callout)
                }
                if detail.canSend {
                    if !photos.isEmpty {
                        ScrollView(.horizontal) {
                            HStack {
                                ForEach(photos) { photo in
                                    if let image = UIImage(data: photo.data) {
                                        Image(uiImage: image).resizable().scaledToFill()
                                            .frame(width: 45, height: 45).clipped()
                                            .clipShape(RoundedRectangle(cornerRadius: 7))
                                            .accessibilityLabel("写真")
                                    }
                                }
                                Button("写真を外す", systemImage: "xmark.circle") {
                                    picked = []
                                    photos = []
                                    loadedSelection = []
                                }.labelStyle(.iconOnly)
                            }
                        }
                    }
                    TextField("メッセージ", text: $draft, axis: .vertical)
                        .lineLimit(1...6)
                    HStack {
                        if detail.supportsImages {
                            PhotosPicker(selection: $picked, maxSelectionCount: 4, matching: .images) {
                                Image(systemName: "photo.on.rectangle")
                                    .accessibilityLabel("写真を添付")
                            }
                        }
                        if let models = catalog?.models(provider: detail.thread.provider, location: detail.thread.location),
                           !models.isEmpty {
                            ModelPicker(models: models, model: $model, effort: $effort, currentModel: detail.model)
                        }
                        Spacer()
                        if detail.canInterrupt {
                            Button("停止", systemImage: "stop.fill") { perform("phone.interrupt", currentTarget.fields) }
                                .labelStyle(.iconOnly)
                                .keyboardShortcut(".", modifiers: .command)
                                .buttonStyle(.bordered)
                        }
                        if detail.canSendNow {
                            Button("今すぐ送る") { send(now: true) }
                                .keyboardShortcut(.return, modifiers: [.command, .shift])
                                .disabled(!canSubmit)
                        }
                        Button(detail.thread.status.isBusy ? "キューに追加" : "送る",
                               systemImage: detail.thread.status.isBusy ? "text.badge.plus" : "arrow.up") {
                            send(now: false)
                        }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.return, modifiers: .command)
                        .disabled(!canSubmit)
                    }
                }
            }
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .background(.bar)
    }

    private var canSubmit: Bool {
        !sending && picked == loadedSelection
            && (!draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !photos.isEmpty)
    }

    private func send(now: Bool) {
        guard canSubmit else { return }
        let text = draft
        let selection = picked
        var parts: [JSONValue] = []
        if !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            parts.append(.object(["type": .string("text"), "text": .string(text)]))
        }
        parts += photos.map { photo in
            .object(["type": .string("image"), "name": .string("photo.jpg"), "dataBase64": .string(photo.data.base64EncodedString())])
        }
        let sendId: UUID
        if let attempt = sendAttempt, attempt.text == text, attempt.selection == selection {
            sendId = attempt.id
        } else {
            sendId = UUID()
            sendAttempt = (sendId, text, selection)
        }
        var body = currentTarget.fields
        body["sendId"] = .string(sendId.uuidString)
        body["parts"] = .array(parts)
        body["now"] = .bool(now)
        body["options"] = .object(turnOptions(model: model, effort: effort))
        sending = true
        Task {
            defer { sending = false }
            do {
                _ = try await computer.remote().call(RPCRequest("phone.send", body), as: SendResult.self)
                sendAttempt = nil
                if draft == text { draft = "" }
                if picked == selection {
                    picked = []
                    photos = []
                    loadedSelection = []
                }
                error = nil
                await refresh()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    private func perform(_ method: String, _ fields: [String: JSONValue]) {
        Task {
            do {
                _ = try await computer.remote().call(RPCRequest(method, fields), as: OK.self)
                error = nil
                await refresh()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    private func apply(_ incoming: ThreadDetail, remote: Remote) async {
        if let previous = detail, let first = incoming.turns.first?.index {
            if incoming.totalTurns < previous.totalTurns { earlier = [] }
            else {
                let prior = previous.turns.filter { $0.index < first && !earlier.contains($0) }
                if !prior.isEmpty { earlier.append(contentsOf: prior) }
            }
        }
        if detail != incoming { detail = incoming }
        let observed = incoming.observed ?? []
        if incoming.thread.unread, observed != marked, scenePhase == .active {
            var fields = incoming.thread.target.fields
            fields["observed"] = incoming.observed.map { .array($0.map(JSONValue.integer)) } ?? .null
            do {
                _ = try await remote.call(RPCRequest("phone.read", fields), as: OK.self)
                marked = observed
            } catch is CancellationError { }
            catch { self.error = error.localizedDescription }
        } else if !incoming.thread.unread {
            marked = nil
        }
    }

    private func refresh() async {
        do {
            let remote = try computer.remote()
            let incoming: ThreadDetail = try await remote.call(RPCRequest("phone.detail", currentTarget.fields))
            await apply(incoming, remote: remote)
        } catch is CancellationError { }
        catch { self.error = error.localizedDescription }
    }

    private func live() async {
        while !Task.isCancelled {
            do {
                let remote = try computer.remote()
                let socket = try remote.openSocket()
                do {
                    while !Task.isCancelled {
                        let incoming: ThreadDetail = try await socket.call(RPCRequest("phone.detail", currentTarget.fields))
                        await apply(incoming, remote: remote)
                        if error == "PC に接続できません" || error == "接続が解除されました" { error = nil }
                        try await Task.sleep(for: incoming.thread.status.isBusy ? .milliseconds(650) : .seconds(2))
                    }
                    await socket.close()
                } catch {
                    await socket.close()
                    throw error
                }
            } catch is CancellationError { return }
            catch {
                await refresh()
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }

    private func loadEarlier() async {
        guard !loadingEarlier, let first = turns.first else { return }
        loadingEarlier = true
        defer { loadingEarlier = false }
        var fields = currentTarget.fields
        fields["before"] = .integer(first.index)
        do {
            let page: ThreadDetail = try await computer.remote().call(RPCRequest("phone.detail", fields))
            earlier = page.turns.filter { turn in !earlier.contains { $0.index == turn.index } } + earlier
        } catch { self.error = error.localizedDescription }
    }

    private func loadPhotos() async {
        let selection = picked
        guard !selection.isEmpty else { photos = []; loadedSelection = []; return }
        var loaded: [Photo] = []
        do {
            for item in selection {
                guard let original = try await item.loadTransferable(type: Data.self),
                      let source = CGImageSourceCreateWithData(original as CFData, nil),
                      let image = CGImageSourceCreateThumbnailAtIndex(source, 0, [
                        kCGImageSourceCreateThumbnailFromImageAlways: true,
                        kCGImageSourceCreateThumbnailWithTransform: true,
                        kCGImageSourceThumbnailMaxPixelSize: 1800,
                      ] as CFDictionary),
                      let data = UIImage(cgImage: image).jpegData(compressionQuality: 0.8)
                else { throw PhotoError.unreadable }
                loaded.append(Photo(data: data))
            }
            if !Task.isCancelled && picked == selection {
                photos = loaded
                loadedSelection = selection
            }
        } catch {
            if !Task.isCancelled && picked == selection {
                self.error = "写真を読めません"
                picked = []
                photos = []
            }
        }
    }
}

private struct Photo: Identifiable {
    let id = UUID()
    let data: Data
}

private enum PhotoError: Error { case unreadable }

private struct TurnView: View {
    let turn: Turn

    private var groups: [[TranscriptItem]] {
        var result: [[TranscriptItem]] = []
        for item in turn.items where !item.text.isEmpty || item.detail != nil {
            if item.isWork && result.last?.first?.isWork == true {
                result[result.count - 1].append(item)
            } else {
                result.append([item])
            }
        }
        return result
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            ForEach(Array(groups.enumerated()), id: \.offset) { _, group in
                if let item = group.first {
                    if item.isWork {
                        DisclosureGroup("\(group.count) 件の作業") {
                            VStack(alignment: .leading, spacing: 10) {
                                ForEach(Array(group.enumerated()), id: \.offset) { _, step in
                                    Text(step.text).font(step.kind == "command" ? .footnote.monospaced() : .footnote)
                                        .textSelection(.enabled)
                                    if let detail = step.detail, !detail.isEmpty {
                                        CodeBlock(code: detail)
                                    }
                                }
                            }
                            .padding(.top, 8)
                        }
                        .font(.callout)
                    } else if item.kind == "user" {
                        Text(item.text).textSelection(.enabled)
                            .padding(11)
                            .background(Color.accentColor.opacity(0.12), in: RoundedRectangle(cornerRadius: 12))
                            .frame(maxWidth: .infinity, alignment: .trailing)
                            .accessibilityLabel("自分: \(item.text)")
                    } else if item.kind == "assistant" {
                        MarkdownMessage(text: item.text)
                    } else if item.kind == "attachment" {
                        Label(item.text, systemImage: "paperclip").font(.footnote)
                    } else {
                        Text(item.text).foregroundStyle(item.kind == "error" ? Color.red : Color.secondary)
                            .font(.callout).textSelection(.enabled)
                    }
                }
            }
        }
    }
}

private struct MarkdownMessage: View {
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(MarkdownBlock.parse(text).enumerated()), id: \.offset) { _, block in
                switch block {
                case .text(let value):
                    let attributed = (try? AttributedString(markdown: value, options: .init(
                        interpretedSyntax: .inlineOnlyPreservingWhitespace
                    ))) ?? AttributedString(value)
                    Text(attributed).textSelection(.enabled)
                case .heading(let value): Text(value).font(.headline).textSelection(.enabled)
                case .code(let value): CodeBlock(code: value)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private enum MarkdownBlock {
    case text(String), heading(String), code(String)

    static func parse(_ source: String) -> [Self] {
        var result: [Self] = []
        var lines: [String] = []
        var fence: String?
        for line in source.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if let current = fence {
                if trimmed.hasPrefix(current) {
                    result.append(.code(lines.joined(separator: "\n")))
                    lines = []
                    fence = nil
                } else { lines.append(line) }
            } else if trimmed.hasPrefix("```") || trimmed.hasPrefix("~~~") {
                if !lines.isEmpty { result.append(.text(lines.joined(separator: "\n"))) }
                lines = []
                fence = String(trimmed.prefix { $0 == trimmed.first })
            } else if trimmed.hasPrefix("#"), let space = trimmed.firstIndex(of: " "),
                      trimmed[..<space].allSatisfy({ $0 == "#" }) {
                if !lines.isEmpty { result.append(.text(lines.joined(separator: "\n"))) }
                lines = []
                result.append(.heading(String(trimmed[trimmed.index(after: space)...])))
            } else { lines.append(line) }
        }
        if !lines.isEmpty {
            let value = lines.joined(separator: "\n")
            result.append(fence == nil ? .text(value) : .code(value))
        }
        return result
    }
}

struct CodeBlock: View {
    let code: String

    var body: some View {
        ScrollView(.horizontal) {
            Text(verbatim: code).font(.footnote.monospaced()).textSelection(.enabled).padding(10)
        }
        .background(Color.secondary.opacity(0.09), in: RoundedRectangle(cornerRadius: 8))
    }
}

private struct ApprovalView: View {
    let approval: Approval
    let submit: ([String: JSONValue]) -> Void
    @State private var answers: [String: String] = [:]

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            Label(approval.kind == "input" ? "回答待ち" : "承認待ち", systemImage: "exclamationmark.circle")
                .font(.headline)
            if !approval.detail.isEmpty { CodeBlock(code: approval.detail) }
            if approval.buttons {
                HStack {
                    Button("拒否", role: .destructive) { submit(["allow": .bool(false)]) }
                        .buttonStyle(.bordered)
                        .keyboardShortcut(.delete, modifiers: .command)
                    Button("許可") { submit(["allow": .bool(true)]) }
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut("y", modifiers: .command)
                }
            } else if !approval.questions.isEmpty {
                ForEach(approval.questions) { question in
                    let value = Binding(get: { answers[question.id, default: ""] }, set: { answers[question.id] = $0 })
                    Text(question.question).font(.callout)
                    if !question.options.isEmpty && !question.isSecret {
                        Menu(value.wrappedValue.isEmpty ? "選ぶ" : value.wrappedValue) {
                            ForEach(Array(question.options.enumerated()), id: \.offset) { _, option in
                                Button(option.label) { value.wrappedValue = option.label }
                            }
                        }
                    }
                    if question.isSecret {
                        SecureField("回答", text: value)
                    } else if question.options.isEmpty || question.isOther {
                        TextField("回答", text: value)
                    }
                }
                Button("回答を送る") {
                    submit(["answers": .object(answers.mapValues { .array([.string($0)]) })])
                }
                .buttonStyle(.borderedProminent)
                .disabled(approval.questions.contains { answers[$0.id, default: ""].isEmpty })
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 12))
    }
}
