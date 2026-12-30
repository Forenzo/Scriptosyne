import AppKit
import SwiftUI
import UniformTypeIdentifiers
import UserNotifications

@MainActor
final class ScriptosyneViewModel: ObservableObject {
    @Published var discName: String = "No Disc Initialized"
    @Published var discId: String = "—"
    @Published var mediaType: String = "8 cm 1.46 GB DVD-RW"
    @Published var generation: Int = 0
    @Published var autoOrganize: Bool = true
    @Published var manualDestination: String = ""

    // Capacity & savings (clearly distinguishing measured vs estimated)
    @Published var logicalBytes: UInt64 = 0
    @Published var compressedBytes: UInt64 = 0
    @Published var remainingBytes: UInt64 = 1_463_386_112
    @Published var savingsBytes: UInt64 = 0
    @Published var pendingCount: Int = 0
    @Published var hasInterruptedTx: Bool = false

    // Progress & safety state
    @Published var busy: Bool = false
    @Published var recordingInProgress: Bool = false
    @Published var progressPercent: Double = 0
    @Published var progressMessage: String = "Drop files or folders to stage onto disc"
    @Published var cancellable: Bool = false
    @Published var hardwareNote: String = "Full-disc safe fallback ready"

    let workspacePath: String
    private let client: EngineClient

    init() {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        let ws = appSupport.appendingPathComponent("Scriptosyne/volumes/default").path
        self.workspacePath = ws
        self.client = EngineClient(workspace: ws)
        refreshAll()
    }

    func refreshAll() {
        client.call(cmd: "hello") { [weak self] resp in
            guard let self = self, resp.ok else { return }
            if let hw = resp.data["hardware"] as? [String: Any] {
                let inc = hw["can_write_incrementally"] as? Bool ?? false
                let mode = hw["recording_mode"] as? String ?? "unknown"
                self.hardwareNote = inc
                    ? "Incremental Restricted Overwrite active"
                    : "Safe full-disc fallback (\(mode))"
            }
        }
        client.call(cmd: "status") { [weak self] resp in
            guard let self = self else { return }
            if resp.ok {
                self.discName = resp.data["volume_label"] as? String ?? "Scriptosyne"
                self.discId = resp.data["disc_id"] as? String ?? "—"
                self.mediaType = (resp.data["media"] as? String ?? "dvd-rw-8cm") == "dvd-rw-8cm"
                    ? "8 cm 1.46 GB DVD-RW"
                    : "12 cm 4.7 GB DVD-RW"
                self.generation = resp.data["generation"] as? Int ?? 0
                self.pendingCount = resp.data["pending_total"] as? Int ?? 0
                self.hasInterruptedTx = resp.data["active_transaction"] is [String: Any]
            } else {
                self.discName = "No Disc Initialized"
                self.discId = "—"
                self.pendingCount = 0
            }
        }
        client.call(cmd: "capacity") { [weak self] resp in
            guard let self = self, resp.ok else { return }
            let measured = resp.data["measured"] as? [String: Any] ?? [:]
            let estimated = resp.data["estimated"] as? [String: Any] ?? [:]
            let hasPending = estimated["has_pending_changes"] as? Bool ?? false
            self.logicalBytes = (hasPending ? estimated["merged_logical_bytes"] : measured["logical_bytes"]) as? UInt64 ?? 0
            self.compressedBytes = (hasPending ? estimated["estimated_commit_archive_bytes"] : measured["actual_compressed_archive_bytes"]) as? UInt64 ?? 0
            let rem = (hasPending ? estimated["estimated_remaining_physical_bytes"] : measured["remaining_physical_bytes"]) as? Int64 ?? 0
            self.remainingBytes = UInt64(max(0, rem))
            let dedup = (hasPending ? estimated["estimated_dedup_saved_bytes"] : measured["dedup_saved_bytes"]) as? UInt64 ?? 0
            let jxl = (hasPending ? estimated["estimated_jxl_saved_bytes"] : measured["jxl_saved_bytes"]) as? UInt64 ?? 0
            self.savingsBytes = dedup + jxl
        }
    }

