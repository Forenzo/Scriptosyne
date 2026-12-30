import Foundation

/// Lightweight stdio JSON-RPC v1.0 client for the shared Rust `scs gui-engine`.
/// Contains zero storage, compression, or recording logic.
final class EngineClient {
    struct ProgressEvent {
        let phase: String
        let percent: Int
        let message: String
        let cancellable: Bool
    }

    struct RpcResponse {
        let ok: Bool
        let data: [String: Any]
        let errorCode: String?
        let errorMessage: String?
    }

    private let workspace: String
    private let scsBinaryPath: String
    private var nextId: UInt64 = 1
    private var activeProcess: Process?
    private var activeStdin: FileHandle?
    private let lock = NSLock()

    init(workspace: String) {
        self.workspace = workspace
        self.scsBinaryPath = EngineClient.locateScsBinary()
    }

    static func locateScsBinary() -> String {
        if let bundled = Bundle.main.executableURL?
            .deletingLastPathComponent()
            .appendingPathComponent("scs").path,
           FileManager.default.isExecutableFile(atPath: bundled) {
            return bundled
        }
        for candidate in [
            "/usr/local/bin/scs",
            "/opt/homebrew/bin/scs",
            FileManager.default.currentDirectoryPath + "/target/release/scs"
        ] {
            if FileManager.default.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return "scs"
    }

    /// Run a single engine command on a background queue, streaming progress events
    /// and releasing process resources immediately upon completion.
    func call(
        cmd: String,
        params: [String: Any] = [:],
        onProgress: ((ProgressEvent) -> Void)? = nil,
        completion: @escaping (RpcResponse) -> Void
    ) {
        DispatchQueue.global(qos: .userInitiated).async {
            let response = self.callSync(cmd: cmd, params: params, onProgress: onProgress)
            DispatchQueue.main.async {
                completion(response)
            }
        }
    }

    func requestCancel() {
        lock.lock()
        let stdin = activeStdin
        lock.unlock()
        guard let stdin = stdin else { return }
        let payload = "{\"id\":999999,\"protocol\":\"1.0\",\"cmd\":\"cancel\"}\n"
        if let data = payload.data(using: .utf8) {
            try? stdin.write(contentsOf: data)
        }
    }

    private func callSync(
        cmd: String,
        params: [String: Any],
        onProgress: ((ProgressEvent) -> Void)?
    ) -> RpcResponse {
        let proc = Process()
        let inPipe = Pipe()
        let outPipe = Pipe()

        if scsBinaryPath.contains("/") {
            proc.executableURL = URL(fileURLWithPath: scsBinaryPath)
            proc.arguments = ["--workspace", workspace, "gui-engine"]
        } else {
            proc.executableURL = URL(fileURLWithPath: "/usr/bin/env")
            proc.arguments = [scsBinaryPath, "--workspace", workspace, "gui-engine"]
        }
        proc.standardInput = inPipe
        proc.standardOutput = outPipe
        proc.standardError = FileHandle.nullDevice

        do {
            try proc.run()
        } catch {
            return RpcResponse(
                ok: false,
                data: [:],
                errorCode: "ENGINE_LAUNCH_FAILED",
                errorMessage: "Cannot launch scs engine (\(scsBinaryPath)): \(error.localizedDescription)"
            )
        }

        lock.lock()
        let reqId = nextId
        nextId += 1
        activeProcess = proc
        activeStdin = inPipe.fileHandleForWriting
        lock.unlock()

        defer {
            lock.lock()
            activeProcess = nil
            activeStdin = nil
            lock.unlock()
            try? inPipe.fileHandleForWriting.close()
            proc.waitUntilExit()
        }

        let reqObj: [String: Any] = [
            "id": reqId,
            "protocol": "1.0",
            "cmd": cmd,
            "params": params
        ]
        guard let reqData = try? JSONSerialization.data(withJSONObject: reqObj),
              var reqStr = String(data: reqData, encoding: .utf8) else {
            return RpcResponse(ok: false, data: [:], errorCode: "ENCODE_ERROR", errorMessage: "Failed to encode JSON request")
        }
        reqStr.append("\n{\"id\":0,\"protocol\":\"1.0\",\"cmd\":\"shutdown\"}\n")
        if let bytes = reqStr.data(using: .utf8) {
            try? inPipe.fileHandleForWriting.write(contentsOf: bytes)
        }

        let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
        guard let output = String(data: outData, encoding: .utf8) else {
            return RpcResponse(ok: false, data: [:], errorCode: "EMPTY_RESPONSE", errorMessage: "No output from engine")
        }

        var finalResp: RpcResponse?
        for rawLine in output.split(separator: "\n") {
            guard let lineData = rawLine.data(using: .utf8),
                  let obj = (try? JSONSerialization.jsonObject(with: lineData)) as? [String: Any] else {
                continue
            }
            let type = obj["type"] as? String ?? ""
            if type == "event", (obj["event"] as? String) == "progress" {
                let ev = ProgressEvent(
                    phase: obj["phase"] as? String ?? "",
                    percent: obj["percent"] as? Int ?? 0,
                    message: obj["message"] as? String ?? "",
                    cancellable: obj["cancellable"] as? Bool ?? false
                )
                if let cb = onProgress {
                    DispatchQueue.main.async { cb(ev) }
                }
            } else if type == "response", (obj["id"] as? UInt64) == reqId {
                let ok = obj["ok"] as? Bool ?? false
                let data = obj["data"] as? [String: Any] ?? [:]
                let err = obj["error"] as? [String: Any]
                finalResp = RpcResponse(
                    ok: ok,
                    data: data,
                    errorCode: err?["code"] as? String,
                    errorMessage: err?["message"] as? String
                )
            }
        }

        return finalResp ?? RpcResponse(
            ok: false,
            data: [:],
            errorCode: "NO_RESPONSE",
            errorMessage: "Engine exited without returning a response"
        )
    }
}
