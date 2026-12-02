import SwiftUI
import HisyocodeKit

func loadCatalog(_ computer: Computer) async throws -> ModelCatalog? {
    let remote = try computer.remote()
    var catalog: ModelCatalog?
    for attempt in 0..<12 {
        if attempt != 0 { try await Task.sleep(for: .seconds(1)) }
        var fields: [String: JSONValue] = [:]
        if let catalog { fields["after"] = .integer(catalog.revision) }
        let update: ModelCatalog? = try await remote.call(RPCRequest("agent.models", fields))
        if let update { catalog = update }
        if catalog?.refreshing == false { break }
    }
    return catalog
}

func turnOptions(model: String, effort: String) -> [String: JSONValue] {
    var fields: [String: JSONValue] = [:]
    if !model.isEmpty { fields["model"] = .string(model) }
    if !effort.isEmpty { fields["effort"] = .string(effort) }
    return fields
}

struct ModelPicker: View {
    let models: [AgentModel]
    @Binding var model: String
    @Binding var effort: String
    var currentModel: String?

    var body: some View {
        let selection = models.first { $0.id == (model.isEmpty ? currentModel : model) }
        Menu {
            Picker("モデル", selection: $model) {
                Text("既定").tag("")
                ForEach(models) { item in Text(item.name.isEmpty ? item.id : item.name).tag(item.id) }
            }
            if let selection, !selection.efforts.isEmpty {
                Picker("思考量", selection: $effort) {
                    Text("既定").tag("")
                    ForEach(selection.efforts, id: \.self) { value in
                        Text(selection.effortLabels?[value] ?? value).tag(value)
                    }
                }
            }
        } label: {
            Label(selection?.name ?? "モデル", systemImage: "cpu").lineLimit(1).font(.callout)
        }
        .onChange(of: model) { _, _ in effort = "" }
    }
}

struct NewThreadView: View {
    let computer: Computer
    let name: String
    let cwd: String?
    let location: Location
    let initialText: String
    let finished: (ThreadTarget) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var providers: [Provider] = []
    @State private var provider = ""
    @State private var model = ""
    @State private var effort = ""
    @State private var catalog: ModelCatalog?
    @State private var text: String
    @State private var pending = false
    @State private var error: String?

    init(computer: Computer, project: Project, finished: @escaping (ThreadTarget) -> Void) {
        self.init(computer: computer, name: project.name, cwd: project.cwd, location: project.location, initialText: "", finished: finished)
    }

    init(computer: Computer, name: String, cwd: String?, location: Location, initialText: String, finished: @escaping (ThreadTarget) -> Void) {
        self.computer = computer
        self.name = name
        self.cwd = cwd
        self.location = location
        self.initialText = initialText
        self.finished = finished
        _text = State(initialValue: initialText)
    }

    var body: some View {
        NavigationStack {
            Form {
                if let error { Text(error).foregroundStyle(.red) }
                if providers.isEmpty && !pending && error == nil { ProgressView() }
                Picker("エージェント", selection: $provider) {
                    ForEach(providers) { Text(providerName($0.id)).tag($0.id) }
                }
                if let models = catalog?.models(provider: provider, location: location), !models.isEmpty {
                    ModelPicker(models: models, model: $model, effort: $effort)
                }
                TextField("メッセージ", text: $text, axis: .vertical).lineLimit(3...12)
            }
            .navigationTitle(name)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("閉じる") { dismiss() }.disabled(pending) }
                ToolbarItem(placement: .confirmationAction) {
                    Button("始める") { Task { await start() } }.disabled(provider.isEmpty || pending)
                }
            }
            .interactiveDismissDisabled(pending)
            .task {
                do {
                    let installed: [Provider] = try await computer.remote().call(RPCRequest("agent.providers"))
                    providers = installed.filter { $0.availability.type == "ready" }
                    provider = providers.first?.id ?? ""
                    if providers.isEmpty { error = "使えるエージェントがありません" }
                    else { catalog = try await loadCatalog(computer) }
                } catch is CancellationError { }
                catch { self.error = error.localizedDescription }
            }
            .onChange(of: provider) { _, _ in model = ""; effort = "" }
        }
    }

    private func start() async {
        guard !pending, let cwd else { return }
        pending = true
        defer { pending = false }
        var fields = turnOptions(model: model, effort: effort)
        fields["provider"] = .string(provider)
        fields["cwd"] = .string(cwd)
        fields["location"] = location.json
        if !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { fields["initialPrompt"] = .string(text) }
        do {
            let started: StartedThread = try await computer.remote().call(RPCRequest("phone.start", fields))
            finished(ThreadTarget(key: "", threadId: started.threadId))
        } catch { self.error = error.localizedDescription }
    }
}

struct DiffView: View {
    let computer: Computer
    let target: ThreadTarget
    @Environment(\.dismiss) private var dismiss
    @State private var files: [DiffFile]?
    @State private var error: String?

    var body: some View {
        NavigationStack {
            List {
                if let error { Text(error).foregroundStyle(.red) }
                ForEach(files ?? []) { file in
                    NavigationLink {
                        DiffPatchView(computer: computer, target: target, path: file.path)
                    } label: {
                        HStack {
                            Text(file.path).lineLimit(2)
                            Spacer()
                            if file.untracked { Image(systemName: "plus.circle").accessibilityLabel("新規ファイル") }
                            else {
                                Text("+\(file.added)").foregroundStyle(.green)
                                Text("−\(file.removed)").foregroundStyle(.red)
                            }
                        }
                    }
                }
            }
            .overlay {
                if files == nil && error == nil { ProgressView() }
                if files?.isEmpty == true { ContentUnavailableView("差分なし", systemImage: "doc.text") }
            }
            .navigationTitle("変更ファイル")
            .toolbar { Button("閉じる") { dismiss() } }
            .task { await load() }
            .refreshable { await load() }
        }
    }

    private func load() async {
        do {
            files = try await computer.remote().call(RPCRequest("phone.diff", target.fields))
            error = nil
        } catch is CancellationError { }
        catch { self.error = error.localizedDescription }
    }
}

private struct DiffPatchView: View {
    let computer: Computer
    let target: ThreadTarget
    let path: String
    @State private var patch: String?
    @State private var error: String?

    var body: some View {
        ScrollView([.horizontal, .vertical]) {
            if let patch {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(patch.components(separatedBy: "\n").enumerated()), id: \.offset) { _, line in
                        Text(verbatim: line.isEmpty ? " " : line)
                            .font(.footnote.monospaced())
                            .foregroundStyle(line.hasPrefix("+") ? Color.green : line.hasPrefix("-") ? Color.red : Color.primary)
                            .textSelection(.enabled)
                    }
                }.padding(10)
            }
        }
        .overlay {
            if let error { Text(error).foregroundStyle(.red) }
            else if patch == nil { ProgressView() }
            else if patch?.isEmpty == true { ContentUnavailableView("差分なし", systemImage: "doc.text") }
        }
        .navigationTitle(path)
        .navigationBarTitleDisplayMode(.inline)
        .task {
            var fields = target.fields
            fields["path"] = .string(path)
            do {
                let files: [DiffFile] = try await computer.remote().call(RPCRequest("phone.diff", fields))
                patch = files.first?.patch ?? ""
            } catch is CancellationError { }
            catch { self.error = error.localizedDescription }
        }
    }
}
