import AppKit
import SwiftUI
import UniformTypeIdentifiers
import UserNotifications

struct DetectedMediaItem: Identifiable, Hashable {
    let id: String
    let sourceKind: String
    let isPhysical: Bool
    let volumePath: String?
    let archivePath: String?
    let workspacePath: String?
    let discId: String
    let volumeLabel: String
    let generation: Int
    let logicalBytes: UInt64
    let archiveBytes: UInt64
    let physicalCapacityBytes: UInt64

    var displayTitle: String {
        let badge = isPhysical ? "Physical Disc" : (sourceKind == "local_workspace" ? "Workspace" : "Archive/Image")
        return "\(volumeLabel) — \(badge) (Gen \(generation))"
    }
}

@MainActor
final class ScriptosyneViewModel: ObservableObject {
    // Moved into ObservableObject to ensure compatibility with macOS toolchains without SwiftUIMacros
    @Published var isDropTargeted: Bool = false

    @Published var detectedMedia: [DetectedMediaItem] = []
    @Published var selectedMediaId: String = ""
    @Published var activeReadOnlyArchivePath: String? = nil
    @Published var activeVolumePath: String? = nil
    @Published var activeVirtualMountPath: String? = nil
    @Published var isReadOnlyMode: Bool = false
    @Published var isPhysicalMedia: Bool = false
    @Published var useSimulationMode: Bool = false

    @Published var discName: String = "No Disc Selected"
    @Published var discId: String = "—"
    @Published var mediaType: String = "8 cm DVD-RW v2 (1.47 GB)"
    @Published var generation: Int = 0
    @Published var autoOrganize: Bool = true
    @Published var manualDestination: String = ""
    @Published var metadataPolicy: String = "preserve"

    // Accurate physical vs recorded vs staged capacity
    @Published var logicalBytes: UInt64 = 0
    @Published var compressedBytes: UInt64 = 0
    @Published var physicalMediaBytes: UInt64 = 1_466_761_216
    @Published var remainingAfterRewriteBytes: UInt64 = 1_466_761_216
    @Published var savingsBytes: UInt64 = 0
    @Published var pendingCount: Int = 0
    @Published var hasInterruptedTx: Bool = false

    // Progress & safety state
    @Published var busy: Bool = false
    @Published var recordingInProgress: Bool = false
    @Published var progressPercent: Double = 0
    @Published var progressMessage: String = "Insert a Scriptosyne disc or drop files to begin"
    @Published var cancellable: Bool = false
    @Published var hardwareNote: String = "Full-disc safe rewrite backend ready"

    let workspacePath: String
    private let client: EngineClient
    private var mountProcess: Process?
    private var workspaceObservers: [NSObjectProtocol] = []

    init() {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        let ws = appSupport.appendingPathComponent("Scriptosyne/volumes/default").path
        self.workspacePath = ws
        self.client = EngineClient(workspace: ws)
        installVolumeNotifications()
        discoverMediaAndRefresh()
    }

    deinit {
        for obs in workspaceObservers {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
        }
    }