    func initializeDisc() {
        let alert = NSAlert()
        alert.messageText = "Initialize New Optical Disc Volume"
        alert.informativeText = "Enter a label for the 8 cm 1.46 GB DVD-RW volume:"
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 240, height: 24))
        field.stringValue = "Scriptosyne_8cm"
        alert.accessoryView = field
        alert.addButton(withTitle: "Initialize")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }

        busy = true
        client.call(cmd: "init", params: ["label": field.stringValue, "media": "dvd-rw-8cm"]) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.progressMessage = resp.ok ? "Initialized \(field.stringValue)" : (resp.errorMessage ?? "Init failed")
            self.refreshAll()
        }
    }

    func importURLs(_ urls: [URL]) {
        let paths = urls.map { $0.path }
        guard !paths.isEmpty else { return }
        let mode = autoOrganize ? "auto" : (manualDestination.trimmingCharacters(in: .whitespaces).isEmpty ? "preserve" : "manual")
        var params: [String: Any] = ["paths": paths, "mode": mode]
        if mode == "manual" {
            params["dest_folder"] = manualDestination.trimmingCharacters(in: .whitespaces)
        }
        busy = true
        client.call(cmd: "import", params: params, onProgress: { [weak self] ev in
            self?.progressPercent = Double(ev.percent)
            self?.progressMessage = ev.message
            self?.cancellable = ev.cancellable
        }) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.cancellable = false
            if resp.ok {
                let n = resp.data["imported_count"] as? Int ?? 0
                let renamed = resp.data["conflicts_renamed"] as? Int ?? 0
                self.progressMessage = renamed > 0
                    ? "Staged \(n) file(s) (\(renamed) conflict(s) renamed safely)"
                    : "Staged \(n) file(s) in persistent overlay"
            } else {
                self.progressMessage = resp.errorMessage ?? "Import failed"
            }
            self.refreshAll()
        }
    }

    func openArchiveURL(_ url: URL) {
        guard url.pathExtension.lowercased() == "scs" else {
            importURLs([url])
            return
        }
        busy = true
        client.call(cmd: "attach", params: ["archive_path": url.path]) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.progressMessage = resp.ok
                ? "Attached archive \(url.lastPathComponent)"
                : (resp.errorMessage ?? "Failed to attach archive")
            self.refreshAll()
        }
    }

    func openInFinder() {
        let mountDir = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("mnt/scriptosyne-\(discId)")
        try? FileManager.default.createDirectory(at: mountDir, withIntermediateDirectories: true)
        let scsPath = EngineClient.locateScsBinary()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: scsPath)
        proc.arguments = ["--workspace", workspacePath, "mount", mountDir.path]
        if (try? proc.run()) != nil {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
                NSWorkspace.shared.open(mountDir)
            }
            progressMessage = "Opened \(mountDir.path) in Finder (macFUSE)"
        } else {
            // Fallback when macFUSE is not installed: extract archive to a chosen folder
            extractArchiveInteractive()
        }
    }

    func extractArchiveInteractive() {
        let openPanel = NSOpenPanel()
        openPanel.allowedContentTypes = [UTType(filenameExtension: "scs") ?? .data]
        openPanel.message = "Select a .scs archive to extract (no macFUSE required)"
        guard openPanel.runModal() == .OK, let archiveURL = openPanel.url else { return }

        let destPanel = NSOpenPanel()
        destPanel.canChooseDirectories = true
        destPanel.canChooseFiles = false
        destPanel.canCreateDirectories = true
        destPanel.message = "Choose destination folder for verified extraction"
        guard destPanel.runModal() == .OK, let destURL = destPanel.url else { return }

        let outDir = destURL.appendingPathComponent(archiveURL.deletingPathExtension().lastPathComponent + "-restored")
        busy = true
        client.call(cmd: "extract", params: ["archive_path": archiveURL.path, "dest_dir": outDir.path], onProgress: { [weak self] ev in
            self?.progressPercent = Double(ev.percent)
            self?.progressMessage = ev.message
            self?.cancellable = ev.cancellable
        }) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.progressMessage = resp.ok ? "Extracted & verified to \(outDir.lastPathComponent)" : (resp.errorMessage ?? "Extract failed")
            if resp.ok { NSWorkspace.shared.open(outDir) }
        }
    }

    func commitChanges() {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Confirm Optical Disc Recording"
        alert.informativeText = """
        Disc: \(discName) (\(discId))
        Pending staged changes: \(pendingCount)
        Strategy: \(hardwareNote)

        A verified local recovery image will be preserved before erasing or rewriting existing media. Do not eject or disconnect the optical drive during recording.
        """
        alert.addButton(withTitle: "Record & Verify Disc")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }

        busy = true
        recordingInProgress = true
        cancellable = false
        client.call(cmd: "commit", params: [
            "confirm_record": true,
            "mode": "auto",
            "backend": "macos"
        ], onProgress: { [weak self] ev in
            self?.progressPercent = Double(ev.percent)
            self?.progressMessage = ev.message
            self?.cancellable = ev.cancellable
        }) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.recordingInProgress = false
            self.cancellable = false
            self.progressMessage = resp.ok
                ? "Commit recorded and verified bit-perfect"
                : (resp.errorMessage ?? "Commit failed — pending changes preserved")
            self.notify(title: "Scriptosyne Commit", body: self.progressMessage)
            self.refreshAll()
        }
    }

    func verifyIntegrity() {
        busy = true
        client.call(cmd: "verify", onProgress: { [weak self] ev in
            self?.progressPercent = Double(ev.percent)
            self?.progressMessage = ev.message
            self?.cancellable = ev.cancellable
        }) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.cancellable = false
            self.progressMessage = resp.ok ? "Integrity verification passed" : (resp.errorMessage ?? "Verification failed")
        }
    }

    func recover() {
        busy = true
        client.call(cmd: "recover") { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.progressMessage = (resp.data["action_taken"] as? String) ?? resp.errorMessage ?? "Recovery checked"
            self.refreshAll()
        }
    }

    func ejectDisc() {
        if recordingInProgress {
            progressMessage = "Blocked: cannot eject while recording is in progress"
            return
        }
        var force = false
        if pendingCount > 0 {
            let alert = NSAlert()
            alert.alertStyle = .warning
            alert.messageText = "Uncommitted Pending Changes"
            alert.informativeText = "There are \(pendingCount) staged change(s) not yet recorded to disc. Eject anyway?"
            alert.addButton(withTitle: "Keep Disc Inserted")
            alert.addButton(withTitle: "Eject Anyway")
            if alert.runModal() != .alertSecondButtonReturn { return }
            force = true
        }
        client.call(cmd: "eject", params: ["backend": "macos", "force": force]) { [weak self] resp in
            self?.progressMessage = resp.ok ? "Disc ejected safely" : (resp.errorMessage ?? "Eject failed")
        }
    }

    func cancelSafe() {
        if cancellable && !recordingInProgress {
            client.requestCancel()
            progressMessage = "Cancelling at next safe boundary…"
        }
    }

    private func notify(title: String, body: String) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        let req = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
        UNUserNotificationCenter.current().add(req, withCompletionHandler: nil)
    }

    static func fmtBytes(_ b: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(b), countStyle: .file)
    }
}

