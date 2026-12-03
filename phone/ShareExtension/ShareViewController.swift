import ImageIO
import SwiftUI
import UIKit
import UniformTypeIdentifiers
import HisyocodeKit

/// 共有メニューの宛先。選んだ会話へ、画像・テキスト・テキストファイルを送る。
final class ShareViewController: UIViewController {
    override func viewDidLoad() {
        super.viewDidLoad()
        let items = (extensionContext?.inputItems as? [NSExtensionItem]) ?? []
        let providers = items.flatMap { $0.attachments ?? [] }
        let view = ShareView(providers: providers) { [weak self] in
            self?.extensionContext?.completeRequest(returningItems: nil)
        } cancel: { [weak self] in
            self?.extensionContext?.cancelRequest(withError: CocoaError(.userCancelled))
        }
        let host = UIHostingController(rootView: view)
        addChild(host)
        host.view.frame = self.view.bounds
        host.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        self.view.addSubview(host.view)
        host.didMove(toParent: self)
    }
}

private enum ShareError: LocalizedError {
    case unsupported(String), tooManyImages, noComputer
    var errorDescription: String? {
        switch self {
        case .unsupported(let name): "\(name) は添付できませんでした"
        case .tooManyImages: "写真は 4 枚までです"
        case .noComputer: "先に hisyocode のアプリで PC をつないでください"
        }
    }
}

private let textLimit = 200_000

private func parts(from providers: [NSItemProvider]) async throws -> [JSONValue] {
    var texts: [JSONValue] = []
    var images: [JSONValue] = []
    for provider in providers {
        if provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) {
            let data = try await load(provider, type: .image)
            guard let source = CGImageSourceCreateWithData(data as CFData, nil),
                  let image = CGImageSourceCreateThumbnailAtIndex(source, 0, [
                    kCGImageSourceCreateThumbnailFromImageAlways: true,
                    kCGImageSourceCreateThumbnailWithTransform: true,
                    kCGImageSourceThumbnailMaxPixelSize: 1800,
                  ] as CFDictionary),
                  let jpeg = UIImage(cgImage: image).jpegData(compressionQuality: 0.8)
            else { throw ShareError.unsupported(provider.suggestedName ?? "画像") }
            images.append(.object(["type": .string("image"), "name": .string("photo.jpg"), "dataBase64": .string(jpeg.base64EncodedString())]))
        } else if provider.hasItemConformingToTypeIdentifier(UTType.url.identifier) {
            let item = try await provider.loadItem(forTypeIdentifier: UTType.url.identifier)
            if let url = item as? URL, !url.isFileURL {
                texts.append(.object(["type": .string("text"), "text": .string(url.absoluteString)]))
            } else if let url = item as? URL {
                texts.append(try fileText(url))
            }
        } else if provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) {
            let item = try await provider.loadItem(forTypeIdentifier: UTType.plainText.identifier)
            if let text = item as? String { texts.append(.object(["type": .string("text"), "text": .string(text)])) }
        } else if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) {
            if let url = try await provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier) as? URL {
                texts.append(try fileText(url))
            }
        } else {
            throw ShareError.unsupported(provider.suggestedName ?? "ファイル")
        }
    }
    if images.count > 4 { throw ShareError.tooManyImages }
    return texts + images
}

private func load(_ provider: NSItemProvider, type: UTType) async throws -> Data {
    try await withCheckedThrowingContinuation { continuation in
        provider.loadDataRepresentation(forTypeIdentifier: type.identifier) { data, error in
            if let data { continuation.resume(returning: data) }
            else { continuation.resume(throwing: error ?? ShareError.unsupported(provider.suggestedName ?? "ファイル")) }
        }
    }
}

private func fileText(_ url: URL) throws -> JSONValue {
    let scoped = url.startAccessingSecurityScopedResource()
    defer { if scoped { url.stopAccessingSecurityScopedResource() } }
    guard let data = try? Data(contentsOf: url), data.count <= textLimit,
          let text = String(data: data, encoding: .utf8), !data.contains(0)
    else { throw ShareError.unsupported(url.lastPathComponent) }
    return .object(["type": .string("text"), "text": .string("\(url.lastPathComponent)\n```\n\(text)\n```")])
}

private struct ShareView: View {
    let providers: [NSItemProvider]
    let finish: () -> Void
    let cancel: () -> Void
    @State private var projects: [Project] = []
    @State private var error: String?
    @State private var sending = false
    @State private var loaded = false
    @State private var computer: Computer?

    var body: some View {
        NavigationStack {
            List {
                if let error { Text(error).foregroundStyle(.red) }
                ForEach(projects) { project in
                    Section(project.name) {
                        ForEach(project.threads) { thread in
                            Button { Task { await send(to: thread) } } label: {
                                Text(thread.title).foregroundStyle(.primary).lineLimit(2)
                            }
                            .disabled(sending)
                        }
                    }
                }
            }
            .overlay {
                if !loaded && error == nil { ProgressView() }
            }
            .navigationTitle("会話に送る")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("閉じる") { cancel() } }
            .task { await load() }
        }
    }

    private func load() async {
        let saved = AppGroup.defaults.string(forKey: "phone.selectedComputer")
        let all = Computer.load()
        guard let target = all.first(where: { $0.id == saved }) ?? all.first else {
            error = ShareError.noComputer.localizedDescription
            return
        }
        computer = target
        do {
            projects = try await target.remote().call(RPCRequest("phone.list"))
            loaded = true
        } catch { self.error = error.localizedDescription }
    }

    private func send(to thread: ThreadSummary) async {
        guard let computer else { return }
        sending = true
        defer { sending = false }
        do {
            var body = thread.target.fields
            body["sendId"] = .string(UUID().uuidString)
            body["parts"] = .array(try await parts(from: providers))
            body["now"] = .bool(false)
            body["options"] = .object([:])
            let _: SendResult = try await computer.remote().call(RPCRequest("phone.send", body))
            finish()
        } catch { self.error = error.localizedDescription }
    }
}