    private func installVolumeNotifications() {
        let nc = NSWorkspace.shared.notificationCenter
        let didMount = nc.addObserver(forName: NSWorkspace.didMountNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in
                self?.progressMessage = "Media inserted — scanning for Scriptosyne discs…"
                self?.discoverMediaAndRefresh()
            }
        }
        let didUnmount = nc.addObserver(forName: NSWorkspace.didUnmountNotification, object: nil, queue: .main) { [weak self] note in
            Task { @MainActor in
                if let url = note.userInfo?[NSWorkspace.volumeURLUserInfoKey] as? URL,
                   url.path == self?.activeVolumePath {
                    self?.progressMessage = "Optical media removed — local pending changes preserved"
                    self?.activeVolumePath = nil
                }
                self?.discoverMediaAndRefresh()
            }
        }
        workspaceObservers = [didMount, didUnmount]
    }

    func discoverMediaAndRefresh() {
        client.call(cmd: "discover_media") { [weak self] resp in
            guard let self = self, resp.ok else { return }
            let raw = resp.data["media"] as? [[String: Any]] ?? []
            let items: [DetectedMediaItem] = raw.compactMap { m in
                guard let id = m["id"] as? String else { return nil }
                return DetectedMediaItem(
                    id: id,
                    sourceKind: m["source_kind"] as? String ?? "standalone_archive",
                    isPhysical: m["is_physical"] as? Bool ?? false,
                    volumePath: m["volume_path"] as? String,
                    archivePath: m["archive_path"] as? String,
                    workspacePath: m["workspace_path"] as? String,
                    discId: m["disc_id"] as? String ?? "—",
                    volumeLabel: m["volume_label"] as? String ?? "Scriptosyne",
                    generation: m["generation"] as? Int ?? 0,
                    logicalBytes: m["logical_bytes"] as? UInt64 ?? 0,
                    archiveBytes: m["archive_bytes"] as? UInt64 ?? 0,
                    physicalCapacityBytes: m["physical_capacity_bytes"] as? UInt64 ?? 1_466_761_216
                )
            }
            self.detectedMedia = items
            if let physical = items.first(where: { $0.isPhysical }), self.selectedMediaId.isEmpty {
                self.selectMedia(physical)
            } else if self.selectedMediaId.isEmpty, let first = items.first {
                self.selectMedia(first)
            }
        }
        refreshWorkspaceStats()
    }

    func selectMedia(_ item: DetectedMediaItem) {
        selectedMediaId = item.id
        discName = item.volumeLabel
        discId = item.discId
        generation = item.generation
        isPhysicalMedia = item.isPhysical
        activeVolumePath = item.volumePath
        activeReadOnlyArchivePath = item.archivePath
        logicalBytes = item.logicalBytes
        compressedBytes = item.archiveBytes
        physicalMediaBytes = item.physicalCapacityBytes
        remainingAfterRewriteBytes = item.physicalCapacityBytes > item.archiveBytes
            ? item.physicalCapacityBytes - item.archiveBytes : 0
        isReadOnlyMode = (item.sourceKind != "local_workspace")
        progressMessage = isReadOnlyMode
            ? "Ready (Read-Only): click Open in Finder to browse directly"
            : "Writable workspace active"
    }

    func refreshWorkspaceStats() {
        client.call(cmd: "hello") { [weak self] resp in
            guard let self = self, resp.ok else { return }
            if let hw = resp.data["hardware"] as? [String: Any] {
                let inc = hw["can_write_incrementally"] as? Bool ?? false
                let mode = hw["recording_mode"] as? String ?? "unknown"
                self.hardwareNote = inc
                    ? "Incremental Restricted Overwrite active"
                    : "Verified full-disc rewrite (\(mode))"
            }
        }
        client.call(cmd: "status") { [weak self] resp in
            guard let self = self, resp.ok else { return }
            if !self.isReadOnlyMode {
                self.discName = resp.data["volume_label"] as? String ?? "Scriptosyne"
                self.discId = resp.data["disc_id"] as? String ?? "—"
                self.generation = resp.data["generation"] as? Int ?? 0
            }
            self.pendingCount = resp.data["pending_total"] as? Int ?? 0
            self.hasInterruptedTx = resp.data["active_transaction"] is [String: Any]
        }
        client.call(cmd: "capacity") { [weak self] resp in
            guard let self = self, resp.ok, !self.isReadOnlyMode else { return }
            let measured = resp.data["measured"] as? [String: Any] ?? [:]
            let estimated = resp.data["estimated"] as? [String: Any] ?? [:]
            let hasPending = estimated["has_pending_changes"] as? Bool ?? false
            self.logicalBytes = (hasPending ? estimated["merged_logical_bytes"] : measured["logical_bytes"]) as? UInt64 ?? 0
            self.compressedBytes = (hasPending ? estimated["estimated_commit_archive_bytes"] : measured["actual_compressed_archive_bytes"]) as? UInt64 ?? 0
            let rem = (hasPending ? estimated["estimated_remaining_physical_bytes"] : measured["remaining_physical_bytes"]) as? Int64 ?? 0
            self.remainingAfterRewriteBytes = UInt64(max(0, rem))
            let dedup = (hasPending ? estimated["estimated_dedup_saved_bytes"] : measured["dedup_saved_bytes"]) as? UInt64 ?? 0
            let jxl = (hasPending ? estimated["estimated_jxl_saved_bytes"] : measured["jxl_saved_bytes"]) as? UInt64 ?? 0
            self.savingsBytes = dedup + jxl
        }
    }

    func openArchiveDialog() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.allowedContentTypes = [UTType(filenameExtension: "scs") ?? .data, .folder]
        panel.message = "Select a Scriptosyne .scs archive, optical disc volume, or workspace"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        openExistingURL(url)
    }

    func openExistingURL(_ url: URL) {
        busy = true
        client.call(cmd: "open_target", params: ["path": url.path]) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            if resp.ok {
                let item = DetectedMediaItem(
                    id: resp.data["id"] as? String ?? url.path,
                    sourceKind: resp.data["source_kind"] as? String ?? "standalone_archive",
                    isPhysical: resp.data["is_physical"] as? Bool ?? false,
                    volumePath: resp.data["volume_path"] as? String,
                    archivePath: resp.data["archive_path"] as? String,
                    workspacePath: resp.data["workspace_path"] as? String,
                    discId: resp.data["disc_id"] as? String ?? "—",
                    volumeLabel: resp.data["volume_label"] as? String ?? url.lastPathComponent,
                    generation: resp.data["generation"] as? Int ?? 0,
                    logicalBytes: resp.data["logical_bytes"] as? UInt64 ?? 0,
                    archiveBytes: resp.data["archive_bytes"] as? UInt64 ?? 0,
                    physicalCapacityBytes: resp.data["physical_capacity_bytes"] as? UInt64 ?? 1_466_761_216
                )
                if !self.detectedMedia.contains(where: { $0.id == item.id }) {
                    self.detectedMedia.insert(item, at: 0)
                }
                self.selectMedia(item)
            } else {
                self.progressMessage = resp.errorMessage ?? "Could not open target"
            }
        }
    }

    func enableWritableSessionForCurrentArchive() {
        guard let arch = activeReadOnlyArchivePath else { return }
        busy = true
        client.call(cmd: "attach", params: ["archive_path": arch]) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            if resp.ok {
                self.isReadOnlyMode = false
                self.progressMessage = "Writable session attached (base archive remains immutable)"
                self.refreshWorkspaceStats()
            } else {
                self.progressMessage = resp.errorMessage ?? "Failed to attach writable session"
            }
        }
    }

    func initializeDisc() {
        let alert = NSAlert()
        alert.messageText = "Initialize New Optical Disc Volume"
        alert.informativeText = "Enter a label for the 8 cm DVD-RW v2 volume (1,466,761,216 bytes):"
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
            self.isReadOnlyMode = false
            self.progressMessage = resp.ok ? "Initialized \(field.stringValue)" : (resp.errorMessage ?? "Init failed")
            self.discoverMediaAndRefresh()
        }
    }

    func importURLs(_ urls: [URL]) {
        let paths = urls.map { $0.path }
        guard !paths.isEmpty else { return }
        if isReadOnlyMode {
            enableWritableSessionForCurrentArchive()
        }
        let mode = autoOrganize ? "auto" : (manualDestination.trimmingCharacters(in: .whitespaces).isEmpty ? "preserve" : "manual")
        var params: [String: Any] = ["paths": paths, "mode": mode, "metadata_policy": metadataPolicy]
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
            self.refreshWorkspaceStats()
        }
    }

    /// Principal v0.3 UX: mounts the physical or standalone `.scs` archive DIRECTLY
    /// read-only via `scs mount-ro` (no full extraction, no mandatory writable workspace),
    /// or mounts the writable overlay when in Writable Session mode.
    func openInFinder() {
        let safeId = discId.replacingOccurrences(of: "/", with: "_")
        let mountDir = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("mnt/scriptosyne-\(safeId)")
        try? FileManager.default.createDirectory(at: mountDir, withIntermediateDirectories: true)

        let scsPath = EngineClient.locateScsBinary()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: scsPath)
        if isReadOnlyMode, let arch = activeReadOnlyArchivePath {
            proc.arguments = ["mount-ro", arch, mountDir.path, "--cache-mb", "64"]
        } else {
            proc.arguments = ["--workspace", workspacePath, "mount", mountDir.path]
        }

        if (try? proc.run()) != nil {
            self.mountProcess = proc
            self.activeVirtualMountPath = mountDir.path
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) {
                NSWorkspace.shared.open(mountDir)
            }
            progressMessage = isReadOnlyMode
                ? "Mounted read-only in Finder (on-demand reconstruction, 64 MiB cache)"
                : "Mounted writable workspace in Finder (macFUSE)"
        } else {
            extractArchiveInteractive()
        }
    }

    func extractArchiveInteractive() {
        let archPath: String
        if let existing = activeReadOnlyArchivePath {
            archPath = existing
        } else {
            let openPanel = NSOpenPanel()
            openPanel.allowedContentTypes = [UTType(filenameExtension: "scs") ?? .data]
            openPanel.message = "Select a .scs archive to extract (no macFUSE required)"
            guard openPanel.runModal() == .OK, let u = openPanel.url else { return }
            archPath = u.path
        }

        let destPanel = NSOpenPanel()
        destPanel.canChooseDirectories = true
        destPanel.canChooseFiles = false
        destPanel.canCreateDirectories = true
        destPanel.message = "Choose destination folder for verified extraction"
        guard destPanel.runModal() == .OK, let destURL = destPanel.url else { return }

        let outDir = destURL.appendingPathComponent("\(discName)-restored")
        busy = true
        client.call(cmd: "extract", params: ["archive_path": archPath, "dest_dir": outDir.path], onProgress: { [weak self] ev in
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
        let modeDesc = useSimulationMode ? "SIMULATION ONLY (no physical disc touched)" : "PHYSICAL OPTICAL DISC (\(hardwareNote))"
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = useSimulationMode ? "Confirm Simulated Recording" : "Confirm Physical Optical Disc Recording"
        alert.informativeText = """
        Disc: \(discName) (\(discId))
        Target: \(modeDesc)
        Pending staged changes: \(pendingCount)

        A verified local recovery image will be preserved before erasing or rewriting existing media. Do not eject or disconnect the optical drive during recording.
        """
        alert.addButton(withTitle: useSimulationMode ? "Run Simulated Commit" : "Record & Verify Disc")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }

        busy = true
        recordingInProgress = true
        cancellable = false

        var params: [String: Any] = [
            "confirm_record": true,
            "mode": "full",
            "simulation": useSimulationMode
        ]
        if useSimulationMode {
            params["backend"] = "sim"
            params["device"] = workspacePath + "/simulated-dvdrw.img"
        } else {
            params["backend"] = "macos"
        }

        client.call(cmd: "commit", params: params, onProgress: { [weak self] ev in
            self?.progressPercent = Double(ev.percent)
            self?.progressMessage = ev.message
            self?.cancellable = ev.cancellable
        }) { [weak self] resp in
            guard let self = self else { return }
            self.busy = false
            self.recordingInProgress = false
            self.cancellable = false
            self.progressMessage = resp.ok
                ? (self.useSimulationMode ? "Simulated commit verified bit-perfect" : "Physical disc recorded and verified bit-perfect")
                : (resp.errorMessage ?? "Commit failed — pending changes preserved")
            self.notify(title: "Scriptosyne Commit", body: self.progressMessage)
            self.discoverMediaAndRefresh()
        }
    }

    func verifyIntegrity() {
        busy = true
        var params: [String: Any] = [:]
        if let arch = activeReadOnlyArchivePath {
            params["archive_path"] = arch
        }
        client.call(cmd: "verify", params: params, onProgress: { [weak self] ev in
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
            self.refreshWorkspaceStats()
        }
    }

    func coordinatedEject() {
        if recordingInProgress {
            progressMessage = "Blocked: cannot eject while recording is in progress"
            return
        }
        var pendingAction = "retain"
        if pendingCount > 0 {
            let alert = NSAlert()
            alert.alertStyle = .warning
            alert.messageText = "Uncommitted Pending Changes (\(pendingCount))"
            alert.informativeText = "Choose how to handle staged changes before ejecting. Pending changes are never silently lost."
            alert.addButton(withTitle: "Retain Pending & Eject")
            alert.addButton(withTitle: "Discard Pending & Eject")
            alert.addButton(withTitle: "Cancel")
            let res = alert.runModal()
            if res == .alertThirdButtonReturn { return }
            pendingAction = (res == .alertSecondButtonReturn) ? "discard" : "retain"
        }

        var params: [String: Any] = [
            "pending_action": pendingAction,
            "simulation": useSimulationMode
        ]
        if let mp = activeVirtualMountPath { params["mountpoint"] = mp }
        if let vol = activeVolumePath { params["volume_path"] = vol }

        client.call(cmd: "coordinated_eject", params: params) { [weak self] resp in
            guard let self = self else { return }
            self.mountProcess?.terminate()
            self.mountProcess = nil
            self.activeVirtualMountPath = nil
            if resp.ok {
                self.progressMessage = "Virtual volume unmounted and disc released safely"
                self.discoverMediaAndRefresh()
            } else {
                self.progressMessage = resp.errorMessage ?? "Coordinated eject failed"
            }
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

    var body: some View {
        VStack(spacing: 11) {
            // Header with official Scriptosyne emblem & status badges
            HStack(spacing: 12) {
                ScriptosyneSymbolView()
                    .frame(width: 58, height: 58)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(vm.discName).font(.headline)
                        Text(vm.isReadOnlyMode ? "Read-Only" : "Writable")
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 6).padding(.vertical, 2)
                            .background(vm.isReadOnlyMode ? Color.blue.opacity(0.15) : Color.orange.opacity(0.18))
                            .cornerRadius(4)
                        Text(vm.useSimulationMode ? "Simulated" : (vm.isPhysicalMedia ? "Physical" : "Local"))
                            .font(.caption2)
                            .padding(.horizontal, 6).padding(.vertical, 2)
                            .background(Color.secondary.opacity(0.15))
                            .cornerRadius(4)
                    }
                    Text("\(vm.mediaType) · Gen \(vm.generation)")
                        .font(.caption)
                        .foregroundColor(.secondary)
                    Text(vm.hardwareNote)
                        .font(.caption2)
                        .foregroundColor(.secondary)
                }
                Spacer()
            }

            // Detected media selector & Open Archive / Open Disc bar
            HStack(spacing: 6) {
                Picker("Media", selection: $vm.selectedMediaId) {
                    if vm.detectedMedia.isEmpty {
                        Text("No media detected").tag("")
                    }
                    ForEach(vm.detectedMedia) { item in
                        Text(item.displayTitle).tag(item.id)
                    }
                }
                .labelsHidden()
                .onChange(of: vm.selectedMediaId) { newId in
                    if let found = vm.detectedMedia.first(where: { $0.id == newId }) {
                        vm.selectMedia(found)
                    }
                }
                Button("Open…") { vm.openArchiveDialog() }.controlSize(.small)
                Button("Scan") { vm.discoverMediaAndRefresh() }.controlSize(.small)
            }

            // Keka-inspired Drag-and-Drop target (bound to vm.isDropTargeted — no @State macro!)
            ZStack {
                RoundedRectangle(cornerRadius: 12)
                    .strokeBorder(
                        vm.isDropTargeted ? Color.accentColor : Color.secondary.opacity(0.4),
                        style: StrokeStyle(lineWidth: 2, dash: [6])
                    )
                    .background(
                        RoundedRectangle(cornerRadius: 12)
                            .fill(vm.isDropTargeted ? Color.accentColor.opacity(0.1) : Color.secondary.opacity(0.05))
                    )
                VStack(spacing: 5) {
                    Text("Drop files, folders, or .scs archives here")
                        .font(.subheadline.weight(.medium))
                    HStack(spacing: 12) {
                        Button("Browse Files…") {
                            let panel = NSOpenPanel()
                            panel.canChooseFiles = true
                            panel.canChooseDirectories = true
                            panel.allowsMultipleSelection = true
                            if panel.runModal() == .OK { vm.importURLs(panel.urls) }
                        }.buttonStyle(.link).font(.caption)
                        if vm.isReadOnlyMode && vm.activeReadOnlyArchivePath != nil {
                            Button("Enable Editing Session") {
                                vm.enableWritableSessionForCurrentArchive()
                            }.buttonStyle(.link).font(.caption)
                        }
                    }
                }
                .padding(12)
            }
            .frame(height: 80)
            .onDrop(of: [.fileURL], isTargeted: $vm.isDropTargeted) { providers in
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
                        vm.openExistingURL(urls[0])
                    } else {
                        vm.importURLs(urls)
                    }
                }
                return true
            }

            // Organization & Simulation safety toggles
            VStack(alignment: .leading, spacing: 5) {
                HStack {
                    Toggle("Auto-organize", isOn: $vm.autoOrganize).font(.caption)
                    Spacer()
                    Toggle("Simulation Mode", isOn: $vm.useSimulationMode).font(.caption)
                }
                if !vm.autoOrganize {
                    TextField("Manual destination folder (blank preserves tree)", text: $vm.manualDestination)
                        .textFieldStyle(.roundedBorder)
                        .font(.caption)
                }
            }

            // Accurate capacity summary
            GroupBox {
                VStack(spacing: 4) {
                    statRow("Logical uncompressed size", ScriptosyneViewModel.fmtBytes(vm.logicalBytes))
                    statRow("Compressed archive size", ScriptosyneViewModel.fmtBytes(vm.compressedBytes))
                    statRow("Total physical media capacity", ScriptosyneViewModel.fmtBytes(vm.physicalMediaBytes))
                    statRow("Remaining after full rewrite", ScriptosyneViewModel.fmtBytes(vm.remainingAfterRewriteBytes))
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
                        Button("Cancel") { vm.cancelSafe() }.font(.caption2)
                    }
                }
                ProgressView(value: vm.progressPercent, total: 100)
            }

            // Primary controls (2x3 grid)
            LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                Button("Initialize Disc") { vm.initializeDisc() }.disabled(vm.busy)
                Button("Open in Finder") { vm.openInFinder() }.disabled(vm.busy)
                Button("Commit Changes") { vm.commitChanges() }
                    .buttonStyle(.borderedProminent)
                    .disabled(vm.busy || vm.pendingCount == 0)
                Button("Verify Integrity") { vm.verifyIntegrity() }.disabled(vm.busy)
                Button("Recover") { vm.recover() }.disabled(vm.busy)
                Button("Eject") { vm.coordinatedEject() }.disabled(vm.recordingInProgress)
            }
            .controlSize(.small)
        }
        .padding(16)
        .frame(width: 440)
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
                    vm.openExistingURL(url)
                }
        }
        .windowResizability(.contentSize)
        .commands {
            CommandGroup(replacing: .appInfo) {
                Button("About Scriptosyne") {
                    let credits = NSAttributedString(
                        string: "As It Was Written\nStore intelligently. Reconstruct faithfully.\n\nAdaptive Computational Optical Storage Engine",
                        attributes: [
                            .font: NSFont.systemFont(ofSize: 11),
                            .foregroundColor: NSColor.secondaryLabelColor
                        ]
                    )
                    var options: [NSApplication.AboutPanelOptionKey: Any] = [
                        .applicationName: "Scriptosyne",
                        .applicationVersion: "0.3.0-alpha.1",
                        .credits: credits
                    ]
                    if let url = Bundle.main.url(forResource: "ScriptosyneEmblem", withExtension: "png"),
                       let img = NSImage(contentsOf: url) {
                        options[.applicationIcon] = img
                    }
                    NSApp.orderFrontStandardAboutPanel(options: options)
                }
            }
        }
    }
}
