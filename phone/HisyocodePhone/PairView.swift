@preconcurrency import AVFoundation
import SwiftUI
import UIKit

struct PairView: View {
    @EnvironmentObject private var store: PairStore
    @Environment(\.dismiss) private var dismiss
    @State private var text = ""
    @State private var name = UIDevice.current.name
    @State private var scanning = false
    @State private var pairing = false
    @State private var error: String?

    var body: some View {
        NavigationStack {
            Form {
                if let error { Text(error).foregroundStyle(.red) }
                Section {
                    TextField("端末名", text: $name)
                        .textInputAutocapitalization(.words)
                    Button("QR を読む", systemImage: "qrcode.viewfinder") { scanning = true }
                    TextField("共有 URL", text: $text)
                        .textContentType(.URL)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .onSubmit { pair(text) }
                    PasteButton(payloadType: String.self) { values in
                        if let value = values.first { text = value }
                    }
                    Button("つなぐ") { pair(text) }
                        .disabled(text.isEmpty || pairing)
                }
                if pairing { ProgressView() }
            }
            .navigationTitle("PC を追加")
            .toolbar { Button("閉じる") { dismiss() } }
            .interactiveDismissDisabled(pairing)
            .sheet(isPresented: $scanning) {
                ScannerView { result in
                    scanning = false
                    switch result {
                    case .success(let code): text = code; pair(code)
                    case .failure(let error): self.error = error.localizedDescription
                    }
                }
                .ignoresSafeArea()
            }
        }
    }

    private func pair(_ value: String) {
        guard !pairing else { return }
        pairing = true
        error = nil
        Task {
            defer { pairing = false }
            do {
                try await store.pair(value, name: name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? UIDevice.current.name : name)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private enum CameraError: LocalizedError {
    case denied, unavailable
    var errorDescription: String? {
        switch self {
        case .denied: "カメラの利用を許可してください"
        case .unavailable: "カメラを開けません"
        }
    }
}

private struct ScannerView: UIViewRepresentable {
    let finish: @MainActor (Result<String, CameraError>) -> Void

    func makeCoordinator() -> ScannerCoordinator { ScannerCoordinator(finish: finish) }

    func makeUIView(context: Context) -> CameraPreview {
        let view = CameraPreview()
        view.preview.videoGravity = .resizeAspectFill
        view.preview.session = context.coordinator.capture.session
        context.coordinator.start()
        return view
    }

    func updateUIView(_ view: CameraPreview, context: Context) { }

    static func dismantleUIView(_ view: CameraPreview, coordinator: ScannerCoordinator) {
        coordinator.stop()
    }
}

private final class CameraPreview: UIView {
    override class var layerClass: AnyClass { AVCaptureVideoPreviewLayer.self }
    var preview: AVCaptureVideoPreviewLayer { layer as! AVCaptureVideoPreviewLayer }
}

private final class Capture: @unchecked Sendable {
    let session = AVCaptureSession()
    let queue = DispatchQueue(label: "app.hisyocode.phone.camera")

    func configure(delegate: AVCaptureMetadataOutputObjectsDelegate) -> Bool {
        guard let device = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: device),
              session.canAddInput(input)
        else { return false }
        session.beginConfiguration()
        defer { session.commitConfiguration() }
        session.addInput(input)
        let output = AVCaptureMetadataOutput()
        output.setMetadataObjectsDelegate(delegate, queue: .main)
        guard session.canAddOutput(output) else { return false }
        session.addOutput(output)
        guard output.availableMetadataObjectTypes.contains(.qr) else { return false }
        output.metadataObjectTypes = [.qr]
        return true
    }
}

@MainActor
private final class ScannerCoordinator: NSObject, AVCaptureMetadataOutputObjectsDelegate {
    let capture = Capture()
    let finish: @MainActor (Result<String, CameraError>) -> Void
    var task: Task<Void, Never>?
    var handled = false

    init(finish: @escaping @MainActor (Result<String, CameraError>) -> Void) { self.finish = finish }

    func start() {
        task = Task {
            let allowed = await AVCaptureDevice.requestAccess(for: .video)
            guard !Task.isCancelled else { return }
            guard allowed else { finish(.failure(.denied)); return }
            let capture = capture
            capture.queue.async { [weak self] in
                guard let self else { return }
                guard capture.configure(delegate: self) else {
                    Task { @MainActor in self.complete(.failure(.unavailable)) }
                    return
                }
                capture.session.startRunning()
            }
        }
    }

    func stop() {
        handled = true
        task?.cancel()
        let capture = capture
        capture.queue.async { capture.session.stopRunning() }
    }

    private func complete(_ result: Result<String, CameraError>) {
        guard !handled else { return }
        handled = true
        finish(result)
    }

    nonisolated func metadataOutput(
        _ output: AVCaptureMetadataOutput, didOutput metadataObjects: [AVMetadataObject],
        from connection: AVCaptureConnection
    ) {
        guard let value = (metadataObjects.first as? AVMetadataMachineReadableCodeObject)?.stringValue else { return }
        Task { @MainActor in complete(.success(value)) }
    }
}