struct ContentView: View {
    @ObservedObject var vm: ScriptosyneViewModel
    @State private var isDropTargeted = false

    var body: some View {
        VStack(spacing: 12) {
            // Header with official Scriptosyne symbol
            HStack(spacing: 12) {
                ScriptosyneSymbolView(color: .primary)
                    .frame(width: 56, height: 42)
                VStack(alignment: .leading, spacing: 2) {
                    Text(vm.discName)
                        .font(.headline)
                    Text("\(vm.mediaType) · Gen \(vm.generation)")
                        .font(.caption)
                        .foregroundColor(.secondary)
                    Text(vm.hardwareNote)
                        .font(.caption2)
                        .foregroundColor(.secondary)
                }
                Spacer()
            }

            // Keka-inspired Drag-and-Drop import target
            ZStack {
                RoundedRectangle(cornerRadius: 12)
                    .strokeBorder(
                        isDropTargeted ? Color.accentColor : Color.secondary.opacity(0.4),
                        style: StrokeStyle(lineWidth: 2, dash: [6])
                    )
                    .background(
                        RoundedRectangle(cornerRadius: 12)
                            .fill(isDropTargeted ? Color.accentColor.opacity(0.1) : Color.secondary.opacity(0.05))
                    )
                VStack(spacing: 6) {
                    Text("Drop files, folders, or .scs archives here")
                        .font(.subheadline.weight(.medium))
                    Button("Choose Files or Folders…") {
                        let panel = NSOpenPanel()
                        panel.canChooseFiles = true
                        panel.canChooseDirectories = true
                        panel.allowsMultipleSelection = true
                        if panel.runModal() == .OK {
                            vm.importURLs(panel.urls)
                        }
                    }
                    .buttonStyle(.link)
                    .font(.caption)
                }
                .padding(14)
            }
            .frame(height: 86)
            .onDrop(of: [.fileURL], isTargeted: $isDropTargeted) { providers in
                var urls: [URL] = []
                let group = DispatchGroup()
                for p in providers {
                    group.enter()
                    _ = p.loadObject(ofClass: URL.self) { url, _ in
                        if let url = url { urls.append(url) }
                        group.leave()
                    }
                }
                group.notify(queue: .main) {
                    if urls.count == 1, urls[0].pathExtension.lowercased() == "scs" {
                        vm.openArchiveURL(urls[0])
                    } else {
                        vm.importURLs(urls)
                    }
                }
                return true
            }

            // Organization controls
            VStack(alignment: .leading, spacing: 6) {
                Toggle("Automatic file organization (Photographs, Documents, Software…)", isOn: $vm.autoOrganize)
                    .font(.caption)
                if !vm.autoOrganize {
                    TextField("Manual destination folder (leave blank to preserve tree)", text: $vm.manualDestination)
                        .textFieldStyle(.roundedBorder)
                        .font(.caption)
                }
            }

            // Compact capacity & savings summary
            GroupBox {
                VStack(spacing: 4) {
                    statRow("Logical data size", ScriptosyneViewModel.fmtBytes(vm.logicalBytes))
                    statRow("Compressed consumption", ScriptosyneViewModel.fmtBytes(vm.compressedBytes))
                    statRow("Remaining physical capacity", ScriptosyneViewModel.fmtBytes(vm.remainingBytes))
                    statRow("Dedup & JXL savings", ScriptosyneViewModel.fmtBytes(vm.savingsBytes))
                    statRow("Pending uncommitted changes", "\(vm.pendingCount) staged")
                }
                .font(.caption)
            }

            // Progress bar & status
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    Text(vm.progressMessage)
                        .font(.caption)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    if vm.busy && vm.cancellable {
                        Button("Cancel") { vm.cancelSafe() }
                            .font(.caption2)
                    }
                }
                ProgressView(value: vm.progressPercent, total: 100)
            }

            // Primary controls (2x3 grid)
            LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                Button("Initialize Disc") { vm.initializeDisc() }
                    .disabled(vm.busy)
                Button("Open in Finder") { vm.openInFinder() }
                    .disabled(vm.busy)
                Button("Commit Changes") { vm.commitChanges() }
                    .buttonStyle(.borderedProminent)
                    .disabled(vm.busy || vm.pendingCount == 0)
                Button("Verify Integrity") { vm.verifyIntegrity() }
                    .disabled(vm.busy)
                Button("Recover") { vm.recover() }
                    .disabled(vm.busy)
                Button("Eject") { vm.ejectDisc() }
                    .disabled(vm.recordingInProgress)
            }
            .controlSize(.small)
        }
        .padding(16)
        .frame(width: 410)
    }

    private func statRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label).foregroundColor(.secondary)
            Spacer()
            Text(value).monospacedDigit().fontWeight(.medium)
        }
    }
}

@main
struct ScriptosyneMacApp: App {
    @StateObject private var vm = ScriptosyneViewModel()

    var body: some Scene {
        WindowGroup("Scriptosyne") {
            ContentView(vm: vm)
                .onOpenURL { url in
                    vm.openArchiveURL(url)
                }
        }
        .windowResizability(.contentSize)
    }
}
